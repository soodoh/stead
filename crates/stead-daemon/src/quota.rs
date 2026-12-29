//! Multi-source quota collection and staleness tracking.
//!
//! Collects quota from:
//! - Harness reports (`usage_limit` and `rate_limits`, ingested by [`crate::harnesses`]);
//! - periodic `agy usage --output-format json` probes while any `agy` profile is enabled;
//! - configured `[usage.sources.<id>]` HTTP endpoints with secret-resolved headers.
//!
//! Every reading is stored in `quota_readings` and aggregated into one `quota` Environment index
//! record per billing account. Failed polls leave prior readings untouched so they age into
//! `stale: true` after `2 * interval`.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::Deserialize;
use stead_harness::LaunchError;
use stead_harness::launch::{ProbeKind, ProbeLaunchRequest, ProbeReport};
use stead_protocol::Timestamp;
use stead_protocol::quota::{QuotaSource, QuotaWindow};
use ureq::Agent;

use crate::connections::Clock;
use crate::database::Database;
use crate::database::quota::{self as db_quota, QuotaReading};
use crate::harnesses::adapter::HarnessAdapter;
use crate::harnesses::write_home_files;
use crate::profile::{HarnessProfile, ProfileSource, Profiles};
use crate::projects::git;
use crate::settings::sections::{SecretValue, Usage, UsageSource};
use crate::upgrade::Upgrader;
use crate::usage_limits::after;

/// Default interval between periodic `agy usage` probes while an `agy` profile is enabled.
pub const DEFAULT_AGY_USAGE_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// How long one `agy usage` probe may run.
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// How long one HTTP quota request may take.
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);

/// Maximum HTTP quota response body size (1 MiB).
const MAX_HTTP_BODY_BYTES: u64 = 1024 * 1024;

/// How often the monitor re-reads Steady's clock while any poll or staleness deadline is pending.
const TICK: Duration = Duration::from_millis(50);

/// Tells the [`Monitor`] that stored quota readings or settings changed.
#[derive(Clone)]
pub struct Notifier(Sender<()>);

impl Notifier {
    /// Wakes the monitor so it re-checks staleness and sources. Never blocks.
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

/// Dependencies of the quota [`Monitor`].
pub struct Context {
    /// Steady's database.
    pub database: Arc<Database>,
    /// Tells the time.
    pub clock: Clock,
    /// Settings, secrets and Harness profiles.
    pub profiles: ProfileSource,
    /// Held off while spawning an `agy usage` probe.
    pub upgrader: Arc<Upgrader>,
    /// How often to run `agy usage` while an `agy` profile is enabled.
    pub agy_usage_interval: Duration,
}

/// Background thread that polls `agy usage`, polls `[usage.sources.<id>]` HTTP sources, and
/// updates `stale` / `profiles` on published `quota` Environment index records.
pub struct Monitor {
    wake: Sender<()>,
    is_stopping: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Monitor {
    /// Starts the quota monitor.
    pub fn start(
        context: Context,
        notifier: &Notifier,
        notifications: Notifications,
    ) -> io::Result<Self> {
        let is_stopping = Arc::new(AtomicBool::new(false));
        let settings_dirty = Arc::new(AtomicBool::new(true));
        let wake_on_settings = notifier.0.clone();
        let dirty_on_settings = Arc::clone(&settings_dirty);
        context.profiles.settings.subscribe(move |_| {
            dirty_on_settings.store(true, Ordering::SeqCst);
            let _ = wake_on_settings.send(());
        });
        let agent = Agent::config_builder()
            .timeout_global(Some(HTTP_TIMEOUT))
            .http_status_as_error(false)
            // Refuse redirects so custom secret headers (e.g. X-Api-Key) can never be forwarded
            // to another host or downgraded to plaintext HTTP.
            .max_redirects(0)
            .user_agent("steady")
            .build()
            .into();
        let mut state = State {
            context,
            agent,
            is_stopping: Arc::clone(&is_stopping),
            settings_dirty,
            agy_polled: BTreeMap::new(),
            http_polled: BTreeMap::new(),
        };
        let thread = thread::Builder::new()
            .name("steady-quota".to_owned())
            .spawn(move || state.run(&notifications.0))?;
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

#[derive(Clone, PartialEq, Eq)]
struct AgyPollKey {
    slug: String,
    fingerprint: String,
    interval: Duration,
}

#[derive(Clone, PartialEq, Eq)]
struct HttpPollKey {
    url: String,
    headers: BTreeMap<String, SecretValue>,
    interval: Duration,
}

struct State {
    context: Context,
    agent: Agent,
    is_stopping: Arc<AtomicBool>,
    settings_dirty: Arc<AtomicBool>,
    agy_polled: BTreeMap<String, (AgyPollKey, Timestamp)>,
    http_polled: BTreeMap<String, (HttpPollKey, Timestamp)>,
}

impl State {
    fn run(&mut self, inbox: &Receiver<()>) {
        loop {
            if self.is_stopping.load(Ordering::SeqCst) {
                return;
            }
            let next_wake = self.step();
            loop {
                if self.is_stopping.load(Ordering::SeqCst) {
                    return;
                }
                let wait = match next_wake {
                    Some(_) => inbox.recv_timeout(TICK),
                    None => match inbox.recv() {
                        Ok(()) => Ok(()),
                        Err(_) => Err(RecvTimeoutError::Disconnected),
                    },
                };
                match wait {
                    Ok(()) => break,
                    Err(RecvTimeoutError::Disconnected) => return,
                    Err(RecvTimeoutError::Timeout) => {}
                }
                let now = (self.context.clock)();
                if next_wake.is_some_and(|due| due <= now)
                    || self.settings_dirty.load(Ordering::SeqCst)
                {
                    break;
                }
            }
            while inbox.try_recv().is_ok() {}
        }
    }

    fn step(&mut self) -> Option<Timestamp> {
        // Clear the dirty flag before snapshotting settings so a concurrent reload is never lost.
        let settings_dirty = self.settings_dirty.swap(false, Ordering::SeqCst);
        let profiles = self.context.profiles.current();
        let usage = profiles.settings().get::<Usage>().clone();
        let agy_targets = enabled_agy_targets(&profiles);
        let active_agy_accounts: BTreeSet<String> = agy_targets.keys().cloned().collect();
        let active_http_ids: BTreeSet<String> = usage.sources.keys().cloned().collect();

        self.agy_polled
            .retain(|account, _| active_agy_accounts.contains(account));
        self.http_polled
            .retain(|source_id, _| active_http_ids.contains(source_id));

        if settings_dirty {
            let now = (self.context.clock)();
            let current_profiles = self.context.profiles.current();
            let agy_accounts = active_agy_accounts.clone();
            let http_ids = active_http_ids.clone();
            if let Err(error) = self.context.database.write(move |tx| {
                db_quota::prune_agy_accounts(tx, &agy_accounts, &current_profiles, now)?;
                db_quota::prune_http_sources(tx, &http_ids, &current_profiles, now)?;
                db_quota::publish_all(tx, &current_profiles, now)
            }) {
                tracing::error!(%error, "cannot prune or refresh quota records");
            }
        }

        let agy_interval = self.context.agy_usage_interval.max(Duration::from_secs(1));
        for (account, candidates) in &agy_targets {
            if self.is_stopping.load(Ordering::SeqCst) {
                return None;
            }
            let Some(chosen) = choose_agy_profile(&profiles, candidates) else {
                continue;
            };
            let key = AgyPollKey {
                slug: chosen.slug.clone(),
                fingerprint: chosen.fingerprint(),
                interval: agy_interval,
            };
            let now = (self.context.clock)();
            let due = self.agy_polled.get(account).is_none_or(|(prev_key, last)| {
                *prev_key != key || now < *last || after(*last, agy_interval) <= now
            });
            if due {
                let completed_at = self.poll_agy_account(account, &chosen, agy_interval);
                self.agy_polled.insert(account.clone(), (key, completed_at));
            }
        }

        for (source_id, source) in &usage.sources {
            if self.is_stopping.load(Ordering::SeqCst) {
                return None;
            }
            let interval = source.interval.0.max(Duration::from_secs(1));
            let key = HttpPollKey {
                url: source.url.clone(),
                headers: source.headers.clone(),
                interval,
            };
            let now = (self.context.clock)();
            let due = self
                .http_polled
                .get(source_id)
                .is_none_or(|(prev_key, last)| {
                    *prev_key != key || now < *last || after(*last, interval) <= now
                });
            if due {
                let completed_at = self.poll_http_source(source_id, source, interval);
                self.http_polled
                    .insert(source_id.clone(), (key, completed_at));
            }
        }

        if self.is_stopping.load(Ordering::SeqCst) {
            return None;
        }

        let now = (self.context.clock)();
        let current_profiles = self.context.profiles.current();
        let needs_refresh = self
            .context
            .database
            .read(|connection| db_quota::index_needs_refresh(connection, &current_profiles, now))
            .unwrap_or_else(|error| {
                tracing::error!(%error, "cannot check quota staleness");
                false
            });
        if needs_refresh {
            let current_profiles = self.context.profiles.current();
            if let Err(error) = self
                .context
                .database
                .write(move |tx| db_quota::publish_all(tx, &current_profiles, now))
            {
                tracing::error!(%error, "cannot refresh stale quota records");
            }
        }

        let mut next: Option<Timestamp> = self
            .context
            .database
            .read(|connection| db_quota::next_stale_at(connection, now))
            .unwrap_or(None);
        for (key, last) in self.agy_polled.values() {
            let due = after(*last, key.interval);
            next = Some(next.map_or(due, |cur| cur.min(due)));
        }
        for (key, last) in self.http_polled.values() {
            let due = after(*last, key.interval);
            next = Some(next.map_or(due, |cur| cur.min(due)));
        }
        next
    }

    fn poll_agy_account(
        &self,
        account: &str,
        profile: &HarnessProfile,
        interval: Duration,
    ) -> Timestamp {
        let profiles = self.context.profiles.current();
        let mut launch = match profiles.resolve(profile) {
            Ok(launch) => launch,
            Err(error) => {
                tracing::debug!(
                    profile = %profile.slug,
                    %error,
                    "cannot resolve agy profile for usage probe"
                );
                return (self.context.clock)();
            }
        };
        launch.extra_args.clear();
        let home_dir: Option<PathBuf> = launch.home_dir.clone();
        let adapter = HarnessAdapter::without_session(profile.harness);
        let request = ProbeLaunchRequest {
            cwd: profiles.user_home(),
            probe: ProbeKind::Usage,
            profile: launch,
        };
        let spec = match adapter.probe_launch_spec(&request) {
            Ok(spec) => spec,
            Err(LaunchError::Unsupported(reason)) => {
                tracing::debug!(
                    profile = %profile.slug,
                    %reason,
                    "agy usage probe unsupported for profile"
                );
                let completed_at = (self.context.clock)();
                let account = account.to_owned();
                let current_profiles = self.context.profiles.current();
                if let Err(error) = self.context.database.write(move |tx| {
                    db_quota::delete_reading(
                        tx,
                        &account,
                        &QuotaSource::AgyUsage,
                        &current_profiles,
                        completed_at,
                    )
                }) {
                    tracing::error!(%error, "cannot clear unsupported agy usage quota");
                }
                return completed_at;
            }
            Err(error) => {
                tracing::warn!(
                    profile = %profile.slug,
                    %error,
                    "cannot prepare agy usage probe"
                );
                return (self.context.clock)();
            }
        };
        if !spec.home_files.is_empty() {
            let Some(dir) = home_dir.as_deref() else {
                tracing::warn!(
                    profile = %profile.slug,
                    "agy usage probe requested home_files without a home_dir"
                );
                return (self.context.clock)();
            };
            if let Err(error) = write_home_files(dir, &spec.home_files) {
                tracing::warn!(
                    profile = %profile.slug,
                    %error,
                    "cannot write agy home files before usage probe"
                );
                return (self.context.clock)();
            }
        }
        let mut command = Command::new(&spec.binary);
        command
            .args(&spec.args)
            .current_dir(&spec.cwd)
            .stdin(Stdio::null());
        for name in crate::MULTIPLEXER_ENV_VARS {
            command.env_remove(name);
        }
        for name in ["HOME", "PATH"] {
            if let Some(value) =
                (self.context.profiles.variables)(name).filter(|value| !value.is_empty())
            {
                command.env(name, value);
            }
        }
        command.envs(&spec.env);
        let stdout = match git::run_cancellable(
            command,
            &spec.binary.display().to_string(),
            Some(Instant::now() + PROBE_TIMEOUT),
            true,
            Some(&self.context.upgrader),
            &|| self.is_stopping.load(Ordering::SeqCst),
        ) {
            Ok(stdout) => stdout,
            Err(error) => {
                if !self.is_stopping.load(Ordering::SeqCst) {
                    tracing::warn!(profile = %profile.slug, %error, "agy usage probe failed");
                }
                return (self.context.clock)();
            }
        };
        let windows = match adapter.parse_probe(ProbeKind::Usage, &stdout) {
            Ok(ProbeReport::Usage { windows }) => windows
                .into_iter()
                .map(db_quota::window_from_harness)
                .collect(),
            Ok(other) => {
                tracing::warn!(
                    profile = %profile.slug,
                    report = ?other,
                    "agy usage probe returned unexpected report"
                );
                return (self.context.clock)();
            }
            Err(error) => {
                tracing::warn!(
                    profile = %profile.slug,
                    %error,
                    "cannot parse agy usage probe output"
                );
                return (self.context.clock)();
            }
        };
        if self.is_stopping.load(Ordering::SeqCst) {
            return (self.context.clock)();
        }
        let completed_at = (self.context.clock)();
        let stale_after_secs = interval.as_secs().max(1).saturating_mul(2);
        let reading = QuotaReading {
            account: account.to_owned(),
            source: QuotaSource::AgyUsage,
            windows,
            updated_at: completed_at,
            stale_after_secs,
        };
        let current_profiles = self.context.profiles.current();
        if let Err(error) = self.context.database.write(move |tx| {
            db_quota::replace_reading(tx, &reading, &current_profiles, completed_at)
        }) {
            tracing::error!(%error, account, "cannot record agy usage quota");
        }
        completed_at
    }

    fn poll_http_source(
        &self,
        source_id: &str,
        source: &UsageSource,
        interval: Duration,
    ) -> Timestamp {
        let secrets = self.context.profiles.files.secrets();
        let mut resolved_headers = Vec::with_capacity(source.headers.len());
        for (name, value) in &source.headers {
            match secrets.resolve(value) {
                Ok(resolved) => resolved_headers.push((name.as_str(), resolved)),
                Err(error) => {
                    tracing::warn!(
                        source = source_id,
                        header = %name,
                        %error,
                        "cannot resolve usage HTTP source header"
                    );
                    return (self.context.clock)();
                }
            }
        }
        let mut request = self.agent.get(&source.url);
        for (name, value) in &resolved_headers {
            request = request.header(*name, value.as_str());
        }
        let response = match request.call() {
            Ok(response) => response,
            Err(error) => {
                if !self.is_stopping.load(Ordering::SeqCst) {
                    tracing::warn!(
                        source = source_id,
                        url = %source.url,
                        %error,
                        "usage HTTP source request failed"
                    );
                }
                return (self.context.clock)();
            }
        };
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            tracing::warn!(
                source = source_id,
                url = %source.url,
                status,
                "usage HTTP source returned non-2xx status"
            );
            return (self.context.clock)();
        }
        let mut body = Vec::new();
        let read_result = response
            .into_body()
            .into_reader()
            .take(MAX_HTTP_BODY_BYTES + 1)
            .read_to_end(&mut body);
        if let Err(error) = read_result {
            tracing::warn!(source = source_id, %error, "cannot read usage HTTP source body");
            return (self.context.clock)();
        }
        if body.len() as u64 > MAX_HTTP_BODY_BYTES {
            tracing::warn!(
                source = source_id,
                "usage HTTP source body exceeded 1 MiB limit"
            );
            return (self.context.clock)();
        }
        let accounts = match parse_http_payload(&body) {
            Ok(accounts) => accounts,
            Err(error) => {
                tracing::warn!(source = source_id, %error, "invalid usage HTTP source payload");
                return (self.context.clock)();
            }
        };
        if self.is_stopping.load(Ordering::SeqCst) {
            return (self.context.clock)();
        }
        let completed_at = (self.context.clock)();
        let stale_after_secs = interval.as_secs().max(1).saturating_mul(2);
        let source_id = source_id.to_owned();
        let current_profiles = self.context.profiles.current();
        if let Err(error) = self.context.database.write(move |tx| {
            db_quota::replace_http_source(
                tx,
                &source_id,
                accounts,
                completed_at,
                stale_after_secs,
                &current_profiles,
                completed_at,
            )
        }) {
            tracing::error!(%error, "cannot record HTTP source quota");
        }
        completed_at
    }
}

/// Enabled `agy` profiles grouped by billing account.
fn enabled_agy_targets(profiles: &Profiles) -> BTreeMap<String, Vec<HarnessProfile>> {
    let mut by_account: BTreeMap<String, Vec<HarnessProfile>> = BTreeMap::new();
    for profile in profiles.all() {
        if profile.harness.id != "agy" || !profiles.is_active(&profile) {
            continue;
        }
        let account = profiles.billing_account(&profile);
        by_account.entry(account).or_default().push(profile);
    }
    by_account
}

/// Picks the first enabled `agy` profile for an account that can produce a usage probe, falling
/// back to the first candidate if none can (so unsupported/missing profiles are logged once per
/// interval rather than skipped silently).
fn choose_agy_profile(
    profiles: &Profiles,
    candidates: &[HarnessProfile],
) -> Option<HarnessProfile> {
    for candidate in candidates {
        if let Ok(mut launch) = profiles.resolve(candidate) {
            launch.extra_args.clear();
            let request = ProbeLaunchRequest {
                cwd: profiles.user_home(),
                probe: ProbeKind::Usage,
                profile: launch,
            };
            if HarnessAdapter::without_session(candidate.harness)
                .probe_launch_spec(&request)
                .is_ok()
            {
                return Some(candidate.clone());
            }
        }
    }
    candidates.first().cloned()
}

#[derive(Deserialize)]
struct HttpQuotaPayload {
    version: u32,
    accounts: Vec<HttpAccount>,
}

#[derive(Deserialize)]
struct HttpAccount {
    id: String,
    windows: Vec<HttpWindow>,
}

#[derive(Deserialize)]
struct HttpWindow {
    name: String,
    used: f64,
    limit: f64,
    #[serde(default)]
    resets_at: Option<String>,
}

fn parse_http_payload(bytes: &[u8]) -> Result<Vec<(String, Vec<QuotaWindow>)>, String> {
    let payload: HttpQuotaPayload =
        serde_json::from_slice(bytes).map_err(|err| format!("invalid JSON: {err}"))?;
    if payload.version != 1 {
        return Err(format!("unsupported version {}", payload.version));
    }
    let mut seen_accounts = BTreeSet::new();
    let mut accounts = Vec::with_capacity(payload.accounts.len());
    for account in payload.accounts {
        let id = account.id.trim().to_owned();
        if id.is_empty() {
            return Err("account id must not be empty".to_owned());
        }
        if !seen_accounts.insert(id.clone()) {
            return Err(format!("duplicate account id `{id}`"));
        }
        let mut windows = Vec::with_capacity(account.windows.len());
        for window in account.windows {
            let name = window.name.trim().to_owned();
            if name.is_empty() {
                return Err(format!("account `{id}` has a window with an empty name"));
            }
            if !window.used.is_finite() || window.used < 0.0 {
                return Err(format!(
                    "account `{id}` window `{name}` has invalid `used` value"
                ));
            }
            if !window.limit.is_finite() || window.limit <= 0.0 {
                return Err(format!(
                    "account `{id}` window `{name}` has invalid `limit` value"
                ));
            }
            let resets_at = match window.resets_at.as_deref() {
                Some(raw) => {
                    let parsed = stead_harness::time::Timestamp::from_rfc3339(raw)
                        .and_then(|ts| Timestamp::from_unix_millis(ts.unix_millis()))
                        .ok_or_else(|| {
                            format!(
                                "account `{id}` window `{name}` has invalid `resets_at` timestamp `{raw}`"
                            )
                        })?;
                    Some(parsed)
                }
                None => None,
            };
            windows.push(QuotaWindow {
                name,
                used: window.used,
                limit: window.limit,
                resets_at,
            });
        }
        accounts.push((id, windows));
    }
    Ok(accounts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_v1_http_quota_payload() {
        let json = br#"{
            "version": 1,
            "accounts": [
                {
                    "id": "work-claude",
                    "windows": [
                        {
                            "name": "5h",
                            "used": 42.5,
                            "limit": 100.0,
                            "resets_at": "2026-12-28T18:00:00Z"
                        },
                        {
                            "name": "monthly_usd",
                            "used": 18.25,
                            "limit": 200.0
                        }
                    ]
                }
            ]
        }"#;
        let parsed = parse_http_payload(json).expect("valid payload");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].0, "work-claude");
        assert_eq!(parsed[0].1.len(), 2);
        assert_eq!(parsed[0].1[0].name, "5h");
        assert_eq!(parsed[0].1[0].used, 42.5);
        assert_eq!(parsed[0].1[0].limit, 100.0);
        assert!(parsed[0].1[0].resets_at.is_some());
        assert_eq!(parsed[0].1[1].resets_at, None);
    }

    #[test]
    fn rejects_invalid_http_quota_payloads() {
        for bad in [
            r#"{"version": 2, "accounts": []}"#,
            r#"{"version": 1, "accounts": [{"id": "", "windows": []}]}"#,
            r#"{"version": 1, "accounts": [{"id": "a", "windows": [{"name": "5h", "used": -1, "limit": 100}]}]}"#,
            r#"{"version": 1, "accounts": [{"id": "a", "windows": [{"name": "5h", "used": 10, "limit": 0}]}]}"#,
            r#"{"version": 1, "accounts": [{"id": "a", "windows": [{"name": "5h", "used": 10, "limit": 100, "resets_at": "not-a-date"}]}]}"#,
            r#"{"version": 1, "accounts": [{"id": "dup", "windows": []}, {"id": "dup", "windows": []}]}"#,
        ] {
            assert!(parse_http_payload(bad.as_bytes()).is_err(), "{bad}");
        }
    }

    fn ts(secs: i64) -> Timestamp {
        Timestamp::from_unix_millis(secs * 1_000).unwrap()
    }

    fn make_state(
        dir: &std::path::Path,
        settings_toml: &str,
        clock_secs: Arc<std::sync::atomic::AtomicI64>,
        agy_usage_interval: Duration,
        extra_path: Option<PathBuf>,
    ) -> (State, crate::settings::watch::Watcher) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("steady.toml"), settings_toml).unwrap();
        let files = Arc::new(crate::settings::files::SettingsFiles::new(
            dir.join("steady.toml"),
            dir.join("secrets.json"),
            crate::settings::registry(),
        ));
        let watcher = crate::settings::watch::Watcher::start(Arc::clone(&files), |_| ()).unwrap();
        let home_str = dir.join("user").display().to_string();
        std::fs::create_dir_all(dir.join("user")).unwrap();
        let path_str = extra_path
            .map(|p| format!("{}:/bin:/usr/bin", p.display()))
            .unwrap_or_else(|| "/bin:/usr/bin".to_owned());
        let profiles = ProfileSource {
            settings: watcher.settings().clone(),
            files,
            variables: Arc::new(move |name| match name {
                "HOME" => Some(home_str.clone().into()),
                "PATH" => Some(path_str.clone().into()),
                _ => None,
            }),
        };
        let initial_now = ts(clock_secs.load(Ordering::SeqCst));
        let database = Arc::new(
            Database::open(
                &dir.join("steady.db"),
                &dir.join("progress"),
                crate::database::MIGRATIONS,
                initial_now,
                |_| (),
            )
            .unwrap(),
        );
        let lock = crate::lock::InstanceLock::acquire(&dir.join("lock")).unwrap();
        let upgrader = Arc::new(Upgrader::new(lock));
        let clock: Clock = Arc::new(move || ts(clock_secs.load(Ordering::SeqCst)));
        let agent = Agent::config_builder()
            .timeout_global(Some(HTTP_TIMEOUT))
            .http_status_as_error(false)
            .max_redirects(0)
            .user_agent("steady")
            .build()
            .into();
        let state = State {
            context: Context {
                database,
                clock,
                profiles,
                upgrader,
                agy_usage_interval,
            },
            agent,
            is_stopping: Arc::new(AtomicBool::new(false)),
            settings_dirty: Arc::new(AtomicBool::new(false)),
            agy_polled: BTreeMap::new(),
            http_polled: BTreeMap::new(),
        };
        (state, watcher)
    }

    fn seed_expiring_harness_reading(state: &State, account: &str, expires_at_secs: i64) {
        let updated_at = ts(expires_at_secs - db_quota::HARNESS_STALE_AFTER_SECS as i64);
        let reading = QuotaReading {
            account: account.to_owned(),
            source: QuotaSource::Harness {
                harness: "claude".to_owned(),
            },
            windows: vec![QuotaWindow {
                name: "five_hour".to_owned(),
                used: 30.0,
                limit: 100.0,
                resets_at: None,
            }],
            updated_at,
            stale_after_secs: db_quota::HARNESS_STALE_AFTER_SECS,
        };
        let profiles = state.context.profiles.current();
        state
            .context
            .database
            .write(move |tx| db_quota::replace_reading(tx, &reading, &profiles, updated_at))
            .unwrap();
    }

    fn quota_changes_since(
        db: &Database,
        account: &str,
        after_seq: i64,
    ) -> Vec<(i64, Timestamp, Option<stead_protocol::quota::QuotaRecord>)> {
        let account = account.to_owned();
        db.read(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT seq, recorded_at, value FROM index_changes
                 WHERE kind = ?1 AND key = ?2 AND seq > ?3
                 ORDER BY seq ASC",
            )?;
            let rows = stmt
                .query_map(
                    rusqlite::params![stead_protocol::quota::QUOTA_RECORD_KIND, account, after_seq],
                    |row| {
                        let seq: i64 = row.get(0)?;
                        let recorded_at =
                            Timestamp::from_unix_millis(row.get::<_, i64>(1)?).unwrap();
                        let value: Option<String> = row.get(2)?;
                        let record = value.map(|raw| serde_json::from_str(&raw).unwrap());
                        Ok((seq, recorded_at, record))
                    },
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .unwrap()
    }

    #[test]
    fn http_poll_stamps_completion_time_and_respects_cooldown_on_failure() {
        use std::io::Write;
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicI64, AtomicUsize};

        let dir = std::env::temp_dir().join(format!(
            "stead-quota-http-completion-{}",
            crate::random::uuid().unwrap()
        ));
        let t0: i64 = 1_700_000_000;
        let clock_secs = Arc::new(AtomicI64::new(t0));
        let hits = Arc::new(AtomicUsize::new(0));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let clock_srv = Arc::clone(&clock_secs);
        let hits_srv = Arc::clone(&hits);
        let server = thread::spawn(move || {
            for request_num in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                hits_srv.fetch_add(1, Ordering::SeqCst);
                if request_num == 0 {
                    // Slow 200 OK: clock advances 11s (> 2 * 5s interval, past sibling expiry +2s).
                    clock_srv.fetch_add(11, Ordering::SeqCst);
                    let body = r#"{"version":1,"accounts":[{"id":"acct-slow","windows":[{"name":"monthly_usd","used":12.0,"limit":100.0}]}]}"#;
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(reply.as_bytes());
                } else {
                    // Slow error/timeout: clock advances 15s (> 5s interval) before failing.
                    clock_srv.fetch_add(15, Ordering::SeqCst);
                    let reply = "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = stream.write_all(reply.as_bytes());
                }
                let _ = stream.flush();
            }
        });

        let toml = format!(
            r#"
[profiles.agy]
enabled = false

[usage.sources.slow]
url = "http://{addr}/quota"
interval = "5s"
"#
        );
        let (mut state, _watcher) = make_state(
            &dir,
            &toml,
            Arc::clone(&clock_secs),
            Duration::from_secs(300),
            None,
        );
        // Sibling Harness reading expires at T0 + 2s (before the slow HTTP poll finishes at T0 + 11s).
        seed_expiring_harness_reading(&state, "acct-slow", t0 + 2);
        let seq_before: i64 = state
            .context
            .database
            .read(|c| {
                c.query_row("SELECT COALESCE(MAX(seq), 0) FROM index_changes", [], |r| {
                    r.get(0)
                })
            })
            .unwrap();

        let next_wake = state.step();
        // Poll completed at T0 + 11s: updated_at, publish now, and http_polled all use T0 + 11s.
        assert_eq!(state.http_polled["slow"].1, ts(t0 + 11));
        assert_eq!(next_wake, Some(ts(t0 + 16)));
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        let changes = quota_changes_since(&state.context.database, "acct-slow", seq_before);
        assert_eq!(
            changes.len(),
            1,
            "must publish once at completion time with no backwards T0 publish: {changes:?}"
        );
        assert_eq!(changes[0].1, ts(t0 + 11));
        let record = changes[0].2.as_ref().expect("quota record");
        assert!(
            !record.stale,
            "fresh slow poll must not immediately go stale"
        );
        assert_eq!(record.updated_at, ts(t0 + 11));
        assert_eq!(record.windows.len(), 1);
        assert_eq!(
            record.windows[0].name, "monthly_usd",
            "expired sibling Harness window must not be resurrected at T0"
        );

        // Advance to T0 + 16s (due), run slow failure that takes 15s (completes at T0 + 31s).
        clock_secs.store(t0 + 16, Ordering::SeqCst);
        let next_after_fail = state.step();
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert_eq!(
            state.http_polled["slow"].1,
            ts(t0 + 31),
            "failed slow poll must anchor next interval at completion time"
        );
        // Next poll is T0 + 31s + 5s = T0 + 36s (reading already went stale at T0 + 21s).
        assert_eq!(next_after_fail, Some(ts(t0 + 36)));

        // Calling step() immediately again at T0 + 31s must respect cooldown (no zero-cooldown loop).
        let _ = state.step();
        assert_eq!(hits.load(Ordering::SeqCst), 2);

        server.join().unwrap();
        drop(_watcher);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn agy_poll_stamps_completion_time_and_respects_cooldown_on_failure() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::AtomicI64;

        let dir = std::env::temp_dir().join(format!(
            "stead-quota-agy-completion-{}",
            crate::random::uuid().unwrap()
        ));
        let bin_dir = dir.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let agy_home = dir.join("agy-home");
        let started_1 = dir.join("started-1");
        let release_1 = dir.join("release-1");
        let started_2 = dir.join("started-2");
        let release_2 = dir.join("release-2");
        let count_file = dir.join("count");

        let fake_agy = bin_dir.join("agy");
        let script = format!(
            r#"#!/bin/sh
PATH=/bin:/usr/bin
n=0
if [ -f '{count}' ]; then n=$(cat '{count}'); fi
n=$((n + 1))
printf '%s' "$n" > '{count}'
if [ "$n" = "1" ]; then
    : > '{s1}'
    while [ ! -f '{r1}' ]; do sleep 0.01; done
    printf '%s' '{{"status":"success","command":{{"status":"success","data":{{"groups":[{{"id":"gemini","name":"Gemini","buckets":[{{"id":"5h","window":"5h","remaining_fraction":0.75,"reset_time":"2026-12-28T20:00:00Z"}}]}}]}}}}}}'
    exit 0
else
    : > '{s2}'
    while [ ! -f '{r2}' ]; do sleep 0.01; done
    exit 1
fi
"#,
            count = count_file.display(),
            s1 = started_1.display(),
            r1 = release_1.display(),
            s2 = started_2.display(),
            r2 = release_2.display(),
        );
        std::fs::write(&fake_agy, script).unwrap();
        std::fs::set_permissions(&fake_agy, std::fs::Permissions::from_mode(0o755)).unwrap();

        let t0: i64 = 1_700_000_000;
        let clock_secs = Arc::new(AtomicI64::new(t0));
        let toml = format!(
            r#"
[profiles.agy]
enabled = false

[profiles.agy-slow]
harness = "agy"
home = "{}"
auth_method = "personal"
usage.account = "acct-agy-slow"
"#,
            agy_home.display()
        );
        let (mut state, _watcher) = make_state(
            &dir,
            &toml,
            Arc::clone(&clock_secs),
            Duration::from_secs(5),
            Some(bin_dir),
        );
        seed_expiring_harness_reading(&state, "acct-agy-slow", t0 + 2);
        let seq_before: i64 = state
            .context
            .database
            .read(|c| {
                c.query_row("SELECT COALESCE(MAX(seq), 0) FROM index_changes", [], |r| {
                    r.get(0)
                })
            })
            .unwrap();

        // Advance the fake clock by 11s while the first `agy usage` probe is running.
        let clock_bg = Arc::clone(&clock_secs);
        let s1 = started_1.clone();
        let r1 = release_1.clone();
        let advancer_1 = thread::spawn(move || {
            while !s1.exists() {
                thread::sleep(Duration::from_millis(5));
            }
            clock_bg.fetch_add(11, Ordering::SeqCst);
            std::fs::write(&r1, b"go").unwrap();
        });

        let next_wake = state.step();
        advancer_1.join().unwrap();

        assert_eq!(state.agy_polled["acct-agy-slow"].1, ts(t0 + 11));
        assert_eq!(next_wake, Some(ts(t0 + 16)));
        assert_eq!(std::fs::read_to_string(&count_file).unwrap(), "1");

        let changes = quota_changes_since(&state.context.database, "acct-agy-slow", seq_before);
        assert_eq!(
            changes.len(),
            1,
            "must publish once at completion time with no backwards T0 publish: {changes:?}"
        );
        assert_eq!(changes[0].1, ts(t0 + 11));
        let record = changes[0].2.as_ref().expect("quota record");
        assert!(
            !record.stale,
            "fresh slow agy probe must not immediately go stale"
        );
        assert_eq!(record.updated_at, ts(t0 + 11));
        assert_eq!(record.windows.len(), 1);
        assert_eq!(
            record.windows[0].name, "Gemini (5h)",
            "expired sibling Harness window must not be resurrected at T0"
        );

        // Advance to T0 + 16s (due), run slow failing probe that takes 15s (completes at T0 + 31s).
        clock_secs.store(t0 + 16, Ordering::SeqCst);
        let clock_bg = Arc::clone(&clock_secs);
        let s2 = started_2.clone();
        let r2 = release_2.clone();
        let advancer_2 = thread::spawn(move || {
            while !s2.exists() {
                thread::sleep(Duration::from_millis(5));
            }
            clock_bg.fetch_add(15, Ordering::SeqCst);
            std::fs::write(&r2, b"go").unwrap();
        });

        let next_after_fail = state.step();
        advancer_2.join().unwrap();

        assert_eq!(std::fs::read_to_string(&count_file).unwrap(), "2");
        assert_eq!(
            state.agy_polled["acct-agy-slow"].1,
            ts(t0 + 31),
            "failed slow agy probe must anchor next interval at completion time"
        );
        assert_eq!(next_after_fail, Some(ts(t0 + 36)));

        // Immediate step() at T0 + 31s must respect cooldown (no zero-cooldown loop).
        let _ = state.step();
        assert_eq!(std::fs::read_to_string(&count_file).unwrap(), "2");

        drop(_watcher);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
