//! Opening a web address with the platform's command, which here is a script.

mod common;

use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use common::{Scratch, wait_for, write_script};
use stead_cli::config::LoadedConfig;
use stead_cli::opener::{
    OpenKind, Opener, RaiseCommand, is_ssh_env, plan_raise, resolve_local_image_path,
};

const URL: &str = "https://github.com/soodoh/stead/pull/57?a=1&b=$(date)";

#[test]
fn plan_raise_uses_bundle_id_on_macos_and_activation_token_on_linux() {
    assert_eq!(
        plan_raise(true, Some("com.mitchellh.ghostty"), Some("tok")),
        Some(RaiseCommand::MacOsBundle(
            "com.mitchellh.ghostty".to_owned()
        ))
    );
    assert_eq!(plan_raise(true, None, Some("tok")), None);
    assert_eq!(plan_raise(true, Some("  "), Some("tok")), None);
    assert_eq!(plan_raise(true, Some("-a"), None), None);
    assert_eq!(plan_raise(true, Some("bad id"), None), None);

    assert_eq!(
        plan_raise(false, Some("com.mitchellh.ghostty"), Some("tok-123")),
        Some(RaiseCommand::LinuxActivation {
            token: "tok-123".to_owned()
        })
    );
    assert_eq!(plan_raise(false, Some("com.mitchellh.ghostty"), None), None);
    assert_eq!(plan_raise(false, None, Some("  ")), None);
    assert_eq!(plan_raise(false, None, Some("bad\ntok")), None);
}

#[test]
fn raise_passes_bundle_id_on_macos_and_activation_token_on_linux() {
    let scratch = Scratch::new("raise");
    let script = scratch.root.join("raise");
    write_script(
        &script,
        "#!/bin/sh\nprintf '%s|%s|%s\\n' \"$1\" \"$2\" \"${XDG_ACTIVATION_TOKEN:-}\" > \"$0.tmp\"\nmv \"$0.tmp\" \"$0.got\"\n",
    );
    let opener = Opener::new(&script).with_raise_command(&script);

    opener
        .raise_with_env(true, Some("com.mitchellh.ghostty"), Some("ignored"))
        .unwrap();
    let got = wait_for(|| fs::read_to_string(scratch.root.join("raise.got")).ok());
    assert_eq!(got, Some("-b|com.mitchellh.ghostty|\n".to_owned()));
    fs::remove_file(scratch.root.join("raise.got")).unwrap();

    opener
        .raise_with_env(false, Some("ignored"), Some("xdg-tok-42"))
        .unwrap();
    let got = wait_for(|| fs::read_to_string(scratch.root.join("raise.got")).ok());
    assert_eq!(got, Some("||xdg-tok-42\n".to_owned()));
    fs::remove_file(scratch.root.join("raise.got")).unwrap();

    // Missing inputs and missing raise command safely no-op.
    opener.raise_with_env(true, None, Some("tok")).unwrap();
    opener.raise_with_env(false, Some("id"), None).unwrap();
    Opener::new("/no/such/command")
        .raise_with_env(false, None, Some("tok"))
        .unwrap();
    assert!(!scratch.root.join("raise.got").exists());
}

#[test]
fn configured_linux_raise_command_runs_from_config_with_activation_token() {
    let scratch = Scratch::new("raise-config");
    let script = scratch.root.join("raise");
    write_script(
        &script,
        "#!/bin/sh\nprintf '%s|%s|%s\\n' \"$1\" \"$2\" \"${XDG_ACTIVATION_TOKEN:-}\" > \"$0.tmp\"\nmv \"$0.tmp\" \"$0.got\"\n",
    );
    let toml = format!(
        "[terminal]\nraise_command = [{:?}, \"launch\", \"org.example.Terminal\"]\n",
        script.to_str().unwrap()
    );
    let loaded: LoadedConfig = toml.parse().unwrap();
    assert_eq!(loaded.warnings, []);
    let opener = Opener::default();

    opener
        .raise_with_env_and_args(
            false,
            Some("ignored"),
            Some("tok-cfg"),
            &loaded.config.terminal.raise_command,
        )
        .unwrap();
    let got = wait_for(|| fs::read_to_string(scratch.root.join("raise.got")).ok());
    assert_eq!(
        got,
        Some("launch|org.example.Terminal|tok-cfg\n".to_owned())
    );
    fs::remove_file(scratch.root.join("raise.got")).unwrap();

    // On Linux, `Opener::default().raise_with(...)` is the exact production call in `tui.rs`.
    #[cfg(not(target_os = "macos"))]
    {
        opener
            .raise_with(&loaded.config.terminal.raise_command, Some("tok-prod"))
            .unwrap();
        let got = wait_for(|| fs::read_to_string(scratch.root.join("raise.got")).ok());
        assert_eq!(
            got,
            Some("launch|org.example.Terminal|tok-prod\n".to_owned())
        );
        fs::remove_file(scratch.root.join("raise.got")).unwrap();
    }

    // Empty or blank config, or missing token, safely no-ops.
    opener
        .raise_with_env_and_args(false, None, Some("tok"), &[])
        .unwrap();
    opener
        .raise_with_env_and_args(false, None, Some("tok"), &["   ".to_owned()])
        .unwrap();
    opener
        .raise_with_env_and_args(false, None, None, &loaded.config.terminal.raise_command)
        .unwrap();
    assert!(!scratch.root.join("raise.got").exists());

    // macOS ignores Linux `terminal.raise_command` and runs its bundle opener command.
    Opener::new(&script)
        .with_raise_command(&script)
        .raise_with_env_and_args(
            true,
            Some("com.mitchellh.ghostty"),
            Some("ignored"),
            &["/no/such/linux/cmd".to_owned()],
        )
        .unwrap();
    let got = wait_for(|| fs::read_to_string(scratch.root.join("raise.got")).ok());
    assert_eq!(got, Some("-b|com.mitchellh.ghostty|\n".to_owned()));
}

#[test]
fn the_command_gets_the_address_as_it_is() {
    let scratch = Scratch::new("opener");
    let script = scratch.root.join("open");
    // It is whole once it has its name.
    write_script(
        &script,
        "#!/bin/sh\nprintf '%s\\n' \"$#\" \"$1\" > \"$0.tmp\"\nmv \"$0.tmp\" \"$0.got\"\n",
    );
    let opener = Opener::new(&script);
    opener.open(URL).unwrap();
    let got = wait_for(|| fs::read_to_string(scratch.root.join("open.got")).ok());
    assert_eq!(got, Some(format!("1\n{URL}\n")));
}

#[test]
fn a_command_that_fails_later_is_reported_once() {
    let scratch = Scratch::new("opener");
    let script = scratch.root.join("open");
    write_script(&script, "#!/bin/sh\nexit 3\n");
    let opener = Opener::new(&script);
    assert_eq!(opener.failure(), None);
    opener.open(URL).unwrap();
    let failure = wait_for(|| opener.failure()).unwrap();
    assert!(failure.ends_with("ended with exit status: 3"), "{failure}");
    assert_eq!(opener.failure(), None);
}

#[test]
fn a_missing_command_and_what_is_no_web_address_are_refused() {
    let opener = Opener::new("/no/such/command");
    let missing = opener.open(URL).unwrap_err();
    assert_eq!(missing.kind(), ErrorKind::NotFound);
    assert!(missing.to_string().starts_with("/no/such/command: "));
    for url in [
        "",
        "/etc/passwd",
        "file:///etc/passwd",
        "--help",
        "javascript:0",
    ] {
        let refused = opener.open(url).unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::InvalidInput, "{url}");
    }
}

#[test]
fn is_ssh_env_checks_standard_non_empty_ssh_variables() {
    assert!(!is_ssh_env(None, None, None));
    assert!(!is_ssh_env(
        Some(OsStr::new("")),
        Some(OsStr::new("")),
        Some(OsStr::new(""))
    ));
    assert!(is_ssh_env(Some(OsStr::new("/dev/pts/3")), None, None));
    assert!(is_ssh_env(
        None,
        Some(OsStr::new("1.2.3.4 123 5.6.7.8 22")),
        None
    ));
    assert!(is_ssh_env(None, None, Some(OsStr::new("1.2.3.4 123 22"))));
}

#[test]
fn open_path_passes_paths_verbatim_and_guards_leading_dashes() {
    let scratch = Scratch::new("opener-path");
    let script = scratch.root.join("open");
    write_script(
        &script,
        "#!/bin/sh\nprintf '%s\\n' \"$#\" \"$1\" > \"$0.tmp\"\nmv \"$0.tmp\" \"$0.got\"\n",
    );
    let opener = Opener::new(&script);

    let weird = scratch.root.join("my chart $(date).png");
    opener.open_path(&weird).unwrap();
    let got = wait_for(|| fs::read_to_string(scratch.root.join("open.got")).ok());
    assert_eq!(got, Some(format!("1\n{}\n", weird.display())));
    fs::remove_file(scratch.root.join("open.got")).unwrap();

    for (input, expected) in [
        ("-chart.png", "./-chart.png"),
        ("shot:1.png", "./shot:1.png"),
        ("ssh://host", "./ssh://host"),
        ("https://evil.example", "./https://evil.example"),
        ("mailto:x@y", "./mailto:x@y"),
        ("out/chart.png", "./out/chart.png"),
        ("./already.png", "./already.png"),
        ("../parent.png", "../parent.png"),
        (".", "."),
        ("..", ".."),
    ] {
        opener.open_path(Path::new(input)).unwrap();
        let got = wait_for(|| fs::read_to_string(scratch.root.join("open.got")).ok());
        assert_eq!(got, Some(format!("1\n{expected}\n")), "{input}");
        fs::remove_file(scratch.root.join("open.got")).unwrap();
    }
}

#[test]
fn resolve_local_image_path_handles_timestamps_and_url_schemes() {
    for (dest, expected) in [
        (
            "2026-01-01T12:30:00.png",
            Some("/work/2026-01-01T12:30:00.png"),
        ),
        ("12:30.png", Some("/work/12:30.png")),
        ("out/shot:1.png", Some("/work/out/shot:1.png")),
        (
            "/abs/2026-01-01T12:30:00.png",
            Some("/abs/2026-01-01T12:30:00.png"),
        ),
        ("//cdn.example.com/pic.png", None),
        ("https://example.com/pic.png", None),
        ("http://example.com/pic.png", None),
        ("ftp://example.com/pic.png", None),
        ("file:///tmp/pic.png", None),
        ("data:image/png;base64,AA==", None),
        ("mailto:a@b.com", None),
        ("#section", None),
        ("", None),
    ] {
        assert_eq!(
            resolve_local_image_path("/work", dest),
            expected.map(PathBuf::from),
            "{dest}"
        );
    }
}

#[test]
fn open_path_rejects_empty_and_reports_late_failure_kind() {
    let opener = Opener::new("/no/such/command");
    assert_eq!(
        opener.open_path(Path::new("")).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );

    let scratch = Scratch::new("opener-path-fail");
    let script = scratch.root.join("open");
    write_script(&script, "#!/bin/sh\nexit 7\n");
    let opener = Opener::new(&script);
    opener.open_path(Path::new("/tmp/x.png")).unwrap();
    let (kind, failure) = wait_for(|| opener.take_failure()).unwrap();
    assert_eq!(kind, OpenKind::Path);
    assert!(failure.ends_with("ended with exit status: 7"), "{failure}");
    assert_eq!(opener.take_failure(), None);
}
