//! Every session reader has to run through the checks of `tests/session_checks`. [`READERS`]
//! runs them on each reader's pinned sessions, and `src` is scanned for the readers, so one
//! that isn't listed there fails.

#[path = "agy_reader/home.rs"]
#[allow(dead_code)]
mod agy_home;
#[path = "claude_reader/home.rs"]
#[allow(dead_code)]
mod claude_home;
mod codex_home;
#[allow(dead_code)]
mod gemini_home;
mod impl_scan;
#[allow(dead_code)]
mod opencode_home;
#[path = "pi_reader/home.rs"]
#[allow(dead_code)]
mod pi_home;
mod session_checks;

use std::collections::BTreeSet;
use std::path::Path;

use stead_harness::NativeSessionId;
use stead_harness::claude::ClaudeReader;
use stead_harness::copilot::CopilotReader;
use stead_harness::reader::{GrowthCheck, SessionReader};

use crate::impl_scan::{implementors, name_of};
use crate::session_checks::{check_growth, check_home};

/// One entry per reader, which runs the checks on its pinned sessions. Add a new reader here,
/// with [`check_reader_and_growth`] when it is a `GrowthCheck` and [`check_reader`] when it
/// isn't.
const READERS: &[fn() -> Checked] = &[agy, claude, codex, copilot, gemini, opencode, pi];

fn agy() -> Checked {
    check_reader_and_growth(&agy_home::Home::pinned().reader())
}

fn claude() -> Checked {
    let checked: Vec<Checked> = claude_home::recorded()
        .into_iter()
        .map(|version| check_reader_and_growth(&ClaudeReader::new(version.join("home"))))
        .collect();
    checked.into_iter().last().unwrap()
}

fn codex() -> Checked {
    check_reader(&codex_home::recorded())
}

fn copilot() -> Checked {
    let home = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/copilot/1.0.129");
    check_reader(&CopilotReader::new(home))
}

fn gemini() -> Checked {
    check_reader(&gemini_home::Home::recorded().reader())
}

fn opencode() -> Checked {
    use opencode_home::{Home, recordings};
    let mut checked = None;
    for (version, scenario) in recordings() {
        checked = Some(check_reader(&Home::scenario(&version, &scenario).reader()));
    }
    checked.expect("no recording")
}

fn pi() -> Checked {
    check_reader_and_growth(&pi_home::Home::pinned().reader())
}

/// Which reader an entry of [`READERS`] checked, and how.
struct Checked {
    reader: String,
    growth: bool,
}

/// Runs `check_home`.
fn check_reader<R: SessionReader>(reader: &R) -> Checked {
    let name = name_of::<R>();
    assert!(!readable(reader).is_empty(), "{name}: no pinned session");
    check_home(reader);
    Checked {
        reader: name,
        growth: false,
    }
}

/// Runs `check_home`, and `check_growth` on every readable session.
fn check_reader_and_growth<R: GrowthCheck>(reader: &R) -> Checked {
    let checked = check_reader(reader);
    for session in readable(reader) {
        check_growth(reader, &session);
    }
    Checked {
        growth: true,
        ..checked
    }
}

fn readable(reader: &dyn SessionReader) -> Vec<NativeSessionId> {
    let sessions = reader.discover().unwrap().into_iter();
    sessions
        .filter(|session| session.flagged.is_none())
        .map(|session| session.session_id)
        .collect()
}

#[test]
fn every_reader_runs_through_the_checks_of_every_reader() {
    let mut listed = Impls::default();
    for check in READERS {
        let checked = check();
        if checked.growth {
            listed.growth.insert(checked.reader.clone());
        }
        listed.readers.insert(checked.reader);
    }

    let [readers, growth] = implementors(["SessionReader", "GrowthCheck"], "tests/readers.rs");
    let found = Impls { readers, growth };
    for name in &found.readers {
        assert!(
            listed.readers.contains(name),
            "{name} implements SessionReader: add it to READERS in tests/readers.rs"
        );
    }
    for name in &found.growth {
        assert!(
            listed.growth.contains(name),
            "{name} implements GrowthCheck: check it with check_reader_and_growth in READERS in \
             tests/readers.rs"
        );
    }
    // A scan that finds too little must not pass for one with nothing to complain about.
    assert_eq!(found, listed);
}

/// The names of the types that implement each reader trait.
#[derive(Debug, Default, PartialEq)]
struct Impls {
    readers: BTreeSet<String>,
    growth: BTreeSet<String>,
}
