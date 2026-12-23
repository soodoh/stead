//! Every session reader has to run through the checks of `tests/session_checks`. [`READERS`]
//! runs them on each reader's pinned sessions, and `src` is scanned for the readers, so one
//! that isn't listed there fails.

#[path = "agy_reader/home.rs"]
#[allow(dead_code)]
mod agy_home;
mod opencode_home;
#[path = "pi_reader/home.rs"]
#[allow(dead_code)]
mod pi_home;
mod session_checks;

use std::any::type_name;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use stead_harness::reader::{GrowthCheck, SessionReader};
use syn::visit::{self, Visit};

use crate::session_checks::{check_growth, check_home};

/// One entry per reader, which runs the checks on its pinned sessions. Add a new reader here,
/// with [`home_and_growth`] when it is a `GrowthCheck` and [`home`] when it isn't.
const READERS: &[fn() -> Checked] = &[agy, opencode, pi];

fn agy() -> Checked {
    home_and_growth(&agy_home::Home::pinned().reader())
}

fn opencode() -> Checked {
    use opencode_home::{Home, V1, V2};
    home(&Home::recorded(V1).reader());
    home(&Home::recorded(V2).reader())
}

fn pi() -> Checked {
    home_and_growth(&pi_home::Home::pinned().reader())
}

/// Which reader an entry of [`READERS`] checked, and how.
struct Checked {
    reader: &'static str,
    growth: bool,
}

/// Runs `check_home`.
fn home<R: SessionReader>(reader: &R) -> Checked {
    check_home(reader);
    let name = type_name::<R>();
    Checked {
        reader: name.rsplit("::").next().unwrap(),
        growth: false,
    }
}

/// Runs `check_home`, and `check_growth` on every readable session.
fn home_and_growth<R: GrowthCheck>(reader: &R) -> Checked {
    let checked = home(reader);
    let mut sessions = reader.discover().unwrap();
    sessions.retain(|session| session.flagged.is_none());
    assert!(!sessions.is_empty(), "{}: no session", checked.reader);
    for session in sessions {
        check_growth(reader, &session.session_id);
    }
    Checked {
        growth: true,
        ..checked
    }
}

#[test]
fn every_reader_runs_through_the_checks_of_every_reader() {
    let mut listed = BTreeSet::new();
    let mut with_growth = BTreeSet::new();
    for check in READERS {
        let checked = check();
        listed.insert(checked.reader.to_owned());
        if checked.growth {
            with_growth.insert(checked.reader.to_owned());
        }
    }

    let mut impls = Impls::default();
    impls.scan(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"));
    for name in &impls.readers {
        assert!(
            listed.contains(name),
            "{name} implements SessionReader: add it to READERS in tests/readers.rs"
        );
    }
    for name in &impls.growth {
        assert!(
            with_growth.contains(name),
            "{name} implements GrowthCheck: check it with home_and_growth in READERS in \
             tests/readers.rs"
        );
    }
    // A scan that finds too little must not pass for one with nothing to complain about.
    assert_eq!(impls.readers, listed);
    assert_eq!(impls.growth, with_growth);
}

/// The types that `src` implements the reader traits for.
#[derive(Default)]
struct Impls {
    readers: BTreeSet<String>,
    growth: BTreeSet<String>,
}

const TRAITS: [&str; 2] = ["SessionReader", "GrowthCheck"];

impl Impls {
    fn scan(&mut self, dir: &Path) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                self.scan(&path);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                let text = fs::read_to_string(&path).unwrap();
                let file = syn::parse_file(&text)
                    .unwrap_or_else(|err| panic!("{}: {err}", path.display()));
                self.visit_file(&file);
            }
        }
    }
}

impl<'ast> Visit<'ast> for Impls {
    fn visit_item_impl(&mut self, node: &'ast syn::ItemImpl) {
        if let Some((_, implemented, _)) = &node.trait_ {
            let implemented = &implemented.segments.last().unwrap().ident;
            let set = match TRAITS.iter().position(|name| implemented == name) {
                Some(0) => Some(&mut self.readers),
                Some(_) => Some(&mut self.growth),
                None => None,
            };
            if let Some(set) = set {
                let syn::Type::Path(of) = &*node.self_ty else {
                    panic!("{implemented} is implemented for a type without a name");
                };
                set.insert(of.path.segments.last().unwrap().ident.to_string());
            }
        }
        visit::visit_item_impl(self, node);
    }

    // The scan can't see into macros, or follow a trait that was renamed.
    fn visit_macro(&mut self, node: &'ast syn::Macro) {
        let tokens = node.tokens.to_string();
        assert!(
            !(tokens.contains("impl") && TRAITS.iter().any(|name| tokens.contains(name))),
            "write reader impls outside macros, so that tests/readers.rs finds them: {tokens}"
        );
    }

    fn visit_use_rename(&mut self, node: &'ast syn::UseRename) {
        assert!(
            node.rename == "_" || !TRAITS.iter().any(|name| node.ident == name),
            "don't rename {}, so that tests/readers.rs finds its impls",
            node.ident
        );
    }
}
