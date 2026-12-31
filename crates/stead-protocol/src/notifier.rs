//! Local socket IPC protocol between Steady (`stead-daemon`) and `Stead Notifier.app`
//! (`stead-notifier`) on macOS.
//!
//! Each message is framed as a big-endian `u32` byte length followed by UTF-8 JSON, capped at
//! [`MAX_MESSAGE_LEN`].

use std::io::{self, Read, Write};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::notification::NotificationObject;
use crate::thread::RunId;
use crate::thread_log::ThreadId;

/// The local notifier IPC protocol version spoken by this build.
pub const PROTOCOL_VERSION: u32 = 1;

/// Maximum encoded JSON payload length for one notifier IPC message (1 MiB).
pub const MAX_MESSAGE_LEN: usize = 1024 * 1024;

/// A message sent from Steady (`stead-daemon`) to `Stead Notifier.app`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum DaemonMessage {
    /// Confirms the connection after [`NotifierMessage::Hello`].
    Welcome {
        /// The notifier IPC protocol version Steady speaks.
        protocol_version: u32,
    },
    /// Shows a notification, replacing any live notification with the same `id`.
    Post {
        /// The notification's identifier (stable per object, from [`notification_id`]).
        id: String,
        /// The notification's title.
        title: String,
        /// The notification's body.
        body: String,
        /// What the notification is about, stored in the notification's payload for clicks.
        object: NotificationObject,
        /// The Needs you item id, if the notification is about one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        needs_you_id: Option<String>,
        /// Steady's local notifier socket path, stored so click relaunches find the same Steady.
        socket_path: String,
    },
    /// Withdraws any pending or delivered notification with `id`.
    Withdraw {
        /// The notification's identifier.
        id: String,
    },
    /// Acknowledges that Steady received and routed a [`NotifierMessage::Clicked`].
    ClickAck {
        /// The clicked notification's identifier.
        id: String,
    },
    /// Tells the Notifier that Steady is stopping cleanly, so it may exit without reconnecting.
    Shutdown,
}

/// Whether the Notifier's macOS notification backend can currently show notifications.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
#[non_exhaustive]
pub enum NotifierStatus {
    /// `UNUserNotificationCenter` is reachable and not denied.
    Ready,
    /// Notifications cannot be shown.
    Unavailable {
        /// Why, in words for the user and `doctor`.
        reason: String,
    },
}

/// A message sent from `Stead Notifier.app` to Steady (`stead-daemon`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum NotifierMessage {
    /// Opens a connection from the Notifier to Steady.
    Hello {
        /// The notifier IPC protocol version the Notifier speaks.
        protocol_version: u32,
        /// The Notifier's name and version, for `doctor`.
        server: String,
        /// Whether macOS notifications are currently available.
        status: NotifierStatus,
    },
    /// Reports a change in macOS notification availability (for example, after an authorization
    /// prompt is denied or a post fails).
    Status {
        /// The new availability status.
        status: NotifierStatus,
    },
    /// The user clicked a notification.
    Clicked {
        /// The clicked notification's identifier.
        id: String,
        /// What the notification was about, when carried in the notification's payload.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        object: Option<NotificationObject>,
        /// The Needs you item id, if the notification was for one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        needs_you_id: Option<String>,
    },
}

/// Stable notification identifier for `object`, used so posting replaces prior notifications and
/// click callbacks map back to the object even after a Steady restart.
///
/// Steady does not currently withdraw notifications posted before a restart because live
/// notification tracking in `stead-daemon::notifications` is kept in memory.
pub fn notification_id(object: &NotificationObject) -> String {
    match object {
        NotificationObject::Thread { thread_id } => format!("thread:{}", thread_id.as_str()),
        NotificationObject::Run { run_id } => format!("run:{}", run_id.as_str()),
        NotificationObject::NeedsYou { item_id } => format!("needs_you:{item_id}"),
        _ => "other".to_owned(),
    }
}

/// Parses an identifier produced by [`notification_id`] back into its [`NotificationObject`].
pub fn parse_notification_id(id: &str) -> Option<NotificationObject> {
    if let Some(thread_id) = id.strip_prefix("thread:").filter(|rest| !rest.is_empty()) {
        return Some(NotificationObject::Thread {
            thread_id: ThreadId::new(thread_id),
        });
    }
    if let Some(run_id) = id.strip_prefix("run:").filter(|rest| !rest.is_empty()) {
        return Some(NotificationObject::Run {
            run_id: RunId::new(run_id),
        });
    }
    if let Some(item_id) = id
        .strip_prefix("needs_you:")
        .filter(|rest| !rest.is_empty())
    {
        return Some(NotificationObject::NeedsYou {
            item_id: item_id.to_owned(),
        });
    }
    None
}

/// Writes one length-prefixed JSON message to `writer` and flushes it.
pub fn write_message<W: Write, T: Serialize>(writer: &mut W, message: &T) -> io::Result<()> {
    let payload = serde_json::to_vec(message)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    if payload.len() > MAX_MESSAGE_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "notifier message of {} bytes exceeds {MAX_MESSAGE_LEN}-byte limit",
                payload.len()
            ),
        ));
    }
    let len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "notifier message too large"))?;
    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(&payload);
    writer.write_all(&frame)?;
    writer.flush()
}

/// Reads one length-prefixed JSON message from `reader`.
///
/// Returns `Ok(None)` on a clean EOF before any bytes of the next length prefix are read.
pub fn read_message<R: Read, T: DeserializeOwned>(reader: &mut R) -> io::Result<Option<T>> {
    let mut header = [0_u8; 4];
    let mut read = 0;
    while read < header.len() {
        match reader.read(&mut header[read..]) {
            Ok(0) if read == 0 => return Ok(None),
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated notifier message length",
                ));
            }
            Ok(n) => read += n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    let len = u32::from_be_bytes(header) as usize;
    if len == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "empty notifier message",
        ));
    }
    if len > MAX_MESSAGE_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("notifier message of {len} bytes exceeds {MAX_MESSAGE_LEN}-byte limit"),
        ));
    }
    let mut payload = vec![0_u8; len];
    reader.read_exact(&mut payload)?;
    serde_json::from_slice(&payload)
        .map(Some)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn notification_ids_round_trip_for_every_known_object() {
        let cases = [
            (
                NotificationObject::Thread {
                    thread_id: ThreadId::new("01HF7YAT00TESTTHREAD000000"),
                },
                "thread:01HF7YAT00TESTTHREAD000000",
            ),
            (
                NotificationObject::Run {
                    run_id: RunId::new("01HF7YAT00TESTRUN000000000"),
                },
                "run:01HF7YAT00TESTRUN000000000",
            ),
            (
                NotificationObject::NeedsYou {
                    item_id: "settings_error".to_owned(),
                },
                "needs_you:settings_error",
            ),
        ];
        for (object, expected_id) in cases {
            let id = notification_id(&object);
            assert_eq!(id, expected_id);
            assert_eq!(parse_notification_id(&id), Some(object));
        }
        assert_eq!(parse_notification_id("thread:"), None);
        assert_eq!(parse_notification_id("run:"), None);
        assert_eq!(parse_notification_id("needs_you:"), None);
        assert_eq!(parse_notification_id("unknown:abc"), None);
        assert_eq!(parse_notification_id(""), None);
    }

    #[test]
    fn daemon_and_notifier_messages_round_trip_over_length_prefixed_framing() {
        let daemon_messages = [
            DaemonMessage::Welcome {
                protocol_version: PROTOCOL_VERSION,
            },
            DaemonMessage::Post {
                id: "thread:t-1".to_owned(),
                title: "Fix login".to_owned(),
                body: "Turn finished\nAll tests pass.".to_owned(),
                object: NotificationObject::Thread {
                    thread_id: ThreadId::new("t-1"),
                },
                needs_you_id: Some("ny-1".to_owned()),
                socket_path: "/tmp/stead-501/notifier.sock".to_owned(),
            },
            DaemonMessage::Withdraw {
                id: "thread:t-1".to_owned(),
            },
            DaemonMessage::ClickAck {
                id: "thread:t-1".to_owned(),
            },
            DaemonMessage::Shutdown,
        ];
        let mut wire = Vec::new();
        for message in &daemon_messages {
            write_message(&mut wire, message).unwrap();
        }
        let mut cursor = Cursor::new(wire);
        for expected in &daemon_messages {
            let decoded: Option<DaemonMessage> = read_message(&mut cursor).unwrap();
            assert_eq!(decoded.as_ref(), Some(expected));
        }
        assert_eq!(read_message::<_, DaemonMessage>(&mut cursor).unwrap(), None);

        let notifier_messages = [
            NotifierMessage::Hello {
                protocol_version: PROTOCOL_VERSION,
                server: "Stead Notifier 0.0.0".to_owned(),
                status: NotifierStatus::Ready,
            },
            NotifierMessage::Status {
                status: NotifierStatus::Unavailable {
                    reason: "notifications denied".to_owned(),
                },
            },
            NotifierMessage::Clicked {
                id: "thread:t-1".to_owned(),
                object: Some(NotificationObject::Thread {
                    thread_id: ThreadId::new("t-1"),
                }),
                needs_you_id: None,
            },
            NotifierMessage::Clicked {
                id: "run:r-9".to_owned(),
                object: None,
                needs_you_id: Some("ask-1".to_owned()),
            },
        ];
        let mut wire = Vec::new();
        for message in &notifier_messages {
            write_message(&mut wire, message).unwrap();
        }
        let mut cursor = Cursor::new(wire);
        for expected in &notifier_messages {
            let decoded: Option<NotifierMessage> = read_message(&mut cursor).unwrap();
            assert_eq!(decoded.as_ref(), Some(expected));
        }
        assert_eq!(
            read_message::<_, NotifierMessage>(&mut cursor).unwrap(),
            None
        );
    }

    #[test]
    fn framing_rejects_empty_oversized_truncated_and_invalid_messages() {
        let mut empty = Cursor::new(0_u32.to_be_bytes());
        let err = read_message::<_, DaemonMessage>(&mut empty).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let too_big = u32::try_from(MAX_MESSAGE_LEN + 1).unwrap().to_be_bytes();
        let mut oversized = Cursor::new(too_big);
        let err = read_message::<_, DaemonMessage>(&mut oversized).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let mut truncated_len = Cursor::new([0_u8, 0]);
        let err = read_message::<_, DaemonMessage>(&mut truncated_len).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);

        let mut truncated_body = Vec::new();
        truncated_body.extend_from_slice(&10_u32.to_be_bytes());
        truncated_body.extend_from_slice(b"{\"type\":");
        let mut cursor = Cursor::new(truncated_body);
        let err = read_message::<_, DaemonMessage>(&mut cursor).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);

        let mut invalid_json = Vec::new();
        invalid_json.extend_from_slice(&3_u32.to_be_bytes());
        invalid_json.extend_from_slice(b"{{{");
        let mut cursor = Cursor::new(invalid_json);
        let err = read_message::<_, DaemonMessage>(&mut cursor).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let huge = DaemonMessage::Withdraw {
            id: "x".repeat(MAX_MESSAGE_LEN),
        };
        let err = write_message(&mut Vec::new(), &huge).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }
}
