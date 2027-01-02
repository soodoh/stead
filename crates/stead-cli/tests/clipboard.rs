//! Reading the system clipboard, with commands that stand in for the platform's.

use std::cell::RefCell;
use std::io::{self, ErrorKind};
use std::time::Duration;

use stead_cli::clipboard::{Clipped, Desktop, Ran, read_with, run};

const WAYLAND: Desktop = Desktop {
    is_macos: false,
    has_wayland: true,
    has_x11: false,
};
const X11: Desktop = Desktop {
    is_macos: false,
    has_wayland: false,
    has_x11: true,
};
const MACOS: Desktop = Desktop {
    is_macos: true,
    has_wayland: false,
    has_x11: false,
};

/// What each command line answers: with what it writes, or with what it complains of. One that
/// isn't here isn't installed.
type Script = [(&'static str, Result<&'static str, &'static str>)];

/// Reads the clipboard of `desktop`, and returns what ran.
fn read(desktop: Desktop, script: &Script) -> (Result<Clipped, String>, Vec<String>) {
    let ran = RefCell::new(Vec::new());
    let read = read_with(desktop, &|program, args, _| {
        let line = [&[program], args].concat().join(" ");
        ran.borrow_mut().push(line.clone());
        let answer = script.iter().find(|(command, _)| *command == line);
        let Some((_, answer)) = answer else {
            return Err(io::Error::from(ErrorKind::NotFound));
        };
        Ok(match answer {
            Ok(written) => Ran {
                is_success: true,
                stdout: written.as_bytes().to_vec(),
                stderr: String::new(),
            },
            Err(complaint) => Ran {
                is_success: false,
                stdout: Vec::new(),
                stderr: (*complaint).to_owned(),
            },
        })
    });
    (read, ran.into_inner())
}

fn png(bytes: &[u8]) -> Clipped {
    Clipped::Image {
        extension: "png",
        bytes: bytes.to_vec(),
    }
}

fn text(text: &str) -> Clipped {
    Clipped::Text(text.to_owned())
}

#[test]
fn wayland_gives_the_image_before_the_text() {
    let (clipped, ran) = read(
        WAYLAND,
        &[
            (
                "wl-paste --list-types",
                Ok("text/html\nimage/jpeg\nimage/png\n"),
            ),
            ("wl-paste --type image/png", Ok("PNG")),
        ],
    );
    assert_eq!(clipped, Ok(png(b"PNG")));
    assert_eq!(ran, ["wl-paste --list-types", "wl-paste --type image/png"]);

    let (clipped, _) = read(
        WAYLAND,
        &[
            ("wl-paste --list-types", Ok("UTF8_STRING\n")),
            ("wl-paste --no-newline --type text", Ok("hello")),
        ],
    );
    assert_eq!(clipped, Ok(text("hello")));
}

#[test]
fn an_empty_clipboard_is_not_an_error() {
    let (clipped, _) = read(
        WAYLAND,
        &[("wl-paste --list-types", Err("Nothing is copied\n"))],
    );
    assert_eq!(clipped, Ok(Clipped::Empty));
    let (clipped, _) = read(
        X11,
        &[(
            "xclip -selection clipboard -t TARGETS -o",
            Err("Error: target TARGETS not available\n"),
        )],
    );
    assert_eq!(clipped, Ok(Clipped::Empty));
}

#[test]
fn x11_reads_with_xclip_also_for_a_wayland_without_wl_paste() {
    let script: &Script = &[
        (
            "xclip -selection clipboard -t TARGETS -o",
            Ok("TARGETS\nUTF8_STRING\n"),
        ),
        ("xclip -selection clipboard -t UTF8_STRING -o", Ok("from X")),
    ];
    assert_eq!(read(X11, script).0, Ok(text("from X")));
    let both = Desktop {
        has_x11: true,
        ..WAYLAND
    };
    assert_eq!(read(both, script).0, Ok(text("from X")));
}

#[test]
fn what_cannot_be_read_says_why() {
    let why = |desktop, script: &Script| read(desktop, script).0.unwrap_err();
    assert_eq!(
        why(WAYLAND, &[]),
        "wl-paste isn't installed (package wl-clipboard)"
    );
    assert_eq!(why(X11, &[]), "xclip isn't installed (package xclip)");
    assert_eq!(
        why(Desktop::default(), &[]),
        "there is no display, and so no clipboard"
    );
    assert_eq!(
        why(
            WAYLAND,
            &[("wl-paste --list-types", Err("Failed to connect\nmore"))]
        ),
        "wl-paste: Failed to connect"
    );
}

#[test]
fn macos_gives_an_image_a_copied_file_or_text() {
    let info = "osascript -e clipboard info";
    let (clipped, _) = read(
        MACOS,
        &[
            (info, Ok("«class PNGf», 4, TIFF picture, 8\n")),
            (
                "osascript -e the clipboard as «class PNGf»",
                Ok("«data PNGf89504E47»\n"),
            ),
        ],
    );
    assert_eq!(clipped, Ok(png(b"\x89PNG")));

    let (clipped, _) = read(
        MACOS,
        &[
            (info, Ok("«class furl», 40, TIFF picture, 8\n")),
            (
                "osascript -e POSIX path of (the clipboard as «class furl»)",
                Ok("/Users/me/My Shot.png\n"),
            ),
        ],
    );
    assert_eq!(clipped, Ok(text("/Users/me/My Shot.png")));

    let (clipped, _) = read(
        MACOS,
        &[(info, Ok("string, 5\n")), ("pbpaste", Ok("words"))],
    );
    assert_eq!(clipped, Ok(text("words")));
}

#[test]
fn a_command_is_cut_short_when_it_writes_or_takes_too_much() {
    let patient = Duration::from_secs(30);
    let sh = |script: &str, limit, patience| run("sh", &["-c", script], limit, patience);

    let ran = sh("printf 123456; echo no >&2; exit 1", 10, patient).unwrap();
    assert_eq!((ran.is_success, &*ran.stdout), (false, &b"123456"[..]));
    assert_eq!(ran.stderr, "no\n");

    // One byte past the limit says that there was more.
    let ran = sh("exec yes", 10, patient).unwrap();
    assert_eq!((ran.is_success, ran.stdout.len()), (true, 11));

    let error = sh("exec sleep 60", 10, Duration::from_millis(50)).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::TimedOut);

    let error = run("stead-no-such-program", &[], 10, patient).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::NotFound);
}
