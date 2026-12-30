//! Seam 1 tests for multi-source Quota collection and per-billing-account Environment index
//! records (`quota` kind): Harness reports (`rate_limit_event`, `get_usage`, `usage_limit`),
//! periodic `agy usage` probes, configured `[usage.sources.<id>]` HTTP sources, staleness,
//! hot reload, and multi-source aggregation.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use common::claude::{FakeClaude, Follower, on_profile};
use common::{Home, outcome, wait_for, write_script};
use serde_json::{Value, json};
use stead_client::Client;
use stead_daemon::serve::Options;
use stead_daemon::session::SteadyRequests;
use stead_fake_harness::{Action, Scenario, TurnResultSpec, TurnSpec};
use stead_protocol::Timestamp;
use stead_protocol::quota::{QUOTA_RECORD_KIND, QuotaRecord, QuotaSource};
use stead_protocol::request::{Outcome, RequestBody, ResponseBody};
use stead_protocol::settings::SecretText;
use stead_protocol::stream::SubscriptionId;

fn steady_options(home: &Home) -> Options {
    common::disable_auto_titles(home);
    Options {
        requests: Arc::new(SteadyRequests),
        ..home.options()
    }
}

fn quota_index_record(
    client: &Client,
    index_sub: SubscriptionId,
    account: &str,
) -> Option<QuotaRecord> {
    client
        .environment_index(index_sub)
        .and_then(|(_, records)| records.get(QUOTA_RECORD_KIND, account).cloned())
        .map(|value| serde_json::from_value(value).unwrap())
}

fn wait_for_quota(
    client: &Client,
    sub_id: SubscriptionId,
    account: &str,
    what: &str,
    mut pred: impl FnMut(Option<&QuotaRecord>) -> bool,
) -> Option<QuotaRecord> {
    wait_for(what, || {
        while client.events().try_recv().is_ok() {}
        // Wait until the snapshot has arrived before checking `None` predicates.
        client.environment_index(sub_id)?;
        let current = quota_index_record(client, sub_id, account);
        pred(current.as_ref()).then_some(current)
    })
}

fn secret_set(client: &Client, name: &str, value: &str) {
    let req = client.request(RequestBody::SecretSet {
        name: name.to_owned(),
        value: SecretText(value.to_owned()),
    });
    assert_eq!(
        outcome(client, req),
        Outcome::Result(ResponseBody::SecretSet)
    );
}

/// Minimal local HTTP/1.1 test server that captures request headers and returns a mutable
/// `(status, body)` response.
struct MockHttpServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    response: Arc<Mutex<(u16, String)>>,
    requests: Arc<Mutex<Vec<BTreeMap<String, String>>>>,
    hit_count: Arc<AtomicUsize>,
    thread: Option<JoinHandle<()>>,
}

impl MockHttpServer {
    fn start(status: u16, body: impl Into<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let response = Arc::new(Mutex::new((status, body.into())));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let hit_count = Arc::new(AtomicUsize::new(0));

        let stop_bg = Arc::clone(&stop);
        let response_bg = Arc::clone(&response);
        let requests_bg = Arc::clone(&requests);
        let hit_count_bg = Arc::clone(&hit_count);

        let thread = thread::spawn(move || {
            while !stop_bg.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 8192];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let raw = String::from_utf8_lossy(&buf[..n]);
                        let mut headers = BTreeMap::new();
                        for line in raw.lines().skip(1) {
                            if line.is_empty() {
                                break;
                            }
                            if let Some((k, v)) = line.split_once(':') {
                                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
                            }
                        }
                        requests_bg.lock().unwrap().push(headers);
                        hit_count_bg.fetch_add(1, Ordering::SeqCst);

                        let (status, body) = response_bg.lock().unwrap().clone();
                        let reason = if (200..300).contains(&status) {
                            "OK"
                        } else {
                            "ERROR"
                        };
                        let reply = format!(
                            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(reply.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            addr,
            stop,
            response,
            requests,
            hit_count,
            thread: Some(thread),
        }
    }

    fn url(&self) -> String {
        format!("http://{}/quota", self.addr)
    }

    fn set_response(&self, status: u16, body: impl Into<String>) {
        *self.response.lock().unwrap() = (status, body.into());
    }

    fn hits(&self) -> usize {
        self.hit_count.load(Ordering::SeqCst)
    }

    fn captured_headers(&self) -> Vec<BTreeMap<String, String>> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for MockHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

#[test]
fn harness_rate_limits_and_usage_limit_publish_quota_record_and_age_to_stale() {
    let home = Home::new();
    let now = home.now();
    let resets_at_ms = now.unix_millis() + 3_600_000;
    let resets_at_secs = resets_at_ms / 1000;
    let resets_at = Timestamp::from_unix_millis(resets_at_secs * 1000).unwrap();

    let scenario = Scenario::claude()
        .with_turn(
            TurnSpec::new()
                .with_action(Action::RateLimitEvent {
                    rate_limit_type: Some("five_hour".to_owned()),
                    status: Some("allowed".to_owned()),
                    utilization: Some(0.42),
                    resets_at_secs: Some(resets_at_secs),
                })
                .with_action(Action::text(["All good."])),
        )
        .with_turn(
            TurnSpec::new()
                .with_action(Action::usage_limit(Some("five_hour"), Some(resets_at_secs)))
                .with_result(TurnResultSpec::failed("Rate limit reached")),
        );
    FakeClaude::install(&home, &scenario);

    let claude_home = home.root().join("user/.claude");
    let default_account = format!("claude:{}", claude_home.display());

    let _steady = home.start(steady_options(&home));
    let thread = Follower::of_a_new_thread(&home);
    let (index_client, _) = home.connect();
    let index_sub = index_client.subscribe_environment_index();

    // Turn 1 emits a `rate_limit_event` (42% of five_hour) -> fresh Harness quota record.
    thread.send("Check usage");
    thread.wait_for_turns(1);

    let record = wait_for_quota(
        &index_client,
        index_sub,
        &default_account,
        "harness rate_limit_event quota",
        |rec| rec.is_some_and(|r| !r.stale && r.windows.iter().any(|w| w.name == "five_hour")),
    )
    .unwrap();
    assert_eq!(
        record.source,
        QuotaSource::Harness {
            harness: "claude".to_owned()
        }
    );
    assert_eq!(record.stale_after_secs, 900);
    assert!(!record.stale);
    assert_eq!(record.profiles, vec!["claude"]);
    assert_eq!(record.windows.len(), 1);
    assert_eq!(record.windows[0].name, "five_hour");
    assert_eq!(record.windows[0].used, 42.0);
    assert_eq!(record.windows[0].limit, 100.0);
    assert_eq!(record.windows[0].resets_at, Some(resets_at));

    // Turn 2 hits `usage_limit` -> merges `five_hour` at 100/100.
    home.advance_clock(Duration::from_secs(60));
    thread.send("Hit limit");
    thread.wait_for_turns(2);

    let record = wait_for_quota(
        &index_client,
        index_sub,
        &default_account,
        "harness usage_limit quota",
        |rec| {
            rec.is_some_and(|r| {
                !r.stale
                    && r.windows
                        .iter()
                        .any(|w| w.name == "five_hour" && (w.used - 100.0).abs() < f64::EPSILON)
            })
        },
    )
    .unwrap();
    assert_eq!(record.windows[0].used, 100.0);
    assert_eq!(record.windows[0].limit, 100.0);

    // Advancing 15 minutes (HARNESS_STALE_AFTER_SECS) flips `stale` to true.
    home.advance_clock(Duration::from_secs(15 * 60));
    let stale_record = wait_for_quota(
        &index_client,
        index_sub,
        &default_account,
        "stale harness quota",
        |rec| rec.is_some_and(|r| r.stale),
    )
    .unwrap();
    assert!(stale_record.stale);
    assert_eq!(stale_record.windows[0].name, "five_hour");
}

#[test]
fn agy_usage_probe_passes_gemini_dir_writes_settings_json_and_stops_when_disabled() {
    let home = Home::new();
    let agy_home = home.root().join("agy-work-home");
    let biz_home = home.root().join("agy-biz-home");
    let log_file = home.root().join("agy-invocations.log");
    let response_file = home.root().join("agy-usage-response.json");

    let initial_response = json!({
        "status": "success",
        "command": {
            "status": "success",
            "data": {
                "groups": [
                    {
                        "id": "gemini",
                        "name": "Gemini",
                        "buckets": [
                            {
                                "id": "5h",
                                "window": "5h",
                                "remaining_fraction": 0.65,
                                "reset_time": "2026-12-28T20:00:00Z"
                            }
                        ]
                    }
                ]
            }
        }
    });
    fs::write(&response_file, initial_response.to_string()).unwrap();

    let fake_agy = home.root().join("agy");
    write_script(
        &fake_agy,
        &format!(
            "PATH=/bin:/usr/bin\nprintf '%s\\n' \"$*\" >> '{}'\ncat '{}'",
            log_file.display(),
            response_file.display()
        ),
    );

    home.configure(&format!(
        r#"
[profiles.agy-work]
harness = "agy"
home = "{agy_home}"
auth_method = "personal"
usage.account = "google-work"

[profiles.agy-biz]
harness = "agy"
home = "{biz_home}"
auth_method = "business"
usage.account = "google-biz"

[profiles.agy]
enabled = false
"#,
        agy_home = agy_home.display(),
        biz_home = biz_home.display(),
    ));

    let options = Options {
        agy_usage_interval: Duration::from_secs(60),
        ..steady_options(&home)
    };
    let _steady = home.start(options);
    let (client, _) = home.connect();
    let index_sub = client.subscribe_environment_index();

    let record = wait_for_quota(
        &client,
        index_sub,
        "google-work",
        "initial agy usage quota",
        |rec| rec.is_some_and(|r| !r.stale && r.source == QuotaSource::AgyUsage),
    )
    .unwrap();
    assert_eq!(record.stale_after_secs, 120);
    assert_eq!(record.profiles, vec!["agy-work"]);
    assert_eq!(record.windows.len(), 1);
    assert_eq!(record.windows[0].name, "Gemini (5h)");
    assert_eq!(record.windows[0].used, 35.0);
    assert_eq!(record.windows[0].limit, 100.0);
    assert!(record.windows[0].resets_at.is_some());

    // Verify `--gemini_dir` was passed and `antigravity-cli/settings.json` was written with 0600.
    let invocations = fs::read_to_string(&log_file).unwrap();
    assert!(
        invocations.contains(&format!(
            "--gemini_dir {} usage --output-format json",
            agy_home.display()
        )),
        "expected --gemini_dir before usage, got: {invocations}"
    );
    let settings_path = agy_home.join("antigravity-cli/settings.json");
    let settings_meta = fs::metadata(&settings_path).expect("settings.json written before probe");
    assert_eq!(settings_meta.permissions().mode() & 0o777, 0o600);
    let settings_json: Value =
        serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert_eq!(settings_json["auth"]["type"], "oauth-personal");

    // `agy-biz` (`business` auth) returns LaunchError::Unsupported -> never spawned, no quota record.
    assert!(!invocations.contains(&biz_home.display().to_string()));

    // Update the response, advance clock by one interval -> second probe updates usage.
    let updated_response = json!({
        "status": "success",
        "command": {
            "status": "success",
            "data": {
                "groups": [
                    {
                        "id": "gemini",
                        "name": "Gemini",
                        "buckets": [
                            {
                                "id": "5h",
                                "window": "5h",
                                "remaining_fraction": 0.20,
                                "reset_time": "2026-12-28T20:00:00Z"
                            }
                        ]
                    }
                ]
            }
        }
    });
    fs::write(&response_file, updated_response.to_string()).unwrap();
    home.advance_clock(Duration::from_secs(60));

    let refreshed = wait_for_quota(
        &client,
        index_sub,
        "google-work",
        "second agy usage quota",
        |rec| {
            rec.is_some_and(|r| {
                r.windows
                    .iter()
                    .any(|w| w.name == "Gemini (5h)" && (w.used - 80.0).abs() < f64::EPSILON)
            })
        },
    )
    .unwrap();
    assert!(!refreshed.stale);

    // Reload `agy-work` to `business` auth (unsupported by agy usage probe) -> prior reading is pruned.
    home.configure(&format!(
        r#"
[profiles.agy-work]
harness = "agy"
home = "{agy_home}"
auth_method = "business"
usage.account = "google-work"

[profiles.agy]
enabled = false
"#,
        agy_home = agy_home.display(),
    ));
    let removed_business = wait_for_quota(
        &client,
        index_sub,
        "google-work",
        "pruned agy quota after switching to business auth",
        |rec| rec.is_none(),
    );
    assert!(removed_business.is_none());

    // Re-enable `personal` auth briefly, then disable -> verifies disabled stops probing.
    home.configure(&format!(
        r#"
[profiles.agy-work]
harness = "agy"
home = "{agy_home}"
auth_method = "personal"
usage.account = "google-work"
enabled = false

[profiles.agy]
enabled = false
"#,
        agy_home = agy_home.display(),
    ));

    let count_before = fs::read_to_string(&log_file).unwrap().lines().count();
    home.advance_clock(Duration::from_secs(120));
    thread::sleep(Duration::from_millis(150));
    let count_after = fs::read_to_string(&log_file).unwrap().lines().count();
    assert_eq!(
        count_before, count_after,
        "disabled agy profile must not be probed"
    );
}

#[test]
fn http_quota_source_resolves_secret_headers_polls_on_interval_ages_stale_and_prunes_on_reload() {
    let home = Home::new();
    let payload_v1 = json!({
        "version": 1,
        "accounts": [
            {
                "id": "shared-team",
                "windows": [
                    {
                        "name": "monthly_usd",
                        "used": 18.5,
                        "limit": 200.0,
                        "resets_at": "2027-01-01T00:00:00Z"
                    }
                ]
            }
        ]
    });
    let server = MockHttpServer::start(200, payload_v1.to_string());

    // Start Steady, store the secret via `secret_set`, then configure the HTTP source.
    let _steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    let index_sub = client.subscribe_environment_index();
    secret_set(&client, "quota_api_key", "Bearer super-secret-token");

    home.configure(&format!(
        r#"
[profiles.claude-a]
harness = "claude"
usage.account = "shared-team"

[profiles.claude-b]
harness = "claude"
usage.account = "shared-team"

[usage.sources.team]
url = "{url}"
interval = "60s"
headers = {{ Authorization = {{ secret = "quota_api_key" }}, "X-Custom" = "plain-val" }}
"#,
        url = server.url()
    ));

    let record = wait_for_quota(
        &client,
        index_sub,
        "shared-team",
        "initial HTTP quota record",
        |rec| {
            rec.is_some_and(|r| {
                !r.stale
                    && r.source
                        == QuotaSource::Http {
                            id: "team".to_owned(),
                        }
            })
        },
    )
    .unwrap();
    assert_eq!(record.stale_after_secs, 120);
    assert_eq!(record.profiles, vec!["claude-a", "claude-b"]);
    assert_eq!(record.windows.len(), 1);
    assert_eq!(record.windows[0].name, "monthly_usd");
    assert_eq!(record.windows[0].used, 18.5);
    assert_eq!(record.windows[0].limit, 200.0);
    assert!(record.windows[0].resets_at.is_some());

    // Verify resolved secret and plain headers reached the server.
    let headers = server.captured_headers();
    assert!(!headers.is_empty());
    assert_eq!(
        headers[0].get("authorization").map(String::as_str),
        Some("Bearer super-secret-token")
    );
    assert_eq!(
        headers[0].get("x-custom").map(String::as_str),
        Some("plain-val")
    );

    // Server starts failing -> prior reading is kept and ages into `stale: true` after 2 * interval.
    let hits_before = server.hits();
    server.set_response(503, r#"{"error":"unavailable"}"#);
    home.advance_clock(Duration::from_secs(60));
    wait_for("failed poll at +60s", || {
        (server.hits() > hits_before).then_some(())
    });

    // At +120s (2 * 60s), the reading becomes stale while retaining its windows.
    home.advance_clock(Duration::from_secs(60));
    let stale = wait_for_quota(
        &client,
        index_sub,
        "shared-team",
        "stale HTTP quota record",
        |rec| rec.is_some_and(|r| r.stale),
    )
    .unwrap();
    assert!(stale.stale);
    assert_eq!(stale.windows[0].used, 18.5);

    // Server recovers -> next poll refreshes and clears `stale`.
    let payload_v2 = json!({
        "version": 1,
        "accounts": [
            {
                "id": "shared-team",
                "windows": [
                    {
                        "name": "monthly_usd",
                        "used": 25.0,
                        "limit": 200.0,
                        "resets_at": "2027-01-01T00:00:00Z"
                    }
                ]
            }
        ]
    });
    server.set_response(200, payload_v2.to_string());
    home.advance_clock(Duration::from_secs(60));
    let recovered = wait_for_quota(
        &client,
        index_sub,
        "shared-team",
        "recovered HTTP quota record",
        |rec| {
            rec.is_some_and(|r| {
                !r.stale
                    && r.windows
                        .iter()
                        .any(|w| w.name == "monthly_usd" && (w.used - 25.0).abs() < f64::EPSILON)
            })
        },
    )
    .unwrap();
    assert!(!recovered.stale);

    // Removing the HTTP source from `steady.toml` prunes its record from the index.
    home.configure(
        r#"
[profiles.claude-a]
harness = "claude"
usage.account = "shared-team"
"#,
    );
    let pruned = wait_for_quota(
        &client,
        index_sub,
        "shared-team",
        "pruned HTTP quota record",
        |rec| rec.is_none(),
    );
    assert!(pruned.is_none());
}

#[test]
fn multi_source_aggregation_merges_harness_and_http_and_prefers_fresh_over_stale() {
    let home = Home::new();
    let now = home.now();
    let resets_at_secs = (now.unix_millis() + 3_600_000) / 1000;

    let scenario = Scenario::claude()
        .with_turn(
            TurnSpec::new()
                .with_action(Action::RateLimitEvent {
                    rate_limit_type: Some("five_hour".to_owned()),
                    status: Some("allowed".to_owned()),
                    utilization: Some(0.35),
                    resets_at_secs: Some(resets_at_secs),
                })
                .with_action(Action::text(["Turn 1."])),
        )
        .with_turn(
            TurnSpec::new()
                .with_action(Action::RateLimitEvent {
                    rate_limit_type: Some("five_hour".to_owned()),
                    status: Some("allowed".to_owned()),
                    utilization: Some(0.55),
                    resets_at_secs: Some(resets_at_secs),
                })
                .with_action(Action::text(["Turn 2."])),
        );
    FakeClaude::install(&home, &scenario);

    let http_payload = json!({
        "version": 1,
        "accounts": [
            {
                "id": "acct-multi",
                "windows": [
                    { "name": "five_hour", "used": 40.0, "limit": 100.0 },
                    { "name": "monthly_usd", "used": 12.5, "limit": 100.0 }
                ]
            }
        ]
    });
    let server = MockHttpServer::start(200, http_payload.to_string());

    home.configure(&format!(
        r#"
[titles]
auto = false
refine = "off"

[profiles.work]
harness = "claude"
usage.account = "acct-multi"

[profiles.work-fast]
harness = "claude"
usage.account = "acct-multi"

[usage.sources.billing]
url = "{url}"
interval = "60s"
"#,
        url = server.url()
    ));

    let _steady = home.start(steady_options(&home));
    let (thread_client, _) = home.connect();
    let thread = Follower::of_a_new_thread_with(thread_client, Some(on_profile("work")));
    let (index_client, _) = home.connect();
    let index_sub = index_client.subscribe_environment_index();

    // Wait for initial HTTP reading first.
    wait_for_quota(
        &index_client,
        index_sub,
        "acct-multi",
        "initial HTTP reading",
        |rec| rec.is_some_and(|r| !r.stale && r.windows.iter().any(|w| w.name == "monthly_usd")),
    );

    // Advance 10s so the Harness report is strictly newer than the HTTP reading.
    home.advance_clock(Duration::from_secs(10));
    thread.send("First turn");
    thread.wait_for_turns(1);

    // Merged record has BOTH windows (`monthly_usd` from HTTP + `five_hour` updated to 35% by newer Harness).
    let merged = wait_for_quota(
        &index_client,
        index_sub,
        "acct-multi",
        "merged HTTP + Harness quota",
        |rec| {
            rec.is_some_and(|r| {
                !r.stale
                    && r.windows.len() == 2
                    && r.windows
                        .iter()
                        .any(|w| w.name == "five_hour" && (w.used - 35.0).abs() < f64::EPSILON)
                    && r.windows
                        .iter()
                        .any(|w| w.name == "monthly_usd" && (w.used - 12.5).abs() < f64::EPSILON)
            })
        },
    )
    .unwrap();
    assert_eq!(merged.profiles, vec!["work", "work-fast"]);
    assert_eq!(
        merged.source,
        QuotaSource::Harness {
            harness: "claude".to_owned()
        }
    );

    // Now break the HTTP source and advance 130s (> 2 * 60s HTTP staleness, < 15m Harness staleness).
    // The fresh Harness reading wins over the stale HTTP reading (`stale: false`, only fresh Harness window).
    server.set_response(500, "down");
    home.advance_clock(Duration::from_secs(130));
    thread.send("Second turn");
    thread.wait_for_turns(2);

    let fresh_harness_only = wait_for_quota(
        &index_client,
        index_sub,
        "acct-multi",
        "fresh harness beats stale HTTP",
        |rec| {
            rec.is_some_and(|r| {
                !r.stale
                    && r.windows.len() == 1
                    && r.windows[0].name == "five_hour"
                    && (r.windows[0].used - 55.0).abs() < f64::EPSILON
            })
        },
    )
    .unwrap();
    assert!(!fresh_harness_only.stale);
    assert_eq!(
        fresh_harness_only.source,
        QuotaSource::Harness {
            harness: "claude".to_owned()
        }
    );
}

#[test]
fn http_quota_source_refuses_redirects_without_forwarding_secret_headers() {
    let home = Home::new();
    let target_server = MockHttpServer::start(
        200,
        json!({
            "version": 1,
            "accounts": [{ "id": "leaked", "windows": [{ "name": "5h", "used": 1.0, "limit": 100.0 }] }]
        })
        .to_string(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let redirect_addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let redirect_hits = Arc::new(AtomicUsize::new(0));
    let stop_bg = Arc::clone(&stop);
    let hits_bg = Arc::clone(&redirect_hits);
    let location = target_server.url();
    let redirect_thread = thread::spawn(move || {
        while !stop_bg.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut buf = [0u8; 4096];
                    let _ = stream.read(&mut buf);
                    hits_bg.fetch_add(1, Ordering::SeqCst);
                    let reply = format!(
                        "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(reply.as_bytes());
                    let _ = stream.flush();
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let _steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    secret_set(&client, "api_secret", "never-leak-this");

    home.configure(&format!(
        r#"
[usage.sources.redirected]
url = "http://{redirect_addr}/quota"
interval = "60s"
headers = {{ "X-Api-Key" = {{ secret = "api_secret" }} }}
"#
    ));

    wait_for("redirect endpoint polled", || {
        (redirect_hits.load(Ordering::SeqCst) >= 1).then_some(())
    });
    thread::sleep(Duration::from_millis(100));
    assert_eq!(
        target_server.hits(),
        0,
        "HTTP quota client must not follow redirects or forward custom secret headers"
    );

    stop.store(true, Ordering::SeqCst);
    let _ = redirect_thread.join();
}

#[test]
fn harness_quota_tracks_per_window_staleness_and_clears_fallback_usage_limit() {
    let home = Home::new();
    let now = home.now();
    let resets_at_secs = (now.unix_millis() + 3_600_000) / 1000;

    let scenario = Scenario::claude()
        // Turn 1: unnamed usage_limit -> inserts fallback `"usage_limit"` window.
        .with_turn(
            TurnSpec::new()
                .with_action(Action::usage_limit(None::<&str>, Some(resets_at_secs)))
                .with_result(TurnResultSpec::failed("limit reached")),
        )
        // Turn 2: named `five_hour` rate_limit_event -> clears fallback `"usage_limit"`.
        .with_turn(
            TurnSpec::new()
                .with_action(Action::RateLimitEvent {
                    rate_limit_type: Some("five_hour".to_owned()),
                    status: Some("allowed".to_owned()),
                    utilization: Some(0.30),
                    resets_at_secs: Some(resets_at_secs),
                })
                .with_action(Action::text(["OK 1"])),
        )
        // Turn 3 (5m later): reports `seven_day` -> must NOT refresh `five_hour`'s staleness.
        .with_turn(
            TurnSpec::new()
                .with_action(Action::RateLimitEvent {
                    rate_limit_type: Some("seven_day".to_owned()),
                    status: Some("allowed".to_owned()),
                    utilization: Some(0.10),
                    resets_at_secs: Some(resets_at_secs),
                })
                .with_action(Action::text(["OK 2"])),
        );
    FakeClaude::install(&home, &scenario);

    let default_account = format!("claude:{}", home.root().join("user/.claude").display());
    let _steady = home.start(steady_options(&home));
    let thread = Follower::of_a_new_thread(&home);
    let (index_client, _) = home.connect();
    let index_sub = index_client.subscribe_environment_index();

    thread.send("Hit unnamed limit");
    thread.wait_for_turns(1);
    wait_for_quota(
        &index_client,
        index_sub,
        &default_account,
        "fallback usage_limit window",
        |rec| rec.is_some_and(|r| r.windows.len() == 1 && r.windows[0].name == "usage_limit"),
    );

    // Turn 2 reports `five_hour`: fallback `"usage_limit"` is cleared.
    thread.send("Recover with five_hour");
    thread.wait_for_turns(2);
    let with_five_hour = wait_for_quota(
        &index_client,
        index_sub,
        &default_account,
        "named five_hour replaces fallback",
        |rec| rec.is_some_and(|r| r.windows.len() == 1 && r.windows[0].name == "five_hour"),
    )
    .unwrap();
    assert_eq!(with_five_hour.windows[0].used, 30.0);

    // Advance 5 minutes and report `seven_day`: both windows are fresh now.
    home.advance_clock(Duration::from_secs(5 * 60));
    thread.send("Report seven_day");
    thread.wait_for_turns(3);
    wait_for_quota(
        &index_client,
        index_sub,
        &default_account,
        "both five_hour and seven_day fresh",
        |rec| rec.is_some_and(|r| !r.stale && r.windows.len() == 2),
    );

    // Advance 10 more minutes (15m after `five_hour`, 10m after `seven_day`):
    // `five_hour` ages out while `seven_day` remains fresh!
    home.advance_clock(Duration::from_secs(10 * 60));
    let only_seven_day = wait_for_quota(
        &index_client,
        index_sub,
        &default_account,
        "five_hour expires independently of seven_day",
        |rec| {
            rec.is_some_and(|r| {
                !r.stale && r.windows.len() == 1 && r.windows[0].name == "seven_day"
            })
        },
    )
    .unwrap();
    assert_eq!(only_seven_day.windows[0].used, 10.0);
}

#[test]
fn agy_usage_probe_does_not_inherit_multiplexer_environment_variables() {
    let mut scratch = common::process::Scratch::new();
    let agy_home = scratch.root.join("agy-work-home");
    let seen = scratch.root.join("agy-probe-env");
    let response_file = scratch.root.join("agy-usage-response.json");
    let response = json!({
        "status": "success",
        "command": {
            "status": "success",
            "data": {
                "groups": [
                    {
                        "id": "gemini",
                        "name": "Gemini",
                        "buckets": [
                            {
                                "id": "5h",
                                "window": "5h",
                                "remaining_fraction": 0.75,
                                "reset_time": "2026-12-28T20:00:00Z"
                            }
                        ]
                    }
                ]
            }
        }
    });
    fs::write(&response_file, response.to_string()).unwrap();

    let agy = scratch.bin().join("agy");
    write_script(
        &agy,
        &format!(
            "printf 'TMUX=%s\\nTMUX_PANE=%s\\nZELLIJ=%s\\nZELLIJ_SESSION_NAME=%s\\nZELLIJ_PANE_ID=%s\\nHERDR_ENV=%s\\nHERDR_PANE_ID=%s\\nHERDR_SOCKET_PATH=%s\\nSTY=%s\\n' \
             \"${{TMUX-unset}}\" \"${{TMUX_PANE-unset}}\" \"${{ZELLIJ-unset}}\" \
             \"${{ZELLIJ_SESSION_NAME-unset}}\" \"${{ZELLIJ_PANE_ID-unset}}\" \
             \"${{HERDR_ENV-unset}}\" \"${{HERDR_PANE_ID-unset}}\" \
             \"${{HERDR_SOCKET_PATH-unset}}\" \"${{STY-unset}}\" > '{}'\n\
             cat '{}'",
            seen.display(),
            response_file.display()
        ),
    );

    let config_dir = scratch.home().join("config");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("steady.toml"),
        format!(
            r#"
[profiles.agy-work]
harness = "agy"
home = "{agy_home}"
auth_method = "personal"
usage.account = "google-work"

[profiles.agy]
enabled = false
"#,
            agy_home = agy_home.display(),
        ),
    )
    .unwrap();

    let child = scratch
        .steady(&["serve"])
        .env("TMUX", "/tmp/tmux-1000/default,123,0")
        .env("TMUX_PANE", "%1")
        .env("ZELLIJ", "0")
        .env("ZELLIJ_SESSION_NAME", "main")
        .env("ZELLIJ_PANE_ID", "7")
        .env("HERDR_ENV", "1")
        .env("HERDR_PANE_ID", "pane-1")
        .env("HERDR_SOCKET_PATH", "/tmp/herdr.sock")
        .env("STY", "12345.pts-0.host")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn steady serve");
    scratch.serve = Some(child);
    scratch.wait_until_accepting();

    let client = scratch.connect();
    let index_sub = client.subscribe_environment_index();
    let record = wait_for_quota(
        &client,
        index_sub,
        "google-work",
        "agy usage probe quota",
        |rec| rec.is_some_and(|r| !r.stale && r.source == QuotaSource::AgyUsage),
    )
    .unwrap();
    assert_eq!(record.windows[0].name, "Gemini (5h)");
    assert_eq!(record.windows[0].used, 25.0);

    assert_eq!(
        fs::read_to_string(&seen).unwrap(),
        "TMUX=unset\nTMUX_PANE=unset\nZELLIJ=unset\nZELLIJ_SESSION_NAME=unset\nZELLIJ_PANE_ID=unset\nHERDR_ENV=unset\nHERDR_PANE_ID=unset\nHERDR_SOCKET_PATH=unset\nSTY=unset\n"
    );
}
