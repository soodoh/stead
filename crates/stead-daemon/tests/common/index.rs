//! Waiting for a Thread's `thread` record in the Environment index.

use std::cell::RefCell;

use serde_json::Value;
use stead_client::Client;
use stead_protocol::stream::SubscriptionId;
use stead_protocol::thread::THREAD_RECORD_KIND;
use stead_protocol::thread_log::ThreadId;

use super::home::Home;
use super::wait::wait_for_or;

/// Waits until `ready` finds something in `thread_id`'s `thread` record, as `client`'s
/// subscription `index` to the Environment index has it. `what` says what the record should show.
///
/// It drops the events that `client` has received, so don't call it while a response is due.
#[track_caller]
pub fn wait_for_thread_record<T>(
    client: &Client,
    index: SubscriptionId,
    thread_id: &ThreadId,
    what: &str,
    mut ready: impl FnMut(&Value) -> Option<T>,
) -> T {
    let last = RefCell::new(None);
    wait_for_or(
        || {
            while client.events().try_recv().is_ok() {}
            let (cursor, records) = client.environment_index(index)?;
            cursor?;
            let record = records.get(THREAD_RECORD_KIND, thread_id.as_str())?;
            let found = ready(record);
            if found.is_none() {
                *last.borrow_mut() = Some(record.clone());
            }
            found
        },
        || match &*last.borrow() {
            Some(record) => format!("{what} never came; the last thread record was {record:#}"),
            None => format!("{what} never came; there was no thread record"),
        },
    )
}

/// Like [`wait_for_thread_record`], on a new connection to the Steady of `home`.
#[track_caller]
pub fn wait_for_thread_index<T>(
    home: &Home,
    thread_id: &ThreadId,
    what: &str,
    ready: impl FnMut(&Value) -> Option<T>,
) -> T {
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();
    wait_for_thread_record(&client, index, thread_id, what, ready)
}
