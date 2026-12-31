//! Plays a script against `stead-client`'s public API, over the in-memory transport.

use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError};
use std::time::Duration;

use stead_client::{Backoff, Client, ClientConfig};
use stead_protocol::client::ClientAuth;
use stead_protocol::handshake::{ClientKind, Ed25519SigningKey, PROTOCOL_MAJOR};
use stead_protocol::request::RequestBody;

use crate::script::{Action, ClientAuthSetup, Hex, Script, Step};
use crate::transport::{self, Received, ServerEnd};

/// How long the runner waits for a frame or an event the script expects.
const EXPECTED_WITHIN: Duration = Duration::from_secs(25);
/// How long the runner waits, after the last step, for anything the script doesn't expect.
const QUIET_FOR: Duration = Duration::from_millis(50);

/// The key whose raw seed is `private_key`.
fn signer(private_key: &Hex) -> Result<Arc<Ed25519SigningKey>, String> {
    let seed: [u8; Ed25519SigningKey::SEED_LEN] = private_key
        .0
        .as_slice()
        .try_into()
        .map_err(|_| "setup.client.auth.private_key must be 32 bytes".to_owned())?;
    Ok(Arc::new(Ed25519SigningKey::from_seed(seed)))
}

/// Plays `script` against a fresh client, or says where it diverged.
pub fn run(script: &Script) -> Result<(), String> {
    let setup = &script.setup.client;
    let auth = match &setup.auth {
        ClientAuthSetup::Local => ClientAuth::Local,
        ClientAuthSetup::Device {
            device_id,
            private_key,
        } => ClientAuth::Device {
            device_id: *device_id,
            signer: signer(private_key)?,
        },
        ClientAuthSetup::Pair {
            code,
            device_name,
            private_key,
        } => ClientAuth::Pair {
            code: code.clone(),
            device_name: device_name.clone(),
            signer: signer(private_key)?,
        },
    };
    let config = ClientConfig {
        protocol_major: setup.protocol_major.unwrap_or(PROTOCOL_MAJOR),
        build: setup
            .build
            .clone()
            .unwrap_or_else(|| script.setup.server.build.clone()),
        capabilities: setup.capabilities.clone(),
        client_kind: setup.client_kind.unwrap_or(ClientKind::Stead),
        auth,
        pinned_environment_id: setup.pinned_environment_id,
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
            Step::ServerStream { stream_id, bytes } => {
                connection(&mut current, &connections, line)?.send_stream(*stream_id, &bytes.0);
            }
            Step::Client { frame } => {
                let sent = receive(&mut current, &connections, line)?;
                if sent != Received::Frame(frame.clone()) {
                    return Err(format!(
                        "line {line}: expected the client to send {frame}, but it {sent}"
                    ));
                }
            }
            Step::ClientStream { stream_id, bytes } => {
                let expected = Received::Stream(*stream_id, bytes.0.clone());
                let sent = receive(&mut current, &connections, line)?;
                if sent != expected {
                    return Err(format!(
                        "line {line}: expected that the client {expected}, but it {sent}"
                    ));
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
                action:
                    Action::Subscribe {
                        thread_id,
                        cursor,
                        tail,
                    },
            } => {
                match (cursor, tail) {
                    (_, None) => client.subscribe_thread_log(thread_id.clone(), *cursor),
                    (None, Some(tail)) => {
                        client.subscribe_thread_log_tail(thread_id.clone(), *tail)
                    }
                    (Some(_), Some(_)) => {
                        return Err(format!(
                            "line {line}: the client subscribes from a cursor or to a tail, not both"
                        ));
                    }
                };
            }
            Step::Action {
                action: Action::SubscribeEnvironmentIndex,
            } => {
                client.subscribe_environment_index();
            }
            Step::Action {
                action:
                    Action::LoadOlder {
                        subscription_id,
                        limit,
                    },
            } => client.load_older(*subscription_id, *limit),
            Step::Action {
                action: Action::Unsubscribe { subscription_id },
            } => client.unsubscribe(*subscription_id),
            Step::Action {
                action: Action::AttachTerminal { terminal_id, size },
            } => {
                client.attach_terminal(terminal_id.clone(), *size);
            }
            Step::Action {
                action:
                    Action::TerminalInput {
                        subscription_id,
                        bytes,
                    },
            } => client.terminal_input(*subscription_id, &bytes.0),
            Step::Action {
                action:
                    Action::ResizeTerminal {
                        subscription_id,
                        size,
                    },
            } => client.resize_terminal(*subscription_id, *size),
            Step::ClientStopsReading
            | Step::Append { .. }
            | Step::ReplaceThreadLog { .. }
            | Step::ChangeEnvironmentIndex { .. }
            | Step::PruneEnvironmentIndex { .. }
            | Step::ReplaceEnvironmentIndex { .. }
            | Step::TerminalOutput { .. }
            | Step::OtherViewResizes { .. }
            | Step::NotificationClicked { .. }
            | Step::OtherClientRevokesDevice { .. }
            | Step::ServerCloseWithReason { .. }
            | Step::Action {
                action: Action::AdvanceClock { .. },
            } => {}
        }
    }

    if let Some(server_end) = &mut current {
        let sent = server_end.receive(QUIET_FOR)?;
        if matches!(sent, Received::Frame(_) | Received::Stream(..)) {
            return Err(format!("after the last step, the client {sent}"));
        }
    }
    match client.events().try_recv() {
        Ok(event) => Err(format!(
            "after the last step, the client emitted {}",
            serde_json::to_value(event).unwrap()
        )),
        Err(TryRecvError::Empty | TryRecvError::Disconnected) => Ok(()),
    }
}

/// The next thing the client does on the open connection, or on the next one it dials.
fn receive(
    current: &mut Option<ServerEnd>,
    connections: &Receiver<ServerEnd>,
    line: usize,
) -> Result<Received, String> {
    connection(current, connections, line)?
        .receive(EXPECTED_WITHIN)
        .map_err(|err| format!("line {line}: {err}"))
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
