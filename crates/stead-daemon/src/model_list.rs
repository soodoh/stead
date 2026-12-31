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
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use stead_harness::HarnessModel;
use stead_harness::launch::{LaunchProfile, ProbeKind, ProbeLaunchRequest, ProbeReport};
use stead_protocol::harness::{ModelInfo, ModelListError, ModelListReason};
use stead_protocol::request::{ErrorCode, Outcome, RequestError, ResponseBody};
use stead_protocol::thread_log::ThreadId;

use crate::connections::Clock;
use crate::database::Database;
use crate::database::model_lists::{self as db_model_lists, StoredModelList};
use crate::database::threads as db_threads;
use crate::harnesses::adapter::HarnessAdapter;
use crate::harnesses::direct_command;
use crate::profile::{HarnessProfile, ProfileError, ProfileSource, Profiles};
use crate::projects::git::{self, CancellableError};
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
    /// Per-profile lock serializing concurrent reads for the same profile while letting different
    /// profiles probe in parallel.
    locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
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
            locks: Mutex::new(HashMap::new()),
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

        let lock = self.profile_lock(&profile.slug);
        let _guard = lock.lock().unwrap_or_else(PoisonError::into_inner);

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

    fn profile_lock(&self, slug: &str) -> Arc<Mutex<()>> {
        let mut locks = self.locks.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(
            locks
                .entry(slug.to_owned())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    /// Generic ACP profiles never open a session just to list models; return whatever the last
    /// live session reported, or `no_session_yet` before any session has opened.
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

        if let Some(error) = availability_error(profiles, profile) {
            let (base_models, default_model, read_at) = cached_fields(cached.as_ref());
            let models = apply_profile_settings(base_models, profile, thread_model);
            return Ok(Outcome::Result(ResponseBody::ModelList {
                profile: profile.slug.clone(),
                models,
                default_model,
                read_at,
                error: Some(Box::new(error)),
            }));
        }

        if let Some(row) = cached
            && let Some(read_at) = row.read_at
        {
            let base = row.models.as_deref().unwrap_or(&[]);
            let models = apply_profile_settings(base, profile, thread_model);
            return Ok(Outcome::Result(ResponseBody::ModelList {
                profile: profile.slug.clone(),
                models,
                default_model: row.default_model,
                read_at: Some(read_at),
                error: None,
            }));
        }

        let models = apply_profile_settings(&[], profile, thread_model);
        Ok(Outcome::Result(ResponseBody::ModelList {
            profile: profile.slug.clone(),
            models,
            default_model: None,
            read_at: None,
            error: Some(Box::new(ModelListError {
                reason: ModelListReason::NoSessionYet,
                message: format!(
                    "no session has opened for `{}` yet; start a Thread to read its models",
                    profile.slug
                ),
            })),
        }))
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
        let cached = self
            .database
            .read(|conn| db_model_lists::get(conn, &profile.slug))?
            .filter(|row| row.harness == profile.harness.id);

        if !profile.settings.enabled {
            let error = ModelListError {
                reason: ModelListReason::ProfileUnavailable,
                message: ProfileError::TurnedOff(profile.slug.clone()).to_string(),
            };
            return self.record_and_return_failure(profile, cached.as_ref(), thread_model, error);
        }

        let launch = match profiles.resolve(profile) {
            Ok(launch) => launch,
            Err(profile_error) => {
                let error = ModelListError {
                    reason: ModelListReason::ProfileUnavailable,
                    message: profile_error.to_string(),
                };
                return self.record_and_return_failure(
                    profile,
                    cached.as_ref(),
                    thread_model,
                    error,
                );
            }
        };

        let fingerprint = probe_fingerprint(profile, &launch);
        let deadline = Instant::now() + self.timeout;
        let cwd = profiles.user_home();
        let adapter = HarnessAdapter::without_session(profile.harness);

        let current_version =
            match self.probe_version(&adapter, profile, &launch, &cwd, deadline, is_stopping) {
                VersionCheckResult::Version(version) => version,
                VersionCheckResult::TimedOut => {
                    let error = timed_out_error();
                    return self.record_and_return_failure(
                        profile,
                        cached.as_ref(),
                        thread_model,
                        error,
                    );
                }
                VersionCheckResult::Stopping => {
                    let (base_models, default_model, read_at) = cached_fields(cached.as_ref());
                    let models = apply_profile_settings(base_models, profile, thread_model);
                    return Ok(Outcome::Result(ResponseBody::ModelList {
                        profile: profile.slug.clone(),
                        models,
                        default_model,
                        read_at,
                        error: Some(Box::new(stopping_error())),
                    }));
                }
            };

        let cache_fresh = !refresh
            && cached.as_ref().is_some_and(|row| {
                row.read_at.is_some()
                    && !row.invalidated
                    && row.fingerprint.as_deref() == Some(fingerprint.as_str())
                    && row.harness_version == current_version
            });
        if cache_fresh && let Some(row) = cached {
            let base = row.models.as_deref().unwrap_or(&[]);
            let models = apply_profile_settings(base, profile, thread_model);
            return Ok(Outcome::Result(ResponseBody::ModelList {
                profile: profile.slug.clone(),
                models,
                default_model: row.default_model,
                read_at: row.read_at,
                error: None,
            }));
        }

        match self.probe_models(&adapter, profile, &launch, &cwd, deadline, is_stopping) {
            Ok((harness_models, default_model)) => {
                let read_at = (self.clock)();
                let slug = profile.slug.clone();
                let harness_id = profile.harness.id.to_owned();
                let stored_models = harness_models.clone();
                let stored_default = default_model.clone();
                let stored_fp = fingerprint.clone();
                let stored_ver = current_version.clone();
                self.database.write(move |tx| {
                    db_model_lists::record_success(
                        tx,
                        &slug,
                        &harness_id,
                        Some(&stored_fp),
                        stored_ver.as_deref(),
                        &stored_models,
                        stored_default.as_deref(),
                        read_at,
                    )
                })?;
                tracing::debug!(
                    profile = %profile.slug,
                    harness = profile.harness.id,
                    count = harness_models.len(),
                    "read Harness model list"
                );
                let models = apply_profile_settings(&harness_models, profile, thread_model);
                Ok(Outcome::Result(ResponseBody::ModelList {
                    profile: profile.slug.clone(),
                    models,
                    default_model,
                    read_at: Some(read_at),
                    error: None,
                }))
            }
            Err(ProbeFailure::Stopping) => {
                let (base_models, default_model, read_at) = cached_fields(cached.as_ref());
                let models = apply_profile_settings(base_models, profile, thread_model);
                Ok(Outcome::Result(ResponseBody::ModelList {
                    profile: profile.slug.clone(),
                    models,
                    default_model,
                    read_at,
                    error: Some(Box::new(stopping_error())),
                }))
            }
            Err(ProbeFailure::Error(error)) => {
                tracing::warn!(
                    profile = %profile.slug,
                    harness = profile.harness.id,
                    reason = ?error.reason,
                    "failed to read Harness model list"
                );
                self.record_and_return_failure(profile, cached.as_ref(), thread_model, error)
            }
        }
    }

    fn record_and_return_failure(
        &self,
        profile: &HarnessProfile,
        cached: Option<&StoredModelList>,
        thread_model: Option<&str>,
        error: ModelListError,
    ) -> rusqlite::Result<Outcome> {
        let slug = profile.slug.clone();
        let harness_id = profile.harness.id.to_owned();
        let stored_error = error.clone();
        self.database.write(move |tx| {
            db_model_lists::record_failure(tx, &slug, &harness_id, &stored_error)
        })?;
        let (base_models, default_model, read_at) = cached_fields(cached);
        let models = apply_profile_settings(base_models, profile, thread_model);
        Ok(Outcome::Result(ResponseBody::ModelList {
            profile: profile.slug.clone(),
            models,
            default_model,
            read_at,
            error: Some(Box::new(error)),
        }))
    }

    fn probe_version(
        &self,
        adapter: &HarnessAdapter,
        profile: &HarnessProfile,
        launch: &LaunchProfile,
        cwd: &Path,
        deadline: Instant,
        is_stopping: &dyn Fn() -> bool,
    ) -> VersionCheckResult {
        let mut version_profile = launch.clone();
        version_profile
            .extra_args
            .clone_from(&profile.settings.args);
        let home_dir = version_profile.home_dir.clone();
        let request = ProbeLaunchRequest {
            cwd: cwd.to_path_buf(),
            probe: ProbeKind::Version,
            profile: version_profile,
        };
        let Ok(spec) = adapter.probe_launch_spec(&request) else {
            return VersionCheckResult::Version(None);
        };
        let Ok(command) = direct_command(&spec, home_dir.as_deref(), &self.profiles.variables)
        else {
            return VersionCheckResult::Version(None);
        };
        match git::output_cancellable_with_stdin(
            command,
            None,
            Some(deadline),
            true,
            false,
            Some(MAX_PROBE_STDOUT_BYTES),
            Some(&self.upgrader),
            is_stopping,
        ) {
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
        profile: &HarnessProfile,
        launch: &LaunchProfile,
        cwd: &Path,
        deadline: Instant,
        is_stopping: &dyn Fn() -> bool,
    ) -> Result<(Vec<HarnessModel>, Option<String>), ProbeFailure> {
        let mut models_profile = launch.clone();
        models_profile.extra_args.clone_from(&profile.settings.args);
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
        let command = direct_command(&spec, home_dir.as_deref(), &self.profiles.variables)
            .map_err(|_| {
                ProbeFailure::Error(ModelListError {
                    reason: ModelListReason::ReadFailed,
                    message: "cannot prepare the Harness environment to read models".to_owned(),
                })
            })?;
        let stdin_bytes = adapter.probe_stdin(ProbeKind::Models);
        let stdin = (!stdin_bytes.is_empty()).then_some(stdin_bytes);
        let output = git::output_cancellable_with_stdin(
            command,
            stdin,
            Some(deadline),
            true,
            false,
            Some(MAX_PROBE_STDOUT_BYTES),
            Some(&self.upgrader),
            is_stopping,
        )
        .map_err(|error| match error {
            CancellableError::TimedOut => ProbeFailure::Error(timed_out_error()),
            CancellableError::Stopping => ProbeFailure::Stopping,
            CancellableError::Io(_) => ProbeFailure::Error(ModelListError {
                reason: ModelListReason::ReadFailed,
                message: "cannot launch the Harness to read its models".to_owned(),
            }),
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

fn availability_error(profiles: &Profiles, profile: &HarnessProfile) -> Option<ModelListError> {
    if !profile.settings.enabled {
        return Some(ModelListError {
            reason: ModelListReason::ProfileUnavailable,
            message: ProfileError::TurnedOff(profile.slug.clone()).to_string(),
        });
    }
    if let Err(error) = profiles.resolve(profile) {
        return Some(ModelListError {
            reason: ModelListReason::ProfileUnavailable,
            message: error.to_string(),
        });
    }
    None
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
        _ => (&[], None, None),
    }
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
