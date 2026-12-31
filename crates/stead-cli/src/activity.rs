//! Pure tracking of outer terminal focus and per-connection `view_activity` reporting.
//!
//! Focus tracking uses terminal focus-in/focus-out reports (`CSI ?1004 h`) only, with zero
//! multiplexer detection or queries (ADR 0004). A terminal that never sends a focus report is
//! treated as focused so notification suppression rests on input time alone.

use std::collections::BTreeMap;
use std::time::Duration;

use stead_protocol::Timestamp;
use stead_protocol::request::{RequestBody, ViewedObject};

/// Minimum interval between consecutive `view_activity` reports for the same View on a
/// connection.
pub const DEBOUNCE: Duration = Duration::from_secs(1);

/// Tracks whether the outer terminal window has focus based strictly on `CSI ?1004 h` focus
/// reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FocusTracker {
    seen_report: bool,
    focused: bool,
}

impl Default for FocusTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl FocusTracker {
    /// Starts with no focus report received yet, treating the terminal as focused.
    pub const fn new() -> Self {
        Self {
            seen_report: false,
            focused: true,
        }
    }

    /// Records a focus-in event (`CSI I`).
    pub fn focus_gained(&mut self) {
        self.seen_report = true;
        self.focused = true;
    }

    /// Records a focus-out event (`CSI O`).
    pub fn focus_lost(&mut self) {
        self.seen_report = true;
        self.focused = false;
    }

    /// Whether the outer terminal should be treated as focused. Returns `true` until a focus-out
    /// report arrives, so a terminal that never reports focus is treated as focused.
    pub const fn is_focused(&self) -> bool {
        !self.seen_report || self.focused
    }

    /// Whether any focus-in or focus-out report has ever been received (for `stead doctor`).
    pub const fn seen_focus_report(&self) -> bool {
        self.seen_report
    }
}

/// Desired activity state for one open View.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewReport {
    /// What the View shows.
    pub object: ViewedObject,
    /// Whether the View is in the focused Pane while the outer terminal has focus.
    pub focused: bool,
    /// When the user last gave input to the client.
    pub last_input: Timestamp,
}

/// A protocol update emitted by [`ActivityTracker`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActivityUpdate {
    /// Report the current state of an open View.
    Report(ViewReport),
    /// Report that a previously reported View closed.
    Close(ViewedObject),
}

impl ActivityUpdate {
    /// Converts this update into the corresponding protocol request body.
    pub fn into_request(self) -> RequestBody {
        match self {
            Self::Report(report) => RequestBody::ViewActivity {
                object: report.object,
                focused: report.focused,
                last_input: report.last_input,
            },
            Self::Close(object) => RequestBody::ViewClose { object },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SentView {
    focused: bool,
    last_input: Timestamp,
    sent_at: Timestamp,
}

/// Debounces `view_activity` and `view_close` updates for a single Steady connection.
///
/// The first report for a View (and the first report after [`on_reconnect`](Self::on_reconnect))
/// is sent immediately. Later changes to `focused` or `last_input` for that View are sent at most
/// once per [`DEBOUNCE`] interval, keeping the latest state to flush once the window elapses.
/// Closing a View emits [`ActivityUpdate::Close`] immediately.
#[derive(Clone, Debug, Default)]
pub struct ActivityTracker {
    sent: BTreeMap<ViewedObject, SentView>,
}

impl ActivityTracker {
    /// Creates an empty tracker for a fresh connection.
    pub fn new() -> Self {
        Self::default()
    }

    /// Clears remembered state after a reconnect so every open View is reported immediately on the
    /// new connection.
    pub fn on_reconnect(&mut self) {
        self.sent.clear();
    }

    /// Clears remembered state after a disconnect.
    pub fn on_disconnect(&mut self) {
        self.sent.clear();
    }

    /// Reconciles the currently open `views` at time `now` and returns the updates to send now.
    pub fn sync(&mut self, views: &[ViewReport], now: Timestamp) -> Vec<ActivityUpdate> {
        let desired = aggregate(views);
        let mut updates = Vec::new();

        let closed: Vec<ViewedObject> = self
            .sent
            .keys()
            .filter(|object| !desired.contains_key(*object))
            .cloned()
            .collect();
        for object in closed {
            self.sent.remove(&object);
            updates.push(ActivityUpdate::Close(object));
        }

        for (object, (focused, last_input)) in desired {
            let should_send = match self.sent.get(&object) {
                None => true,
                Some(prev) if prev.focused == focused && prev.last_input == last_input => false,
                Some(prev) => debounce_elapsed(prev.sent_at, now),
            };
            if should_send {
                self.sent.insert(
                    object.clone(),
                    SentView {
                        focused,
                        last_input,
                        sent_at: now,
                    },
                );
                updates.push(ActivityUpdate::Report(ViewReport {
                    object,
                    focused,
                    last_input,
                }));
            }
        }

        updates
    }

    /// How long until the earliest deferred View update becomes eligible to send, if any.
    pub fn next_flush_delay(&self, views: &[ViewReport], now: Timestamp) -> Option<Duration> {
        let desired = aggregate(views);
        desired
            .into_iter()
            .filter_map(|(object, (focused, last_input))| {
                let prev = self.sent.get(&object)?;
                if prev.focused == focused && prev.last_input == last_input {
                    return None;
                }
                let elapsed_ms = now.unix_millis() - prev.sent_at.unix_millis();
                if elapsed_ms < 0 {
                    return Some(Duration::ZERO);
                }
                let debounce_ms = i64::try_from(DEBOUNCE.as_millis()).unwrap_or(i64::MAX);
                let remaining_ms = debounce_ms.saturating_sub(elapsed_ms);
                Some(Duration::from_millis(
                    u64::try_from(remaining_ms).unwrap_or(0),
                ))
            })
            .min()
    }
}

/// Collapses multiple Panes showing the same object on one connection into a single entry, as
/// Steady tracks one entry per `(ConnectionId, ViewedObject)`.
fn aggregate(views: &[ViewReport]) -> BTreeMap<ViewedObject, (bool, Timestamp)> {
    let mut desired: BTreeMap<ViewedObject, (bool, Timestamp)> = BTreeMap::new();
    for view in views {
        desired
            .entry(view.object.clone())
            .and_modify(|(focused, last_input)| {
                *focused |= view.focused;
                if view.last_input > *last_input {
                    *last_input = view.last_input;
                }
            })
            .or_insert((view.focused, view.last_input));
    }
    desired
}

fn debounce_elapsed(sent_at: Timestamp, now: Timestamp) -> bool {
    let elapsed_ms = now.unix_millis() - sent_at.unix_millis();
    // If the wall clock moved backwards, send now rather than stalling updates until it catches up.
    if elapsed_ms < 0 {
        return true;
    }
    u128::try_from(elapsed_ms).unwrap_or(0) >= DEBOUNCE.as_millis()
}
