//! Where notifications go: the interface that every way of showing them implements, such as the
//! desktop's.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use stead_protocol::notification::{NotificationClicked, NotificationObject};

use super::decision::Notification;
use crate::paths::Paths;
use crate::profile::Variables;
use crate::settings::sections::NotificationKind;

/// One that a [`Sink`] shows notifications to, such as one browser.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recipient {
    /// Its id, unique within its sink.
    pub id: String,
    /// The kinds it wants. It gets only those that the Environment's switches leave on too.
    pub kinds: BTreeSet<NotificationKind>,
}

impl Recipient {
    /// The one recipient of a sink that shows everything to the user of this machine.
    pub fn local() -> Self {
        Self {
            id: "local".to_owned(),
            kinds: NotificationKind::ALL.iter().copied().collect(),
        }
    }
}

/// A way of showing notifications.
///
/// What to show, to whom, and when to take it away is [decided](super::decision) for all sinks
/// alike. None of these may block for long: they hold up every other sink.
pub trait Sink: Send + Sync {
    /// Whom it can show something to now, with the kinds that each wants.
    fn recipients(&self) -> Vec<Recipient> {
        vec![Recipient::local()]
    }

    /// Shows a recipient a notification, in place of its last one about the same object. One that
    /// can't be shown is dropped.
    fn deliver(&self, recipient: &str, notification: &Notification);

    /// Takes a recipient's notification about `object` away, if it still shows.
    fn withdraw(&self, recipient: &str, object: &NotificationObject);

    /// Whether it works, for diagnostics.
    fn status(&self) -> BackendStatus;
}

/// Whether a [`Sink`] works, for diagnostics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackendStatus {
    /// What shows its notifications.
    pub backend: &'static str,
    /// Whether that works.
    pub state: BackendState,
}

/// The state of a [`Sink`]'s backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BackendState {
    /// It isn't known yet.
    Connecting,
    /// It works.
    Ready {
        /// What is on the other side, such as a notification server's name and version.
        server: String,
    },
    /// It shows nothing.
    Unavailable {
        /// Why, in words for the user.
        reason: String,
    },
}

/// Takes the user's clicks on notifications, from any sink. It never blocks.
pub type OnClick = Arc<dyn Fn(NotificationClicked) + Send + Sync>;

/// What Steady hands to [`MakeSinks`] when starting notification sinks.
pub struct SinkContext {
    /// Reports clicks on notifications to Steady's click router.
    pub on_click: OnClick,
    /// Steady's resolved directories (including [`Paths::notifier_socket`] on macOS).
    pub paths: Paths,
    /// The `steady` binary, used to locate companion helpers under `libexec/stead/`.
    pub steady_binary: PathBuf,
    /// Process environment variables for overrides such as `STEAD_NOTIFIER_APP`.
    pub variables: Variables,
}

/// Makes the sinks of a Steady, which report clicks through [`SinkContext::on_click`].
pub type MakeSinks = Arc<dyn Fn(SinkContext) -> Vec<Box<dyn Sink>> + Send + Sync>;

/// The sinks that this platform has.
pub fn native() -> MakeSinks {
    Arc::new(|context| {
        #[cfg(target_os = "linux")]
        let sinks: Vec<Box<dyn Sink>> = vec![Box::new(super::freedesktop::DesktopSink::start(
            context.on_click,
        ))];
        #[cfg(target_os = "macos")]
        let sinks: Vec<Box<dyn Sink>> = vec![Box::new(super::macos::MacosSink::start(
            context.paths.notifier_socket(),
            &context.steady_binary,
            &context.variables,
            context.on_click,
        ))];
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let sinks = {
            drop(context);
            Vec::new()
        };
        sinks
    })
}

/// No sinks at all, for tests that mustn't show anything on the desktop they run on.
pub fn none() -> MakeSinks {
    Arc::new(|_| Vec::new())
}
