//! A sans-IO JSON-RPC 2.0 connection whose whole state can be saved, unanswered requests
//! included. The official crate's own connection keeps them in memory only, so it would lose
//! them when Steady restarts.

use std::collections::BTreeMap;

use agent_client_protocol::v2::schema as acp;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::jsonl::{self, LineBuffer};

/// The client's side of the connection. A `P` says what a request was for.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Connection<P> {
    lines: LineBuffer,
    /// How many requests were sent, which numbers the next one.
    requests_sent: i64,
    /// Requests the agent hasn't answered, by request id.
    pending: BTreeMap<i64, P>,
}

/// Something the agent sent. `raw` is the whole message.
pub(super) enum Incoming<P> {
    /// The answer to one of our requests.
    Response {
        request: P,
        result: Result<Value, acp::Error>,
        raw: Value,
    },
    Request {
        id: acp::RequestId,
        method: String,
        params: Value,
        raw: Value,
    },
    Notification {
        method: String,
        params: Value,
        raw: Value,
    },
    /// Not JSON-RPC, or an answer to nothing we asked.
    Unrecognized(Value),
}

impl<P> Connection<P> {
    pub(super) fn new() -> Self {
        Self {
            lines: LineBuffer::default(),
            requests_sent: 0,
            pending: BTreeMap::new(),
        }
    }

    /// Registers a request and returns its bytes.
    pub(super) fn request(&mut self, method: &str, params: &impl Serialize, request: P) -> Vec<u8> {
        let id = self.requests_sent;
        self.requests_sent += 1;
        self.pending.insert(id, request);
        line(acp::Request {
            id: acp::RequestId::Number(id),
            method: method.into(),
            params: Some(params),
        })
    }

    /// Whether the agent has yet to answer a request that `is_it` is true for.
    pub(super) fn is_waiting_for(&self, is_it: impl Fn(&P) -> bool) -> bool {
        self.pending.values().any(is_it)
    }

    /// Takes bytes the agent wrote, and returns the messages they complete.
    pub(super) fn receive(&mut self, bytes: &[u8]) -> Vec<Incoming<P>> {
        let lines = self.lines.push(bytes);
        lines.iter().filter_map(|line| self.message(line)).collect()
    }

    /// Takes the end of the agent's output, and returns the message that it left without a
    /// newline, if any.
    pub(super) fn finish(&mut self) -> Option<Incoming<P>> {
        let line = self.lines.take();
        self.message(&line)
    }

    fn message(&mut self, line: &[u8]) -> Option<Incoming<P>> {
        let line = line.trim_ascii();
        if line.is_empty() {
            return None;
        }
        let Some(raw) = jsonl::parse(line) else {
            let text = String::from_utf8_lossy(line).into_owned();
            return Some(Incoming::Unrecognized(Value::String(text)));
        };
        let id = raw.get("id").filter(|id| !id.is_null());
        let Some(method) = raw.get("method").and_then(Value::as_str) else {
            let request = id
                .and_then(Value::as_i64)
                .and_then(|id| self.pending.remove(&id));
            return Some(match request {
                Some(request) => Incoming::Response {
                    request,
                    result: response_result(&raw),
                    raw,
                },
                None => Incoming::Unrecognized(raw),
            });
        };
        let method = method.to_owned();
        Some(match id.map(acp::RequestId::deserialize) {
            None => Incoming::Notification {
                method,
                params: raw.get("params").cloned().unwrap_or_default(),
                raw,
            },
            Some(Ok(id)) => Incoming::Request {
                id,
                method,
                params: raw.get("params").cloned().unwrap_or_default(),
                raw,
            },
            Some(Err(_)) => Incoming::Unrecognized(raw),
        })
    }
}

/// What a response holds. An answer has to settle its request however malformed it is, so an
/// error of the wrong shape is still an error, and a missing result is `null`, as JavaScript
/// agents write it.
fn response_result(raw: &Value) -> Result<Value, acp::Error> {
    match raw.get("error").filter(|error| !error.is_null()) {
        None => Ok(raw.get("result").cloned().unwrap_or_default()),
        Some(error) => Err(acp::Error::deserialize(error)
            .unwrap_or_else(|_| acp::Error::internal_error().data(error.clone()))),
    }
}

/// The bytes of a notification.
pub(super) fn notification(method: &str, params: &impl Serialize) -> Vec<u8> {
    line(acp::Notification {
        method: method.into(),
        params: Some(params),
    })
}

/// The bytes of the answer to a request of the agent's.
pub(super) fn response(id: acp::RequestId, answer: Result<Value, acp::Error>) -> Vec<u8> {
    line(match answer {
        Ok(result) => acp::Response::Result { id, result },
        Err(error) => acp::Response::Error {
            id: Some(id),
            error,
        },
    })
}

fn line(message: impl Serialize) -> Vec<u8> {
    let mut bytes =
        serde_json::to_vec(&acp::JsonRpcMessage::wrap(message)).expect("a message serializes");
    bytes.push(b'\n');
    bytes
}
