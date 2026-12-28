//! Notification facts emitted by Steady when notable Thread events occur.
//!
//! Full notification delivery, `view_activity` suppression, withdrawal and OS sinks land in #205.
//! Until then, facts are collected transactionally on [`Changes`](crate::database::Changes) and
//! dispatched after commit to a [`NotificationSink`] (defaulting to structured tracing logs, and
//! injectable via [`serve::Options`](crate::serve::Options) for tests and downstream sinks).

use std::sync::Arc;

use stead_protocol::Timestamp;
use stead_protocol::thread_log::ThreadId;

/// A notable fact that Steady's notification pipeline acts on.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum NotificationFact {
    /// A Thread's Turn failed, or its scheduled usage-limit resume ran out of retries.
    ThreadFailed {
        /// The Thread that failed.
        thread_id: ThreadId,
        /// Why it failed, when known.
        reason: Option<String>,
        /// When it failed.
        at: Timestamp,
    },
    /// A Thread that was scheduled to resume at its usage-limit reset successfully resumed.
    ResumedAtReset {
        /// The Thread that resumed.
        thread_id: ThreadId,
        /// When the resume succeeded.
        at: Timestamp,
    },
}

/// Receives [`NotificationFact`]s after the transaction that produced them commits.
pub type NotificationSink = Arc<dyn Fn(NotificationFact) + Send + Sync>;

/// Default sink that logs emitted facts via `tracing`.
pub fn log_sink() -> NotificationSink {
    Arc::new(|fact| match fact {
        NotificationFact::ThreadFailed {
            thread_id,
            reason,
            at,
        } => {
            tracing::info!(
                fact = "thread_failed",
                %thread_id,
                reason = reason.as_deref().unwrap_or(""),
                %at,
                "notification fact emitted"
            );
        }
        NotificationFact::ResumedAtReset { thread_id, at } => {
            tracing::info!(
                fact = "resumed_at_reset",
                %thread_id,
                %at,
                "notification fact emitted"
            );
        }
    })
}
