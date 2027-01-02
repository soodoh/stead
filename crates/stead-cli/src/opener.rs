//! Opens web addresses in the user's browser, opens local files in the system's viewer, and raises
//! the terminal app after a notification click, with the platform's own command.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, BufReader, ErrorKind, Read, Seek};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;

use imagesize::{Compression, ImageType};
use stead_protocol::thread_log::ImageDimensions;

use crate::text::is_url;

/// What `stead` found when inspecting a local markdown image path without copying it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocalImage {
    /// A readable regular file at `path`.
    Found {
        /// The resolved path on disk.
        path: PathBuf,
        /// What the file appears to be, such as `image/png`.
        media_type: String,
        /// How large the image is, when `imagesize` can read its header.
        dimensions: Option<ImageDimensions>,
        /// The file's size in bytes.
        size: u64,
    },
    /// No regular file exists at the path.
    Missing,
    /// The file could not be read.
    Unreadable(String),
}

/// Resolves a markdown image target against `cwd`, returning `None` for web addresses,
/// protocol-relative URLs, and other RFC 3986 URL schemes so Stead never downloads or opens them
/// as paths.
pub fn resolve_local_image_path(cwd: &str, dest: &str) -> Option<PathBuf> {
    let dest = dest.trim();
    if dest.is_empty()
        || dest.starts_with('#')
        || dest.starts_with("//")
        || is_url(dest)
        || dest.contains("://")
    {
        return None;
    }
    if let Some((scheme, _)) = dest.split_once(':')
        && scheme.len() > 1
        && scheme.as_bytes()[0].is_ascii_alphabetic()
        && !scheme.contains('/')
        && scheme
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'))
    {
        return None;
    }
    let path = Path::new(dest);
    Some(if path.is_absolute() {
        path.to_path_buf()
    } else {
        Path::new(cwd).join(path)
    })
}

/// Reads metadata and image header bytes from `path` in place without copying the file.
pub fn probe_local_image(path: &Path) -> LocalImage {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return LocalImage::Missing,
        Err(error) => return LocalImage::Unreadable(error.to_string()),
    };
    if !metadata.is_file() {
        return LocalImage::Missing;
    }
    let size = metadata.len();
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return LocalImage::Missing,
        Err(error) => return LocalImage::Unreadable(error.to_string()),
    };
    let mut head = Vec::with_capacity(64);
    if let Err(error) = file.by_ref().take(64).read_to_end(&mut head) {
        return LocalImage::Unreadable(error.to_string());
    }
    let media_type = sniff_media_type(&head, path);
    let dimensions = if media_type.starts_with("image/") && media_type != "image/svg+xml" {
        file.rewind().ok().and_then(|()| {
            let mut reader = BufReader::new(file);
            imagesize::reader_size(&mut reader).ok().and_then(|dims| {
                Some(ImageDimensions {
                    width: dims.width.try_into().ok()?,
                    height: dims.height.try_into().ok()?,
                })
            })
        })
    } else {
        None
    };
    LocalImage::Found {
        path: path.to_path_buf(),
        media_type,
        dimensions,
        size,
    }
}

/// What the first bytes of a file say that it is, if it is an image or a PDF.
pub(crate) fn sniff_content(head: &[u8]) -> Option<&'static str> {
    match imagesize::image_type(head) {
        Ok(ImageType::Png) => Some("image/png"),
        Ok(ImageType::Jpeg) => Some("image/jpeg"),
        Ok(ImageType::Gif) => Some("image/gif"),
        Ok(ImageType::Webp) => Some("image/webp"),
        Ok(ImageType::Tiff) => Some("image/tiff"),
        Ok(ImageType::Heif(Compression::Av1)) => Some("image/avif"),
        Ok(ImageType::Heif(Compression::Hevc)) => Some("image/heic"),
        Ok(ImageType::Bmp) if is_bmp(head) => Some("image/bmp"),
        _ if head.starts_with(b"%PDF-") => Some("application/pdf"),
        _ => None,
    }
}

fn sniff_media_type(head: &[u8], path: &Path) -> String {
    if let Some(media_type) = sniff_content(head) {
        return media_type.to_owned();
    }
    let extension = path
        .extension()
        .and_then(OsStr::to_str)
        .map(str::to_ascii_lowercase);
    let from_extension = match extension.as_deref() {
        Some("png") => Some("image/png"),
        Some("jpg" | "jpeg") => Some("image/jpeg"),
        Some("gif") => Some("image/gif"),
        Some("webp") => Some("image/webp"),
        Some("tiff" | "tif") => Some("image/tiff"),
        Some("avif") => Some("image/avif"),
        Some("heic") => Some("image/heic"),
        Some("bmp") => Some("image/bmp"),
        Some("svg") => Some("image/svg+xml"),
        Some("pdf") => Some("application/pdf"),
        _ => None,
    };
    from_extension
        .unwrap_or("application/octet-stream")
        .to_owned()
}

fn is_bmp(bytes: &[u8]) -> bool {
    let header = bytes.get(14..18).and_then(|len| len.try_into().ok());
    matches!(
        header.map(u32::from_le_bytes),
        Some(12 | 40 | 52 | 56 | 108 | 124)
    )
}

/// What an [`Opener`] launch was asked to open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenKind {
    /// A web address in the user's browser.
    Url,
    /// A local file path in the system's viewer.
    Path,
}

/// Whether `stead` appears to be running inside an SSH session from explicit environment values.
pub fn is_ssh_env(
    ssh_tty: Option<&OsStr>,
    ssh_connection: Option<&OsStr>,
    ssh_client: Option<&OsStr>,
) -> bool {
    [ssh_tty, ssh_connection, ssh_client]
        .into_iter()
        .flatten()
        .any(|value| !value.is_empty())
}

/// Whether `stead` appears to be running inside an SSH session.
pub fn is_ssh() -> bool {
    let tty = std::env::var_os("SSH_TTY");
    let connection = std::env::var_os("SSH_CONNECTION");
    let client = std::env::var_os("SSH_CLIENT");
    is_ssh_env(tty.as_deref(), connection.as_deref(), client.as_deref())
}

/// The command that opens an address in the default browser.
const PLATFORM_COMMAND: &str = if cfg!(target_os = "macos") {
    "open"
} else {
    "xdg-open"
};

/// The default command that raises the terminal app. On Linux there is no universal standalone CLI
/// binary that consumes `XDG_ACTIVATION_TOKEN`, so raising runs `terminal.raise_command` from
/// `config.toml` when set and no-ops otherwise.
const PLATFORM_RAISE_COMMAND: Option<&str> = if cfg!(target_os = "macos") {
    Some("open")
} else {
    None
};

/// How to ask the desktop to raise the terminal app that runs `stead`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RaiseCommand {
    /// macOS: run `open -b <bundle_id>` when `$__CFBundleIdentifier` is set.
    MacOsBundle(String),
    /// Linux: raise using the `XDG_ACTIVATION_TOKEN` passed by Steady with the click.
    LinuxActivation {
        /// The activation token from the desktop notification click.
        token: String,
    },
}

/// Decides how to raise the terminal app from the platform, macOS bundle identifier, and Linux
/// activation token. Performs zero multiplexer detection or queries (ADR 0004).
pub fn plan_raise(
    is_macos: bool,
    bundle_id: Option<&str>,
    activation_token: Option<&str>,
) -> Option<RaiseCommand> {
    if is_macos {
        let bundle_id = bundle_id.map(str::trim).filter(|id| {
            !id.is_empty()
                && !id.starts_with('-')
                && !id.chars().any(|ch| ch.is_control() || ch.is_whitespace())
        })?;
        return Some(RaiseCommand::MacOsBundle(bundle_id.to_owned()));
    }
    let token = activation_token
        .map(str::trim)
        .filter(|token| !token.is_empty() && !token.chars().any(char::is_control))?;
    Some(RaiseCommand::LinuxActivation {
        token: token.to_owned(),
    })
}

/// Opens addresses, opens local files, and raises the terminal app with commands, without waiting
/// for them.
#[derive(Debug)]
pub struct Opener {
    command: OsString,
    raise_command: Option<Vec<OsString>>,
    failed: Sender<(OpenKind, String)>,
    failures: Receiver<(OpenKind, String)>,
}

impl Default for Opener {
    /// The platform's: `open` on macOS and `xdg-open` elsewhere (and `open -b` for raising on
    /// macOS).
    fn default() -> Self {
        let mut opener = Self::new(PLATFORM_COMMAND);
        opener.raise_command = PLATFORM_RAISE_COMMAND.map(|command| vec![OsString::from(command)]);
        opener
    }
}

impl Opener {
    /// An opener that runs `command` with the address for its argument.
    pub fn new(command: impl Into<OsString>) -> Self {
        let (failed, failures) = channel();
        Self {
            command: command.into(),
            raise_command: None,
            failed,
            failures,
        }
    }

    /// Configures the command used to raise the terminal app.
    pub fn with_raise_command(mut self, command: impl Into<OsString>) -> Self {
        self.raise_command = Some(vec![command.into()]);
        self
    }

    /// Starts opening `url`. If the command fails later, [`failure`](Self::failure) or
    /// [`take_failure`](Self::take_failure) says so.
    pub fn open(&self, url: &str) -> io::Result<()> {
        // The command would open files and start programs as well, and pages show what others
        // have written.
        if !is_url(url) {
            let refusal = format!("{url:?} is no web address");
            return Err(io::Error::new(ErrorKind::InvalidInput, refusal));
        }
        self.spawn_open(OpenKind::Url, OsStr::new(url))
    }

    /// Starts opening local file `path` in the system's viewer. If the command fails later,
    /// [`failure`](Self::failure) or [`take_failure`](Self::take_failure) says so.
    pub fn open_path(&self, path: &Path) -> io::Result<()> {
        if path.as_os_str().is_empty() {
            return Err(io::Error::new(ErrorKind::InvalidInput, "the path is empty"));
        }
        // Prefix `./` on relative paths so leading `-` is never parsed as an option and any `:`
        // before `/` is never dispatched as a URL scheme by `open` or `xdg-open`.
        let bytes = path.as_os_str().as_encoded_bytes();
        if path.is_relative()
            && bytes != b"."
            && bytes != b".."
            && !bytes.starts_with(b"./")
            && !bytes.starts_with(b"../")
        {
            let mut prefixed = OsString::from("./");
            prefixed.push(path.as_os_str());
            return self.spawn_open(OpenKind::Path, &prefixed);
        }
        self.spawn_open(OpenKind::Path, path.as_os_str())
    }

    fn spawn_open(&self, kind: OpenKind, arg: &OsStr) -> io::Result<()> {
        let name = self.command.to_string_lossy().into_owned();
        let mut child = Command::new(&self.command)
            .arg(arg)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // In the background of the terminal, a text viewer can't take it from the TUI.
            .process_group(0)
            .spawn()
            .map_err(|error| io::Error::new(error.kind(), format!("{name}: {error}")))?;
        let failed = self.failed.clone();
        // Some viewers only return once they are closed.
        thread::spawn(move || {
            let failure = match child.wait() {
                Ok(status) if status.success() => return,
                Ok(status) => format!("{name} ended with {status}"),
                Err(error) => format!("{name}: {error}"),
            };
            // It fails only once `stead` is done.
            let _ = failed.send((kind, failure));
        });
        Ok(())
    }

    /// Raises the terminal app using `$__CFBundleIdentifier` on macOS or `activation_token` on
    /// Linux, and no-ops otherwise.
    pub fn raise(&self, activation_token: Option<&str>) -> io::Result<()> {
        self.raise_with(&[], activation_token)
    }

    /// Raises the terminal app using `$__CFBundleIdentifier` on macOS, or `configured` (falling
    /// back to this opener's default raise command) with `XDG_ACTIVATION_TOKEN` set on Linux, and
    /// no-ops otherwise.
    pub fn raise_with(
        &self,
        configured: &[String],
        activation_token: Option<&str>,
    ) -> io::Result<()> {
        let bundle_id = if cfg!(target_os = "macos") {
            std::env::var("__CFBundleIdentifier").ok()
        } else {
            None
        };
        self.raise_with_env_and_args(
            cfg!(target_os = "macos"),
            bundle_id.as_deref(),
            activation_token,
            configured,
        )
    }

    /// Raises the terminal app from explicit platform inputs without reading process environment
    /// variables.
    pub fn raise_with_env(
        &self,
        is_macos: bool,
        bundle_id: Option<&str>,
        activation_token: Option<&str>,
    ) -> io::Result<()> {
        self.raise_with_env_and_args(is_macos, bundle_id, activation_token, &[])
    }

    /// Like [`raise_with_env`](Self::raise_with_env), overriding the Linux command and arguments
    /// when `configured` is non-empty.
    pub fn raise_with_env_and_args(
        &self,
        is_macos: bool,
        bundle_id: Option<&str>,
        activation_token: Option<&str>,
        configured: &[String],
    ) -> io::Result<()> {
        let Some(plan) = plan_raise(is_macos, bundle_id, activation_token) else {
            return Ok(());
        };
        let owned_command: Option<Vec<OsString>> = if !is_macos && !configured.is_empty() {
            configured
                .first()
                .is_some_and(|program| !program.trim().is_empty())
                .then(|| configured.iter().map(OsString::from).collect())
        } else {
            None
        };
        let command = match owned_command.as_deref().or(self.raise_command.as_deref()) {
            Some(command) if !command.is_empty() => command,
            _ => return Ok(()),
        };
        let (program, args) = (&command[0], &command[1..]);
        let mut cmd = Command::new(program);
        cmd.args(args);
        match plan {
            RaiseCommand::MacOsBundle(bundle_id) => {
                cmd.args(["-b", &bundle_id]);
            }
            RaiseCommand::LinuxActivation { token } => {
                cmd.env("XDG_ACTIVATION_TOKEN", token);
            }
        }
        let name = program.to_string_lossy().into_owned();
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .map_err(|error| io::Error::new(error.kind(), format!("{name}: {error}")))?;
        // Reap the spawned command in the background without blocking the TUI loop.
        thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }

    /// Why a command that was started has failed, and what it tried to open, if one has since the
    /// last call.
    pub fn take_failure(&self) -> Option<(OpenKind, String)> {
        self.failures.try_recv().ok()
    }

    /// Why a command that was started has failed, if one has since the last call.
    pub fn failure(&self) -> Option<String> {
        self.take_failure().map(|(_, failure)| failure)
    }
}
