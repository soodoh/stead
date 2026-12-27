//! What is wrong with the settings, for clients: the Environment index's settings status record,
//! and the [Needs you](crate::needs_you) item.

use std::path::Path;

use serde_json::Map;
use stead_protocol::Timestamp;
use stead_protocol::environment_index::IndexRecord;
use stead_protocol::settings::{SETTINGS_STATUS_KEY, SETTINGS_STATUS_KIND, SettingsStatus};

use super::SettingsError;
use crate::database::environment_index::{self, RecordTooLarge};
use crate::database::{Database, WriteTx};
use crate::needs_you::{self, Content, Kind, NewItem, Owner, State};

/// The id of the Needs you item, of which there is one at most.
const NEEDS_YOU_ID: &str = "settings_error";

/// Has the Environment index and Needs you say that the settings in `file` were refused with
/// `error`, or that nothing is wrong. A failure is only logged, because the settings themselves
/// are unaffected.
pub(crate) fn publish(
    database: &Database,
    file: &Path,
    error: Option<&SettingsError>,
    now: Timestamp,
) {
    let refused = error.map(|error| {
        let status = SettingsStatus {
            file: file.display().to_string(),
            line: error.line.and_then(|line| line.try_into().ok()),
            message: error.message.clone(),
        };
        let value = serde_json::to_value(status).expect("the status has only strings and numbers");
        // The item's details are what the record says of where the mistake is.
        let mut details: Map<_, _> = value.as_object().cloned().unwrap_or_default();
        details.remove("message");
        let record = IndexRecord {
            kind: SETTINGS_STATUS_KIND.to_owned(),
            key: SETTINGS_STATUS_KEY.to_owned(),
            value,
        };
        let content = Content {
            title: "steady.toml was refused".to_owned(),
            summary: Some(error.to_string()),
            details,
        };
        (record, content)
    });
    let written = database.write(move |tx| match refused {
        Some((record, content)) => {
            let status = environment_index::upsert(tx, &record, now)?;
            let item = put_item(tx, content, now)?;
            Ok((status, item))
        }
        None => {
            environment_index::delete(tx, SETTINGS_STATUS_KIND, SETTINGS_STATUS_KEY, now)?;
            needs_you::resolve(tx, NEEDS_YOU_ID, now)?;
            Ok((Ok(()), Ok(())))
        }
    });
    match written {
        Ok((status, item)) => {
            if status.is_err() {
                tracing::error!("the settings status is too large for the Environment index");
            }
            if item.is_err() {
                tracing::error!("the settings error is too large for Needs you");
            }
        }
        Err(error) => tracing::error!(%error, "cannot publish the settings status"),
    }
}

/// Creates the Needs you item, or has the one there is say `content`.
fn put_item(
    tx: &mut WriteTx<'_>,
    content: Content,
    now: Timestamp,
) -> rusqlite::Result<Result<(), RecordTooLarge>> {
    match needs_you::update(tx, NEEDS_YOU_ID, content.clone(), State::OPEN, now)? {
        Ok(false) => {}
        updated => return Ok(updated.map(|_| ())),
    }
    let item = NewItem {
        id: NEEDS_YOU_ID.to_owned(),
        kind: Kind::SETTINGS_ERROR,
        owner: Owner::Environment,
        content,
    };
    needs_you::create(tx, item, now)
}
