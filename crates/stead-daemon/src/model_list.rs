//! `model_list`: cached model lists and effort levels per Harness profile (#767).
//!
//! Probeable Harnesses (Claude, pi, agy) are queried via [`ProbeKind::Models`] without sending a
//! prompt or leaving a session behind. Results are cached in SQLite per profile and re-read when:
//!
//! - the profile's launch-affecting settings change (including resolved secrets, hashed via
//!   SHA-256 so secrets are never stored or logged);
//! - the Harness's reported `--version` changes;
//! - a sign-in Terminal for that profile ended (`invalidated = 1`); or
//! - the caller passes `refresh: true`.
//!
//! Generic ACP agents are never probed on demand; their list is whatever the latest live session
//! of that profile reported, or none (`no_session_yet`) before any session has opened.
//!
//! Profile overlay settings (`custom_models`, `hidden_models`, `model_order`, `favorite_models`)
//! and the optional Thread's current model are applied dynamically on every response without
//! triggering a Harness re-probe.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use stead_harness::HarnessModel;
use stead_harness::launch::{LaunchProfile, ProbeKind, ProbeLaunchRequest, ProbeReport};
use stead_protocol::harness::{ModelInfo, ModelListError, ModelListReason};
use stead_protocol::request::{ErrorCode, Outcome, RequestError, ResponseBody};
use stead_protocol::thread_log::ThreadId;

use crate::connections::Clock;
use crate::database::Database;
use crate::database::model_lists::{self as db_model_lists, ModelListSnapshot, StoredModelList};
use crate::database::threads as db_threads;
use crate::harnesses::adapter::HarnessAdapter;
use crate::harnesses::{direct_command, home_variable};
use crate::profile::{HarnessProfile, ProfileError, ProfileSource, Profiles};
use crate::projects::git::{self, CancellableError, ProcessOptions};
use crate::upgrade::Upgrader;

/// Default wall-clock budget for reading a Harness profile's models (including its version check).
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);

/// Maximum stdout bytes captured from a single model-list or version probe.
const MAX_PROBE_STDOUT_BYTES: usize = 16 * 1024 * 1024;

/// Coordinates per-profile model-list reads, caching, and settings overlay.
pub struct ModelLists {
    database: Arc<Database>,
    profiles: ProfileSource,
    upgrader: Arc<Upgrader>,
    clock: Clock,
    timeout: Duration,
    /// Per-profile gate serializing concurrent probes for the same profile and sharing a
    /// completed read's result with waiters instead of queueing fresh timeouts behind a hung
    /// Harness, while letting different profiles probe in parallel.
    gates: Mutex<HashMap<String, Arc<ProfileGate>>>,
}

struct ProfileGate {
    state: Mutex<GateState>,
    done: Condvar,
}

impl ProfileGate {
    fn new() -> Self {
        Self {
            state: Mutex::new(GateState::default()),
            done: Condvar::new(),
        }
    }
}

#[derive(Default)]
struct GateState {
    in_flight: bool,
    completed: u64,
    last_result: Option<SharedProbeResult>,
}

#[derive(Clone)]
struct SharedProbeResult {
    fingerprint: String,
    sign_in_generation: i64,
    probed: bool,
    base_models: Vec<HarnessModel>,
    default_model: Option<String>,
    read_at: Option<stead_protocol::Timestamp>,
    error: Option<ModelListError>,
}

struct GateGuard<'a> {
    gate: &'a ProfileGate,
    result: Option<SharedProbeResult>,
}

impl Drop for GateGuard<'_> {
    fn drop(&mut self) {
        let mut state = self
            .gate
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.in_flight = false;
        state.completed = state.completed.wrapping_add(1);
        state.last_result = self.result.take();
        self.gate.done.notify_all();
    }
}

enum GateOutcome<'a> {
    Run(GateGuard<'a>),
    Shared(SharedProbeResult),
    TimedOut,
    Stopping,
}

fn acquire_or_share<'a>(
    gate: &'a ProfileGate,
    fingerprint: &str,
    refresh: bool,
    waiter_generation: i64,
    waiter_active_sign_ins: i64,
    deadline: Instant,
    is_stopping: &dyn Fn() -> bool,
) -> GateOutcome<'a> {
    let mut state = gate.state.lock().unwrap_or_else(PoisonError::into_inner);
    if !state.in_flight {
        state.in_flight = true;
        return GateOutcome::Run(GateGuard { gate, result: None });
    }
    let joined_at = state.completed;
    let mut waited_from = joined_at;
    loop {
        if is_stopping() {
            return GateOutcome::Stopping;
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return GateOutcome::TimedOut;
        };
        let wait = remaining.min(Duration::from_millis(50));
        let (next, _) = gate
            .done
            .wait_timeout(state, wait)
            .unwrap_or_else(PoisonError::into_inner);
        state = next;
        if state.completed != waited_from {
            // The read that was already running may have loaded its list before this request came,
            // so a refresh shares its failure but not its success.
            let started_before = state.completed == joined_at.wrapping_add(1);
            if let Some(shared) = &state.last_result
                && shared.fingerprint == fingerprint
                && (!refresh || (shared.probed && (shared.error.is_some() || !started_before)))
                && shared.sign_in_generation >= waiter_generation
                && (shared.probed || waiter_active_sign_ins == 0)
            {
                return GateOutcome::Shared(shared.clone());
            }
            if !state.in_flight {
                state.in_flight = true;
                return GateOutcome::Run(GateGuard { gate, result: None });
            }
            waited_from = state.completed;
        }
    }
}

impl ModelLists {
    /// Creates a model-list coordinator with the given dependencies and per-read `timeout`.
    pub fn new(
        database: Arc<Database>,
        profiles: ProfileSource,
        upgrader: Arc<Upgrader>,
        clock: Clock,
        timeout: Duration,
    ) -> Self {
        Self {
            database,
            profiles,
            upgrader,
            clock,
            timeout,
            gates: Mutex::new(HashMap::new()),
        }
    }

    /// Handles `RequestBody::ModelList`.
    pub fn list(
        &self,
        slug: &str,
        refresh: bool,
        thread_id: Option<&ThreadId>,
        is_stopping: &dyn Fn() -> bool,
    ) -> rusqlite::Result<Outcome> {
        let profiles = self.profiles.current();
        let profile = match profiles.find(slug) {
            Ok(profile) => profile,
            Err(error) => return Ok(Outcome::Error(RequestError::from(error))),
        };

        let thread_model = match thread_id {
            Some(tid) => {
                let Some(thread) = self.database.read(|conn| db_threads::get(conn, tid))? else {
                    return Ok(Outcome::Error(RequestError::new(
                        ErrorCode::UnknownThread,
                        format!("there is no Thread `{tid}`"),
                    )));
                };
                if thread.profile == profile.slug {
                    thread.model
                } else {
                    None
                }
            }
            None => None,
        };

        if !HarnessAdapter::supports_models_probe(profile.harness) {
            return self.list_from_session(&profiles, &profile, thread_model.as_deref());
        }

        self.list_from_probe(
            &profiles,
            &profile,
            refresh,
            thread_model.as_deref(),
            is_stopping,
        )
    }

    fn profile_gate(&self, slug: &str) -> Arc<ProfileGate> {
        let mut gates = self.gates.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(
            gates
                .entry(slug.to_owned())
                .or_insert_with(|| Arc::new(ProfileGate::new())),
        )
    }

    /// Generic ACP profiles never open a session just to list models; return whatever the last
    /// live session reported (keeping the list with `stale` if launch settings changed or a
    /// sign-in happened since), or `no_session_yet` when no session has ever reported one.
    fn list_from_session(
        &self,
        profiles: &Profiles,
        profile: &HarnessProfile,
        thread_model: Option<&str>,
    ) -> rusqlite::Result<Outcome> {
        let cached = self
            .database
            .read(|conn| db_model_lists::get(conn, &profile.slug))?
            .filter(|row| row.harness == profile.harness.id);

        let launch = match resolve_profile_launch(profiles, profile) {
            Ok(launch) => launch,
            Err(error) => {
                return Ok(cached_response(
                    profile,
                    cached.as_ref(),
                    thread_model,
                    Some(error),
                ));
            }
        };

        let fingerprint = probe_fingerprint(profile, &launch);
        if let Some(row) = cached
            && let Some(read_at) = row.read_at
        {
            let base = row.models.as_deref().unwrap_or(&[]);
            let error = if row.active_sign_ins > 0 {
                Some(ModelListError {
                    reason: ModelListReason::Stale,
                    message: format!(
                        "`{}` is signing in; start a new Thread once sign-in finishes to read its models again",
                        profile.slug
                    ),
                })
            } else if row.invalidated {
                Some(ModelListError {
                    reason: ModelListReason::Stale,
                    message: format!(
                        "`{}` was signed in since its last session; start a Thread to read its models again",
                        profile.slug
                    ),
                })
            } else if row.fingerprint.as_deref() != Some(fingerprint.as_str()) {
                Some(ModelListError {
                    reason: ModelListReason::Stale,
                    message: format!(
                        "settings for `{}` changed since its last session; start a Thread to read its models again",
                        profile.slug
                    ),
                })
            } else {
                None
            };
            return Ok(model_list_response(
                profile,
                base,
                row.default_model,
                Some(read_at),
                thread_model,
                error,
            ));
        }

        Ok(model_list_response(
            profile,
            &[],
            None,
            None,
            thread_model,
            Some(ModelListError {
                reason: ModelListReason::NoSessionYet,
                message: format!(
                    "no session has opened for `{}` yet; start a Thread to read its models",
                    profile.slug
                ),
            }),
        ))
    }

    /// Probeable Harnesses (Claude, pi, agy): check version + settings fingerprint + sign-in
    /// invalidation, returning the cached list when fresh or running [`ProbeKind::Models`].
    fn list_from_probe(
        &self,
        profiles: &Profiles,
        profile: &HarnessProfile,
        refresh: bool,
        thread_model: Option<&str>,
        is_stopping: &dyn Fn() -> bool,
    ) -> rusqlite::Result<Outcome> {
        let launch = match resolve_profile_launch(profiles, profile) {
            Ok(launch) => launch,
            Err(error) => {
                let cached = self
                    .database
                    .read(|conn| db_model_lists::get(conn, &profile.slug))?
                    .filter(|row| row.harness == profile.harness.id);
                return Ok(cached_response(
                    profile,
                    cached.as_ref(),
                    thread_model,
                    Some(error),
                ));
            }
        };

        let fingerprint = probe_fingerprint(profile, &launch);
        // Start the deadline before waiting on the per-profile gate so concurrent requests never
        // stack multiple timeouts behind a hung Harness. Capture the current sign-in generation so
        // a request arriving after sign-in never shares an older pre-sign-in probe's result.
        let deadline = Instant::now() + self.timeout;
        let waiter_row = self
            .database
            .read(|conn| db_model_lists::get(conn, &profile.slug))?;
        let waiter_generation = waiter_row.as_ref().map_or(0, |row| row.sign_in_generation);
        let waiter_active_sign_ins = waiter_row.as_ref().map_or(0, |row| row.active_sign_ins);
        let gate = self.profile_gate(&profile.slug);
        let mut guard = match acquire_or_share(
            &gate,
            &fingerprint,
            refresh,
            waiter_generation,
            waiter_active_sign_ins,
            deadline,
            is_stopping,
        ) {
            GateOutcome::Run(guard) => guard,
            GateOutcome::Shared(shared) => {
                return Ok(model_list_response(
                    profile,
                    &shared.base_models,
                    shared.default_model,
                    shared.read_at,
                    thread_model,
                    shared.error,
                ));
            }
            GateOutcome::TimedOut => {
                let cached = self
                    .database
                    .read(|conn| db_model_lists::get(conn, &profile.slug))?
                    .filter(|row| row.harness == profile.harness.id);
                return Ok(cached_response(
                    profile,
                    cached.as_ref(),
                    thread_model,
                    Some(timed_out_error()),
                ));
            }
            GateOutcome::Stopping => {
                let cached = self
                    .database
                    .read(|conn| db_model_lists::get(conn, &profile.slug))?
                    .filter(|row| row.harness == profile.harness.id);
                return Ok(cached_response(
                    profile,
                    cached.as_ref(),
                    thread_model,
                    Some(stopping_error()),
                ));
            }
        };

        let pre_version_row = self
            .database
            .read(|conn| db_model_lists::get(conn, &profile.slug))?;
        let pre_version_generation = pre_version_row
            .as_ref()
            .map_or(0, |row| row.sign_in_generation);
        let cwd = profiles.user_home();
        let adapter = HarnessAdapter::without_session(profile.harness);
        let home_var = home_variable(profile.harness);

        let current_version =
            match self.probe_version(&adapter, &launch, home_var, &cwd, deadline, is_stopping) {
                VersionCheckResult::Version(version) => version,
                VersionCheckResult::TimedOut => {
                    let error = timed_out_error();
                    let latest_row = self
                        .database
                        .read(|conn| db_model_lists::get(conn, &profile.slug))?;
                    let still_current = latest_row.as_ref().is_none_or(|row| {
                        row.sign_in_generation == pre_version_generation && row.active_sign_ins == 0
                    });
                    let cached = latest_row.filter(|row| row.harness == profile.harness.id);
                    let (base_models, default_model, read_at) = cached_fields(cached.as_ref());
                    if still_current {
                        guard.result = Some(SharedProbeResult {
                            fingerprint,
                            sign_in_generation: pre_version_generation,
                            probed: true,
                            base_models: base_models.to_vec(),
                            default_model: default_model.clone(),
                            read_at,
                            error: Some(error.clone()),
                        });
                    }
                    return Ok(model_list_response(
                        profile,
                        base_models,
                        default_model,
                        read_at,
                        thread_model,
                        Some(error),
                    ));
                }
                VersionCheckResult::Stopping => {
                    let cached = pre_version_row.filter(|row| row.harness == profile.harness.id);
                    return Ok(cached_response(
                        profile,
                        cached.as_ref(),
                        thread_model,
                        Some(stopping_error()),
                    ));
                }
            };

        // Re-read the row after `probe_version` so any sign-in that started or finished during the
        // version check immediately invalidates the cache and updates `captured_generation` before
        // `probe_models` runs.
        let raw_cached = self
            .database
            .read(|conn| db_model_lists::get(conn, &profile.slug))?;
        let captured_generation = raw_cached.as_ref().map_or(0, |row| row.sign_in_generation);
        let cached = raw_cached.filter(|row| row.harness == profile.harness.id);

        let same_context = cached.as_ref().is_some_and(|row| {
            row.fingerprint.as_deref() == Some(fingerprint.as_str())
                && row.harness_version == current_version
        });
        let cache_fresh = !refresh
            && same_context
            && cached.as_ref().is_some_and(|row| {
                row.read_at.is_some() && !row.invalidated && row.active_sign_ins == 0
            });
        if cache_fresh && let Some(row) = cached {
            let base = row.models.unwrap_or_default();
            guard.result = Some(SharedProbeResult {
                fingerprint,
                sign_in_generation: captured_generation,
                probed: false,
                base_models: base.clone(),
                default_model: row.default_model.clone(),
                read_at: row.read_at,
                error: row.last_error.clone(),
            });
            return Ok(model_list_response(
                profile,
                &base,
                row.default_model,
                row.read_at,
                thread_model,
                row.last_error,
            ));
        }

        match self.probe_models(&adapter, &launch, home_var, &cwd, deadline, is_stopping) {
            Ok((harness_models, default_model)) => {
                let read_at = (self.clock)();
                let slug = profile.slug.clone();
                let harness_id = profile.harness.id.to_owned();
                let stored_models = harness_models.clone();
                let stored_default = default_model.clone();
                let stored_fp = fingerprint.clone();
                let stored_ver = current_version.clone();
                let fresh = self.database.write(move |tx| {
                    db_model_lists::record_success(
                        tx,
                        &ModelListSnapshot {
                            profile: &slug,
                            harness: &harness_id,
                            fingerprint: Some(&stored_fp),
                            harness_version: stored_ver.as_deref(),
                            models: &stored_models,
                            default_model: stored_default.as_deref(),
                            read_at,
                            expected_generation: Some(captured_generation),
                        },
                    )
                })?;
                tracing::debug!(
                    profile = %profile.slug,
                    harness = profile.harness.id,
                    count = harness_models.len(),
                    "read Harness model list"
                );
                if fresh {
                    guard.result = Some(SharedProbeResult {
                        fingerprint,
                        sign_in_generation: captured_generation,
                        probed: true,
                        base_models: harness_models.clone(),
                        default_model: default_model.clone(),
                        read_at: Some(read_at),
                        error: None,
                    });
                }
                Ok(model_list_response(
                    profile,
                    &harness_models,
                    default_model,
                    Some(read_at),
                    thread_model,
                    None,
                ))
            }
            Err(ProbeFailure::Stopping) => Ok(cached_response(
                profile,
                cached.as_ref(),
                thread_model,
                Some(stopping_error()),
            )),
            Err(ProbeFailure::Error(error)) => {
                tracing::warn!(
                    profile = %profile.slug,
                    harness = profile.harness.id,
                    reason = ?error.reason,
                    "failed to read Harness model list"
                );
                let outcome = self.record_and_return_failure(
                    profile,
                    cached.as_ref(),
                    same_context,
                    thread_model,
                    error.clone(),
                )?;
                let still_current = self
                    .database
                    .read(|conn| db_model_lists::get(conn, &profile.slug))?
                    .is_none_or(|row| {
                        row.sign_in_generation == captured_generation && row.active_sign_ins == 0
                    });
                if still_current {
                    let (base_models, default_model, read_at) = cached_fields(cached.as_ref());
                    guard.result = Some(SharedProbeResult {
                        fingerprint,
                        sign_in_generation: captured_generation,
                        probed: true,
                        base_models: base_models.to_vec(),
                        default_model,
                        read_at,
                        error: Some(error),
                    });
                }
                Ok(outcome)
            }
        }
    }

    fn record_and_return_failure(
        &self,
        profile: &HarnessProfile,
        cached: Option<&StoredModelList>,
        same_context: bool,
        thread_model: Option<&str>,
        error: ModelListError,
    ) -> rusqlite::Result<Outcome> {
        let slug = profile.slug.clone();
        let harness_id = profile.harness.id.to_owned();
        let stored_error = error.clone();
        self.database.write(move |tx| {
            db_model_lists::record_failure(tx, &slug, &harness_id, same_context, &stored_error)
        })?;
        Ok(cached_response(profile, cached, thread_model, Some(error)))
    }

    fn probe_version(
        &self,
        adapter: &HarnessAdapter,
        launch: &LaunchProfile,
        home_var: Option<&str>,
        cwd: &Path,
        deadline: Instant,
        is_stopping: &dyn Fn() -> bool,
    ) -> VersionCheckResult {
        let version_profile = launch.clone();
        let home_dir = version_profile.home_dir.clone();
        let request = ProbeLaunchRequest {
            cwd: cwd.to_path_buf(),
            probe: ProbeKind::Version,
            profile: version_profile,
        };
        let Ok(spec) = adapter.probe_launch_spec(&request) else {
            return VersionCheckResult::Version(None);
        };
        let Ok(command) = direct_command(
            &spec,
            home_dir.as_deref(),
            home_var,
            &self.profiles.variables,
        ) else {
            return VersionCheckResult::Version(None);
        };
        let options = ProcessOptions {
            stdin: None,
            deadline: Some(deadline),
            capture_stdout: true,
            capture_stderr: false,
            max_stdout_bytes: Some(MAX_PROBE_STDOUT_BYTES),
            upgrader: Some(&self.upgrader),
        };
        match git::output_cancellable_with_stdin(command, options, is_stopping) {
            Ok(output) if output.status.success() => {
                let version = match adapter.parse_probe(ProbeKind::Version, &output.stdout) {
                    Ok(ProbeReport::Version { version }) => Some(version),
                    _ => None,
                };
                VersionCheckResult::Version(version)
            }
            Ok(_) | Err(CancellableError::Io(_)) => VersionCheckResult::Version(None),
            Err(CancellableError::TimedOut) => VersionCheckResult::TimedOut,
            Err(CancellableError::Stopping) => VersionCheckResult::Stopping,
        }
    }

    fn probe_models(
        &self,
        adapter: &HarnessAdapter,
        launch: &LaunchProfile,
        home_var: Option<&str>,
        cwd: &Path,
        deadline: Instant,
        is_stopping: &dyn Fn() -> bool,
    ) -> Result<(Vec<HarnessModel>, Option<String>), ProbeFailure> {
        let models_profile = launch.clone();
        let home_dir = models_profile.home_dir.clone();
        let request = ProbeLaunchRequest {
            cwd: cwd.to_path_buf(),
            probe: ProbeKind::Models,
            profile: models_profile,
        };
        let spec = adapter.probe_launch_spec(&request).map_err(|_| {
            ProbeFailure::Error(ModelListError {
                reason: ModelListReason::ReadFailed,
                message: "cannot construct the Harness model list command".to_owned(),
            })
        })?;
        let command = direct_command(
            &spec,
            home_dir.as_deref(),
            home_var,
            &self.profiles.variables,
        )
        .map_err(|_| {
            ProbeFailure::Error(ModelListError {
                reason: ModelListReason::ReadFailed,
                message: "cannot prepare the Harness environment to read models".to_owned(),
            })
        })?;
        let stdin_bytes = adapter.probe_stdin(ProbeKind::Models);
        let options = ProcessOptions {
            stdin: (!stdin_bytes.is_empty()).then_some(stdin_bytes),
            deadline: Some(deadline),
            capture_stdout: true,
            capture_stderr: false,
            max_stdout_bytes: Some(MAX_PROBE_STDOUT_BYTES),
            upgrader: Some(&self.upgrader),
        };
        let output =
            git::output_cancellable_with_stdin(command, options, is_stopping).map_err(|error| {
                match error {
                    CancellableError::TimedOut => ProbeFailure::Error(timed_out_error()),
                    CancellableError::Stopping => ProbeFailure::Stopping,
                    CancellableError::Io(_) => ProbeFailure::Error(ModelListError {
                        reason: ModelListReason::ReadFailed,
                        message: "cannot launch the Harness to read its models".to_owned(),
                    }),
                }
            })?;

        if !output.status.success() {
            let message = match output.status.code() {
                Some(code) => format!("the Harness exited with status {code}"),
                None => "the Harness exited abnormally while listing models".to_owned(),
            };
            return Err(ProbeFailure::Error(ModelListError {
                reason: ModelListReason::ReadFailed,
                message,
            }));
        }

        match adapter.parse_probe(ProbeKind::Models, &output.stdout) {
            Ok(ProbeReport::Models {
                models,
                default_model,
            }) => Ok((models, default_model)),
            Ok(_) => Err(ProbeFailure::Error(ModelListError {
                reason: ModelListReason::ReadFailed,
                message: "the Harness returned an unexpected probe answer".to_owned(),
            })),
            Err(stead_harness::OutputError::Failed(_)) => {
                Err(ProbeFailure::Error(ModelListError {
                    reason: ModelListReason::ReadFailed,
                    message: "the Harness reported an error while listing models".to_owned(),
                }))
            }
            Err(_) => Err(ProbeFailure::Error(ModelListError {
                reason: ModelListReason::ReadFailed,
                message: "the Harness returned an unreadable model list".to_owned(),
            })),
        }
    }
}

enum VersionCheckResult {
    Version(Option<String>),
    TimedOut,
    Stopping,
}

enum ProbeFailure {
    Stopping,
    Error(ModelListError),
}

fn resolve_profile_launch(
    profiles: &Profiles,
    profile: &HarnessProfile,
) -> Result<LaunchProfile, ModelListError> {
    if !profile.settings.enabled {
        return Err(ModelListError {
            reason: ModelListReason::ProfileUnavailable,
            message: ProfileError::TurnedOff(profile.slug.clone()).to_string(),
        });
    }
    profiles.resolve(profile).map_err(|error| ModelListError {
        reason: ModelListReason::ProfileUnavailable,
        message: error.to_string(),
    })
}

fn model_list_response(
    profile: &HarnessProfile,
    base_models: &[HarnessModel],
    default_model: Option<String>,
    read_at: Option<stead_protocol::Timestamp>,
    thread_model: Option<&str>,
    error: Option<ModelListError>,
) -> Outcome {
    let models = apply_profile_settings(base_models, profile, thread_model);
    Outcome::Result(ResponseBody::ModelList {
        profile: profile.slug.clone(),
        models,
        default_model,
        read_at,
        error: error.map(Box::new),
    })
}

fn cached_fields(
    cached: Option<&StoredModelList>,
) -> (
    &[HarnessModel],
    Option<String>,
    Option<stead_protocol::Timestamp>,
) {
    match cached {
        Some(row) if row.read_at.is_some() => (
            row.models.as_deref().unwrap_or(&[]),
            row.default_model.clone(),
            row.read_at,
        ),
        _ => (&[][..], None, None),
    }
}

fn cached_response(
    profile: &HarnessProfile,
    cached: Option<&StoredModelList>,
    thread_model: Option<&str>,
    error: Option<ModelListError>,
) -> Outcome {
    let (base_models, default_model, read_at) = cached_fields(cached);
    model_list_response(
        profile,
        base_models,
        default_model,
        read_at,
        thread_model,
        error,
    )
}

fn timed_out_error() -> ModelListError {
    ModelListError {
        reason: ModelListReason::TimedOut,
        message: "reading the model list timed out".to_owned(),
    }
}

fn stopping_error() -> ModelListError {
    ModelListError {
        reason: ModelListReason::ReadFailed,
        message: "Steady is stopping".to_owned(),
    }
}

/// Computes a one-way SHA-256 fingerprint of every setting that can affect which models a Harness
/// profile returns (binary path, arguments, resolved environment and API key, home directory, auth
/// method, GCP settings, and Harness id).
///
/// Display and overlay settings (`name`, `color`, `custom_models`, `hidden_models`, `model_order`,
/// `favorite_models`, `usage`) are intentionally excluded so editing them takes effect immediately
/// without triggering a Harness re-probe. Resolved secret values are hashed and never stored or
/// logged.
pub(crate) fn probe_fingerprint(profile: &HarnessProfile, launch: &LaunchProfile) -> String {
    let payload = serde_json::json!({
        "harness": profile.harness.id,
        "auth_method_id": profile.settings.auth_method_id,
        "launch": launch,
    });
    let bytes = serde_json::to_vec(&payload).expect("LaunchProfile is JSON");
    let hash = Sha256::digest(&bytes);
    hash.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Applies `custom_models`, the Thread's current model, `hidden_models`, `favorite_models`, and
/// `model_order` on top of the Harness's base model list.
///
/// Ordering: models listed in `model_order` come first in that order, followed by remaining models
/// in the Harness's own order, then remaining `custom_models`, then the Thread's current model if
/// missing. Hidden models remain in the returned list with `hidden: true`.
pub(crate) fn apply_profile_settings(
    base_models: &[HarnessModel],
    profile: &HarnessProfile,
    thread_model: Option<&str>,
) -> Vec<ModelInfo> {
    let hidden: BTreeSet<&str> = profile
        .settings
        .hidden_models
        .iter()
        .map(String::as_str)
        .collect();
    let favorites: BTreeSet<&str> = profile
        .settings
        .favorite_models
        .iter()
        .map(String::as_str)
        .collect();

    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut combined: Vec<ModelInfo> = Vec::with_capacity(
        base_models.len()
            + profile.settings.custom_models.len()
            + usize::from(thread_model.is_some()),
    );

    for model in base_models {
        if !seen.insert(model.id.clone()) {
            continue;
        }
        combined.push(ModelInfo {
            id: model.id.clone(),
            name: model.name.clone(),
            description: model.description.clone(),
            effort_levels: model.effort_levels.clone(),
            default_effort: model.default_effort.clone(),
            hidden: hidden.contains(model.id.as_str()),
            favorite: favorites.contains(model.id.as_str()),
            custom: false,
        });
    }

    for custom_id in &profile.settings.custom_models {
        let id = custom_id.trim();
        if id.is_empty() || !seen.insert(id.to_owned()) {
            continue;
        }
        combined.push(ModelInfo {
            id: id.to_owned(),
            name: id.to_owned(),
            description: None,
            effort_levels: None,
            default_effort: None,
            hidden: hidden.contains(id),
            favorite: favorites.contains(id),
            custom: true,
        });
    }

    if let Some(current) = thread_model.map(str::trim).filter(|s| !s.is_empty())
        && seen.insert(current.to_owned())
    {
        combined.push(ModelInfo {
            id: current.to_owned(),
            name: current.to_owned(),
            description: None,
            effort_levels: None,
            default_effort: None,
            hidden: hidden.contains(current),
            favorite: favorites.contains(current),
            custom: false,
        });
    }

    if profile.settings.model_order.is_empty() {
        return combined;
    }

    let mut ordered = Vec::with_capacity(combined.len());
    for wanted in &profile.settings.model_order {
        if let Some(pos) = combined.iter().position(|model| model.id == *wanted) {
            ordered.push(combined.remove(pos));
        }
    }
    ordered.extend(combined);
    ordered
}
