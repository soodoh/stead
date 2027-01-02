//! Steady core behind the protocol's server session: the storage traits over the
//! [`Database`], and the requests Steady answers.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};

use rusqlite::Connection;
use stead_protocol::handshake::Build;
use stead_protocol::pairing::PairingCode;
use stead_protocol::request::{
    ErrorCode, Outcome, RequestBody, RequestError, ResponseBody, RewindMode,
};
use stead_protocol::server::{
    BuildMismatchDecision, BuildMismatchPolicy, DedupeKey, DedupeStore, DeviceRegistry,
    EnvironmentIndexHead, EnvironmentIndexSnapshot, EnvironmentIndexSource, NewDevice,
    PairingCodeStore, Principal, RecordedIndexChange, RecordedResponse, RegisteredDevice,
    RequestHandler, StoredPairingCode, TerminalSnapshot, TerminalSource, TerminalViewId,
    ThreadLogHead, ThreadLogSnapshot, ThreadLogSource,
};
use stead_protocol::settings::SettingsEdit;
use stead_protocol::stream::Cursor;
use stead_protocol::terminal::{TerminalId, TerminalSize};
use stead_protocol::thread_log::{Entry, ItemId, Items, ThreadId};
use stead_protocol::{Timestamp, Ulid};

use crate::attachments::{self, AttachmentFiles};
use crate::checkpoints;
use crate::connections::{Clock, ConnectionId, Socket, ViewSink};
use crate::database::open_items::{self, OpenItemsError};
use crate::database::{Database, WriteTx, dedupe, environment_index, search, thread_log};
use crate::devices::{self, Devices};
use crate::diagnostics::Diagnostics;
use crate::directory_suggest;
use crate::file_search::{self, FileSearchParams};
use crate::forge;
use crate::harness_list;
use crate::harnesses::catch_up;
use crate::migration::{self, MigrationRequest};
use crate::model_list::ModelLists;
use crate::profile::{ProfileSource, Profiles};
use crate::projects::{self, ProjectContext};
use crate::settings::files::SettingsFiles;
use crate::settings::sections::Listen;
use crate::settings::{self, requests as settings_requests};
use crate::stop::Shutdown;
use crate::terminals::Terminals;
use crate::threads::withdrawals::Withdrawals;
use crate::threads::{self, NewThread, NewThreadDefaults, RewindPoint, Withdrawal};
use crate::upgrade::{self, Upgrader};
use crate::usage_limits;
use crate::usage_report;
use crate::view_activity::ViewActivityTracker;
use crate::worktrees::cleanup::Cleaner;
use crate::worktrees::{self, Placement, Worktrees};

/// The requests Steady answers.
pub trait Requests: Send + Sync {
    /// Why the mutating request `body` is refused whatever the database holds, if it is. It
    /// runs before the transaction, so that anything slow in it holds up only its own
    /// connection. Unless the request turns out to be a repeat, the refusal is recorded for
    /// dedupe like any other outcome. `profiles` are the Harness profiles as of this request, and
    /// `project_path` is the repository of the Project that a `thread_create`'s `cwd` is in.
    fn check(&self, _: &RequestBody, _: &Profiles, _: Option<&str>) -> Option<RequestError> {
        None
    }

    /// Applies `body`, which passed [`check`](Self::check), for `principal` at `now` inside
    /// `tx`, and returns its outcome, which
    /// is recorded for dedupe in the same transaction. `repo` is the repository that a
    /// `thread_create`'s `cwd` is in, whether or not it is a Project's.
    ///
    /// To refuse a request, return an [`Outcome::Error`] before changing anything: that
    /// outcome commits too. An `Err` means the database failed. It rolls everything back
    /// and drops the connection, and the client sends the request again on its next one.
    fn apply(
        &self,
        tx: &mut WriteTx<'_>,
        principal: Principal,
        body: RequestBody,
        profiles: &Profiles,
        repo: Option<&str>,
        now: Timestamp,
    ) -> rusqlite::Result<Outcome>;

    /// Answers `body`, which changes nothing, from one state of the database. An `Err` means
    /// the database failed, as in [`apply`](Self::apply).
    fn answer(&self, _: &Connection, _: Principal, _: RequestBody) -> rusqlite::Result<Outcome> {
        Ok(unknown_request())
    }
}

/// This build's requests.
pub struct SteadyRequests;

impl Requests for SteadyRequests {
    fn check(
        &self,
        body: &RequestBody,
        profiles: &Profiles,
        project_path: Option<&str>,
    ) -> Option<RequestError> {
        threads::check(body, profiles, project_path).or_else(|| upgrade::check(body))
    }

    fn apply(
        &self,
        tx: &mut WriteTx<'_>,
        principal: Principal,
        body: RequestBody,
        profiles: &Profiles,
        repo: Option<&str>,
        now: Timestamp,
    ) -> rusqlite::Result<Outcome> {
        match body {
            RequestBody::ThreadCreate {
                cwd,
                title,
                options,
                // `cwd` is where that came to.
                workspace: _,
            } => threads::create(
                tx,
                NewThread {
                    cwd,
                    title,
                    options: options.map(|it| *it).unwrap_or_default(),
                    defaults: NewThreadDefaults::All,
                    resume_any_lost_work: false,
                },
                repo,
                profiles,
                now,
            ),
            RequestBody::ThreadSetOptions {
                thread_id,
                options,
                on_background_work,
            } => threads::set_options(tx, &thread_id, options, on_background_work, profiles, now),
            RequestBody::ThreadApplyProfileSettings { thread_id } => {
                threads::apply_profile_settings(tx, &thread_id, profiles, now)
            }
            RequestBody::ThreadCancelProfileSwitch { thread_id } => {
                threads::cancel_profile_switch(tx, &thread_id, profiles, now)
            }
            RequestBody::ThreadFreshSession {
                thread_id,
                on_background_work,
            } => threads::start_fresh_session(tx, &thread_id, on_background_work, profiles, now),
            RequestBody::ThreadFork {
                thread_id,
                item_id,
                title,
            } => threads::fork(tx, &thread_id, &item_id, title, profiles, now),
            RequestBody::ThreadRewind {
                thread_id,
                target_item_id,
                mode,
            } => threads::rewind(tx, &thread_id, &target_item_id, mode, profiles, now),
            RequestBody::ThreadRewindBefore {
                thread_id,
                item_id,
                mode,
            } => threads::rewind_before(tx, &thread_id, &item_id, mode, profiles, now),
            RequestBody::ThreadSetupRetry { thread_id } => {
                worktrees::retry_setup(tx, &thread_id, profiles, now)
            }
            RequestBody::ThreadSetupContinue { thread_id } => {
                worktrees::continue_anyway(tx, &thread_id, profiles, now)
            }
            RequestBody::ThreadResumeNow { thread_id } => {
                usage_limits::resume_now(tx, &thread_id, profiles, now)
            }
            RequestBody::ThreadResumeAtReset { thread_id } => {
                usage_limits::resume_at_reset(tx, &thread_id, profiles, now)
            }
            RequestBody::ThreadSend {
                thread_id,
                text,
                follow_up,
                attachments,
            } => threads::send(tx, &thread_id, text, &attachments, follow_up, profiles, now),
            RequestBody::ThreadInterrupt { thread_id } => threads::interrupt(tx, &thread_id, now),
            RequestBody::ThreadInterruptAndSend {
                thread_id,
                text,
                attachments,
            } => threads::interrupt_and_send(tx, &thread_id, text, &attachments, profiles, now),
            RequestBody::ThreadStop { thread_id } => threads::stop(tx, &thread_id, profiles, now),
            RequestBody::ThreadQueueEdit {
                thread_id,
                item_id,
                text,
                attachments,
            } => threads::queue::edit(tx, &thread_id, &item_id, text, attachments.as_deref(), now),
            RequestBody::ThreadQueueCancel { thread_id, item_id } => {
                threads::queue::cancel(tx, &thread_id, &item_id, now)
            }
            RequestBody::ThreadQueueMove {
                thread_id,
                item_id,
                before,
            } => threads::queue::move_message(tx, &thread_id, &item_id, before.as_ref(), now),
            RequestBody::ThreadQueueSendNow { thread_id, item_id } => {
                threads::queue::send_now(tx, &thread_id, &item_id, profiles, now)
            }
            RequestBody::ThreadMarkRead { thread_id, seq } => {
                threads::mark_read(tx, &thread_id, seq, profiles, now)
            }
            RequestBody::ThreadPin { thread_id } => {
                threads::lifecycle::pin(tx, &thread_id, profiles, now)
            }
            RequestBody::ThreadUnpin { thread_id } => {
                threads::lifecycle::unpin(tx, &thread_id, profiles, now)
            }
            RequestBody::ThreadArchive { thread_id } => {
                threads::lifecycle::archive(tx, &thread_id, profiles, now)
            }
            RequestBody::ThreadUnarchive { thread_id } => {
                threads::lifecycle::unarchive(tx, &thread_id, profiles, now)
            }
            RequestBody::ThreadDelete {
                thread_id,
                remove_worktree,
            } => threads::lifecycle::delete(tx, &thread_id, remove_worktree, profiles, now),
            RequestBody::ThreadSetDraft {
                thread_id,
                text,
                attachments,
            } => threads::lifecycle::set_draft(
                tx,
                &thread_id,
                text,
                attachments.as_deref(),
                profiles,
                now,
            ),
            RequestBody::ThreadRename { thread_id, title } => {
                threads::lifecycle::rename(tx, &thread_id, title, profiles, now)
            }
            RequestBody::ThreadRegenerateTitle { thread_id } => {
                crate::titles::regenerate(tx, &thread_id)
            }
            RequestBody::ThreadLink { thread_id, url } => forge::link(tx, &thread_id, &url, now),
            RequestBody::ApprovalAnswer {
                thread_id,
                request_id,
                option_id,
                message,
            } => threads::answer_approval(
                tx, principal, &thread_id, request_id, option_id, message, profiles, now,
            ),
            RequestBody::QuestionAnswer {
                thread_id,
                request_id,
                answers,
            } => threads::answer_question(
                tx, principal, &thread_id, request_id, answers, profiles, now,
            ),
            RequestBody::QuestionDismiss {
                thread_id,
                request_id,
            } => threads::dismiss_question(tx, principal, &thread_id, request_id, profiles, now),
            RequestBody::SubagentStop {
                thread_id,
                subagent_id,
            } => threads::stop_subagent(tx, &thread_id, &subagent_id, now),
            RequestBody::SubagentBackground {
                thread_id,
                subagent_id,
            } => threads::background_subagent(tx, &thread_id, &subagent_id, now),
            RequestBody::SubagentSteer {
                thread_id,
                subagent_id,
                text,
            } => threads::steer_subagent(tx, &thread_id, &subagent_id, text, profiles, now),
            RequestBody::BackgroundWorkStop { thread_id, work_id } => {
                threads::stop_background_work(tx, &thread_id, &work_id, now)
            }
            RequestBody::OpenItemsLayoutEdit {
                project_id,
                thread_id,
                base_revision,
                layout,
            } => match open_items::edit_layout(
                tx,
                &project_id,
                &thread_id,
                base_revision,
                *layout,
                now,
            )? {
                Ok(updated) => Ok(Outcome::Result(ResponseBody::OpenItemsLayoutEdited {
                    revision: updated.revision,
                })),
                Err(OpenItemsError::RevisionConflict { latest }) => {
                    Ok(Outcome::Result(ResponseBody::OpenItemsLayoutConflict {
                        latest,
                    }))
                }
                Err(error) => Ok(Outcome::Error(error.into_request_error())),
            },
            _ => Ok(unknown_request()),
        }
    }

    fn answer(
        &self,
        connection: &Connection,
        _: Principal,
        body: RequestBody,
    ) -> rusqlite::Result<Outcome> {
        match body {
            RequestBody::ThreadList => threads::list(connection),
            RequestBody::AttachmentPath { content_ref } => {
                attachments::answer_path(connection, &content_ref)
            }
            RequestBody::SettingsSchema => Ok(Outcome::Result(ResponseBody::SettingsSchema {
                schema: settings::registry().schema().clone(),
            })),
            RequestBody::UsageReport(request) => usage_report::answer(connection, &request),
            _ => Ok(unknown_request()),
        }
    }
}

fn unknown_request() -> Outcome {
    Outcome::Error(RequestError {
        code: ErrorCode::UnknownRequest,
        message: "this Steady doesn't answer the request type".to_owned(),
        details: None,
    })
}

/// What a request gets whose connection drops before it is sent, as when the database failed.
fn unsent_outcome() -> Outcome {
    Outcome::Error(RequestError {
        code: ErrorCode::UnknownRequest,
        message: "the database failed".to_owned(),
        details: None,
    })
}

/// Whether the database has failed under a connection. The session's storage traits have no
/// way to say so, and anything the session makes of the failure would mislead the client,
/// so the connection drops instead of sending it. The client then reconnects and resumes.
#[derive(Clone, Default)]
pub struct StorageFailure(Rc<Cell<bool>>);

impl StorageFailure {
    /// Whether the database has failed.
    pub fn happened(&self) -> bool {
        self.0.get()
    }

    /// What the database answered, unless it failed, which this notes.
    pub fn check<T>(&self, result: rusqlite::Result<T>) -> Option<T> {
        result
            .inspect_err(|error| {
                tracing::error!(%error, "the database failed; dropping the connection");
                self.0.set(true);
            })
            .ok()
    }
}

/// The threads of the requests that sessions have begun. A request goes on when its connection is
/// gone, so that the client finds the outcome when it asks again.
#[derive(Clone, Default)]
pub struct RequestThreads(Arc<Mutex<Vec<JoinHandle<()>>>>);

impl RequestThreads {
    /// Waits until every request is done. No session may begin one any more.
    pub fn join(&self) {
        for thread in self.lock().drain(..) {
            let _ = thread.join();
        }
    }

    fn lock(&self) -> MutexGuard<'_, Vec<JoinHandle<()>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Begins the requests that a session doesn't wait for, each on a thread of its own.
pub struct BegunRequests {
    answer: Arc<dyn Fn(u64, rusqlite::Result<Outcome>) + Send + Sync>,
    threads: RequestThreads,
}

impl BegunRequests {
    /// Passes the id and the outcome of each request to `answer`, and leaves its thread to
    /// `threads`.
    pub fn new(
        threads: RequestThreads,
        answer: impl Fn(u64, rusqlite::Result<Outcome>) + Send + Sync + 'static,
    ) -> Self {
        Self {
            answer: Arc::new(answer),
            threads,
        }
    }

    fn begin(&self, id: u64, apply: impl FnOnce() -> rusqlite::Result<Outcome> + Send + 'static) {
        let answer = Arc::clone(&self.answer);
        let thread = thread::Builder::new()
            .name("steady-request".to_owned())
            .spawn(move || answer(id, apply()));
        match thread {
            Ok(thread) => {
                let mut threads = self.threads.lock();
                threads.retain(|thread| !thread.is_finished());
                threads.push(thread);
            }
            // The connection then drops, and the client sends the request again.
            Err(error) => (self.answer)(
                id,
                Err(rusqlite::Error::ToSqlConversionFailure(Box::new(error))),
            ),
        }
    }
}

/// What a `thread_create` needs. It runs git, and one in a new Worktree fetches its base ref, so no
/// session waits for it.
struct ThreadCreation {
    database: Arc<Database>,
    requests: Arc<dyn Requests>,
    settings: Arc<SettingsFiles>,
    profiles: ProfileSource,
    worktrees: Arc<Worktrees>,
    upgrader: Arc<Upgrader>,
}

impl ThreadCreation {
    /// Creates the Thread that `body` asks for, once its workspace is there, and records the
    /// outcome for dedupe.
    fn create(
        &self,
        key: DedupeKey,
        mut body: RequestBody,
        now: Timestamp,
    ) -> rusqlite::Result<Outcome> {
        // An upgrade would cut git short.
        let _holding_off = self.upgrader.hold_off();
        let _under_way = self.worktrees.requests().begin(key);
        if let Some(recorded) = self
            .database
            .write(move |tx| dedupe::current(tx, &key, now))?
        {
            return Ok(recorded);
        }
        let profiles = self.profiles.current();
        let repo = match &body {
            RequestBody::ThreadCreate { cwd, .. } => {
                let path = Path::new(cwd);
                (path.is_absolute() && path.is_dir())
                    .then(|| projects::git::resolve_repo(path).ok())
                    .flatten()
            }
            _ => None,
        };
        let project = repo
            .as_deref()
            .filter(|repo| self.settings.has_project(repo));
        let settled = match self.requests.check(&body, &profiles, project) {
            Some(refusal) => Err(refusal),
            None => self.settle_workspace(&mut body, project)?,
        };
        // The client asks again on its next connection.
        if let Err(refusal) = &settled
            && self.worktrees.requests().is_stopping()
        {
            return Ok(Outcome::Error(refusal.clone()));
        }
        let made = settled.as_ref().ok().cloned().flatten();
        let requests = Arc::clone(&self.requests);
        let outcome = self.database.write(move |tx| {
            dedupe::once(tx, &key, now, |tx| {
                let made = match settled {
                    Ok(made) => made,
                    Err(refusal) => return Ok(Outcome::Error(refusal)),
                };
                let principal = key.principal;
                let created =
                    requests.apply(tx, principal, body, &profiles, repo.as_deref(), now)?;
                if let Outcome::Result(ResponseBody::ThreadCreated { thread }) = &created
                    && let Some(made) = made
                {
                    worktrees::adopt(tx, &made, Some(&thread.id), &profiles, now)?;
                }
                Ok(created)
            })
        });
        if let Some(made) = made
            && !matches!(outcome, Ok(Outcome::Result(_)))
        {
            self.worktrees.undo(&made)?;
        }
        outcome
    }

    /// Makes the `cwd` of `body` the directory that the Thread is to work in, and makes that if it
    /// is a new Worktree.
    fn settle_workspace(
        &self,
        body: &mut RequestBody,
        project: Option<&str>,
    ) -> rusqlite::Result<Result<Option<worktrees::Made>, RequestError>> {
        let RequestBody::ThreadCreate {
            cwd,
            title,
            workspace,
            ..
        } = body
        else {
            return Ok(Ok(None));
        };
        let placement = self
            .worktrees
            .place(cwd, workspace.as_deref(), title.as_deref(), project);
        match placement {
            Ok(Placement::In(dir)) => {
                *cwd = dir;
                Ok(Ok(None))
            }
            Ok(Placement::New(new)) => Ok(self.worktrees.make(&new)?.map(|made| {
                cwd.clone_from(&made.path);
                Some(made)
            })),
            Err(refusal) => Ok(Err(refusal)),
        }
    }
}

/// What one connection's server session reaches Steady through.
pub struct SteadyCore {
    /// The database.
    pub database: Arc<Database>,
    /// Paired Devices, pairing codes and throttled last-seen state.
    pub devices: Arc<Devices>,
    /// Tells the time.
    pub clock: Clock,
    /// The requests Steady answers.
    pub requests: Arc<dyn Requests>,
    /// `steady.toml` and the secret store.
    pub settings: Arc<SettingsFiles>,
    /// What the requests on Projects reach Steady through.
    pub projects: ProjectContext,
    /// Steady's Terminals manager.
    pub terminals: Arc<Terminals>,
    /// Makes Worktrees.
    pub worktrees: Arc<Worktrees>,
    /// Runs on-demand `worktree_prune` sweeps.
    pub cleaner: Arc<Cleaner>,
    /// The Attachments' files.
    pub attachment_files: Arc<AttachmentFiles>,
    /// Tracks open Views across connected clients.
    pub view_activity: Arc<ViewActivityTracker>,
    /// This connection's unique id inside Steady.
    pub connection_id: ConnectionId,
    /// Delivers Terminal output and resyncs back to this connection's session thread.
    pub view_sink: ViewSink,
    /// The requests that the session doesn't wait for.
    pub begun: BegunRequests,
    /// Says when a Harness has answered about a message that is to be taken back.
    pub withdrawals: Arc<Withdrawals>,
    /// The Harness profiles.
    pub profiles: ProfileSource,
    /// Cached model lists and effort levels per Harness profile.
    pub model_lists: Arc<ModelLists>,
    /// Answers the requests on Steady itself.
    pub diagnostics: Arc<Diagnostics>,
    /// Set once the database has failed.
    pub failure: StorageFailure,
    /// This Steady's build.
    pub build: Build,
    /// Replaces this Steady when the client asks for it, or is newer.
    pub upgrader: Arc<Upgrader>,
    /// Coordinates requested clean shutdown (`steady stop [--all]`).
    pub shutdown: Arc<Shutdown>,
    /// The connection, which says what program a local client is.
    pub socket: Arc<Socket>,
    /// The HTTP `Host` header of a `/ws` connection, if it came over the network listener.
    pub ws_host: Option<String>,
}

impl Drop for SteadyCore {
    fn drop(&mut self) {
        self.terminals.connection_closed(self.connection_id);
        self.view_activity.connection_closed(self.connection_id);
    }
}

impl BuildMismatchPolicy for SteadyCore {
    fn local_build_mismatch(&mut self, client_build: &Build) -> BuildMismatchDecision {
        if let Socket::Unix(stream) = &*self.socket {
            // When it upgrades Steady, this process and the connection are gone before it returns.
            self.upgrader
                .follow(&self.database, &self.build, client_build, stream);
        }
        BuildMismatchDecision::Refuse
    }
}

impl DeviceRegistry for SteadyCore {
    fn device(&mut self, device_id: Ulid) -> Option<RegisteredDevice> {
        self.failure
            .check(self.devices.device(&self.database, device_id))
            .flatten()
    }

    fn device_seen(&mut self, device_id: Ulid, now: Timestamp) {
        let _ = self.failure.check(self.devices.note_seen(
            &self.database,
            device_id,
            now,
            self.ws_host.as_deref(),
        ));
    }
}

impl PairingCodeStore for SteadyCore {
    fn pairing_code(&mut self, code: &PairingCode) -> Option<StoredPairingCode> {
        self.failure
            .check(devices::pairing_code(&self.database, code))
            .flatten()
    }

    fn record_wrong_pairing_attempt(&mut self, code: &PairingCode) {
        let _ = self
            .failure
            .check(devices::record_wrong_pairing_attempt(&self.database, code));
    }

    fn pair_device(
        &mut self,
        code: &PairingCode,
        device: NewDevice,
        now: Timestamp,
    ) -> Option<Ulid> {
        self.failure
            .check(self.devices.pair_device(
                &self.database,
                code,
                device,
                self.ws_host.clone(),
                now,
            ))
            .flatten()
    }
}

impl DedupeStore for SteadyCore {
    fn recorded_response(&mut self, key: &DedupeKey) -> Option<RecordedResponse> {
        if let Some(recorded) = self.devices.recorded_pair_mint(key, (self.clock)()) {
            return Some(recorded);
        }
        self.read(|connection| dedupe::recorded(connection, key))
    }
}

impl RequestHandler for SteadyCore {
    fn begin_request(
        &mut self,
        id: u64,
        body: RequestBody,
        dedupe_key: Option<DedupeKey>,
        now: Timestamp,
    ) -> Option<RequestBody> {
        // `handle_request` refuses it once the database has failed, as it may just have.
        if self.failure.happened() {
            return Some(body);
        }
        // Only a mutating request has a key.
        let Some(key) = dedupe_key else {
            match body {
                RequestBody::HarnessList => {
                    let profiles = self.profiles.clone();
                    let upgrader = Arc::clone(&self.upgrader);
                    let requests = Arc::clone(&self.projects.clones);
                    self.begun.begin(id, move || {
                        let is_stopping = || requests.is_stopping();
                        let harnesses = harness_list::list(&profiles, &upgrader, &is_stopping);
                        Ok(Outcome::Result(ResponseBody::HarnessList { harnesses }))
                    });
                    return None;
                }
                RequestBody::ModelList {
                    profile,
                    refresh,
                    thread_id,
                } => {
                    let model_lists = Arc::clone(&self.model_lists);
                    let requests = Arc::clone(&self.projects.clones);
                    self.begun.begin(id, move || {
                        let is_stopping = || requests.is_stopping();
                        model_lists.list(&profile, refresh, thread_id.as_ref(), &is_stopping)
                    });
                    return None;
                }
                RequestBody::Doctor => {
                    let diagnostics = Arc::clone(&self.diagnostics);
                    let requests = Arc::clone(&self.projects.clones);
                    self.begun.begin(id, move || {
                        let is_stopping = || requests.is_stopping();
                        let report = Box::new(diagnostics.doctor(&is_stopping)?);
                        Ok(Outcome::Result(ResponseBody::Doctor { report }))
                    });
                    return None;
                }
                RequestBody::HoldersList => {
                    let diagnostics = Arc::clone(&self.diagnostics);
                    self.begun.begin(id, move || {
                        let holders = diagnostics.holders_list()?;
                        Ok(Outcome::Result(ResponseBody::HoldersList { holders }))
                    });
                    return None;
                }
                RequestBody::ThreadSearch {
                    query,
                    project_id,
                    harness,
                    kinds,
                    origin,
                    limit,
                } => {
                    let database = Arc::clone(&self.database);
                    let profiles = self.profiles.current();
                    self.begun.begin(id, move || {
                        let results = database.read(|connection| {
                            search::query(
                                connection,
                                &profiles,
                                &search::SearchQuery {
                                    query: &query,
                                    project_id: project_id.as_ref(),
                                    harness: harness.as_deref(),
                                    kinds: &kinds,
                                    origin,
                                    limit,
                                },
                            )
                        })?;
                        Ok(Outcome::Result(ResponseBody::ThreadSearchResults {
                            hits: results.hits,
                            truncated: results.truncated,
                        }))
                    });
                    return None;
                }
                RequestBody::FileSearch {
                    project_id,
                    cwd,
                    query,
                    limit,
                } => {
                    let database = Arc::clone(&self.database);
                    let upgrader = Arc::clone(&self.upgrader);
                    self.begun.begin(id, move || {
                        file_search::answer(
                            &database,
                            FileSearchParams {
                                project_id,
                                cwd,
                                query,
                                limit,
                            },
                            Some(&upgrader),
                        )
                    });
                    return None;
                }
                RequestBody::DirectorySuggest { query, limit } => {
                    let database = Arc::clone(&self.database);
                    let variables = Arc::clone(&self.profiles.variables);
                    let upgrader = Arc::clone(&self.upgrader);
                    let requests = Arc::clone(&self.projects.clones);
                    self.begun.begin(id, move || {
                        let is_stopping = || requests.is_stopping();
                        directory_suggest::answer(
                            &database,
                            &variables,
                            query.as_deref(),
                            limit,
                            &upgrader,
                            &is_stopping,
                        )
                    });
                    return None;
                }
                RequestBody::ThreadDiff {
                    thread_id,
                    range,
                    ignore_whitespace,
                } => {
                    let database = Arc::clone(&self.database);
                    let upgrader = Arc::clone(&self.upgrader);
                    let requests = Arc::clone(&self.projects.clones);
                    self.begun.begin(id, move || {
                        let is_stopping = || requests.is_stopping();
                        checkpoints::answer_diff(
                            &database,
                            &thread_id,
                            range,
                            ignore_whitespace,
                            Some(&upgrader),
                            &is_stopping,
                        )
                    });
                    return None;
                }
                other => return Some(other),
            }
        };
        match body {
            RequestBody::ThreadRewind {
                thread_id,
                target_item_id,
                mode: RewindMode::FilesToo,
            } => {
                let point = RewindPoint::After(target_item_id);
                self.begin_file_rewind(id, key, thread_id, point, now);
                None
            }
            RequestBody::ThreadRewindBefore {
                thread_id,
                item_id,
                mode: RewindMode::FilesToo,
            } => {
                let point = RewindPoint::Before(item_id);
                self.begin_file_rewind(id, key, thread_id, point, now);
                None
            }
            RequestBody::WorktreePrune { dry_run } => {
                let database = Arc::clone(&self.database);
                let cleaner = Arc::clone(&self.cleaner);
                let requests = Arc::clone(&self.projects.clones);
                self.begun.begin(id, move || {
                    let _under_way = requests.begin(key);
                    if let Some(recorded) =
                        database.write(move |tx| dedupe::current(tx, &key, now))?
                    {
                        return Ok(recorded);
                    }
                    let report = cleaner.prune(dry_run)?;
                    if requests.is_stopping() {
                        return Ok(Outcome::Error(RequestError {
                            code: ErrorCode::WorktreeFailed,
                            message: "Steady is stopping".to_owned(),
                            details: None,
                        }));
                    }
                    let outcome = Outcome::Result(ResponseBody::WorktreePruned {
                        dry_run,
                        removed: report.removed,
                        kept: report.kept,
                        pruned_pull_refs: report.pruned_pull_refs,
                    });
                    database.write(move |tx| dedupe::once(tx, &key, now, |_| Ok(outcome)))
                });
                None
            }
            RequestBody::HolderKill { holder_id, signal } => {
                let database = Arc::clone(&self.database);
                let diagnostics = Arc::clone(&self.diagnostics);
                let requests = Arc::clone(&self.projects.clones);
                self.begun.begin(id, move || {
                    let _under_way = requests.begin(key);
                    if let Some(recorded) =
                        database.write(move |tx| dedupe::current(tx, &key, now))?
                    {
                        return Ok(recorded);
                    }
                    let outcome = diagnostics.holder_kill(&holder_id, signal)?;
                    database.write(move |tx| dedupe::once(tx, &key, now, |_| Ok(outcome)))
                });
                None
            }
            RequestBody::MigrationRun {
                harnesses,
                t3_overlay,
                dry_run,
            } => {
                let request = MigrationRequest {
                    harnesses,
                    t3_overlay,
                    dry_run,
                };
                let projects = self.projects.clone();
                let files = Arc::clone(&self.attachment_files);
                self.begun.begin(id, move || {
                    migration::run(&projects, &files, key, &request, now)
                });
                None
            }
            RequestBody::ThreadCreate { .. } => {
                let creation = ThreadCreation {
                    database: Arc::clone(&self.database),
                    requests: Arc::clone(&self.requests),
                    settings: Arc::clone(&self.settings),
                    profiles: self.profiles.clone(),
                    worktrees: Arc::clone(&self.worktrees),
                    upgrader: Arc::clone(&self.upgrader),
                };
                self.begun
                    .begin(id, move || creation.create(key, body, now));
                None
            }
            RequestBody::AttachmentUpload { name, bytes } => {
                let files = Arc::clone(&self.attachment_files);
                self.begun
                    .begin(id, move || files.upload(key, name, &bytes, now));
                None
            }
            RequestBody::TerminalOpen(request) => {
                let terminals = Arc::clone(&self.terminals);
                self.begun
                    .begin(id, move || terminals.open(key, *request, now));
                None
            }
            RequestBody::ProfileSignIn { profile } => {
                let terminals = Arc::clone(&self.terminals);
                self.begun
                    .begin(id, move || terminals.sign_in(key, profile, now));
                None
            }
            RequestBody::TerminalClose { terminal_id } => {
                let terminals = Arc::clone(&self.terminals);
                self.begun
                    .begin(id, move || terminals.close_request(key, &terminal_id, now));
                None
            }
            RequestBody::TerminalRestart { terminal_id } => {
                let terminals = Arc::clone(&self.terminals);
                self.begun
                    .begin(id, move || terminals.restart(key, &terminal_id, now));
                None
            }
            RequestBody::ThreadMessageWithdraw { thread_id, item_id } => {
                let database = Arc::clone(&self.database);
                let withdrawals = Arc::clone(&self.withdrawals);
                let profiles = self.profiles.clone();
                self.begun.begin(id, move || {
                    withdraw(
                        &database,
                        &withdrawals,
                        &profiles,
                        key,
                        &thread_id,
                        &item_id,
                        now,
                    )
                });
                None
            }
            other => {
                if !projects::is_slow(&other) {
                    return Some(other);
                }
                let projects = self.projects.clone();
                self.begun
                    .begin(id, move || projects::handle(&projects, key, other, now));
                None
            }
        }
    }

    fn handle_request(
        &mut self,
        principal: Principal,
        body: RequestBody,
        dedupe_key: Option<DedupeKey>,
        now: Timestamp,
    ) -> Outcome {
        if self.failure.happened() {
            return unsent_outcome();
        }
        // Only a mutating request has a key.
        let Some(key) = dedupe_key else {
            if let RequestBody::DevicesList = body {
                let outcome = devices::list(&self.database, principal, now);
                return self.failure.check(outcome).unwrap_or_else(unsent_outcome);
            }
            if let RequestBody::TerminalPalette { palette } = body {
                return match self
                    .terminals
                    .set_client_palette(self.connection_id, palette)
                {
                    Ok(()) => Outcome::Result(ResponseBody::TerminalPaletteSet),
                    Err(error) => Outcome::Error(error),
                };
            }
            if let RequestBody::ViewActivity {
                object,
                focused,
                last_input,
            } = body
            {
                self.terminals
                    .note_view_activity(self.connection_id, last_input);
                self.view_activity
                    .report(self.connection_id, object, focused, last_input, now);
                return Outcome::Result(ResponseBody::ViewActivityNoted);
            }
            if let RequestBody::ViewClose { object } = body {
                self.view_activity.close(self.connection_id, &object);
                return Outcome::Result(ResponseBody::ViewClosed);
            }
            if let Some(outcome) = settings_requests::answer(&self.settings, &body) {
                return outcome;
            }
            if projects::answers(&body) {
                let profiles = self.profiles.current();
                let outcome =
                    projects::answer(&self.database, &profiles, body, now, &self.upgrader);
                return self.failure.check(outcome).unwrap_or_else(unsent_outcome);
            }
            let outcome = self
                .database
                .read(|connection| self.requests.answer(connection, principal, body));
            return self.failure.check(outcome).unwrap_or_else(unsent_outcome);
        };
        // The session looks the key up first, and may have failed to.
        if self.failure.happened() {
            return unsent_outcome();
        }
        if let RequestBody::PairMint = body {
            let public_url = self
                .profiles
                .settings
                .current()
                .get::<Listen>()
                .listen
                .public_url
                .clone();
            let outcome =
                self.devices
                    .mint(&self.database, key, public_url, self.ws_host.clone(), now);
            return self.failure.check(outcome).unwrap_or_else(unsent_outcome);
        }
        if let RequestBody::DeviceRevoke { device_id } = body {
            let outcome = devices::revoke_device(&self.database, key, device_id, now);
            return self.failure.check(outcome).unwrap_or_else(unsent_outcome);
        }
        if let RequestBody::PairCodeRevoke { pairing_code } = body {
            let outcome = devices::revoke_pairing_code(&self.database, key, pairing_code, now);
            return self.failure.check(outcome).unwrap_or_else(unsent_outcome);
        }
        if settings_requests::changes(&body) {
            let outcome = self.change_settings(key, body, now);
            return self.failure.check(outcome).unwrap_or_else(unsent_outcome);
        }
        if projects::handles(&body) {
            let outcome = projects::handle(&self.projects, key, body, now);
            return self.failure.check(outcome).unwrap_or_else(unsent_outcome);
        }
        let requests = Arc::clone(&self.requests);
        let profiles = self.profiles.current();
        let refusal = requests.check(&body, &profiles, None);
        // It needs the process rather than a transaction, so it isn't among the `requests`.
        if let (None, RequestBody::SteadyRestart { path }) = (&refusal, &body) {
            let target = PathBuf::from(path);
            let outcome = self.upgrader.restart(&self.database, target, key, now);
            return self.failure.check(outcome).unwrap_or_else(unsent_outcome);
        }
        if let (None, RequestBody::SteadyStop { all }) = (&refusal, &body) {
            let all = *all;
            let _stopping = self.upgrader.hold_off();
            let outcome = self.database.write(move |tx| {
                let mut fresh = false;
                let outcome = dedupe::once(tx, &key, now, |_| {
                    fresh = true;
                    Ok(Outcome::Result(ResponseBody::SteadyStopping))
                })?;
                Ok((fresh, outcome))
            });
            let Some((fresh, outcome)) = self.failure.check(outcome) else {
                return unsent_outcome();
            };
            if fresh {
                self.shutdown.request(all);
            }
            return outcome;
        }
        // Check for external writes before accepting a Turn, Fork, or Rewind so imported external
        // Turns precede the operation in the Thread log and any stale headless process is replaced.
        if refusal.is_none()
            && let RequestBody::ThreadSend { thread_id, .. }
            | RequestBody::ThreadInterruptAndSend { thread_id, .. }
            | RequestBody::ThreadQueueSendNow { thread_id, .. }
            | RequestBody::ThreadFork { thread_id, .. }
            | RequestBody::ThreadRewind { thread_id, .. }
            | RequestBody::ThreadRewindBefore { thread_id, .. } = &body
            && self
                .failure
                .check(catch_up::check_thread(
                    &self.database,
                    &self.attachment_files,
                    &self.profiles,
                    &self.clock,
                    thread_id,
                ))
                .is_none()
        {
            return unsent_outcome();
        }
        let outcome = self.database.write(move |tx| {
            dedupe::once(tx, &key, now, |tx| match refusal {
                Some(error) => Ok(Outcome::Error(error)),
                None => requests.apply(tx, principal, body, &profiles, None, now),
            })
        });
        self.failure.check(outcome).unwrap_or_else(unsent_outcome)
    }
}

impl SteadyCore {
    /// Begins a Rewind that restores files too, which runs git outside the transaction.
    fn begin_file_rewind(
        &mut self,
        id: u64,
        key: DedupeKey,
        thread_id: ThreadId,
        point: RewindPoint,
        now: Timestamp,
    ) {
        let database = Arc::clone(&self.database);
        let files = Arc::clone(&self.attachment_files);
        let profiles = self.profiles.clone();
        let clock = Arc::clone(&self.clock);
        let upgrader = Arc::clone(&self.upgrader);
        let clones = Arc::clone(&self.projects.clones);
        self.begun.begin(id, move || {
            let _under_way = clones.begin(key);
            threads::rewind_with_files(
                &database, &files, &thread_id, &point, key, &profiles, &clock, &upgrader, now,
            )
        });
    }

    /// Applies `body`, which changes the settings' files, and records its outcome for dedupe.
    ///
    /// The files aren't part of the transaction, so a crash can come between the two, and dedupe
    /// (ADR 0011) then doesn't know of the request. The files still end up as the client asked,
    /// but its repeat can get another answer: an edit that was made is a conflict, because the
    /// file is no longer at its base, and a secret that was removed is unknown.
    fn change_settings(
        &self,
        key: DedupeKey,
        body: RequestBody,
        now: Timestamp,
    ) -> rusqlite::Result<Outcome> {
        // An upgrade would be such a crash.
        let _writing = self.upgrader.hold_off();
        // Until the outcome is recorded, so that a repeat on another connection finds it.
        let files = self.settings.change();
        let recorded = self
            .database
            .write(move |tx| dedupe::current(tx, &key, now))?;
        if let Some(outcome) = recorded {
            return Ok(outcome);
        }
        let renamed = renamed_profiles(&body);
        let outcome = settings_requests::change(&files, body);
        if let Outcome::Result(ResponseBody::SettingsWritten { .. }) = &outcome {
            // The client's next request can already be about a profile that it has just made,
            // and republishing renamed Threads below needs the new profile's Harness.
            self.profiles.settings.catch_up_locked(&files);
        }
        let current_profiles = self.profiles.current();
        let recorded = outcome.clone();
        let terminals = Arc::clone(&self.terminals);
        self.database.write(move |tx| {
            if let Outcome::Result(_) = &recorded {
                for (from, to) in &renamed {
                    threads::rename_profile(tx, from, to, &current_profiles, now)?;
                    crate::database::model_lists::rename_profile(tx, from, to)?;
                    terminals.rename_sign_in_profile(from, to);
                }
            }
            dedupe::record(tx, &key, now, &recorded)
        })?;
        Ok(outcome)
    }

    fn read<T>(&self, query: impl FnOnce(&Connection) -> rusqlite::Result<Option<T>>) -> Option<T> {
        self.failure.check(self.database.read(query)).flatten()
    }

    /// The cursor of the entry `seq` of any Thread's log, or the change `seq` of the Environment
    /// index.
    fn cursor(&self, seq: u64) -> Cursor {
        Cursor {
            epoch: self.database.epoch(),
            seq,
        }
    }
}

/// Carries out a `thread_message_withdraw`, and waits until it is settled. Only then is the outcome
/// recorded for dedupe: a client that sends the request again before that, such as to the next
/// Steady, waits for the same withdrawal.
fn withdraw(
    database: &Database,
    withdrawals: &Withdrawals,
    profiles: &ProfileSource,
    key: DedupeKey,
    thread_id: &ThreadId,
    item_id: &ItemId,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    loop {
        let settled_before = withdrawals.count();
        let (thread_id, item_id) = (thread_id.clone(), item_id.clone());
        let profiles = profiles.current();
        let settled = database.write(move |tx| {
            if let Some(outcome) = dedupe::current(tx, &key, now)? {
                return Ok(Some(outcome));
            }
            match threads::withdraw(tx, &thread_id, &item_id, &profiles, now)? {
                Withdrawal::Settled(outcome) => {
                    dedupe::record(tx, &key, now, &outcome)?;
                    Ok(Some(outcome))
                }
                Withdrawal::Asked => Ok(None),
            }
        })?;
        if let Some(outcome) = settled {
            return Ok(outcome);
        }
        if !withdrawals.wait_past(settled_before) {
            // Steady closed every connection before it stopped the wait, so nobody gets this. The
            // client asks the next Steady.
            return Ok(unsent_outcome());
        }
    }
}

/// The Harness profiles that `body` renames, each from its old slug to its new one.
fn renamed_profiles(body: &RequestBody) -> Vec<(String, String)> {
    let RequestBody::SettingsEdit { edits, .. } = body else {
        return Vec::new();
    };
    let renamed = edits.iter().filter_map(|edit| match edit {
        SettingsEdit::RenameProfile { from, to } => Some((from.clone(), to.clone())),
        _ => None,
    });
    renamed.collect()
}

impl TerminalSource for SteadyCore {
    fn attach_terminal(
        &mut self,
        view: TerminalViewId,
        terminal_id: &TerminalId,
        size: TerminalSize,
    ) -> Result<TerminalSnapshot, RequestError> {
        self.terminals
            .attach(self.view_sink.clone(), view, terminal_id, size)
    }

    fn resize_terminal_view(
        &mut self,
        view: TerminalViewId,
        terminal_id: &TerminalId,
        size: TerminalSize,
    ) {
        self.terminals
            .resize_view(self.connection_id, view, terminal_id, size);
    }

    fn terminal_input(&mut self, view: TerminalViewId, terminal_id: &TerminalId, bytes: Vec<u8>) {
        self.terminals
            .input(self.connection_id, view, terminal_id, bytes);
    }

    fn resync_terminal_view(
        &mut self,
        view: TerminalViewId,
        renewed: TerminalViewId,
        terminal_id: &TerminalId,
    ) -> Option<TerminalSnapshot> {
        self.terminals
            .resync_view(self.connection_id, view, renewed, terminal_id)
    }

    fn detach_terminal(&mut self, view: TerminalViewId, terminal_id: &TerminalId) {
        self.terminals.detach(self.connection_id, view, terminal_id);
    }
}

impl ThreadLogSource for SteadyCore {
    fn thread_log_head(&mut self, thread_id: &ThreadId) -> Option<ThreadLogHead> {
        self.failure.check(catch_up::check_thread(
            &self.database,
            &self.attachment_files,
            &self.profiles,
            &self.clock,
            thread_id,
        ))?;
        let last_seq = self.read(|connection| thread_log::last_seq(connection, thread_id))?;
        Some(ThreadLogHead {
            cursor: self.cursor(last_seq),
            retained_from_seq: 1,
        })
    }

    fn thread_log_entries_after(
        &mut self,
        thread_id: &ThreadId,
        cursor: &Cursor,
        limit: usize,
    ) -> Option<Vec<Entry>> {
        if cursor.epoch != self.database.epoch() {
            return None;
        }
        self.read(|connection| {
            let entries = thread_log::entries_after(connection, thread_id, cursor.seq, limit)?;
            if entries.is_empty() && thread_log::last_seq(connection, thread_id)?.is_none() {
                return Ok(None);
            }
            Ok(Some(entries))
        })
    }

    fn thread_log_snapshot(&mut self, thread_id: &ThreadId) -> Option<ThreadLogSnapshot> {
        let (last_seq, items) =
            self.read(|connection| thread_log::snapshot(connection, thread_id))?;
        Some(ThreadLogSnapshot {
            cursor: self.cursor(last_seq),
            items,
        })
    }

    fn thread_log_items_at(&mut self, thread_id: &ThreadId, cursor: &Cursor) -> Option<Items> {
        if cursor.epoch != self.database.epoch() {
            return None;
        }
        self.read(|connection| thread_log::items_at(connection, thread_id, cursor.seq).map(Some))
    }
}

impl EnvironmentIndexSource for SteadyCore {
    fn environment_index_head(&mut self) -> Option<EnvironmentIndexHead> {
        let head = self.read(|connection| environment_index::head(connection).map(Some))?;
        Some(EnvironmentIndexHead {
            cursor: self.cursor(head.last_seq),
            retained_from_seq: head.retained_from_seq,
        })
    }

    fn environment_index_changes_after(
        &mut self,
        cursor: &Cursor,
        limit: usize,
    ) -> Option<Vec<RecordedIndexChange>> {
        if cursor.epoch != self.database.epoch() {
            return None;
        }
        self.read(|connection| environment_index::changes_after(connection, cursor.seq, limit))
    }

    fn environment_index_snapshot(&mut self) -> Option<EnvironmentIndexSnapshot> {
        let (last_seq, records) =
            self.read(|connection| environment_index::snapshot(connection).map(Some))?;
        Some(EnvironmentIndexSnapshot {
            cursor: self.cursor(last_seq),
            records,
        })
    }
}
