//! Plays a script against `stead-client`'s public API, over the in-memory transport.

use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError};
use std::time::Duration;

use stead_client::{Backoff, Client, ClientConfig};
use stead_protocol::handshake::{Auth, ClientKind, PROTOCOL_MAJOR};
use stead_protocol::request::RequestBody;

use crate::script::{Action, Script, Step};
use crate::transport::{self, Received, ServerEnd};

/// How long the runner waits for a frame or an event the script expects.
const EXPECTED_WITHIN: Duration = Duration::from_secs(10);
/// How long the runner waits, after the last step, for anything the script doesn't expect.
const QUIET_FOR: Duration = Duration::from_millis(50);

/// Plays `script` against a fresh client, or says where it diverged.
pub fn run(script: &Script) -> Result<(), String> {
    let setup = &script.setup.client;
    let config = ClientConfig {
        protocol_major: setup.protocol_major.unwrap_or(PROTOCOL_MAJOR),
        build: setup
            .build
            .clone()
            .unwrap_or_else(|| script.setup.server.build.clone()),
        capabilities: setup.capabilities.clone(),
        client_kind: setup.client_kind.unwrap_or(ClientKind::Stead),
        auth: Auth::Local,
    };
    let (dial, connections) = transport::dialer();
    // The script's reconnects shouldn't wait.
    let backoff = Backoff {
        initial: Duration::from_millis(1),
        max: Duration::from_millis(1),
    };
    let client = Client::with_dialer(config, backoff, dial);
    let mut current: Option<ServerEnd> = None;

    for (index, step) in script.steps.iter().enumerate() {
        // Line 1 is the setup.
        let line = index + 2;
        match step {
            Step::Server { frame } => connection(&mut current, &connections, line)?.send(frame),
            Step::ServerCloses
            | Step::Action {
                action: Action::DropTransport,
            } => {
                current
                    .take()
                    .ok_or(format!("line {line}: no connection is open to close"))?
                    .close();
            }
            Step::Client { frame } => {
                let received = connection(&mut current, &connections, line)?
                    .receive(EXPECTED_WITHIN)
                    .map_err(|err| format!("line {line}: {err}"))?;
                match received {
                    Received::Frame(sent) if &sent == frame => {}
                    Received::Frame(sent) => {
                        return Err(format!(
                            "line {line}: expected the client to send {frame}, but it sent {sent}"
                        ));
                    }
                    Received::Nothing => {
                        return Err(format!(
                            "line {line}: expected the client to send {frame}, but it sent nothing"
                        ));
                    }
                    Received::Closed => {
                        return Err(format!(
                            "line {line}: expected the client to send {frame}, but it closed the connection"
                        ));
                    }
                }
            }
            Step::ClientEvent { event } => match client.events().recv_timeout(EXPECTED_WITHIN) {
                Ok(emitted) => {
                    let emitted = serde_json::to_value(emitted).unwrap();
                    if &emitted != event {
                        return Err(format!(
                            "line {line}: expected the event {event}, but the client emitted {emitted}"
                        ));
                    }
                }
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {
                    return Err(format!(
                        "line {line}: expected the event {event}, but the client emitted nothing"
                    ));
                }
            },
            Step::ClientThreadLog {
                subscription_id,
                items,
            } => {
                let held = client.thread_log(*subscription_id).map(|(_, items)| items);
                let held = serde_json::to_value(held).unwrap();
                if &held != items {
                    return Err(format!(
                        "line {line}: expected the client to hold {items}, but it holds {held}"
                    ));
                }
            }
            Step::Action {
                action:
                    Action::Request {
                        body,
                        client_request_id,
                    },
            } => {
                let body: RequestBody = serde_json::from_value(body.clone())
                    .map_err(|err| format!("line {line}: not a request body: {err}"))?;
                client.request_with_client_request_id(body, *client_request_id);
            }
            Step::Action {
                action: Action::Subscribe { thread_id, cursor },
            } => {
                client.subscribe_thread_log(thread_id.clone(), *cursor);
            }
            Step::Action {
                action: Action::Unsubscribe { subscription_id },
            } => client.unsubscribe(*subscription_id),
            Step::Append { .. }
            | Step::ReplaceThreadLog { .. }
            | Step::Action {
                action: Action::AdvanceClock { .. },
            } => {}
        }
    }

    if let Some(server_end) = &mut current
        && let Received::Frame(sent) = server_end.receive(QUIET_FOR)?
    {
        return Err(format!("after the last step, the client sent {sent}"));
    }
    match client.events().try_recv() {
        Ok(event) => Err(format!(
            "after the last step, the client emitted {}",
            serde_json::to_value(event).unwrap()
        )),
        Err(TryRecvError::Empty | TryRecvError::Disconnected) => Ok(()),
    }
}

/// The open connection, or the next one the client dials.
fn connection<'a>(
    current: &'a mut Option<ServerEnd>,
    connections: &Receiver<ServerEnd>,
    line: usize,
) -> Result<&'a mut ServerEnd, String> {
    if current.is_none() {
        let next = connections
            .recv_timeout(EXPECTED_WITHIN)
            .map_err(|_| format!("line {line}: the client didn't connect"))?;
        *current = Some(next);
    }
    Ok(current.as_mut().expect("just connected"))
}
