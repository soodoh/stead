//! One command's use of the connection: requests, their responses and the events between.

use std::io;
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use stead_client::{Client, ClientEvent};
use stead_protocol::request::{Outcome, RequestBody, ResponseBody};

use super::ExitStatus;
use crate::build;
use crate::connect::{EnvironmentName, format_rejection, rejection_exit_status};

/// Why a command stopped, and how `stead` exits for it.
#[derive(Debug)]
pub(super) struct Failure {
    pub status: ExitStatus,
    /// What to tell the user, if anything.
    pub message: Option<String>,
}

impl Failure {
    /// A usage or request error.
    pub fn request(message: impl Into<String>) -> Self {
        Self {
            status: ExitStatus::UsageOrRequestError,
            message: Some(message.into()),
        }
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

/// A connected [`Client`], read by one command.
pub(super) struct Session<'a> {
    client: &'a Client,
    /// How long a dropped connection may take to come back.
    patience: Duration,
    /// When the command gives up on the connection that has dropped, if one has.
    give_up_at: Option<Instant>,
}

impl<'a> Session<'a> {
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
            message: Some("lost the connection to Steady".to_owned()),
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
                return Err(Failure {
                    status: rejection_exit_status(reason),
                    message: Some(format_rejection(
                        reason,
                        &build::current(),
                        &EnvironmentName::Local,
                    )),
                });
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
        mut meanwhile: impl FnMut(ClientEvent),
    ) -> Result<ResponseBody, Failure> {
        let sent = self.client.request(body);
        loop {
            match self.next_event()? {
                ClientEvent::Response {
                    request_id,
                    outcome,
                } if request_id == sent => {
                    return match outcome {
                        Outcome::Result(response) => Ok(response),
                        Outcome::Error(error) => Err(Failure::request(error.message)),
                    };
                }
                event => meanwhile(event),
            }
        }
    }
}
