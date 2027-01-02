//! Per-Project pi trust detection, `trust.json` lookup, owner prompting, and launch gating.
//!
//! When Steady launches pi in RPC mode, pi cannot prompt the user for project trust and silently
//! skips project-level `.pi/*` and `.agents/skills` files unless `--approve` or `--no-approve` is
//! passed. Steady resolves project trust before each pi launch in this order:
//!
//! 1. A Worktree holding a fork's pull request (`worktrees.holds_fork_pr`) always gets
//!    `--no-approve`, even in a trusted Project, and never asks.
//! 2. A decision stored in Stead (`projects.pi_trust`) overrides pi's `trust.json` and applies to
//!    every Worktree and pi profile for the Project.
//! 3. Otherwise, a decision saved in pi's `trust.json` covering the Project's root counts as the
//!    answer across all active pi profiles (if profiles with different homes disagree, any `"no"`
//!    wins).
//! 4. Otherwise, if the launch working directory has trust-gated files (`.pi/settings.json`,
//!    `.pi/mcp.json`, `.pi/extensions`, `.pi/skills`, `.pi/prompts`, `.pi/themes`, `.pi/SYSTEM.md`,
//!    `.pi/APPEND_SYSTEM.md`, or `.agents/skills` in `cwd` or any ancestor other than the user's
//!    `~/.agents/skills`), Steady opens one blocking question on the Thread for the Project and
//!    holds the launch until the owner answers (or sets trust via `project_set_trust`). A repo
//!    without such files never asks.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use serde_json::Value;
use stead_harness::catalogue::Protocol;
use stead_harness::request::{
    OptionId, Question, QuestionId, QuestionOption, RequestId, check_answers,
};
use stead_protocol::Timestamp;
use stead_protocol::project::{
    Project, ProjectId, ProjectTrust, ProjectTrustDecision, ProjectTrustSource,
};
use stead_protocol::request::{ErrorCode, Outcome, ResponseBody};
use stead_protocol::thread_log::{
    ChoiceId, EntryBody, HarnessRequestId, ItemKind, Patch, PromptAnswer, PromptId, QuestionAnswer,
    QuestionChoice, QuestionPrompt, Resolution, ThreadId,
};

use crate::database::open_requests::{self, RequestStatus, ResolvedBy, StoredRequest};
use crate::database::thread_log::{self, NewEntry};
use crate::database::{
    WriteTx, harness_sessions, outbox, projects as db_projects, threads as db_threads,
    worktrees as db_worktrees,
};
use crate::harnesses::Context;
use crate::profile::{HarnessProfile, Profiles};
use crate::threads::{add_item, fresh_id, index, queue, refuse, to_harness_answers};

/// Prompt id used by Stead's pi project-trust question.
pub const PROMPT_ID: &str = "project_trust";

/// Choice id that trusts project-level pi files (`--approve`).
pub const CHOICE_TRUSTED: &str = "trusted";

/// Choice id that refuses project-level pi files (`--no-approve`).
pub const CHOICE_UNTRUSTED: &str = "untrusted";

/// Entries directly under `<cwd>/.pi/` that pi gates behind project trust (verified in pi 1.10.0
/// and 1.11.0 `trust-manager.js`). A bare `.pi/` directory does not require trust.
const PI_TRUST_GATED_ENTRIES: &[&str] = &[
    "settings.json",
    "mcp.json",
    "extensions",
    "skills",
    "prompts",
    "themes",
    "SYSTEM.md",
    "APPEND_SYSTEM.md",
];

/// Snapshot of database-backed trust inputs re-checked inside `launch::claim_slot`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LaunchTrustSnapshot {
    /// The Thread's profile slug observed when preparing the launch.
    pub profile: String,
    /// Whether `profile` resolved to pi when preparing the launch.
    pub is_pi: bool,
    /// The Project whose stored trust was read, if any.
    pub project_id: Option<ProjectId>,
    /// The `projects.pi_trust` value observed when preparing the launch.
    pub stored: Option<ProjectTrustDecision>,
    /// Whether the launch Worktree held a fork PR when preparing the launch.
    pub holds_fork_pr: bool,
    /// Working directory checked for Worktree membership.
    pub cwd: PathBuf,
}

/// Outcome of checking pi project trust before launching a Harness process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LaunchTrust {
    /// Launch may proceed, passing `project_trust` (`--approve` / `--no-approve` / unset) and
    /// verifying `snapshot` inside the atomic launch claim transaction.
    Ready {
        /// Effective trust flag for [`HeadlessLaunchRequest::project_trust`](stead_harness::HeadlessLaunchRequest::project_trust).
        project_trust: Option<bool>,
        /// Snapshot to re-verify inside `claim_slot`.
        snapshot: LaunchTrustSnapshot,
    },
    /// Launch must wait until the owner answers the open project-trust question (or sets trust).
    Waiting,
    /// Thread metadata changed while checking trust; the caller should re-run the check.
    Retry,
}

/// Inputs to [`answer_question`] for settling an open Stead pi project-trust question.
pub(crate) struct ProjectTrustAnswer<'a> {
    /// Thread on which the project-trust question is open.
    pub thread_id: &'a ThreadId,
    /// Who answered the question (only the owner is permitted).
    pub by: ResolvedBy,
    /// Stored open-request row being settled.
    pub request: StoredRequest,
    /// Project whose trust decision is being recorded.
    pub project_id: ProjectId,
    /// Question schema stored with the open request.
    pub questions: &'a [Question],
    /// Answers submitted by the caller.
    pub answers: Vec<PromptAnswer>,
}

/// Resolution details written when settling a Stead-owned open project-trust question.
struct SteadResolution<'a> {
    status: RequestStatus,
    by: Option<&'a ResolvedBy>,
    answer: QuestionAnswer,
}

/// Builds [`ProjectTrust`] from Stead's stored decision and pi's `trust.json` across active pi
/// profiles for `project`.
pub fn status_from_stored(
    profiles: &Profiles,
    project: &Project,
    stored: Option<ProjectTrustDecision>,
) -> ProjectTrust {
    let pi_trust_file = pi_trust_from_profiles(profiles, Path::new(&project.path));
    build_status(project.id.clone(), stored, pi_trust_file)
}

/// Combines Stead's stored decision and pi's `trust.json` decision into a [`ProjectTrust`] reply.
pub(crate) fn build_status(
    project_id: ProjectId,
    stored: Option<ProjectTrustDecision>,
    pi_trust_file: Option<ProjectTrustDecision>,
) -> ProjectTrust {
    let (decision, source) = match (stored, pi_trust_file) {
        (Some(decision), _) => (Some(decision), Some(ProjectTrustSource::Stead)),
        (None, Some(decision)) => (Some(decision), Some(ProjectTrustSource::PiTrustFile)),
        (None, None) => (None, None),
    };
    ProjectTrust {
        project_id,
        decision,
        source,
        stored,
        pi_trust_file,
    }
}

/// Returns the trust-gated pi resources present for a launch in `cwd`, matching pi's
/// `hasTrustRequiringProjectResources`:
/// - `.pi/settings.json`, `.pi/mcp.json`, `.pi/extensions`, `.pi/skills`, `.pi/prompts`,
///   `.pi/themes`, `.pi/SYSTEM.md`, `.pi/APPEND_SYSTEM.md` directly in `cwd`;
/// - `.agents/skills` in `cwd` or any ancestor directory, except `<user_home>/.agents/skills`.
pub fn find_trust_gated_files(cwd: &Path, user_home: Option<&Path>) -> Vec<String> {
    let canonical_cwd = canonicalize_best_effort(cwd);
    let canonical_home = user_home.map(canonicalize_best_effort);

    let mut found = Vec::new();
    let pi_dir = canonical_cwd.join(".pi");
    for entry in PI_TRUST_GATED_ENTRIES {
        if pi_dir.join(entry).exists() {
            found.push(format!(".pi/{entry}"));
        }
    }

    for ancestor in canonical_cwd.ancestors() {
        // Match pi's `trust-manager.js`: compare `<ancestor>/.agents/skills` against
        // `<canonical_home>/.agents/skills` without canonicalizing `.agents/skills` itself,
        // so a symlinked `~/.agents/skills -> <repo>/.agents/skills` still requires trust for
        // `<repo>` while `$HOME` itself never triggers.
        if canonical_home.as_deref() == Some(ancestor) {
            continue;
        }
        let candidate = ancestor.join(".agents").join("skills");
        if !candidate.exists() {
            continue;
        }
        if ancestor == canonical_cwd {
            found.push(".agents/skills".to_owned());
        } else {
            found.push(candidate.display().to_string());
        }
    }

    found
}

/// Reads pi's `trust.json` at `trust_file` (never writing or locking it) and returns the nearest
/// boolean trust entry covering `project_root` (walking ancestors upward from `project_root`),
/// skipping `null` entries as pi does. If duplicate or alias keys resolve to the same ancestor,
/// any `false` wins.
pub fn read_pi_trust_file(trust_file: &Path, project_root: &Path) -> Option<ProjectTrustDecision> {
    let raw = fs::read_to_string(trust_file).ok()?;
    let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let Value::Object(entries) = serde_json::from_str::<Value>(trimmed).ok()? else {
        return None;
    };

    let canonical_root = canonicalize_best_effort(project_root);
    let normalized: Vec<(PathBuf, bool)> = entries
        .iter()
        .filter_map(|(key, value)| match value {
            Value::Bool(trusted) => Some((canonicalize_best_effort(Path::new(key)), *trusted)),
            _ => None,
        })
        .collect();

    for ancestor in canonical_root.ancestors() {
        let mut matched: Option<bool> = None;
        for (path, trusted) in &normalized {
            if path == ancestor {
                matched = Some(match matched {
                    Some(prev) => prev && *trusted,
                    None => *trusted,
                });
            }
        }
        if let Some(trusted) = matched {
            return Some(ProjectTrustDecision::from_trusted(trusted));
        }
    }

    None
}

/// Checks `trust.json` across every active pi profile's home directory for `project_root`.
/// When profiles with different homes disagree, any `Untrusted` ("no") wins.
pub fn pi_trust_from_profiles(
    profiles: &Profiles,
    project_root: &Path,
) -> Option<ProjectTrustDecision> {
    pi_trust_from_profiles_with(profiles, None, project_root)
}

fn pi_trust_from_profiles_with(
    profiles: &Profiles,
    launching: Option<&HarnessProfile>,
    project_root: &Path,
) -> Option<ProjectTrustDecision> {
    let mut pi_profiles: Vec<HarnessProfile> = profiles
        .all()
        .into_iter()
        .filter(|profile| profile.harness.protocol == Protocol::Pi && profiles.is_active(profile))
        .collect();
    if let Some(profile) = launching
        && profile.harness.protocol == Protocol::Pi
        && !pi_profiles.iter().any(|p| p.slug == profile.slug)
    {
        pi_profiles.push(profile.clone());
    }
    if pi_profiles.is_empty()
        && let Ok(default_pi) = profiles.find("pi")
        && default_pi.settings.enabled
    {
        pi_profiles.push(default_pi);
    }

    let mut homes = BTreeSet::new();
    for profile in &pi_profiles {
        let home = profiles.continuation_key(profile).home_dir;
        if home.is_absolute() {
            homes.insert(canonicalize_best_effort(&home));
        }
    }

    let mut saw_trusted = false;
    for home in homes {
        match read_pi_trust_file(&home.join("trust.json"), project_root) {
            Some(ProjectTrustDecision::Untrusted) => return Some(ProjectTrustDecision::Untrusted),
            Some(ProjectTrustDecision::Trusted) => saw_trusted = true,
            None => {}
        }
    }
    saw_trusted.then_some(ProjectTrustDecision::Trusted)
}

/// Canonicalizes `path` if it exists, or canonicalizes its deepest existing ancestor and rejoins
/// the remaining path components so symlinks (such as macOS `/tmp` -> `/private/tmp`) match
/// reliably even when the leaf directory has not been created yet.
pub(crate) fn canonicalize_best_effort(path: &Path) -> PathBuf {
    if let Ok(canonical) = fs::canonicalize(path) {
        return canonical;
    }
    let mut suffix = Vec::new();
    let mut current = path;
    while let Some(name) = current.file_name() {
        suffix.push(name.to_os_string());
        let Some(parent) = current.parent() else {
            break;
        };
        if let Ok(mut canonical) = fs::canonicalize(parent) {
            for part in suffix.into_iter().rev() {
                canonical.push(part);
            }
            return canonical;
        }
        current = parent;
    }
    path.components().collect()
}

/// Whether `thread_id` (or its working directory `cwd`) belongs to a Worktree that holds a fork's
/// pull request (`worktrees.holds_fork_pr`).
pub(crate) fn worktree_holds_fork_pr(
    connection: &Connection,
    thread_id: &ThreadId,
    cwd: &Path,
) -> rusqlite::Result<bool> {
    let worktree = match db_worktrees::of_thread(connection, thread_id)? {
        Some(worktree) => Some(worktree),
        None => crate::worktrees::containing_canonical(connection, cwd)?,
    };
    Ok(worktree.is_some_and(|worktree| worktree.holds_fork_pr))
}

/// Checks whether a Thread about to launch its Harness has its pi project trust decided.
///
/// For non-pi profiles, returns `Ready { project_trust: None, snapshot }` with `is_pi: false` so
/// `launch::claim_slot` still detects a concurrent switch onto a pi profile. For pi profiles,
/// enforces fork-PR Worktree untrusting, Stead's stored decision, `trust.json`, and otherwise
/// checks `cwd` for trust-gated files — opening one per-Project question (or joining an existing
/// wait) when files exist and no decision is known.
pub(crate) fn ensure_launch_trust(
    context: &Context,
    thread_id: &ThreadId,
) -> rusqlite::Result<LaunchTrust> {
    let profiles = context.profiles.current();
    let read = context.database.read(|connection| {
        let Some(thread) = db_threads::get(connection, thread_id)? else {
            return Ok(None);
        };
        let cwd = PathBuf::from(&thread.cwd);
        let holds_fork_pr = worktree_holds_fork_pr(connection, thread_id, &cwd)?;
        let (project, stored) = match &thread.project_id {
            Some(project_id) => {
                let project = db_projects::get(connection, project_id)?;
                let stored = db_projects::pi_trust(connection, project_id)?;
                (project, stored)
            }
            None => (None, None),
        };
        Ok(Some((thread, cwd, holds_fork_pr, project, stored)))
    })?;
    let Some((thread, cwd, holds_fork_pr, project, stored)) = read else {
        return Ok(LaunchTrust::Waiting);
    };

    let Ok(profile) = profiles.find(&thread.profile) else {
        return Ok(LaunchTrust::Ready {
            project_trust: None,
            snapshot: LaunchTrustSnapshot {
                profile: thread.profile,
                is_pi: false,
                project_id: None,
                stored: None,
                holds_fork_pr: false,
                cwd,
            },
        });
    };
    if profile.harness.protocol != Protocol::Pi {
        return Ok(LaunchTrust::Ready {
            project_trust: None,
            snapshot: LaunchTrustSnapshot {
                profile: thread.profile,
                is_pi: false,
                project_id: None,
                stored: None,
                holds_fork_pr: false,
                cwd,
            },
        });
    }

    let snapshot = LaunchTrustSnapshot {
        profile: thread.profile.clone(),
        is_pi: true,
        project_id: project.as_ref().map(|p| p.id.clone()),
        stored,
        holds_fork_pr,
        cwd: cwd.clone(),
    };

    // Worktrees holding fork PRs are never trusted, even in a trusted Project, and never ask.
    if holds_fork_pr {
        return Ok(LaunchTrust::Ready {
            project_trust: Some(false),
            snapshot,
        });
    }

    let Some(project) = project else {
        return Ok(LaunchTrust::Ready {
            project_trust: None,
            snapshot,
        });
    };

    if let Some(decision) = stored {
        return Ok(LaunchTrust::Ready {
            project_trust: Some(decision.is_trusted()),
            snapshot,
        });
    }

    if let Some(decision) =
        pi_trust_from_profiles_with(&profiles, Some(&profile), Path::new(&project.path))
    {
        return Ok(LaunchTrust::Ready {
            project_trust: Some(decision.is_trusted()),
            snapshot,
        });
    }

    let user_home = profiles
        .variable(&profile, "HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let found_files = find_trust_gated_files(&cwd, user_home.as_deref());
    if found_files.is_empty() {
        return Ok(LaunchTrust::Ready {
            project_trust: None,
            snapshot,
        });
    }

    let now = (context.clock)();
    let thread_id = thread_id.clone();
    let project_id = project.id.clone();
    let expected_profile = thread.profile;
    let expected_cwd = thread.cwd;
    context.database.write(move |tx| {
        let Some(latest_thread) = db_threads::get(tx, &thread_id)? else {
            return Ok(LaunchTrust::Waiting);
        };
        if db_threads::is_archived(tx, &thread_id)?
            || !outbox::wants_process(tx, &thread_id)?
            || harness_sessions::current(tx, &thread_id)?.process.is_some()
        {
            return Ok(LaunchTrust::Waiting);
        }
        if latest_thread.profile != expected_profile
            || latest_thread.cwd != expected_cwd
            || latest_thread.project_id.as_ref() != Some(&project_id)
        {
            return Ok(LaunchTrust::Retry);
        }
        if worktree_holds_fork_pr(tx, &thread_id, &cwd)? {
            return Ok(LaunchTrust::Ready {
                project_trust: Some(false),
                snapshot: LaunchTrustSnapshot {
                    profile: expected_profile,
                    is_pi: true,
                    project_id: Some(project_id),
                    stored: db_projects::pi_trust(tx, &project.id)?,
                    holds_fork_pr: true,
                    cwd,
                },
            });
        }
        let Some(latest_project) = db_projects::get(tx, &project_id)? else {
            return Ok(LaunchTrust::Ready {
                project_trust: None,
                snapshot: LaunchTrustSnapshot {
                    profile: expected_profile,
                    is_pi: true,
                    project_id: None,
                    stored: None,
                    holds_fork_pr: false,
                    cwd,
                },
            });
        };
        if let Some(decision) = db_projects::pi_trust(tx, &latest_project.id)? {
            return Ok(LaunchTrust::Ready {
                project_trust: Some(decision.is_trusted()),
                snapshot: LaunchTrustSnapshot {
                    profile: expected_profile,
                    is_pi: true,
                    project_id: Some(latest_project.id),
                    stored: Some(decision),
                    holds_fork_pr: false,
                    cwd,
                },
            });
        }

        db_threads::set_waiting_project_trust(tx, &thread_id, Some(&latest_project.id))?;
        if open_requests::open_project_trust_for_project(tx, &latest_project.id)?.is_empty() {
            open_prompt(
                tx,
                &thread_id,
                &latest_project,
                &found_files,
                &profiles,
                now,
            )?;
        }
        Ok(LaunchTrust::Waiting)
    })
}

/// Verifies inside `launch::claim_slot` that database-backed trust inputs (including the
/// Thread's profile and working directory) have not changed since [`ensure_launch_trust`]
/// prepared this launch.
pub(crate) fn snapshot_matches(
    tx: &WriteTx<'_>,
    thread_id: &ThreadId,
    snapshot: &LaunchTrustSnapshot,
    profiles: &Profiles,
) -> rusqlite::Result<bool> {
    let Some(thread) = db_threads::get(tx, thread_id)? else {
        return Ok(false);
    };
    if thread.profile != snapshot.profile || Path::new(&thread.cwd) != snapshot.cwd {
        return Ok(false);
    }
    let current_is_pi = profiles
        .find(&thread.profile)
        .is_ok_and(|profile| profile.harness.protocol == Protocol::Pi);
    if current_is_pi != snapshot.is_pi {
        return Ok(false);
    }
    if !snapshot.is_pi {
        return Ok(true);
    }
    if worktree_holds_fork_pr(tx, thread_id, &snapshot.cwd)? != snapshot.holds_fork_pr {
        return Ok(false);
    }
    if thread.project_id != snapshot.project_id {
        return Ok(false);
    }
    if let Some(project_id) = &snapshot.project_id
        && db_projects::pi_trust(tx, project_id)? != snapshot.stored
    {
        return Ok(false);
    }
    Ok(true)
}

/// Opens Stead's blocking project-trust question on `thread_id` for `project`.
fn open_prompt(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    project: &Project,
    found_files: &[String],
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let request_id = RequestId::new(format!("project-trust-{}", fresh_id(now)?));
    let project_label = project.title.as_deref().unwrap_or(&project.path);
    let listed = found_files.join(", ");
    let text = format!(
        "Trust project-level pi files for {project_label}?\n\nFound: {listed}\n\n\
         Trusted Projects pass `--approve` to pi across every Worktree and pi profile \
         (except fork PR Worktrees). Untrusted Projects pass `--no-approve`."
    );

    let question = Question {
        id: QuestionId::new(PROMPT_ID),
        header: Some("Project trust".to_owned()),
        text: text.clone(),
        options: vec![
            QuestionOption {
                id: OptionId::new(CHOICE_TRUSTED),
                label: "Trust project".to_owned(),
                description: Some(
                    "Load project-level pi configuration, extensions, skills, and prompts \
                     (--approve)."
                        .to_owned(),
                ),
                preview: None,
            },
            QuestionOption {
                id: OptionId::new(CHOICE_UNTRUSTED),
                label: "Do not trust".to_owned(),
                description: Some("Skip project-level pi files (--no-approve).".to_owned()),
                preview: None,
            },
        ],
        multi_select: false,
        free_text: false,
        required: true,
        default: None,
        min_selected: None,
        max_selected: None,
    };

    let prompt = QuestionPrompt {
        id: PromptId::new(PROMPT_ID),
        header: question.header.clone(),
        text,
        choices: question
            .options
            .iter()
            .map(|option| QuestionChoice {
                id: ChoiceId::new(option.id.as_str()),
                label: option.label.clone(),
                description: option.description.clone(),
                preview: None,
            })
            .collect(),
        multi_select: false,
        free_text: false,
        required: true,
        default: None,
        min_choices: None,
        max_choices: None,
    };

    let session_index = harness_sessions::current(tx, thread_id)?.index;
    let item_id = add_item(
        tx,
        thread_id,
        session_index,
        ItemKind::Question {
            request_id: HarnessRequestId::new(request_id.as_str()),
            prompts: vec![prompt],
            blocking: true,
        },
        now,
    )?;

    open_requests::record_project_trust(
        tx,
        thread_id,
        &request_id,
        &item_id,
        &project.id,
        vec![question],
        now,
    )?;

    let mut mapping = harness_sessions::mapping(tx, thread_id)?;
    mapping.open_stead_question(request_id, item_id);
    harness_sessions::set_mapping(tx, thread_id, &mapping)?;
    db_threads::set_state(tx, thread_id, mapping.thread_state())?;
    index::publish(tx, thread_id, profiles, now)
}

/// Answers an open Stead pi project-trust question on `input.thread_id`.
///
/// Only the owner (never another Thread) may answer. Stores the decision on `input.project_id`,
/// resolves the prompt in the Thread log and Needs you without queueing any Harness command,
/// clears `waiting_project_trust` for every Thread waiting on `input.project_id`, and wakes them.
pub(crate) fn answer_question(
    tx: &mut WriteTx<'_>,
    input: ProjectTrustAnswer<'_>,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let ProjectTrustAnswer {
        thread_id,
        by,
        request,
        project_id,
        questions,
        answers,
    } = input;
    if matches!(by, ResolvedBy::Thread { .. }) {
        return Ok(refuse(
            ErrorCode::InvalidAnswer,
            "only the owner can decide project trust",
        ));
    }

    let harness_answers = to_harness_answers(&answers);
    if let Err(error) = check_answers(questions, &harness_answers) {
        return Ok(refuse(ErrorCode::InvalidAnswer, &error.to_string()));
    }

    let decision = match harness_answers
        .first()
        .and_then(|answer| answer.selected.first())
        .map(OptionId::as_str)
    {
        Some(CHOICE_TRUSTED) => ProjectTrustDecision::Trusted,
        Some(CHOICE_UNTRUSTED) => ProjectTrustDecision::Untrusted,
        _ => {
            return Ok(refuse(
                ErrorCode::InvalidAnswer,
                "choose either `trusted` or `untrusted`",
            ));
        }
    };

    db_projects::set_pi_trust(tx, &project_id, Some(decision))?;
    settle_stead_question(
        tx,
        thread_id,
        request,
        SteadResolution {
            status: RequestStatus::Answered,
            by: Some(&by),
            answer: QuestionAnswer::Answered { answers },
        },
        profiles,
        now,
    )?;
    resolve_open_for_project(tx, &project_id, decision, by, profiles, now)?;
    Ok(Outcome::Result(ResponseBody::QuestionAnswered))
}

/// Settles every remaining open pi project-trust question for `project_id` with `decision` and
/// wakes all Threads waiting on `project_id`.
pub(crate) fn resolve_open_for_project(
    tx: &mut WriteTx<'_>,
    project_id: &ProjectId,
    decision: ProjectTrustDecision,
    by: ResolvedBy,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let choice_id = match decision {
        ProjectTrustDecision::Trusted => CHOICE_TRUSTED,
        ProjectTrustDecision::Untrusted => CHOICE_UNTRUSTED,
    };
    let answer = QuestionAnswer::Answered {
        answers: vec![PromptAnswer {
            prompt_id: PromptId::new(PROMPT_ID),
            choices: vec![ChoiceId::new(choice_id)],
            other: None,
        }],
    };
    for (waiting_thread, request) in open_requests::open_project_trust_for_project(tx, project_id)?
    {
        settle_stead_question(
            tx,
            &waiting_thread,
            request,
            SteadResolution {
                status: RequestStatus::Answered,
                by: Some(&by),
                answer: answer.clone(),
            },
            profiles,
            now,
        )?;
    }
    db_threads::clear_waiting_project_trust_for_project(tx, project_id)?;
    Ok(())
}

/// Cancels any open project-trust question on `thread_id` and clears its `waiting_project_trust`
/// state without publishing its Environment index record (callers publish as part of their own
/// operation). If cancelling leaves other Threads waiting on the same Project without an open
/// prompt, wakes them so one of them asks the owner.
///
/// Returns `true` when `thread_id` had an open project-trust question or was waiting on one.
pub(crate) fn cancel_thread(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    now: Timestamp,
) -> rusqlite::Result<bool> {
    let open = open_requests::open_project_trust_on_thread(tx, thread_id)?;
    let waiting = db_threads::waiting_project_trust(tx, thread_id)?;
    if open.is_empty() && waiting.is_none() {
        return Ok(false);
    }

    db_threads::set_waiting_project_trust(tx, thread_id, None)?;

    let mut affected_projects = BTreeSet::new();
    if !open.is_empty() {
        let mut mapping = harness_sessions::mapping(tx, thread_id)?;
        let resolution = Resolution {
            answer: serde_json::to_value(QuestionAnswer::Cancelled).expect("an answer serializes"),
            device_id: None,
            thread_id: None,
        };
        for (project_id, request) in open {
            open_requests::resolve(
                tx,
                thread_id,
                &request.request_id,
                RequestStatus::Cancelled,
                None,
                now,
            )?;
            mapping.resolve_request(&request.request_id);
            thread_log::append(
                tx,
                thread_id,
                NewEntry {
                    timestamp: now,
                    turn_id: mapping.visible_turn_id().cloned(),
                    body: EntryBody::Patch {
                        item_id: request.item_id,
                        patch: Patch::Resolve {
                            resolution: resolution.clone(),
                        },
                    },
                },
            )?;
            affected_projects.insert(project_id);
        }
        harness_sessions::set_mapping(tx, thread_id, &mapping)?;
        db_threads::set_state(tx, thread_id, mapping.thread_state())?;
    }

    for project_id in affected_projects {
        if open_requests::open_project_trust_for_project(tx, &project_id)?.is_empty() {
            db_threads::clear_waiting_project_trust_for_project(tx, &project_id)?;
        }
    }
    Ok(true)
}

/// Cancels every open project-trust question for `project_id` and wakes all Threads waiting on it
/// (called when removing a Project from Steady).
pub(crate) fn cancel_for_project(
    tx: &mut WriteTx<'_>,
    project_id: &ProjectId,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<()> {
    for (waiting_thread, request) in open_requests::open_project_trust_for_project(tx, project_id)?
    {
        settle_stead_question(
            tx,
            &waiting_thread,
            request,
            SteadResolution {
                status: RequestStatus::Cancelled,
                by: None,
                answer: QuestionAnswer::Cancelled,
            },
            profiles,
            now,
        )?;
    }
    db_threads::clear_waiting_project_trust_for_project(tx, project_id)?;
    Ok(())
}

fn settle_stead_question(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    request: StoredRequest,
    resolution: SteadResolution<'_>,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let StoredRequest {
        request_id,
        item_id,
        ..
    } = request;
    let SteadResolution { status, by, answer } = resolution;
    open_requests::resolve(tx, thread_id, &request_id, status, by, now)?;
    let mut mapping = harness_sessions::mapping(tx, thread_id)?;
    mapping.resolve_request(&request_id);
    let resolution = Resolution {
        answer: serde_json::to_value(answer).expect("an answer serializes"),
        device_id: by.and_then(ResolvedBy::device_id),
        thread_id: by.and_then(ResolvedBy::thread_id),
    };
    thread_log::append(
        tx,
        thread_id,
        NewEntry {
            timestamp: now,
            turn_id: mapping.visible_turn_id().cloned(),
            body: EntryBody::Patch {
                item_id,
                patch: Patch::Resolve { resolution },
            },
        },
    )?;
    harness_sessions::set_mapping(tx, thread_id, &mapping)?;
    db_threads::set_state(tx, thread_id, mapping.thread_state())?;
    crate::usage_limits::wake_if_ready(tx, thread_id, &mapping)?;
    if by.is_some_and(|who| !matches!(who, ResolvedBy::Thread { .. })) {
        db_threads::touch_activity(tx, thread_id, now)?;
    }
    queue::advance(tx, thread_id, &mapping, profiles, now)?;
    index::publish(tx, thread_id, profiles, now)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;

    use super::*;
    use crate::random;
    use crate::settings::files::SettingsFiles;
    use crate::settings::registry;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(label: &str) -> Self {
            let root = std::env::temp_dir()
                .join(format!("stead-trust-{label}-{}", random::uuid().unwrap()));
            fs::create_dir_all(&root).unwrap();
            Self(fs::canonicalize(&root).unwrap())
        }

        fn dir(&self, rel: &str) -> PathBuf {
            let path = self.0.join(rel);
            fs::create_dir_all(&path).unwrap();
            path
        }

        fn write(&self, rel: &str, text: &str) -> PathBuf {
            let path = self.0.join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&path, text).unwrap();
            path
        }

        fn install_bin(&self, name: &str) -> PathBuf {
            let path = self.dir("bin").join(name);
            fs::write(&path, "#!/bin/sh\n").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            path
        }

        fn profiles(&self, toml: &str, home: &Path) -> Profiles {
            let files = SettingsFiles::new(
                self.0.join("steady.toml"),
                self.0.join("secrets.json"),
                registry(),
            );
            let bin = self.dir("bin");
            let home = home.to_path_buf();
            Profiles::from_settings(
                Arc::new(registry().load(toml, &Default::default()).unwrap()),
                Arc::new(files),
                Arc::new(move |name| match name {
                    "PATH" => Some(bin.clone().into()),
                    "HOME" => Some(home.clone().into()),
                    _ => None,
                }),
            )
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn detects_every_trust_gated_pi_entry_and_ignores_bare_pi_dir() {
        let scratch = Scratch::new("entries");
        let home = scratch.dir("home");
        let repo = scratch.dir("repo");

        // Bare .pi directory or unrelated files under .pi do not require trust.
        scratch.dir("repo/.pi");
        scratch.write("repo/.pi/notes.txt", "hello");
        assert!(find_trust_gated_files(&repo, Some(&home)).is_empty());

        for entry in PI_TRUST_GATED_ENTRIES {
            let case = scratch.dir(&format!("case-{entry}"));
            let path = case.join(".pi").join(entry);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            if entry.contains('.') {
                fs::write(&path, "{}").unwrap();
            } else {
                fs::create_dir_all(&path).unwrap();
            }
            assert_eq!(
                find_trust_gated_files(&case, Some(&home)),
                vec![format!(".pi/{entry}")],
                "expected .pi/{entry} to require trust"
            );
        }

        // Ancestor .pi/settings.json does NOT trigger for a child cwd (matches pi's own check).
        scratch.write("parent/.pi/settings.json", "{}");
        let child = scratch.dir("parent/child");
        assert!(find_trust_gated_files(&child, Some(&home)).is_empty());
    }

    #[test]
    fn detects_agents_skills_in_cwd_and_ancestors_except_user_home() {
        let scratch = Scratch::new("agents-skills");
        let home = scratch.dir("home");
        // User's global ~/.agents/skills must never require trust.
        scratch.dir("home/.agents/skills");
        let repo_under_home = scratch.dir("home/code/repo");
        assert!(find_trust_gated_files(&repo_under_home, Some(&home)).is_empty());
        assert!(find_trust_gated_files(&home, Some(&home)).is_empty());

        // Project-level .agents/skills in cwd triggers.
        scratch.dir("home/code/repo/.agents/skills");
        assert_eq!(
            find_trust_gated_files(&repo_under_home, Some(&home)),
            vec![".agents/skills"]
        );

        // Ancestor .agents/skills (other than ~/.agents/skills) triggers for nested cwds.
        let nested = scratch.dir("home/code/repo/packages/app");
        let found = find_trust_gated_files(&nested, Some(&home));
        assert_eq!(
            found,
            vec![repo_under_home.join(".agents/skills").display().to_string()]
        );

        // If ~/.agents/skills is a symlink to <repo>/.agents/skills, pi still gates <repo>
        // (it compares paths without canonicalizing `.agents/skills` itself) while $HOME does not.
        let sym_home = scratch.dir("sym-home");
        let sym_repo = scratch.dir("sym-home/repo");
        let repo_skills = scratch.dir("sym-home/repo/.agents/skills");
        fs::create_dir_all(sym_home.join(".agents")).unwrap();
        std::os::unix::fs::symlink(&repo_skills, sym_home.join(".agents/skills")).unwrap();
        assert!(find_trust_gated_files(&sym_home, Some(&sym_home)).is_empty());
        assert_eq!(
            find_trust_gated_files(&sym_repo, Some(&sym_home)),
            vec![".agents/skills"]
        );
    }

    #[test]
    fn reads_pi_trust_file_with_ancestors_null_fallthrough_and_bom() {
        let scratch = Scratch::new("trust-json");
        let parent = scratch.dir("code");
        let repo = scratch.dir("code/repo");
        let other = scratch.dir("other");
        let trust_file = scratch.write(
            "agent/trust.json",
            &format!(
                "\u{feff}{{\n  \"{}\": true,\n  \"{}\": null,\n  \"{}\": false\n}}",
                parent.display(),
                repo.display(),
                other.display(),
            ),
        );

        // `null` on repo falls through to parent (`true`).
        assert_eq!(
            read_pi_trust_file(&trust_file, &repo),
            Some(ProjectTrustDecision::Trusted)
        );
        assert_eq!(
            read_pi_trust_file(&trust_file, &other),
            Some(ProjectTrustDecision::Untrusted)
        );
        assert_eq!(
            read_pi_trust_file(&trust_file, &scratch.dir("unknown")),
            None
        );

        // Exact `false` on repo overrides parent `true`.
        scratch.write(
            "agent/trust.json",
            &format!(
                "{{\"{}\": true, \"{}\": false}}",
                parent.display(),
                repo.display()
            ),
        );
        assert_eq!(
            read_pi_trust_file(&trust_file, &repo),
            Some(ProjectTrustDecision::Untrusted)
        );

        // An alias key (such as a trailing slash or symlink) saying `false` wins over an exact
        // canonical key saying `true`.
        let symlink_repo = scratch.0.join("repo-link");
        std::os::unix::fs::symlink(&repo, &symlink_repo).unwrap();
        scratch.write(
            "agent/trust.json",
            &format!(
                "{{\"{}\": true, \"{}\": false}}",
                repo.display(),
                symlink_repo.display()
            ),
        );
        assert_eq!(
            read_pi_trust_file(&trust_file, &repo),
            Some(ProjectTrustDecision::Untrusted)
        );

        // Invalid JSON returns None.
        scratch.write("agent/trust.json", "not json");
        assert_eq!(read_pi_trust_file(&trust_file, &repo), None);
    }

    #[test]
    fn profiles_with_different_homes_let_any_no_win_and_ignore_disabled_profiles() {
        let scratch = Scratch::new("profiles");
        let home = scratch.dir("home");
        let repo = scratch.dir("repo");
        let home_a = scratch.dir("pi-a");
        let home_b = scratch.dir("pi-b");
        let home_disabled = scratch.dir("pi-disabled");
        scratch.install_bin("pi");

        scratch.write(
            "pi-a/trust.json",
            &format!("{{\"{}\": true}}", repo.display()),
        );
        scratch.write(
            "pi-b/trust.json",
            &format!("{{\"{}\": false}}", repo.display()),
        );
        scratch.write(
            "pi-disabled/trust.json",
            &format!("{{\"{}\": false}}", repo.display()),
        );

        // Two active pi profiles disagree -> any "no" wins.
        let profiles = scratch.profiles(
            &format!(
                r#"
                [profiles.pi-a]
                harness = "pi"
                home = "{}"

                [profiles.pi-b]
                harness = "pi"
                home = "{}"
                "#,
                home_a.display(),
                home_b.display(),
            ),
            &home,
        );
        assert_eq!(
            pi_trust_from_profiles(&profiles, &repo),
            Some(ProjectTrustDecision::Untrusted)
        );

        // Disabled profile's "no" is ignored while enabled profile says "yes".
        let profiles = scratch.profiles(
            &format!(
                r#"
                [profiles.pi-a]
                harness = "pi"
                home = "{}"

                [profiles.pi-off]
                harness = "pi"
                enabled = false
                home = "{}"
                "#,
                home_a.display(),
                home_disabled.display(),
            ),
            &home,
        );
        assert_eq!(
            pi_trust_from_profiles(&profiles, &repo),
            Some(ProjectTrustDecision::Trusted)
        );
    }
}
