//! The Environment index's record of what is wrong with the settings.

use std::path::Path;

use stead_protocol::Timestamp;
use stead_protocol::environment_index::IndexRecord;
use stead_protocol::settings::{SETTINGS_STATUS_KEY, SETTINGS_STATUS_KIND, SettingsStatus};

use super::SettingsError;
use crate::database::{Database, environment_index};

/// Has the Environment index say that the settings in `file` were refused with `error`, or that
/// nothing is wrong. A failure is only logged, because the settings themselves are unaffected.
pub(crate) fn publish(
    database: &Database,
    file: &Path,
    error: Option<&SettingsError>,
    now: Timestamp,
) {
    let record = error.map(|error| {
        let status = SettingsStatus {
            file: file.display().to_string(),
            line: error.line.and_then(|line| line.try_into().ok()),
            message: error.message.clone(),
        };
        IndexRecord {
            kind: SETTINGS_STATUS_KIND.to_owned(),
            key: SETTINGS_STATUS_KEY.to_owned(),
            value: serde_json::to_value(status).expect("the status has only strings and numbers"),
        }
    });
    let written = database.write(move |tx| match &record {
        Some(record) => environment_index::upsert(tx, record, now),
        None => {
            environment_index::delete(tx, SETTINGS_STATUS_KIND, SETTINGS_STATUS_KEY, now)?;
            Ok(Ok(()))
        }
    });
    match written {
        Ok(Ok(())) => {}
        Ok(Err(environment_index::RecordTooLarge)) => {
            tracing::error!("the settings status is too large for the Environment index");
        }
        Err(error) => tracing::error!(%error, "cannot publish the settings status"),
    }
}
