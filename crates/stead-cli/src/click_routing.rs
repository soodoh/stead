//! Pure routing logic for incoming notification clicks.
//!
//! Routing maps a clicked notification object to focusing an existing View of the object or
//! opening one, and never answers a Needs you item.

use std::collections::BTreeMap;

use stead_protocol::Ulid;
use stead_protocol::notification::{NotificationClicked, NotificationObject};
use stead_protocol::thread::RunId;
use stead_protocol::thread_log::{ItemId, ThreadId};

use crate::config::View;
use crate::connect::EnvironmentName;

/// What a notification click asks `stead` to show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClickTarget {
    /// A Thread, optionally focusing one approval or question request item.
    Thread {
        /// The Environment the Thread belongs to.
        environment_id: Ulid,
        /// The Thread to show.
        thread_id: ThreadId,
        /// The request item to focus, when the notification was for a Needs you request.
        request_id: Option<ItemId>,
    },
    /// A Run's Needs you entry.
    Run {
        /// The Environment the Run belongs to.
        environment_id: Ulid,
        /// The Run.
        run_id: RunId,
        /// The Needs you item key carried by the click, if any.
        needs_you_id: Option<String>,
    },
    /// A Needs you item that belongs to neither a Thread nor a Run (such as a settings error).
    NeedsYou {
        /// The Environment the item belongs to.
        environment_id: Ulid,
        /// The key of the item's Environment index record.
        item_id: String,
    },
    /// A summary notification for a remote Environment.
    RemoteSummary {
        /// The remote Environment whose Threads the picker should list.
        environment: EnvironmentName,
    },
}

impl ClickTarget {
    /// Converts a protocol [`NotificationClicked`] from `environment_id` into a [`ClickTarget`],
    /// returning `None` for unknown object kinds from a newer Steady.
    pub fn from_protocol(click: &NotificationClicked, environment_id: Ulid) -> Option<Self> {
        match &click.object {
            NotificationObject::Thread { thread_id } => Some(Self::Thread {
                environment_id,
                thread_id: thread_id.clone(),
                request_id: click.needs_you_id.as_deref().map(ItemId::new),
            }),
            NotificationObject::Run { run_id } => Some(Self::Run {
                environment_id,
                run_id: run_id.clone(),
                needs_you_id: click.needs_you_id.clone(),
            }),
            NotificationObject::NeedsYou { item_id } => Some(Self::NeedsYou {
                environment_id,
                item_id: item_id.clone(),
            }),
            _ => None,
        }
    }
}

/// The current shell state consulted when routing a notification click.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RoutingContext {
    /// The currently open View, if any.
    pub open_view: Option<View>,
    /// Mapping from `(environment_id, run_id)` to the Needs you index record key for that Run.
    pub run_needs_you: BTreeMap<(Ulid, RunId), String>,
}

/// The navigation action produced by [`route_click`].
///
/// None of these variants ever answer a Needs you item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClickAction {
    /// Focus the already-open View of this Thread, optionally focusing a request item.
    FocusThread {
        /// The Environment the Thread belongs to.
        environment_id: Ulid,
        /// The Thread.
        thread_id: ThreadId,
        /// The request item to focus, if any.
        request_id: Option<ItemId>,
    },
    /// Open this Thread's View, optionally focusing a request item.
    OpenThread {
        /// The Environment the Thread belongs to.
        environment_id: Ulid,
        /// The Thread.
        thread_id: ThreadId,
        /// The request item to focus, if any.
        request_id: Option<ItemId>,
    },
    /// Focus the already-open Needs you View and select `item_id` when known.
    FocusNeedsYou {
        /// The Needs you item key to select, if known.
        item_id: Option<String>,
    },
    /// Open the Needs you View and select `item_id` when known.
    OpenNeedsYou {
        /// The Needs you item key to select, if known.
        item_id: Option<String>,
    },
    /// Open the Thread picker scoped to `environment`.
    OpenThreadPicker {
        /// The Environment whose Threads the picker shows.
        environment: EnvironmentName,
    },
    /// Nothing to navigate to.
    None,
}

/// Maps `target` against `context` to focus an existing View of the object or open one.
///
/// Never answers a Needs you item.
pub fn route_click(target: Option<&ClickTarget>, context: &RoutingContext) -> ClickAction {
    let Some(target) = target else {
        return ClickAction::None;
    };
    match target {
        ClickTarget::Thread {
            environment_id,
            thread_id,
            request_id,
        } => {
            let is_open = matches!(
                &context.open_view,
                Some(View::Thread {
                    environment_id: open_env,
                    thread_id: open_thread,
                }) if open_env == environment_id && open_thread == thread_id
            );
            if is_open {
                ClickAction::FocusThread {
                    environment_id: *environment_id,
                    thread_id: thread_id.clone(),
                    request_id: request_id.clone(),
                }
            } else {
                ClickAction::OpenThread {
                    environment_id: *environment_id,
                    thread_id: thread_id.clone(),
                    request_id: request_id.clone(),
                }
            }
        }
        ClickTarget::NeedsYou { item_id, .. } => {
            needs_you_action(context.open_view.as_ref(), Some(item_id.clone()))
        }
        ClickTarget::Run {
            environment_id,
            run_id,
            needs_you_id,
        } => {
            let item_id = needs_you_id.clone().or_else(|| {
                context
                    .run_needs_you
                    .get(&(*environment_id, run_id.clone()))
                    .cloned()
            });
            needs_you_action(context.open_view.as_ref(), item_id)
        }
        ClickTarget::RemoteSummary { environment } => ClickAction::OpenThreadPicker {
            environment: environment.clone(),
        },
    }
}

fn needs_you_action(open_view: Option<&View>, item_id: Option<String>) -> ClickAction {
    if open_view == Some(&View::NeedsYou) {
        ClickAction::FocusNeedsYou { item_id }
    } else {
        ClickAction::OpenNeedsYou { item_id }
    }
}
