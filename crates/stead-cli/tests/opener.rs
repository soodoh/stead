//! Opening a web address with the platform's command, which here is a script.

mod common;

use std::fs;
use std::io::ErrorKind;

use common::{Scratch, wait_for, write_script};
use stead_cli::opener::Opener;

const URL: &str = "https://github.com/soodoh/stead/pull/57?a=1&b=$(date)";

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
