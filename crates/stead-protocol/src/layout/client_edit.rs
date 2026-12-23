//! [`ThreadLayout::check_client_edit`]: what a client's edit may not do to the Tabs that aren't
//! terminal Tabs.

use std::collections::{HashMap, HashSet};
use std::fmt;

use serde_json::Value;

use super::{Tab, TabId, TabKind, ThreadLayout};

/// What a client's edit did to a Tab that isn't a terminal Tab, which no client's edit may do.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ClientEditRefusal {
    /// It added this Tab.
    TabAdded(TabId),
    /// It removed this Tab.
    TabRemoved(TabId),
    /// It changed this Tab, or turned it into a terminal Tab, or a terminal Tab into it.
    TabChanged(TabId),
}

impl fmt::Display for ClientEditRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (did, tab) = match self {
            Self::TabAdded(tab) => ("add", tab),
            Self::TabRemoved(tab) => ("remove", tab),
            Self::TabChanged(tab) => ("change", tab),
        };
        write!(
            f,
            "a layout edit can't {did} Tab {tab}, because it isn't a terminal Tab"
        )
    }
}

impl std::error::Error for ClientEditRefusal {}

impl ThreadLayout {
    /// Checks a client's edit of this document, which is the stored one: `edited` has the same
    /// Tabs that aren't terminal Tabs, each unchanged. They may be in another order. Both
    /// documents are valid.
    ///
    /// This holds for every kind but `terminal`, whether or not this build knows it. Each such
    /// kind has its own requests to open, change and close its Tabs.
    pub fn check_client_edit(&self, edited: &Self) -> Result<(), ClientEditRefusal> {
        let stored: HashMap<_, _> = self.tabs.iter().map(|tab| (&tab.id, tab)).collect();
        for tab in &edited.tabs {
            match stored.get(&tab.id) {
                None if !tab.is_terminal() => {
                    return Err(ClientEditRefusal::TabAdded(tab.id.clone()));
                }
                Some(before)
                    if !(before.is_terminal() && tab.is_terminal()) && !before.is_same(tab) =>
                {
                    return Err(ClientEditRefusal::TabChanged(tab.id.clone()));
                }
                _ => {}
            }
        }
        let kept: HashSet<_> = edited.tabs.iter().map(|tab| &tab.id).collect();
        match self
            .tabs
            .iter()
            .find(|tab| !tab.is_terminal() && !kept.contains(&tab.id))
        {
            Some(removed) => Err(ClientEditRefusal::TabRemoved(removed.id.clone())),
            None => Ok(()),
        }
    }
}

impl Tab {
    fn is_terminal(&self) -> bool {
        matches!(self.kind, TabKind::Terminal { .. })
    }

    /// Whether `edited` is this Tab as a client would send it back.
    fn is_same(&self, edited: &Self) -> bool {
        let json = |tab| serde_json::to_value(tab).expect("a Tab always encodes");
        same_json(&json(self), &json(edited))
    }
}

/// Whether `edited` is `stored` as a client would send it back. JavaScript has one number type,
/// so the TypeScript client sends a stored `1.0` back as `1`, which any reader of a float takes.
/// No client turns `1` into `1.0`, which a reader of an integer refuses, so that is a change.
fn same_json(stored: &Value, edited: &Value) -> bool {
    match (stored, edited) {
        (Value::Number(stored), Value::Number(edited)) => {
            stored == edited || (stored.is_f64() && stored.as_f64() == edited.as_f64())
        }
        (Value::Array(stored), Value::Array(edited)) => {
            stored.len() == edited.len() && stored.iter().zip(edited).all(|(a, b)| same_json(a, b))
        }
        (Value::Object(stored), Value::Object(edited)) => {
            stored.len() == edited.len()
                && stored
                    .iter()
                    .all(|(key, a)| edited.get(key).is_some_and(|b| same_json(a, b)))
        }
        _ => stored == edited,
    }
}
