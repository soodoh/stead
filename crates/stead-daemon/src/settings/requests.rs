//! The requests on `steady.toml` and the secret store. They work on files rather than in the
//! database, so they aren't among the [`Requests`](crate::session::Requests).

use std::io;

use stead_protocol::request::{ErrorCode, Outcome, RequestBody, RequestError, ResponseBody};
use stead_protocol::settings::{MAX_SECRET_LEN, MAX_SECRET_NAME_LEN, RESERVED_SECRET_PREFIX};

use super::files::{Changing, SettingsFiles};
use super::secrets::is_reserved;

/// Answers `body` if it reads the settings' files, and changes nothing.
pub fn answer(files: &SettingsFiles, body: &RequestBody) -> Option<Outcome> {
    let result = match body {
        RequestBody::SettingsText => files
            .text()
            .map(|(revision, text)| ResponseBody::SettingsText { revision, text }),
        RequestBody::SecretList => files
            .secrets()
            .names()
            .map(|names| ResponseBody::SecretList { names })
            .map_err(store_failed),
        _ => return None,
    };
    Some(outcome(result))
}

/// Whether [`change`] answers `body`.
pub fn changes(body: &RequestBody) -> bool {
    matches!(
        body,
        RequestBody::SettingsEdit { .. }
            | RequestBody::SettingsReplace { .. }
            | RequestBody::SecretSet { .. }
            | RequestBody::SecretRemove { .. }
    )
}

/// Applies `body`, which [`changes`] the files.
pub fn change(files: &Changing<'_>, body: RequestBody) -> Outcome {
    let written = |revision| ResponseBody::SettingsWritten { revision };
    outcome(match body {
        RequestBody::SettingsEdit { base, edits } => files.edit(&base, &edits).map(written),
        RequestBody::SettingsReplace { base, text } => files.replace(&base, text).map(written),
        RequestBody::SecretSet { name, value } => check_secret(&name, &value.0).and_then(|()| {
            let stored = files.secrets().set(&name, &value.0);
            stored.map_err(store_failed)?;
            Ok(ResponseBody::SecretSet)
        }),
        RequestBody::SecretRemove { name } => remove_secret(files, &name),
        _ => unreachable!("only a request that `changes` accepts gets here"),
    })
}

fn outcome(result: Result<ResponseBody, RequestError>) -> Outcome {
    match result {
        Ok(result) => Outcome::Result(result),
        Err(error) => Outcome::Error(error),
    }
}

/// Refuses a secret that a client can't put in the store.
fn check_secret(name: &str, value: &str) -> Result<(), RequestError> {
    check_not_reserved(name)?;
    if name.trim().is_empty()
        || name.len() > MAX_SECRET_NAME_LEN
        || name.chars().any(char::is_control)
    {
        return Err(invalid_secret(format!(
            "a secret's name can't be blank, have control characters or be longer than \
             {MAX_SECRET_NAME_LEN} bytes"
        )));
    }
    if value.is_empty() || value.len() > MAX_SECRET_LEN {
        return Err(invalid_secret(format!(
            "a secret can't be empty or longer than {MAX_SECRET_LEN} bytes"
        )));
    }
    Ok(())
}

fn check_not_reserved(name: &str) -> Result<(), RequestError> {
    if is_reserved(name) {
        return Err(invalid_secret(format!(
            "names that start with `{RESERVED_SECRET_PREFIX}` are for Steady's own secrets"
        )));
    }
    Ok(())
}

fn remove_secret(files: &Changing<'_>, name: &str) -> Result<ResponseBody, RequestError> {
    check_not_reserved(name)?;
    if files.secrets().remove(name).map_err(store_failed)? {
        return Ok(ResponseBody::SecretRemoved);
    }
    Err(RequestError {
        code: ErrorCode::UnknownSecret,
        message: "there is no such secret".to_owned(),
        details: None,
    })
}

fn invalid_secret(message: String) -> RequestError {
    RequestError {
        code: ErrorCode::InvalidSecret,
        message,
        details: None,
    }
}

fn store_failed(error: io::Error) -> RequestError {
    RequestError {
        code: ErrorCode::SecretStoreFailed,
        message: format!("the secret store can't be read or written: {error}"),
        details: None,
    }
}
