//! The rows for what the user didn't write: a message from Stead, and what started a Turn that no
//! message started.

use ratatui::style::{Style, Stylize};
use stead_protocol::thread::BackgroundWorkKind;
use stead_protocol::thread_log::{MessageSender, SteadReasonKind, TurnCause};

use super::rows::{Row, cut, plain};
use crate::text::{one_line, wire_name};

/// What started a Turn, on one line.
pub(super) fn turn_cause(cause: &TurnCause, width: usize) -> Vec<Row> {
    let text = match cause {
        TurnCause::Message => return Vec::new(),
        TurnCause::Harness => "The Harness started this Turn".to_owned(),
        TurnCause::BackgroundWork { finished } => match finished.as_slice() {
            // It goes on, or the Harness doesn't say which of it ended.
            [] => "Background work reported".to_owned(),
            [work] => {
                let what = match work.kind {
                    BackgroundWorkKind::Command => "Background command",
                    BackgroundWorkKind::Monitor => "Background monitor",
                    BackgroundWorkKind::Subagent => "Subagent",
                    _ => "Background work",
                };
                format!("{what} finished: {}", one_line(&work.description))
            }
            several => {
                let all = several.iter().map(|work| one_line(&work.description));
                let all = all.collect::<Vec<_>>().join(", ");
                format!("Background work finished: {all}")
            }
        },
    };
    vec![cut(&text, Style::new().dim(), width)]
}

/// A message from Stead: its reasons on one line, and under that the text that the agent got
/// while it is open.
pub(super) fn message(
    sender: Option<&MessageSender>,
    text: &str,
    open: bool,
    width: usize,
) -> Vec<Row> {
    let Some(MessageSender::Stead { reasons }) = sender else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for reason in reasons {
        let name = match &reason.kind {
            SteadReasonKind::InterruptedTurn => "Continued after a restart".to_owned(),
            SteadReasonKind::LostBackgroundWork => "Background work was lost".to_owned(),
            SteadReasonKind::UsageLimitReset => "Continued after the usage limit reset".to_owned(),
            // One that only a newer build knows.
            other => {
                let name = match other {
                    SteadReasonKind::Unknown(name) => name.clone(),
                    known => wire_name(known),
                };
                let mut name = one_line(&name.replace('_', " "));
                if let Some(first) = name.get_mut(..1) {
                    first.make_ascii_uppercase();
                }
                name
            }
        };
        if !names.contains(&name) {
            names.push(name);
        }
    }
    // Steady only recognized it in a Harness session.
    if names.is_empty() {
        names.push("Automatic message".to_owned());
    }
    let mark = if open { " ⌄" } else { " ›" };
    let summary = format!("Stead · {}", names.join(", "));
    let room = width.saturating_sub(mark.chars().count());
    let mut rows = vec![cut(&summary, Style::new().dim(), room).then(mark.dim())];
    if open {
        rows.extend(plain(text, Style::new().dim(), width));
    }
    rows
}
