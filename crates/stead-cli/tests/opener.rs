//! Opening a web address with the platform's command, which here is a script.

mod common;

use std::fs;
use std::io::ErrorKind;

use common::{Scratch, wait_for, write_script};
use stead_cli::opener::{Opener, RaiseCommand, plan_raise};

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
