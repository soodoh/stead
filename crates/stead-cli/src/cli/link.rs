//! One command's use of the connection: requests, their responses and the events between.

use std::io::{self, Write};
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use stead_client::{Client, ClientEvent};
use stead_protocol::environment_index::IndexRecords;
use stead_protocol::handshake::RejectReason;
use stead_protocol::request::{Outcome, RequestBody, ResponseBody};
use stead_protocol::stream::SubscriptionId;
use stead_protocol::thread_log::{Items, ThreadId};

use super::ExitStatus;
use crate::build;
use crate::connect::{ConnectError, EnvironmentName};

/// Why a command stopped, and how `stead` exits for it.
#[derive(Debug)]
pub(super) struct Failure {
    pub status: ExitStatus,
    /// The line to tell the user, if any.
    pub message: Option<String>,
}

impl Failure {
    /// A usage or request error.
    pub fn request(message: impl Into<String>) -> Self {
        Self {
            status: ExitStatus::UsageOrRequestError,
            message: Some(format!("stead: {}", message.into())),
        }
    }

    /// Steady couldn't be reached.
    pub fn unreachable(message: impl Into<String>) -> Self {
        Self {
            status: ExitStatus::SteadyUnreachable,
            message: Some(format!("stead: {}", message.into())),
        }
    }

    /// Why connecting failed. A refusal from Steady is printed as it stands, since it says
    /// what to do.
    pub fn connect(error: &ConnectError) -> Self {
        let message = match error {
            ConnectError::Rejected { .. } => error.to_string(),
            _ => format!("stead: {error}"),
        };
        Self {
            status: error.exit_status(),
            message: Some(message),
        }
    }

    /// Steady refused a connection it had accepted before, such as after an upgrade.
    pub fn rejected(reason: RejectReason) -> Self {
        Self::connect(&ConnectError::Rejected {
            environment: EnvironmentName::Local,
            reason: Box::new(reason),
            client_build: Box::new(build::current()),
        })
    }

    /// Standard output couldn't be written. A reader that has gone, as in `| head`, is no
    /// error.
    pub fn output(error: &io::Error) -> Self {
        if error.kind() == io::ErrorKind::BrokenPipe {
            return Self {
                status: ExitStatus::Ok,
                message: None,
            };
        }
        Self::request(format!("can't write the output: {error}"))
    }
}

/// Error returned when Steady responds with a variant a command does not expect.
pub(super) fn unexpected_response() -> Failure {
    Failure::request("Steady answered with something this stead doesn't expect")
}

/// Writes `line` followed by a newline and flushes `stdout`.
pub(super) fn write_line(stdout: &mut impl Write, line: &str) -> Result<(), Failure> {
    stdout
        .write_all(line.as_bytes())
        .and_then(|()| stdout.write_all(b"\n"))
        .and_then(|()| stdout.flush())
        .map_err(|error| Failure::output(&error))
}

/// Encodes `value` as compact JSON.
pub(super) fn to_json(value: &impl serde::Serialize) -> Result<String, Failure> {
    serde_json::to_string(value)
        .map_err(|error| Failure::request(format!("can't encode the output: {error}")))
}

/// Encodes `value` as JSON and writes it as one line to `stdout`.
pub(super) fn write_json(
    stdout: &mut impl Write,
    value: &impl serde::Serialize,
) -> Result<(), Failure> {
    write_line(stdout, &to_json(value)?)
}

/// Prints a command outcome as JSON with `--json`, nothing with `--quiet`, or `plain` otherwise.
pub(super) fn report_outcome(
    cli: &super::Cli,
    stdout: &mut impl Write,
    json: &serde_json::Value,
    plain: &str,
) -> Result<(), Failure> {
    if cli.json {
        write_line(stdout, &json.to_string())
    } else if cli.quiet {
        Ok(())
    } else {
        write_line(stdout, plain)
    }
}

/// A connected [`Client`], read by one command.
pub(super) struct Link<'a> {
    client: &'a Client,
    /// How long a dropped connection may take to come back.
    patience: Duration,
    /// When the command gives up on the connection that has dropped, if one has.
    give_up_at: Option<Instant>,
}

impl<'a> Link<'a> {
    pub fn new(client: &'a Client, patience: Duration) -> Self {
        Self {
            client,
            patience,
            give_up_at: None,
        }
    }

    pub fn client(&self) -> &'a Client {
        self.client
    }

    /// Waits for the next event. It waits as long as the connection is up, since a Turn can
    /// take hours, and fails once a dropped connection has stayed down too long.
    pub fn next_event(&mut self) -> Result<ClientEvent, Failure> {
        let events = self.client.events();
        let event = match self.give_up_at {
            Some(at) => events.recv_timeout(at.saturating_duration_since(Instant::now())),
            None => events.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        let event = event.map_err(|_| Failure {
            status: ExitStatus::SteadyUnreachable,
            message: Some("stead: lost the connection to Steady".to_owned()),
        })?;
        self.note(event)
    }

    /// The next event, if one is already waiting.
    pub fn waiting_event(&mut self) -> Result<Option<ClientEvent>, Failure> {
        let waiting = self.client.events().try_recv().ok();
        waiting.map(|event| self.note(event)).transpose()
    }

    /// Keeps track of the connection, and fails when Steady refuses it.
    fn note(&mut self, event: ClientEvent) -> Result<ClientEvent, Failure> {
        match &event {
            ClientEvent::Connected { .. } => self.give_up_at = None,
            ClientEvent::Disconnected => self.give_up_at = Some(Instant::now() + self.patience),
            ClientEvent::Rejected { reason } => {
                return Err(Failure::rejected(reason.clone()));
            }
            // At first, or again after a reconnect: either way nothing more will arrive.
            ClientEvent::SubscribeFailed { error, .. } => {
                return Err(Failure::request(error.message.as_str()));
            }
            _ => {}
        }
        Ok(event)
    }

    /// Sends `body` and returns its result, handing every event that arrives first to
    /// `meanwhile`.
    pub fn call(
        &mut self,
        body: RequestBody,
        meanwhile: impl FnMut(ClientEvent),
    ) -> Result<ResponseBody, Failure> {
        match self.request_outcome(body, meanwhile)? {
            Outcome::Result(response) => Ok(response),
            Outcome::Error(error) => Err(Failure::request(error.message)),
        }
    }

    /// Sends `body` and returns the raw [`Outcome`], handing every event that arrives first to
    /// `meanwhile`.
    pub fn request_outcome(
        &mut self,
        body: RequestBody,
        mut meanwhile: impl FnMut(ClientEvent),
    ) -> Result<Outcome, Failure> {
        let sent = self.client.request(body);
        loop {
            match self.next_event()? {
                ClientEvent::Response {
                    request_id,
                    outcome,
                } if request_id == sent => return Ok(outcome),
                event => meanwhile(event),
            }
        }
    }

    /// Subscribes to the log of `thread_id` (optionally limited to its last `tail` items), and
    /// returns the subscription with the items of its snapshot.
    pub fn subscribe_thread_log(
        &mut self,
        thread_id: &ThreadId,
        tail: Option<u32>,
    ) -> Result<(SubscriptionId, Items), Failure> {
        let subscription = match tail {
            Some(tail) => self
                .client
                .subscribe_thread_log_tail(thread_id.clone(), tail),
            None => self.client.subscribe_thread_log(thread_id.clone(), None),
        };
        loop {
            if let ClientEvent::ThreadLogSnapshot {
                subscription_id,
                items,
                ..
            } = self.next_event()?
                && subscription_id == subscription
            {
                return Ok((subscription, items));
            }
        }
    }

    /// Subscribes to the Environment index, and returns the subscription with its snapshot.
    pub fn subscribe_environment_index(
        &mut self,
    ) -> Result<(SubscriptionId, IndexRecords), Failure> {
        let subscription = self.client.subscribe_environment_index();
        loop {
            if let ClientEvent::EnvironmentIndexSnapshot {
                subscription_id,
                records,
                ..
            } = self.next_event()?
                && subscription_id == subscription
            {
                return Ok((subscription, records));
            }
        }
    }
}
