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
                self.poll_agy_account(account, &chosen, agy_interval);
                let polled_at = (self.context.clock)();
                self.agy_polled.insert(account.clone(), (key, polled_at));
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
                self.poll_http_source(source_id, source, interval);
                let polled_at = (self.context.clock)();
                self.http_polled.insert(source_id.clone(), (key, polled_at));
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

    fn poll_agy_account(&self, account: &str, profile: &HarnessProfile, interval: Duration) {
        let profiles = self.context.profiles.current();
        let mut launch = match profiles.resolve(profile) {
            Ok(launch) => launch,
            Err(error) => {
                tracing::debug!(
                    profile = %profile.slug,
                    %error,
                    "cannot resolve agy profile for usage probe"
                );
                return;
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
                let now = (self.context.clock)();
                let account = account.to_owned();
                let current_profiles = self.context.profiles.current();
                if let Err(error) = self.context.database.write(move |tx| {
                    db_quota::delete_reading(
                        tx,
                        &account,
                        &QuotaSource::AgyUsage,
                        &current_profiles,
                        now,
                    )
                }) {
                    tracing::error!(%error, "cannot clear unsupported agy usage quota");
                }
                return;
            }
            Err(error) => {
                tracing::warn!(
                    profile = %profile.slug,
                    %error,
                    "cannot prepare agy usage probe"
                );
                return;
            }
        };
        if !spec.home_files.is_empty() {
            let Some(dir) = home_dir.as_deref() else {
                tracing::warn!(
                    profile = %profile.slug,
                    "agy usage probe requested home_files without a home_dir"
                );
                return;
            };
            if let Err(error) = write_home_files(dir, &spec.home_files) {
                tracing::warn!(
                    profile = %profile.slug,
                    %error,
                    "cannot write agy home files before usage probe"
                );
                return;
            }
        }
        let mut command = Command::new(&spec.binary);
        command
            .args(&spec.args)
            .current_dir(&spec.cwd)
            .stdin(Stdio::null());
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
                return;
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
                return;
            }
            Err(error) => {
                tracing::warn!(
                    profile = %profile.slug,
                    %error,
                    "cannot parse agy usage probe output"
                );
                return;
            }
        };
        if self.is_stopping.load(Ordering::SeqCst) {
            return;
        }
        let now = (self.context.clock)();
        let stale_after_secs = interval.as_secs().max(1).saturating_mul(2);
        let reading = QuotaReading {
            account: account.to_owned(),
            source: QuotaSource::AgyUsage,
            windows,
            updated_at: now,
            stale_after_secs,
        };
        let current_profiles = self.context.profiles.current();
        if let Err(error) = self
            .context
            .database
            .write(move |tx| db_quota::replace_reading(tx, &reading, &current_profiles, now))
        {
            tracing::error!(%error, account, "cannot record agy usage quota");
        }
    }

    fn poll_http_source(&self, source_id: &str, source: &UsageSource, interval: Duration) {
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
                    return;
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
                return;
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
            return;
        }
        let mut body = Vec::new();
        let read_result = response
            .into_body()
            .into_reader()
            .take(MAX_HTTP_BODY_BYTES + 1)
            .read_to_end(&mut body);
        if let Err(error) = read_result {
            tracing::warn!(source = source_id, %error, "cannot read usage HTTP source body");
            return;
        }
        if body.len() as u64 > MAX_HTTP_BODY_BYTES {
            tracing::warn!(
                source = source_id,
                "usage HTTP source body exceeded 1 MiB limit"
            );
            return;
        }
        let accounts = match parse_http_payload(&body) {
            Ok(accounts) => accounts,
            Err(error) => {
                tracing::warn!(source = source_id, %error, "invalid usage HTTP source payload");
                return;
            }
        };
        if self.is_stopping.load(Ordering::SeqCst) {
            return;
        }
        let now = (self.context.clock)();
        let stale_after_secs = interval.as_secs().max(1).saturating_mul(2);
        let source_id = source_id.to_owned();
        let current_profiles = self.context.profiles.current();
        if let Err(error) = self.context.database.write(move |tx| {
            db_quota::replace_http_source(
                tx,
                &source_id,
                accounts,
                now,
                stale_after_secs,
                &current_profiles,
                now,
            )
        }) {
            tracing::error!(%error, "cannot record HTTP source quota");
        }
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
}
