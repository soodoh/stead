//! Automatic Thread titles with single refinement, failure fallback, Harness title push,
//! Worktree branch rename trigger, and explicit regeneration.
//!
//! Only eligible user messages (`scope: None`, `rewound_by: None`, `turn_id: Some(_)`,
//! `withdrawn: false`, `sender: None`) are sent to text generation, used for the truncated
//! fallback, or counted toward the three-request refinement threshold. Messages from Stead are
//! never used and never count.
//!
//! Pending title jobs are stored durably in `threads.title_pending` so a crash or restart resumes
//! unfinished work without losing it.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rusqlite::Connection;
use stead_harness::{Capability, Command, CommandBody, CommandId};
use stead_protocol::Timestamp;
use stead_protocol::request::{ErrorCode, MAX_TITLE_LEN, Outcome, ResponseBody};
use stead_protocol::thread_log::{ItemKind, NoticeLevel, ThreadId};

use crate::database::threads::{GeneratedTitle, TitlePending, TitleSource, TitleState};
use crate::database::{
    WriteTx, harness_sessions, holders, projects, thread_log, threads, turn_usage,
};
use crate::settings::sections::{Refine, Titles};
use crate::text_generation::{self, Purpose, Target};
use crate::threads::{add_notice, fresh_id, index, refuse, unknown_thread};

/// Minimum eligible user messages before auto-refinement checks a generated title.
pub const REFINE_AFTER_REQUESTS: usize = 3;

/// Initial backoff after a database error in the titles worker loop.
const ERROR_BACKOFF_INITIAL: Duration = Duration::from_millis(50);

/// Maximum backoff after repeated database errors in the titles worker loop.
const ERROR_BACKOFF_MAX: Duration = Duration::from_secs(5);

/// Maximum Unicode scalar values kept in a truncated-message fallback title (including `…`).
const FALLBACK_MAX_CHARS: usize = 60;

/// Maximum Unicode scalar values kept in a generated title before protocol byte clamping.
const GENERATED_MAX_CHARS: usize = 80;

/// Maximum Unicode scalar values kept from each individual user message in the prompt input.
const MAX_MESSAGE_PROMPT_CHARS: usize = 1000;

/// Maximum Unicode scalar values across all formatted user messages in the prompt input.
const MAX_TOTAL_PROMPT_CHARS: usize = 8000;

/// Tells the [`Monitor`] that a Thread has pending title work.
#[derive(Clone)]
pub struct Notifier(Sender<()>);

impl Notifier {
    /// Wakes the titles worker. Never blocks.
    pub fn changed(&self) {
        let _ = self.0.send(());
    }
}

/// What the [`Notifier`] wakes. Taken by [`Monitor::start`].
pub struct Notifications(Receiver<()>);

/// Creates a [`Notifier`] / [`Notifications`] pair.
pub fn notifier() -> (Notifier, Notifications) {
    let (sender, receiver) = mpsc::channel();
    (Notifier(sender), Notifications(receiver))
}

/// Dependencies reached by the automatic titles [`Monitor`].
pub struct Context {
    /// Shared dependencies for one-shot text generation (including Steady's database).
    pub generation: text_generation::Context,
    /// Whether automatic Turn 1 title generation and refinement are enabled.
    pub auto_titles: bool,
}

/// Background thread that executes durable `title_pending` jobs one at a time.
pub struct Monitor {
    wake: Sender<()>,
    is_stopping: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Monitor {
    /// Starts the titles worker. It scans for durable pending jobs immediately before sleeping so
    /// jobs left behind by a crash or restart finish promptly.
    pub fn start(
        context: Context,
        notifier: &Notifier,
        notifications: Notifications,
    ) -> io::Result<Self> {
        let is_stopping = Arc::new(AtomicBool::new(false));
        let worker = Worker {
            context,
            is_stopping: Arc::clone(&is_stopping),
        };
        let thread = thread::Builder::new()
            .name("steady-titles".to_owned())
            .spawn(move || worker.run(&notifications.0))?;
        Ok(Self {
            wake: notifier.0.clone(),
            is_stopping,
            thread: Some(thread),
        })
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        self.is_stopping.store(true, Ordering::SeqCst);
        let _ = self.wake.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Worker {
    context: Context,
    is_stopping: Arc<AtomicBool>,
}

impl Worker {
    fn run(&self, inbox: &Receiver<()>) {
        // Reap any one-shot holders left behind by a crash or restart before launching new ones.
        match self.context.generation.database.read(holders::one_shot) {
            Ok(leftover) if !leftover.is_empty() => {
                text_generation::reap_one_shot_holders(&self.context.generation.database, leftover);
            }
            Ok(_) => {}
            Err(error) => {
                tracing::error!(%error, "cannot read leftover one-shot holders");
            }
        }
        let mut backoff = ERROR_BACKOFF_INITIAL;
        loop {
            if self.is_stopping.load(Ordering::SeqCst) {
                return;
            }
            let mut had_error = false;
            let pending = match self
                .context
                .generation
                .database
                .read(threads::pending_title_ids)
            {
                Ok(ids) => ids,
                Err(error) => {
                    tracing::error!(%error, "cannot read pending Thread title jobs");
                    had_error = true;
                    Vec::new()
                }
            };
            if pending.is_empty() && !had_error {
                backoff = ERROR_BACKOFF_INITIAL;
                if inbox.recv().is_err() {
                    return;
                }
                while inbox.try_recv().is_ok() {}
                continue;
            }
            for thread_id in pending {
                if self.is_stopping.load(Ordering::SeqCst) {
                    return;
                }
                if let Err(error) = self.process_one(&thread_id) {
                    tracing::error!(%thread_id, %error, "cannot process Thread title job");
                    had_error = true;
                }
            }
            while inbox.try_recv().is_ok() {}
            if had_error {
                if !matches!(
                    inbox.recv_timeout(backoff),
                    Ok(()) | Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    return;
                }
                backoff = (backoff * 2).min(ERROR_BACKOFF_MAX);
            } else {
                backoff = ERROR_BACKOFF_INITIAL;
            }
        }
    }

    fn process_one(&self, thread_id: &ThreadId) -> rusqlite::Result<()> {
        let Some(job) = self.load_job(thread_id)? else {
            return Ok(());
        };
        let titles_settings = self
            .context
            .generation
            .profiles
            .settings
            .current()
            .get::<Titles>()
            .clone();
        let count = u64::try_from(job.messages.len()).unwrap_or(u64::MAX);

        let should_skip = match job.pending {
            TitlePending::Initial => {
                !self.context.auto_titles
                    || !titles_settings.auto
                    || job.state.user_set
                    || job.archived
                    || job.messages.is_empty()
            }
            TitlePending::Refine => {
                !self.context.auto_titles
                    || titles_settings.refine != Refine::Once
                    || job.state.user_set
                    || job.state.refined
                    || job.archived
                    || job.state.title.is_none()
                    || job.messages.len() < REFINE_AFTER_REQUESTS
                    || count <= job.state.checked_count
            }
            TitlePending::Regenerate => job.messages.is_empty(),
        };
        if should_skip {
            let tid = thread_id.clone();
            let pending = job.pending;
            let pending_seq = job.state.pending_seq;
            self.context
                .generation
                .database
                .write(move |tx| threads::finish_title_job(tx, &tid, pending, pending_seq, None))?;
            return Ok(());
        }

        let (purpose, input) = match job.pending {
            TitlePending::Initial | TitlePending::Regenerate => {
                (Purpose::Title, format_title_input(&job.messages))
            }
            TitlePending::Refine => {
                let current = job.state.title.as_deref().unwrap_or_default();
                (
                    Purpose::TitleRefine,
                    format_refine_input(current, &job.messages),
                )
            }
        };
        let generated = text_generation::generate(
            &self.context.generation,
            &job.target,
            purpose,
            &input,
            &self.is_stopping,
        );
        if self.is_stopping.load(Ordering::SeqCst) {
            // Leave `title_pending` intact so the next Steady resumes this job.
            return Ok(());
        }

        let now = (self.context.generation.clock)();
        let profiles = self.context.generation.profiles.current();
        let tid = thread_id.clone();
        self.context
            .generation
            .database
            .write(move |tx| apply_result(tx, &tid, &job, count, generated, &profiles, now))
    }

    fn load_job(&self, thread_id: &ThreadId) -> rusqlite::Result<Option<TitleJob>> {
        self.context.generation.database.read(|connection| {
            let Some(meta) = threads::metadata(connection, thread_id)? else {
                return Ok(None);
            };
            let Some(state) = threads::title_state(connection, thread_id)? else {
                return Ok(None);
            };
            let Some(pending) = state.pending else {
                return Ok(None);
            };
            let project_path = match meta.thread.project_id.as_ref() {
                Some(project_id) => projects::get(connection, project_id)?.map(|p| p.path),
                None => None,
            };
            let thread_model = match meta.thread.model.filter(|m| !m.trim().is_empty()) {
                Some(model) => Some(model),
                None => turn_usage::latest_model_for_profile(
                    connection,
                    thread_id,
                    &meta.thread.profile,
                )?,
            };
            let messages = eligible_user_messages(connection, thread_id)?;
            Ok(Some(TitleJob {
                pending,
                state,
                archived: meta.archived_at.is_some(),
                target: Target {
                    project_path,
                    thread_profile: meta.thread.profile,
                    thread_model,
                },
                messages,
            }))
        })
    }
}

struct TitleJob {
    pending: TitlePending,
    state: TitleState,
    archived: bool,
    target: Target,
    messages: Vec<String>,
}

fn apply_result(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    job: &TitleJob,
    count: u64,
    generated: Result<String, text_generation::Error>,
    profiles: &crate::profile::Profiles,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let Some(live_state) = threads::title_state(tx, thread_id)? else {
        return Ok(());
    };
    let expected_pending = job.pending;
    let expected_pending_seq = job.state.pending_seq;
    if live_state.pending != Some(expected_pending)
        || live_state.pending_seq != expected_pending_seq
    {
        return Ok(());
    }
    let first_message = job.messages.first().map(String::as_str).unwrap_or_default();
    let generated = match generated {
        Ok(raw)
            if matches!(
                expected_pending,
                TitlePending::Initial | TitlePending::Regenerate
            ) =>
        {
            match clean_title(&raw) {
                Some(title) => Ok(title),
                None => Err(text_generation::Error::Failed(
                    "one-shot generation returned an empty or unusable title".to_owned(),
                )),
            }
        }
        other => other,
    };
    match (expected_pending, generated) {
        (TitlePending::Initial | TitlePending::Regenerate, Ok(title)) => {
            // An initial or regenerated title produced from >=3 requests shouldn't immediately
            // auto-refine on the next Turn.
            let refined = job.messages.len() >= REFINE_AFTER_REQUESTS;
            commit_title(
                tx,
                thread_id,
                GeneratedTitle {
                    expected_pending,
                    expected_pending_seq,
                    title: &title,
                    source: TitleSource::Generated,
                    refined,
                    checked_count: count,
                },
                profiles,
                now,
            )
        }
        (TitlePending::Refine, Ok(raw)) => {
            if is_keep_response(&raw) {
                threads::finish_title_job(
                    tx,
                    thread_id,
                    expected_pending,
                    expected_pending_seq,
                    Some(count),
                )?;
                return Ok(());
            }
            let Some(title) = clean_title(&raw) else {
                threads::finish_title_job(
                    tx,
                    thread_id,
                    expected_pending,
                    expected_pending_seq,
                    Some(count),
                )?;
                return Ok(());
            };
            if live_state.title.as_deref() == Some(title.as_str()) {
                threads::finish_title_job(
                    tx,
                    thread_id,
                    expected_pending,
                    expected_pending_seq,
                    Some(count),
                )?;
                return Ok(());
            }
            commit_title(
                tx,
                thread_id,
                GeneratedTitle {
                    expected_pending,
                    expected_pending_seq,
                    title: &title,
                    source: TitleSource::Generated,
                    refined: true,
                    checked_count: count,
                },
                profiles,
                now,
            )
        }
        (TitlePending::Initial, Err(error)) => {
            match &error {
                text_generation::Error::Unsupported(reason) => {
                    tracing::debug!(%thread_id, %reason, "one-shot title generation unsupported");
                }
                text_generation::Error::Failed(reason) => {
                    tracing::warn!(%thread_id, %reason, "automatic title generation failed; using fallback");
                }
            }
            // Keep a Harness-supplied title rather than replacing it on unsupported or failed generation.
            if live_state.source == Some(TitleSource::Harness) && live_state.title.is_some() {
                threads::finish_title_job(
                    tx,
                    thread_id,
                    expected_pending,
                    expected_pending_seq,
                    Some(count),
                )?;
                return Ok(());
            }
            if let Some(title) = fallback_title(first_message) {
                commit_title(
                    tx,
                    thread_id,
                    GeneratedTitle {
                        expected_pending,
                        expected_pending_seq,
                        title: &title,
                        source: TitleSource::Fallback,
                        refined: false,
                        checked_count: count,
                    },
                    profiles,
                    now,
                )?;
            } else {
                threads::finish_title_job(
                    tx,
                    thread_id,
                    expected_pending,
                    expected_pending_seq,
                    Some(count),
                )?;
            }
            Ok(())
        }
        (TitlePending::Refine, Err(error)) => {
            tracing::debug!(%thread_id, %error, "title refinement skipped");
            threads::finish_title_job(
                tx,
                thread_id,
                expected_pending,
                expected_pending_seq,
                Some(count),
            )?;
            Ok(())
        }
        (TitlePending::Regenerate, Err(error)) => {
            if matches!(error, text_generation::Error::Unsupported(_))
                && live_state.source == Some(TitleSource::Harness)
                && live_state.title.is_some()
            {
                threads::finish_title_job(
                    tx,
                    thread_id,
                    expected_pending,
                    expected_pending_seq,
                    Some(count),
                )?;
                return Ok(());
            }
            if live_state.title.is_none()
                && let Some(title) = fallback_title(first_message)
            {
                return commit_title(
                    tx,
                    thread_id,
                    GeneratedTitle {
                        expected_pending,
                        expected_pending_seq,
                        title: &title,
                        source: TitleSource::Fallback,
                        refined: false,
                        checked_count: count,
                    },
                    profiles,
                    now,
                );
            }
            tracing::warn!(%thread_id, %error, "title regeneration failed");
            if threads::finish_title_job(
                tx,
                thread_id,
                expected_pending,
                expected_pending_seq,
                Some(count),
            )? {
                add_notice(
                    tx,
                    thread_id,
                    NoticeLevel::Warning,
                    &format!("Stead couldn't regenerate the title: {error}"),
                    now,
                )?;
                index::publish(tx, thread_id, profiles, now)?;
            }
            Ok(())
        }
    }
}

fn commit_title(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    update: GeneratedTitle<'_>,
    profiles: &crate::profile::Profiles,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let title = update.title.to_owned();
    if threads::set_generated_title(tx, thread_id, update)? {
        push_to_harness(tx, thread_id, &title, now)?;
        index::publish(tx, thread_id, profiles, now)?;
    }
    Ok(())
}

/// Evaluates whether completing an owner Turn should queue initial title generation or a single
/// refinement check. Called from `ingest` inside the Turn-completion transaction.
pub(crate) fn on_turn_finished(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    settings: &Titles,
) -> rusqlite::Result<()> {
    if threads::is_archived(tx, thread_id)? {
        return Ok(());
    }
    let Some(state) = threads::title_state(tx, thread_id)? else {
        return Ok(());
    };
    if state.user_set || state.pending.is_some() {
        return Ok(());
    }
    let messages = eligible_user_messages(tx, thread_id)?;
    let count = u64::try_from(messages.len()).unwrap_or(u64::MAX);
    if count == 0 {
        return Ok(());
    }
    match state.source {
        None | Some(TitleSource::Harness) => {
            if settings.auto && state.checked_count == 0 {
                threads::set_title_pending(tx, thread_id, Some(TitlePending::Initial))?;
            }
        }
        Some(TitleSource::Generated | TitleSource::Fallback) => {
            if settings.refine == Refine::Once
                && !state.refined
                && messages.len() >= REFINE_AFTER_REQUESTS
                && count > state.checked_count
            {
                threads::set_title_pending(tx, thread_id, Some(TitlePending::Refine))?;
            }
        }
        Some(TitleSource::User) => {}
    }
    Ok(())
}

/// Answers `thread_regenerate_title`: queues explicit regeneration from eligible user messages.
pub fn regenerate(tx: &mut WriteTx<'_>, thread_id: &ThreadId) -> rusqlite::Result<Outcome> {
    if threads::state(tx, thread_id)?.is_none() {
        return Ok(unknown_thread());
    }
    if eligible_user_messages(tx, thread_id)?.is_empty() {
        return Ok(refuse(
            ErrorCode::NoMessages,
            "the Thread has no user messages to generate a title from",
        ));
    }
    threads::set_title_pending(tx, thread_id, Some(TitlePending::Regenerate))?;
    Ok(Outcome::Result(
        ResponseBody::ThreadTitleRegenerateRequested,
    ))
}

/// Pushes `title` to the Thread's running Harness when the session is active, unarchived, and
/// advertises [`Capability::Rename`]. Never spawns a new Harness process.
pub(crate) fn push_to_harness(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    title: &str,
    now: Timestamp,
) -> rusqlite::Result<()> {
    if threads::is_archived(tx, thread_id)? {
        return Ok(());
    }
    let Some(session) = harness_sessions::current_optional(tx, thread_id)? else {
        return Ok(());
    };
    if !session.supports(Capability::Rename) {
        return Ok(());
    }
    let command = Command::new(
        CommandId::new(fresh_id(now)?.to_string()),
        CommandBody::Rename {
            title: title.to_owned(),
        },
    );
    crate::database::outbox::push(tx, thread_id, &command)
}

/// Whether the Thread has at least one unscoped, non-rewound, non-withdrawn owner user message
/// (`sender: None`), even before `TurnStarted` stamps `turn_id` on it.
pub(crate) fn has_owner_user_message(
    connection: &Connection,
    thread_id: &ThreadId,
) -> rusqlite::Result<bool> {
    let Some((_, items)) = thread_log::snapshot(connection, thread_id)? else {
        return Ok(false);
    };
    Ok(items.as_slice().iter().any(|item| {
        item.scope.is_none()
            && item.rewound_by.is_none()
            && matches!(
                &item.kind,
                ItemKind::UserMessage {
                    text,
                    withdrawn: false,
                    sender: None,
                    ..
                } if !text.trim().is_empty()
            )
    }))
}

/// Eligible user messages for titling, fallback, and refinement counting: unscoped, non-rewound,
/// Turn-assigned `user_message` items with `sender: None` and `withdrawn: false`.
pub(crate) fn eligible_user_messages(
    connection: &Connection,
    thread_id: &ThreadId,
) -> rusqlite::Result<Vec<String>> {
    let Some((_, items)) = thread_log::snapshot(connection, thread_id)? else {
        return Ok(Vec::new());
    };
    Ok(items
        .as_slice()
        .iter()
        .filter(|item| item.scope.is_none() && item.rewound_by.is_none() && item.turn_id.is_some())
        .filter_map(|item| match &item.kind {
            ItemKind::UserMessage {
                text,
                withdrawn: false,
                sender: None,
                ..
            } if !text.trim().is_empty() => Some(text.clone()),
            _ => None,
        })
        .collect())
}

/// Formats eligible user messages for initial title generation or regeneration.
pub fn format_title_input(messages: &[String]) -> String {
    let mut out = String::from("User messages:\n");
    append_messages(&mut out, messages);
    out
}

/// Formats the current title and eligible user messages for a single refinement check.
pub fn format_refine_input(current_title: &str, messages: &[String]) -> String {
    let mut out = format!("Current title: {current_title}\n\nUser messages:\n");
    append_messages(&mut out, messages);
    out
}

fn append_messages(out: &mut String, messages: &[String]) {
    let mut used = 0usize;
    for (idx, message) in messages.iter().enumerate() {
        let remaining = MAX_TOTAL_PROMPT_CHARS.saturating_sub(used);
        if remaining == 0 {
            break;
        }
        let budget = remaining.min(MAX_MESSAGE_PROMPT_CHARS);
        let trimmed = message.trim();
        let snippet = truncate_chars(trimmed, budget);
        used += snippet.chars().count();
        out.push_str(&format!("{}. {snippet}\n", idx + 1));
    }
}

/// Normalizes a generated title to a clean, non-empty single line within [`MAX_TITLE_LEN`].
pub fn clean_title(raw: &str) -> Option<String> {
    let first_line = raw.lines().map(str::trim).find(|line| !line.is_empty())?;
    let without_hashes = first_line.trim_start_matches('#');
    let stripped = if without_hashes.len() < first_line.len()
        && (without_hashes.is_empty() || without_hashes.starts_with(' '))
    {
        without_hashes.trim_start()
    } else {
        first_line
            .strip_prefix("- ")
            .or_else(|| first_line.strip_prefix("* "))
            .unwrap_or(first_line)
    };
    let collapsed = collapse_whitespace(stripped);
    let unquoted = strip_matching_quotes(&collapsed);
    let cleaned = unquoted.trim();
    if cleaned.is_empty() {
        return None;
    }
    Some(truncate_title(cleaned, GENERATED_MAX_CHARS))
}

/// Builds a fallback title from the first eligible user message by collapsing whitespace and
/// truncating cleanly.
pub fn fallback_title(first_user_message: &str) -> Option<String> {
    let first_line = first_user_message
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let collapsed = collapse_whitespace(first_line);
    if collapsed.is_empty() {
        return None;
    }
    Some(truncate_title(&collapsed, FALLBACK_MAX_CHARS))
}

/// Whether a refinement response asks to keep the existing title.
pub fn is_keep_response(raw: &str) -> bool {
    let first_line = raw.lines().map(str::trim).find(|line| !line.is_empty());
    let Some(line) = first_line else {
        return true;
    };
    let unquoted = strip_matching_quotes(line).trim_end_matches('.');
    unquoted.trim().eq_ignore_ascii_case("KEEP")
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn strip_matching_quotes(text: &str) -> &str {
    for (open, close) in [('"', '"'), ('\'', '\''), ('`', '`')] {
        if let Some(inner) = text.strip_prefix(open).and_then(|s| s.strip_suffix(close)) {
            return inner.trim();
        }
    }
    text
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut iter = text.char_indices();
    match iter.nth(max_chars) {
        Some((byte_idx, _)) => text[..byte_idx].to_owned(),
        None => text.to_owned(),
    }
}

fn truncate_title(text: &str, max_chars: usize) -> String {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut result = if chars.len() <= max_chars {
        text.to_owned()
    } else {
        let keep = max_chars.saturating_sub(1);
        let cut_byte = chars[keep].0;
        let prefix = &text[..cut_byte];
        // Break on a word boundary when the last word is reasonably close to the limit.
        let word_cut = prefix
            .rfind(' ')
            .filter(|&space| prefix[..space].chars().count() >= keep / 2)
            .map_or(prefix, |space| &prefix[..space]);
        format!("{}…", word_cut.trim_end())
    };
    if result.len() > MAX_TITLE_LEN {
        let ellipsis_len = '…'.len_utf8();
        let limit = result.floor_char_boundary(MAX_TITLE_LEN.saturating_sub(ellipsis_len));
        result.truncate(limit);
        result.push('…');
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_title_normalizes_quotes_prefixes_whitespace_and_multiline() {
        assert_eq!(
            clean_title("\n  \"Fix   login redirect\"\nExtra line"),
            Some("Fix login redirect".to_owned())
        );
        assert_eq!(
            clean_title("# Add retry logic"),
            Some("Add retry logic".to_owned())
        );
        assert_eq!(
            clean_title("  `Refactor parser`  "),
            Some("Refactor parser".to_owned())
        );
        assert_eq!(clean_title("   \n\t  "), None);
    }

    #[test]
    fn fallback_title_truncates_on_word_and_utf8_boundaries() {
        assert_eq!(
            fallback_title("  First line\nSecond line  "),
            Some("First line".to_owned())
        );
        let long = "Investigate intermittent timeout failures during nightly integration testing runs on Linux";
        let truncated = fallback_title(long).unwrap();
        assert!(truncated.ends_with('…'), "{truncated}");
        assert!(
            truncated.chars().count() <= FALLBACK_MAX_CHARS,
            "{truncated}"
        );
        assert!(truncated.len() <= MAX_TITLE_LEN);

        let cjk = "テスト".repeat(40);
        let truncated_cjk = fallback_title(&cjk).unwrap();
        assert!(truncated_cjk.ends_with('…'));
        assert!(truncated_cjk.chars().count() <= FALLBACK_MAX_CHARS);
        assert!(truncated_cjk.len() <= MAX_TITLE_LEN);

        assert_eq!(fallback_title("   "), None);
    }

    #[test]
    fn is_keep_response_matches_keep_variants() {
        assert!(is_keep_response("KEEP"));
        assert!(is_keep_response("  keep. \n"));
        assert!(is_keep_response("\"KEEP\""));
        assert!(is_keep_response("   "));
        assert!(!is_keep_response("Keepalive socket timeout fix"));
    }

    #[test]
    fn format_helpers_bound_prompt_size() {
        let huge = "a".repeat(MAX_MESSAGE_PROMPT_CHARS + 500);
        let formatted = format_title_input(&[huge, "second".to_owned()]);
        assert!(formatted.contains("1. "));
        assert!(formatted.contains("2. second"));
        assert!(formatted.chars().count() < MAX_MESSAGE_PROMPT_CHARS + 100);
    }
}
