//! Reads the system clipboard of the machine that `stead` runs on, with the platform's own
//! commands: `wl-paste` on Wayland, `xclip` on X11, and `osascript` and `pbpaste` on macOS.
//!
//! An image is read as it is, and comes before any text that is there with it. [`Commands`] stands
//! between the commands and what is made of them, so that tests run without a clipboard.

use std::io::{self, ErrorKind, Read};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use stead_protocol::request::MAX_ATTACHMENT_LEN;

/// What is on the clipboard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Clipped {
    /// An image, as a file with this extension has it. One that is too large to attach is cut
    /// just past [`MAX_ATTACHMENT_LEN`].
    Image {
        /// Such as `png`.
        extension: &'static str,
        /// The file.
        bytes: Vec<u8>,
    },
    /// Text.
    Text(String),
    /// Neither.
    Empty,
}

/// Which clipboards there may be.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Desktop {
    /// This is macOS.
    pub is_macos: bool,
    /// There is a Wayland compositor.
    pub has_wayland: bool,
    /// There is an X server.
    pub has_x11: bool,
}

impl Desktop {
    /// What `stead` runs on.
    pub fn current() -> Self {
        let is_set = |name| std::env::var_os(name).is_some_and(|value| !value.is_empty());
        Self {
            is_macos: cfg!(target_os = "macos"),
            has_wayland: is_set("WAYLAND_DISPLAY"),
            has_x11: is_set("DISPLAY"),
        }
    }
}

/// What a command did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ran {
    /// Whether it succeeded.
    pub is_success: bool,
    /// What it wrote, cut just past the limit that it was run with.
    pub stdout: Vec<u8>,
    /// What it complained of.
    pub stderr: String,
}

/// Runs a program with arguments, and reads at most one byte more than `limit` of what it writes.
pub type Commands<'a> = dyn Fn(&str, &[&str], usize) -> io::Result<Ran> + 'a;

/// The types of image that are taken, the best first, with their extensions.
const IMAGES: [(&str, &str); 6] = [
    ("image/png", "png"),
    ("image/jpeg", "jpg"),
    ("image/webp", "webp"),
    ("image/gif", "gif"),
    ("image/bmp", "bmp"),
    ("image/tiff", "tiff"),
];

/// How long a command may take, as when whatever has the clipboard doesn't answer.
const PATIENCE: Duration = Duration::from_secs(5);

/// Reads the clipboard. The error says why it can't be.
pub fn read() -> Result<Clipped, String> {
    read_with(Desktop::current(), &|program, args, limit| {
        run(program, args, limit, PATIENCE)
    })
}

/// Reads the clipboard of `desktop` with these commands.
pub fn read_with(desktop: Desktop, run: &Commands<'_>) -> Result<Clipped, String> {
    if desktop.is_macos {
        return read_macos(run);
    }
    if desktop.has_wayland {
        match read_wayland(run) {
            // XWayland has the same clipboard.
            Err(Failed::Missing) if desktop.has_x11 => {}
            read => return read.map_err(|failed| failed.because("wl-paste", "wl-clipboard")),
        }
    }
    if desktop.has_x11 {
        let tool = if desktop.has_wayland {
            ("wl-paste", "wl-clipboard")
        } else {
            ("xclip", "xclip")
        };
        return read_x11(run).map_err(|failed| failed.because(tool.0, tool.1));
    }
    Err("there is no display, and so no clipboard".to_owned())
}

/// Why a command didn't read the clipboard.
enum Failed {
    /// It isn't installed.
    Missing,
    Other(String),
}

impl Failed {
    fn because(self, program: &str, package: &str) -> String {
        match self {
            Self::Missing => format!("{program} isn't installed (package {package})"),
            Self::Other(why) => why,
        }
    }
}

/// Runs a command which is only allowed to fail with `nothing`, which says that the clipboard has
/// nothing of the sort.
fn ask(
    run: &Commands<'_>,
    program: &str,
    args: &[&str],
    limit: usize,
    nothing: &[&str],
) -> Result<Option<Vec<u8>>, Failed> {
    let ran = run(program, args, limit).map_err(|error| match error.kind() {
        ErrorKind::NotFound => Failed::Missing,
        _ => Failed::Other(format!("{program}: {error}")),
    })?;
    if ran.is_success {
        return Ok(Some(ran.stdout));
    }
    let why = ran.stderr.lines().next().unwrap_or_default().trim();
    if nothing.iter().any(|it| why.contains(it)) {
        return Ok(None);
    }
    let why = if why.is_empty() { "it failed" } else { why };
    Err(Failed::Other(format!("{program}: {why}")))
}

/// The best image among the types that the clipboard offers.
fn best_image(types: &str) -> Option<(&'static str, &'static str)> {
    let mut images = IMAGES.into_iter();
    images.find(|(media_type, _)| types.lines().any(|it| it.trim() == *media_type))
}

fn image(extension: &'static str, bytes: Option<Vec<u8>>) -> Clipped {
    match bytes {
        Some(bytes) if !bytes.is_empty() => Clipped::Image { extension, bytes },
        _ => Clipped::Empty,
    }
}

fn text(bytes: Option<Vec<u8>>) -> Result<Clipped, Failed> {
    let bytes = bytes.unwrap_or_default();
    if bytes.len() > MAX_ATTACHMENT_LEN {
        return Err(Failed::Other("its text is over 10 MiB".to_owned()));
    }
    Ok(match String::from_utf8_lossy(&bytes) {
        text if text.is_empty() => Clipped::Empty,
        text => Clipped::Text(text.into_owned()),
    })
}

fn read_wayland(run: &Commands<'_>) -> Result<Clipped, Failed> {
    const NOTHING: [&str; 2] = ["Nothing is copied", "No selection"];
    let paste = |args: &[&str]| ask(run, "wl-paste", args, MAX_ATTACHMENT_LEN, &NOTHING);
    let Some(types) = paste(&["--list-types"])? else {
        return Ok(Clipped::Empty);
    };
    let types = String::from_utf8_lossy(&types);
    if let Some((media_type, extension)) = best_image(&types) {
        return Ok(image(extension, paste(&["--type", media_type])?));
    }
    let is_text = |it: &str| {
        it.starts_with("text/") || matches!(it.trim(), "TEXT" | "STRING" | "UTF8_STRING")
    };
    if !types.lines().any(is_text) {
        return Ok(Clipped::Empty);
    }
    text(paste(&["--no-newline", "--type", "text"])?)
}

fn read_x11(run: &Commands<'_>) -> Result<Clipped, Failed> {
    // What `xclip` says when no one has the clipboard, or not as this.
    const NOTHING: [&str; 1] = ["not available"];
    let paste = |target: &str| {
        let args = ["-selection", "clipboard", "-t", target, "-o"];
        ask(run, "xclip", &args, MAX_ATTACHMENT_LEN, &NOTHING)
    };
    let Some(types) = paste("TARGETS")? else {
        return Ok(Clipped::Empty);
    };
    match best_image(&String::from_utf8_lossy(&types)) {
        Some((media_type, extension)) => Ok(image(extension, paste(media_type)?)),
        None => text(paste("UTF8_STRING")?),
    }
}

fn read_macos(run: &Commands<'_>) -> Result<Clipped, String> {
    let failed = |failed: Failed| failed.because("osascript", "macOS");
    let script = |script: &str, limit: usize| {
        let read = ask(run, "osascript", &["-e", script], limit, &[]);
        read.map(Option::unwrap_or_default).map_err(failed)
    };
    let info = script("clipboard info", MAX_ATTACHMENT_LEN)?;
    let info = String::from_utf8_lossy(&info);
    // A file that was copied in Finder comes with its icon, so the file goes first.
    if info.contains("«class furl»") {
        let path = script(
            "POSIX path of (the clipboard as «class furl»)",
            MAX_ATTACHMENT_LEN,
        )?;
        let path = String::from_utf8_lossy(&path);
        return Ok(Clipped::Text(path.trim_end_matches('\n').to_owned()));
    }
    let images = [
        "«class PNGf»",
        "TIFF picture",
        "JPEG picture",
        "GIF picture",
    ];
    if images.iter().any(|it| info.contains(it)) {
        // It writes the file in hexadecimal, and converts what isn't a PNG.
        let written = script("the clipboard as «class PNGf»", 2 * MAX_ATTACHMENT_LEN + 64)?;
        let bytes = from_hex(&written).ok_or("osascript didn't write the image")?;
        return Ok(image("png", Some(bytes)));
    }
    let read = ask(run, "pbpaste", &[], MAX_ATTACHMENT_LEN, &[]);
    let read = read.and_then(text);
    read.map_err(|failed| failed.because("pbpaste", "macOS"))
}

/// The bytes that `osascript` writes as `«data PNGf89504E47…»`.
fn from_hex(written: &[u8]) -> Option<Vec<u8>> {
    let written = std::str::from_utf8(written).ok()?.trim_end();
    let data = written.strip_prefix("«data PNGf")?;
    // Cut short, it has no end.
    let data = data.strip_suffix('»').unwrap_or(data);
    let digit = |byte: u8| char::from(byte).to_digit(16);
    let (pairs, _) = data.as_bytes().as_chunks::<2>();
    pairs
        .iter()
        .map(|&[high, low]| u8::try_from(digit(high)? * 16 + digit(low)?).ok())
        .collect()
}

/// Runs a program, and kills it when it takes longer than `patience` or has written more than
/// `limit`.
pub fn run(program: &str, args: &[&str], limit: usize, patience: Duration) -> io::Result<Ran> {
    let mut child = Command::new(program)
        .args(args)
        // So that `pbpaste` writes UTF-8.
        .env("LC_CTYPE", "UTF-8")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = child.stdout.take().expect("piped");
    let stderr = child.stderr.take().expect("piped");
    let deadline = Instant::now() + patience;
    let written = read_apart(stdout, limit + 1);
    let complained = read_apart(stderr, 4096);
    let left = || deadline.saturating_duration_since(Instant::now());
    let stdout = written.recv_timeout(left());
    let is_cut = stdout.as_ref().is_ok_and(|read| read.len() > limit);
    if stdout.is_err() || is_cut {
        let _ = child.kill();
    }
    let status = child.wait()?;
    let stderr_read = complained.recv_timeout(left()).unwrap_or_default();
    let Ok(stdout) = stdout else {
        return Err(io::Error::new(ErrorKind::TimedOut, "it didn't answer"));
    };
    Ok(Ran {
        is_success: is_cut || status.success(),
        stdout,
        stderr: String::from_utf8_lossy(&stderr_read).into_owned(),
    })
}

/// Reads at most `limit` bytes of `pipe` in a thread of its own.
fn read_apart(pipe: impl Read + Send + 'static, limit: usize) -> mpsc::Receiver<Vec<u8>> {
    let (send, receive) = mpsc::channel();
    // What a program leaves running keeps its pipes open, so no one waits for the thread.
    thread::spawn(move || {
        let mut read = Vec::new();
        // What was read before an error is as much as there is.
        let _ = pipe.take(limit as u64).read_to_end(&mut read);
        let _ = send.send(read);
    });
    receive
}
