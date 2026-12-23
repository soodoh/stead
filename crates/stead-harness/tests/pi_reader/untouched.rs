use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use stead_harness::reader::{GrowthCheck, SessionReader};

use crate::home::Home;

/// Every file under `dir`, with its bytes and when it changed.
fn files(dir: &Path) -> BTreeMap<PathBuf, (Vec<u8>, SystemTime)> {
    let mut found = BTreeMap::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files(&path));
        } else {
            let modified = fs::metadata(&path).unwrap().modified().unwrap();
            found.insert(path.clone(), (fs::read(&path).unwrap(), modified));
        }
    }
    found
}

#[test]
fn reading_leaves_the_home_as_it_was() {
    let home = Home::pinned();
    let before = files(home.path());
    let reader = home.reader();
    for session in reader.discover().unwrap() {
        let events = reader.read(&session.session_id, None).unwrap();
        for anchor in events
            .iter()
            .filter_map(|event| event.event.anchor.as_ref())
        {
            reader.has_grown(&session.session_id, anchor).unwrap();
        }
    }
    assert_eq!(files(home.path()), before);
}
