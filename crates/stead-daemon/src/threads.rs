//! The requests on Threads. [`check`] refuses what is wrong with a request in itself. The
//! rest runs inside the transaction that records the response, and refuses before it changes
//! anything. Sending messages and taking them back is in `messages`, those that wait for a Turn to
//! end in [`queue`], those from Stead itself in [`stead_messages`], Stop in `stop`, what a Thread
//! runs on in `options`, and Environment index publishing in [`index`].

use std::path::Path;

use rusqlite::Connection;
use serde_json::Value;
use stead_harness::request::{
    AnswerError, ApprovalOption, ApprovalOptionKind, OptionId,
    QuestionAnswer as HarnessQuestionAnswer, QuestionId, RequestId, check_answers,
};
use stead_harness::{
    BackgroundWorkId as HarnessBackgroundWorkId, Capability, Command, CommandBody, CommandId,
    ContentBlock,
};
use stead_protocol::request::{
    ErrorCode, FreshSessionBackgroundWork, MAX_MESSAGE_LEN, MAX_TITLE_LEN, Outcome, RequestBody,
    RequestError, ResponseBody,
};
use stead_protocol::server::Principal;
use stead_protocol::thread::{
    BackgroundWorkId, BackgroundWorkReport, Thread, ThreadOptions, ThreadState,
};
use stead_protocol::thread_log::{
    ApprovalAnswer, ApprovalDecision, ApprovalOptionId, EntryBody, HarnessRequestId, Item, ItemId,
    ItemKind, NoticeLevel, Origin, Patch, PromptAnswer, QuestionAnswer, Resolution, SubagentId,
    ThreadId,
};
use stead_protocol::{Timestamp, Ulid};

use crate::database::harness_sessions::SessionStart;
use crate::database::open_requests::{
    self, RequestPayload, RequestStatus, ResolvedBy, StoredRequest,
};
use crate::database::thread_log::{self, NewEntry};
use crate::database::{WriteTx, harness_sessions, outbox, projects as db_projects, threads};
use crate::harnesses::adapter::HarnessAdapter;
use crate::profile::Profiles;
use crate::{attachments, handoff, random};

mod fork;
pub mod index;
pub mod lifecycle;
pub(crate) mod messages;
mod options;
pub mod queue;
mod rewind;
pub mod stead_messages;
mod stop;
pub mod withdrawals;

pub use fork::fork;
pub(crate) use fork::{can_fork, is_at_session_tip};
pub use messages::{Withdrawal, interrupt_and_send, send, withdraw};
pub(crate) use options::for_new_thread;
pub use options::{
    NewThreadDefaults, apply_pending_switch, apply_profile_settings, cancel_profile_switch,
    rename_profile, set as set_options, settle_pending_switch,
};
pub use rewind::{RewindPoint, rewind, rewind_before, rewind_with_files};
pub(crate) use stop::prepare_end_all;
pub use stop::stop;

/// Why `body` is wrong in itself, if it is. This looks at the filesystem, which can be slow,
/// so it runs outside the transaction. `project_path` is the registered Project repository path
/// resolved from a `thread_create`'s `cwd`, if any.
pub fn check(
    body: &RequestBody,
    profiles: &Profiles,
    project_path: Option<&str>,
) -> Option<RequestError> {
    match body {
        RequestBody::ThreadCreate {
            cwd,
            title,
            options,
            ..
        } => {
            let path = Path::new(cwd);
            if !path.is_absolute() || !path.is_dir() {
                return Some(RequestError {
                    code: ErrorCode::InvalidCwd,
                    message: "the cwd isn't an absolute path to a directory".to_owned(),
                    details: None,
                });
            }
            let title = title.as_deref();
            title
                .and_then(|it| check_text(it, MAX_TITLE_LEN, "title", ErrorCode::InvalidTitle))
                .or_else(|| {
                    let options = options.as_deref().cloned().unwrap_or_default();
                    options::check_for_new_thread(options, project_path, profiles).err()
                })
        }
        RequestBody::ThreadFork { title, .. } | RequestBody::ThreadRename { title, .. } => title
            .as_deref()
            .and_then(|it| check_text(it, MAX_TITLE_LEN, "title", ErrorCode::InvalidTitle)),
        RequestBody::ThreadSetDraft {
            text, attachments, ..
        } => {
            let len = text.as_ref().map_or(0, String::len);
            let too_long = (len > MAX_MESSAGE_LEN).then(|| RequestError {
                code: ErrorCode::InvalidMessage,
                message: format!("a draft can't be longer than {MAX_MESSAGE_LEN} bytes"),
                details: None,
            });
            too_long.or_else(|| attachments::check_refs(attachments.as_deref().unwrap_or_default()))
        }
        RequestBody::ThreadSetOptions { options, .. } => options::check(options, profiles).err(),
        RequestBody::ThreadSend {
            text, attachments, ..
        }
        | RequestBody::ThreadInterruptAndSend {
            text, attachments, ..
        } => check_message(text).or_else(|| attachments::check_refs(attachments)),
        RequestBody::ThreadQueueEdit {
            text, attachments, ..
        } => check_message(text)
            .or_else(|| attachments::check_refs(attachments.as_deref().unwrap_or_default())),
        RequestBody::SubagentSteer { text, .. } => check_message(text),
        RequestBody::ApprovalAnswer { message, .. } => message
            .as_deref()
            .filter(|text| text.len() > MAX_MESSAGE_LEN)
            .map(|_| RequestError {
                code: ErrorCode::InvalidAnswer,
                message: format!(
                    "an approval message can't be longer than {MAX_MESSAGE_LEN} bytes"
                ),
                details: None,
            }),
        RequestBody::QuestionAnswer { answers, .. } => {
            let texts = answers.iter().filter_map(|answer| answer.other.as_deref());
            (texts.map(str::len).sum::<usize>() > MAX_MESSAGE_LEN).then(|| RequestError {
                code: ErrorCode::InvalidAnswer,
                message: format!(
                    "what is typed for a question can't be longer than {MAX_MESSAGE_LEN} bytes in all"
                ),
                details: None,
            })
        }
        _ => None,
    }
}

fn check_message(text: &str) -> Option<RequestError> {
    check_text(text, MAX_MESSAGE_LEN, "message", ErrorCode::InvalidMessage)
}

/// Why `text` can't be the `what` of something, if it can't.
pub(crate) fn check_text(
    text: &str,
    max_len: usize,
    what: &str,
    code: ErrorCode,
) -> Option<RequestError> {
    (text.trim().is_empty() || text.len() > max_len).then(|| RequestError {
        code,
        message: format!("a {what} can't be blank or longer than {max_len} bytes"),
        details: None,
    })
}

/// A Thread to start.
#[derive(Clone, Debug, Default)]
pub struct NewThread {
    /// The directory that its Harness runs in.
    pub cwd: String,
    /// Its title, if it has one.
    pub title: Option<String>,
    /// What it runs on, where that isn't left to the settings.
    pub options: ThreadOptions,
    /// What the settings choose for it.
    pub defaults: NewThreadDefaults,
    /// Whether its agent goes on by itself after any Background work is lost, and not only
    /// Subagents. That is for Delegated threads and workflow steps (M4).
    pub resume_any_lost_work: bool,
}

/// Answers a `thread_create` that passed [`check`]. `resolved_repo` is the canonical repository
/// path resolved from the `cwd` outside the transaction, if that lies inside a git repository.
pub fn create(
    tx: &mut WriteTx<'_>,
    new: NewThread,
    resolved_repo: Option<&str>,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    if let Some(worktree) = crate::worktrees::containing_canonical(tx, Path::new(&new.cwd))?
        && worktree.stage == crate::database::worktrees::Stage::Removing
    {
        return Ok(Outcome::Error(crate::worktrees::worktree_failed(
            crate::worktrees::removing_message(&worktree.path),
        )));
    }
    let project = match resolved_repo {
        Some(repo_path) => db_projects::by_path(tx, repo_path)?,
        None => None,
    };
    let project_path = project.as_ref().map(|project| project.path.as_str());
    let chosen = options::for_new_thread(new.options, new.defaults, project_path, profiles);
    let options = match chosen {
        Ok(options) => options,
        Err(refusal) => return Ok(Outcome::Error(refusal)),
    };
    let mut thread = Thread {
        id: ThreadId::new(fresh_id(now)?.to_string()),
        project_id: project.map(|project| project.id),
        cwd: new.cwd,
        title: new.title,
        state: ThreadState::Idle,
        profile: options.profile,
        model: options.model,
        effort: options.effort,
        model_options: options.model_options,
        access_level: options.access_level,
        plan_mode: options.plan_mode,
        parent: None,
    };
    threads::create(tx, &thread, now)?;
    if new.resume_any_lost_work {
        threads::set_resume_any_lost_work(tx, &thread.id, true)?;
    }
    threads::touch_activity(tx, &thread.id, now)?;
    harness_sessions::create_first(tx, &thread.id)?;
    for left_out in options.left_out {
        let (level, text) = (NoticeLevel::Warning, left_out.to_string());
        add_item(tx, &thread.id, 0, ItemKind::Notice { level, text }, now)?;
    }
    // The setup of an existing Worktree can have failed.
    threads::set_state(tx, &thread.id, thread.state)?;
    thread.state = threads::state(tx, &thread.id)?.unwrap_or(thread.state);
    index::publish(tx, &thread.id, profiles, now)?;
    Ok(Outcome::Result(ResponseBody::ThreadCreated {
        thread: Box::new(thread),
    }))
}

/// Answers `thread_interrupt`: it queues the command that interrupts the Harness. An idle
/// Thread is refused, because the command would interrupt its next Turn instead. A Thread that
/// is `waiting_on_user` during a running Turn can still be interrupted.
pub fn interrupt(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    if threads::state(tx, thread_id)?.is_none() {
        return Ok(unknown_thread());
    }
    if threads::waiting_project_trust(tx, thread_id)?.is_some() {
        return Ok(refuse(
            ErrorCode::ThreadNotWorking,
            "the Thread has no Turn to interrupt",
        ));
    }
    let mapping = harness_sessions::mapping(tx, thread_id)?;
    if !mapping.is_working_visible() {
        return Ok(refuse(
            ErrorCode::ThreadNotWorking,
            "the Thread has no Turn to interrupt",
        ));
    }
    messages::interrupt_turn(tx, thread_id, now)?;
    Ok(Outcome::Result(ResponseBody::ThreadInterruptRequested))
}

/// Answers `thread_fresh_session`: it marks in the Thread log that a Fresh session starts there,
/// and has the Thread's next message go to a new Harness session.
pub fn start_fresh_session(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    on_background_work: Option<FreshSessionBackgroundWork>,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    if threads::state(tx, thread_id)?.is_none() {
        return Ok(unknown_thread());
    }
    let mapping = harness_sessions::mapping(tx, thread_id)?;
    if mapping.is_working_visible() || mapping.has_open_requests() {
        return Ok(refuse(
            ErrorCode::ThreadWorking,
            "the Thread is working; interrupt it or wait for it first",
        ));
    }
    let session = harness_sessions::current(tx, thread_id)?;
    let keep_work = if session.process.is_some() && mapping.has_reported_background_work() {
        match on_background_work {
            None => {
                return Ok(Outcome::Error(RequestError::background_work_running(
                    "the Thread's Background work would stop; stop it anyway, or keep it",
                    mapping.reported_background_work().to_vec(),
                )));
            }
            Some(FreshSessionBackgroundWork::Stop) => false,
            Some(FreshSessionBackgroundWork::Keep) => {
                if !session.supports(Capability::FreshSession) {
                    return Ok(refuse(
                        ErrorCode::UnsupportedCapability,
                        "the running Harness cannot keep Background work across a Fresh session",
                    ));
                }
                true
            }
            Some(_) => {
                return Ok(refuse(
                    ErrorCode::UnsupportedOption,
                    "unsupported `on_background_work` value for Fresh session",
                ));
            }
        }
    } else {
        false
    };
    let already_pending_fresh = mapping.has_pending_fresh_session();
    crate::usage_limits::cancel(tx, thread_id, true, now)?;
    harness_sessions::update_mapping(tx, thread_id, |mapping| {
        mapping.clear_sticky_state();
        if keep_work {
            mapping.begin_fresh_session();
        } else {
            mapping.clear_pending_fresh_session();
        }
    })?;
    threads::set_state(tx, thread_id, ThreadState::Idle)?;
    threads::set_resets_at(tx, thread_id, None)?;
    threads::touch_activity(tx, thread_id, now)?;
    stead_messages::forget_interrupted_turn(tx, thread_id)?;
    stead_messages::forget_lost_background_work(tx, thread_id)?;
    crate::notifications::turns::forget(tx, thread_id)?;
    if keep_work {
        harness_sessions::set_suggested_reply(tx, thread_id, None)?;
        if !already_pending_fresh {
            outbox::push(
                tx,
                thread_id,
                &Command::new(fresh_command_id(now)?, CommandBody::FreshSession),
            )?;
        }
    } else {
        leave_session(tx, thread_id, SessionStart::Fresh, now)?;
    }
    let session_index = next_message_session(tx, thread_id)?;
    add_item(tx, thread_id, session_index, ItemKind::FreshSession, now)?;
    index::publish(tx, thread_id, profiles, now)?;
    Ok(Outcome::Result(ResponseBody::ThreadFreshSessionStarted))
}

/// Answers `approval_answer`. The first valid answer wins, and a later one is told who gave it.
/// Only the owner answers an approval, never another Thread.
#[expect(
    clippy::too_many_arguments,
    reason = "all parameters come directly from the request handler context"
)]
pub fn answer_approval(
    tx: &mut WriteTx<'_>,
    principal: Principal,
    thread_id: &ThreadId,
    request_id: HarnessRequestId,
    option_id: ApprovalOptionId,
    message: Option<String>,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let request = match open_request(tx, thread_id, &request_id)? {
        Ok(request) => request,
        Err(refusal) => return Ok(refusal),
    };
    let RequestPayload::Approval { options } = &request.payload else {
        return Ok(invalid_answer(
            "that request is a question, not an approval",
        ));
    };
    let is_chosen = |option: &&ApprovalOption| option.id.as_str() == option_id.as_str();
    let Some(chosen) = options.iter().find(is_chosen) else {
        let message = format!("approval request \"{request_id}\" has no option \"{option_id}\"");
        return Ok(invalid_answer(&message));
    };
    let answer = ApprovalAnswer {
        decision: match chosen.kind {
            ApprovalOptionKind::AllowOnce => ApprovalDecision::AllowOnce,
            ApprovalOptionKind::AllowAlways => ApprovalDecision::AllowAlways,
            _ => ApprovalDecision::Deny,
        },
        option_id: Some(option_id),
        message: message.clone(),
    };
    let settled = Settled {
        status: RequestStatus::Answered,
        by: ResolvedBy::from_principal(principal),
        answer: serde_json::to_value(answer).expect("an answer serializes"),
        command: CommandBody::AnswerApproval {
            request_id: request.request_id.clone(),
            option_id: chosen.id.clone(),
            message,
        },
    };
    settle_request(tx, thread_id, request, settled, profiles, now)?;
    Ok(Outcome::Result(ResponseBody::ApprovalAnswered))
}

/// Answers `question_answer`. An answer that doesn't fit its question is refused, and leaves it
/// open and nothing recorded.
pub fn answer_question(
    tx: &mut WriteTx<'_>,
    principal: Principal,
    thread_id: &ThreadId,
    request_id: HarnessRequestId,
    answers: Vec<PromptAnswer>,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let by = ResolvedBy::from_principal(principal);
    answer_question_as(tx, by, thread_id, request_id, answers, profiles, now)
}

/// Does what [`answer_question`] does for another Thread, `answering_thread`, whose agent gives
/// the answer. That is for a Delegated thread's parent (M4).
pub fn answer_question_by_thread(
    tx: &mut WriteTx<'_>,
    answering_thread: ThreadId,
    thread_id: &ThreadId,
    request_id: HarnessRequestId,
    answers: Vec<PromptAnswer>,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let by = ResolvedBy::Thread {
        thread_id: answering_thread,
    };
    answer_question_as(tx, by, thread_id, request_id, answers, profiles, now)
}

fn answer_question_as(
    tx: &mut WriteTx<'_>,
    by: ResolvedBy,
    thread_id: &ThreadId,
    request_id: HarnessRequestId,
    answers: Vec<PromptAnswer>,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let request = match open_request(tx, thread_id, &request_id)? {
        Ok(request) => request,
        Err(refusal) => return Ok(refusal),
    };
    let questions = match &request.payload {
        RequestPayload::Question { questions } => questions,
        RequestPayload::ProjectTrust {
            project_id,
            questions,
        } => {
            let project_id = project_id.clone();
            let questions = questions.clone();
            return crate::project_trust::answer_question(
                tx,
                crate::project_trust::ProjectTrustAnswer {
                    thread_id,
                    by,
                    request,
                    project_id,
                    questions: &questions,
                    answers,
                },
                profiles,
                now,
            );
        }
        RequestPayload::Approval { .. } => return Ok(not_a_question()),
    };
    let harness_answers = to_harness_answers(&answers);
    if let Err(error) = check_answers(questions, &harness_answers) {
        return Ok(invalid_answer(&error.to_string()));
    }
    // The adapter can have rules of its own, such as the format of a field in an ACP form.
    if let Some(process) = harness_sessions::current(tx, thread_id)?.process
        && let Ok(adapter) = HarnessAdapter::restore(&process.adapter_state)
    {
        match adapter.check_answers(&request.request_id, &harness_answers) {
            Ok(()) | Err(AnswerError::NotOpen) => {}
            Err(error) => return Ok(invalid_answer(&error.to_string())),
        }
    }
    let settled = Settled {
        status: RequestStatus::Answered,
        by,
        answer: serde_json::to_value(QuestionAnswer::Answered { answers })
            .expect("an answer serializes"),
        command: CommandBody::AnswerQuestion {
            request_id: request.request_id.clone(),
            answers: harness_answers,
        },
    };
    settle_request(tx, thread_id, request, settled, profiles, now)?;
    Ok(Outcome::Result(ResponseBody::QuestionAnswered))
}

/// Answers `question_dismiss`.
pub fn dismiss_question(
    tx: &mut WriteTx<'_>,
    principal: Principal,
    thread_id: &ThreadId,
    request_id: HarnessRequestId,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let request = match open_request(tx, thread_id, &request_id)? {
        Ok(request) => request,
        Err(refusal) => return Ok(refusal),
    };
    match request.payload {
        RequestPayload::Question { .. } => {}
        RequestPayload::ProjectTrust { .. } => {
            return Ok(invalid_answer(
                "a project-trust question cannot be dismissed; choose `trusted` or `untrusted`",
            ));
        }
        RequestPayload::Approval { .. } => return Ok(not_a_question()),
    }
    let settled = Settled {
        status: RequestStatus::Dismissed,
        by: ResolvedBy::from_principal(principal),
        answer: serde_json::to_value(QuestionAnswer::Dismissed).expect("an answer serializes"),
        command: CommandBody::DismissQuestion {
            request_id: request.request_id.clone(),
        },
    };
    settle_request(tx, thread_id, request, settled, profiles, now)?;
    Ok(Outcome::Result(ResponseBody::QuestionDismissed))
}

/// The open approval request or question that `request_id` names, or the refusal that says why
/// it can't be answered.
fn open_request(
    tx: &WriteTx<'_>,
    thread_id: &ThreadId,
    request_id: &HarnessRequestId,
) -> rusqlite::Result<Result<StoredRequest, Outcome>> {
    if threads::state(tx, thread_id)?.is_none() {
        return Ok(Err(unknown_thread()));
    }
    let request = open_requests::get(tx, thread_id, &RequestId::new(request_id.as_str()))?;
    Ok(match request {
        None => Err(refuse(
            ErrorCode::UnknownRequestId,
            "there is no such approval request or question on this Thread",
        )),
        Some(request) if request.status != RequestStatus::Open => Err(already_answered(&request)),
        Some(request) => Ok(request),
    })
}

/// How a request that was open is settled.
struct Settled {
    status: RequestStatus,
    by: ResolvedBy,
    /// The answer for the Thread log.
    answer: Value,
    /// What tells the Harness.
    command: CommandBody,
}

/// Settles an open request: in the Thread log, in the Thread's state, and with the Harness.
fn settle_request(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    request: StoredRequest,
    settled: Settled,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let Settled {
        status,
        by,
        answer,
        command,
    } = settled;
    let StoredRequest {
        request_id,
        item_id,
        ..
    } = request;
    open_requests::resolve(tx, thread_id, &request_id, status, Some(&by), now)?;
    let mut mapping = harness_sessions::mapping(tx, thread_id)?;
    mapping.resolve_request(&request_id);
    let resolution = Resolution {
        answer,
        device_id: by.device_id(),
        thread_id: by.thread_id(),
    };
    let entry = NewEntry {
        timestamp: now,
        turn_id: mapping.visible_turn_id().cloned(),
        body: EntryBody::Patch {
            item_id,
            patch: Patch::Resolve { resolution },
        },
    };
    thread_log::append(tx, thread_id, entry)?;
    outbox::push(
        tx,
        thread_id,
        &Command::new(fresh_command_id(now)?, command),
    )?;
    harness_sessions::set_mapping(tx, thread_id, &mapping)?;
    threads::set_state(tx, thread_id, mapping.thread_state())?;
    crate::usage_limits::wake_if_ready(tx, thread_id, &mapping)?;
    if !matches!(by, ResolvedBy::Thread { .. }) {
        threads::touch_activity(tx, thread_id, now)?;
    }
    queue::advance(tx, thread_id, &mapping, profiles, now)?;
    index::publish(tx, thread_id, profiles, now)
}

/// Stops one running Subagent on `thread_id` where live capabilities advertise
/// [`Capability::StopSubagent`].
pub fn stop_subagent(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    subagent_id: &SubagentId,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let scope = match running_subagent(tx, thread_id, subagent_id, Capability::StopSubagent)? {
        Ok(scope) => scope,
        Err(refusal) => return Ok(refusal),
    };
    if let Some(process) = harness_sessions::current(tx, thread_id)?.process
        && let Ok(adapter) = HarnessAdapter::restore(&process.adapter_state)
    {
        let work = adapter.work_of_subagent(&scope);
        harness_sessions::update_mapping(tx, thread_id, |mapping| {
            mapping.background_work_stopped(BackgroundWorkId::new(work.0));
        })?;
    }
    let command = Command::new(
        fresh_command_id(now)?,
        CommandBody::StopSubagent { subagent: scope },
    );
    outbox::push(tx, thread_id, &command)?;
    Ok(Outcome::Result(ResponseBody::SubagentStopRequested))
}

/// Moves one running Subagent on `thread_id` to the background where live capabilities advertise
/// [`Capability::BackgroundSubagent`].
pub fn background_subagent(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    subagent_id: &SubagentId,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let scope = match running_subagent(tx, thread_id, subagent_id, Capability::BackgroundSubagent)?
    {
        Ok(scope) => scope,
        Err(refusal) => return Ok(refusal),
    };
    let command = Command::new(
        fresh_command_id(now)?,
        CommandBody::BackgroundSubagent { subagent: scope },
    );
    outbox::push(tx, thread_id, &command)?;
    Ok(Outcome::Result(ResponseBody::SubagentBackgroundRequested))
}

/// Sends a steer message to one running Subagent on `thread_id` where live capabilities advertise
/// [`Capability::SteerSubagent`].
pub fn steer_subagent(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    subagent_id: &SubagentId,
    text: String,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let scope = match running_subagent(tx, thread_id, subagent_id, Capability::SteerSubagent)? {
        Ok(scope) => scope,
        Err(refusal) => return Ok(refusal),
    };
    let command = Command::new(
        fresh_command_id(now)?,
        CommandBody::SteerSubagent {
            subagent: scope,
            content: vec![ContentBlock::text(text)],
        },
    );
    outbox::push(tx, thread_id, &command)?;
    threads::touch_activity(tx, thread_id, now)?;
    index::publish(tx, thread_id, profiles, now)?;
    Ok(Outcome::Result(ResponseBody::SubagentSteerRequested))
}

/// Stops one entry of Background work on `thread_id` where live capabilities advertise
/// [`Capability::StopBackgroundWork`].
pub fn stop_background_work(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    work_id: &BackgroundWorkId,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    if threads::state(tx, thread_id)?.is_none() {
        return Ok(unknown_thread());
    }
    let session = harness_sessions::current(tx, thread_id)?;
    if !session.supports(Capability::StopBackgroundWork) {
        return Ok(refuse(
            ErrorCode::UnsupportedCapability,
            "the running Harness does not support stopping Background work",
        ));
    }
    let exists = matches!(
        &session.background_work,
        BackgroundWorkReport::Reported { entries }
            if entries.iter().any(|entry| entry.id == *work_id)
    );
    if !exists {
        return Ok(refuse(
            ErrorCode::UnknownBackgroundWork,
            "there is no such active Background work on this Thread",
        ));
    }
    harness_sessions::update_mapping(tx, thread_id, |mapping| {
        mapping.background_work_stopped(work_id.clone());
    })?;
    let command = Command::new(
        fresh_command_id(now)?,
        CommandBody::StopBackgroundWork {
            work: HarnessBackgroundWorkId::new(work_id.as_str()),
        },
    );
    outbox::push(tx, thread_id, &command)?;
    Ok(Outcome::Result(ResponseBody::BackgroundWorkStopRequested))
}

/// Verifies the Thread exists, its live process advertises `capability`, and `subagent_id` names
/// a currently running Subagent, returning its Harness scope.
fn running_subagent(
    tx: &WriteTx<'_>,
    thread_id: &ThreadId,
    subagent_id: &SubagentId,
    capability: Capability,
) -> rusqlite::Result<Result<stead_harness::SubagentScope, Outcome>> {
    if threads::state(tx, thread_id)?.is_none() {
        return Ok(Err(unknown_thread()));
    }
    let session = harness_sessions::current(tx, thread_id)?;
    if !session.supports(capability) {
        return Ok(Err(refuse(
            ErrorCode::UnsupportedCapability,
            "the running Harness does not support this Subagent control",
        )));
    }
    let mapping = harness_sessions::mapping(tx, thread_id)?;
    let Some(scope) = mapping.subagent_scope(subagent_id).cloned() else {
        return Ok(Err(refuse(
            ErrorCode::UnknownSubagent,
            "there is no such Subagent on this Thread",
        )));
    };
    if !mapping.is_subagent_running(&scope) {
        return Ok(Err(refuse(
            ErrorCode::UnknownSubagent,
            "that Subagent is no longer running",
        )));
    }
    Ok(Ok(scope))
}

/// Refuses an answer to a request that has been settled, and says by whom.
fn already_answered(request: &StoredRequest) -> Outcome {
    let what = match request.payload {
        RequestPayload::Approval { .. } => "approval request",
        RequestPayload::Question { .. } | RequestPayload::ProjectTrust { .. } => "question",
    };
    let how = match (request.status, &request.resolved_by) {
        (RequestStatus::Dismissed, Some(by)) => format!("dismissed by {}", by.describe()),
        (_, Some(by)) => format!("answered by {}", by.describe()),
        (_, None) => "cancelled".to_owned(),
    };
    let message = format!("{what} \"{}\" was already {how}", request.request_id);
    refuse(ErrorCode::AlreadyAnswered, &message)
}

fn not_a_question() -> Outcome {
    invalid_answer("that request is an approval, not a question")
}

fn invalid_answer(message: &str) -> Outcome {
    refuse(ErrorCode::InvalidAnswer, message)
}

/// Converts protocol [`PromptAnswer`] values into Harness-side [`HarnessQuestionAnswer`] values
/// for validation with [`check_answers`].
pub(crate) fn to_harness_answers(answers: &[PromptAnswer]) -> Vec<HarnessQuestionAnswer> {
    answers
        .iter()
        .map(|answer| HarnessQuestionAnswer {
            question_id: QuestionId::new(answer.prompt_id.as_str()),
            selected: answer
                .choices
                .iter()
                .map(|id| OptionId::new(id.as_str()))
                .collect(),
            text: answer.other.clone(),
        })
        .collect()
}

/// Has a Thread go on in another Harness session, which starts with `start`: at once, or, while a
/// process runs the current one, once that has ended. Its runner sees to that.
pub(crate) fn leave_session(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    start: SessionStart,
    now: Timestamp,
) -> rusqlite::Result<()> {
    // A pending profile-switch Handoff can be cancelled with `harness_sessions::stay` before the
    // running process exits; wait until `harness_sessions::begin` actually switches sessions.
    if !start.is_reversible_profile_switch() {
        harness_sessions::set_suggested_reply(tx, thread_id, None)?;
    }
    threads::set_next_session(tx, thread_id, Some(start))?;
    if harness_sessions::current(tx, thread_id)?.process.is_some() {
        tx.wake_harness(thread_id);
        return Ok(());
    }
    handoff::start_next_session(tx, thread_id, now)
}

/// The index of the Harness session that a message sent now goes to.
pub(crate) fn next_message_session(
    tx: &WriteTx<'_>,
    thread_id: &ThreadId,
) -> rusqlite::Result<u32> {
    let current = harness_sessions::current(tx, thread_id)?.index;
    let will_switch = harness_sessions::mapping(tx, thread_id)?.has_pending_fresh_session()
        || threads::next_session(tx, thread_id)?.is_some();
    Ok(current + u32::from(will_switch))
}

/// Tells the user something in the Thread log.
pub(crate) fn add_notice(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    level: NoticeLevel,
    text: &str,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let session_index = next_message_session(tx, thread_id)?;
    let text = text.to_owned();
    let notice = ItemKind::Notice { level, text };
    add_item(tx, thread_id, session_index, notice, now)?;
    Ok(())
}

/// Adds an item of Steady's own to the Thread log, outside any Turn.
pub(crate) fn add_item(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    session_index: u32,
    kind: ItemKind,
    now: Timestamp,
) -> rusqlite::Result<ItemId> {
    let id = ItemId::new(fresh_id(now)?.to_string());
    add_item_as(tx, thread_id, id.clone(), session_index, kind, now)?;
    Ok(id)
}

/// Does what [`add_item`] does, under an id that was picked before.
fn add_item_as(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    id: ItemId,
    session_index: u32,
    kind: ItemKind,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let item = Item {
        id,
        turn_id: None,
        scope: None,
        session_index,
        anchor: None,
        origin: Origin::Live,
        rewound_by: None,
        resolution: None,
        kind,
    };
    let entry = NewEntry {
        timestamp: now,
        turn_id: None,
        body: EntryBody::Create { item },
    };
    thread_log::append(tx, thread_id, entry)?;
    Ok(())
}

/// Answers `thread_mark_read`: it moves the Thread's read watermark up to `seq`, but not past
/// the end of its log, and publishes the updated `thread` Environment index record.
pub fn mark_read(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    seq: u64,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let Some(last_seq) = thread_log::last_seq(tx, thread_id)? else {
        return Ok(unknown_thread());
    };
    threads::mark_read(tx, thread_id, seq.min(last_seq))?;
    index::publish(tx, thread_id, profiles, now)?;
    Ok(Outcome::Result(ResponseBody::ThreadMarkedRead))
}

/// Answers `thread_list`.
pub fn list(connection: &Connection) -> rusqlite::Result<Outcome> {
    let threads = threads::all(connection)?;
    Ok(Outcome::Result(ResponseBody::ThreadList { threads }))
}

pub(crate) fn unknown_thread() -> Outcome {
    refuse(ErrorCode::UnknownThread, "there is no such Thread")
}

pub(crate) fn refuse(code: ErrorCode, message: &str) -> Outcome {
    Outcome::Error(RequestError {
        code,
        message: message.to_owned(),
        details: None,
    })
}

/// A fresh id. Without one the transaction can't go on, so a failure rolls it back as one
/// of the database would.
pub(crate) fn fresh_id(now: Timestamp) -> rusqlite::Result<Ulid> {
    random::ulid(now).map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

fn fresh_command_id(now: Timestamp) -> rusqlite::Result<CommandId> {
    Ok(CommandId::new(fresh_id(now)?.to_string()))
}
