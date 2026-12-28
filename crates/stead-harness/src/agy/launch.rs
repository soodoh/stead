//! The [`LaunchSpec`]s for Antigravity (`agy`), and parsers for its one-shot and usage probe
//! outputs.

use std::path::Path;

use serde::Deserialize;
use serde_json::{Map, Value};

use crate::adapter::LaunchSettings;
use crate::capabilities::Capabilities;
use crate::event::{Anchor, NativeSessionId};
use crate::jsonl::{self, LineBuffer};
use crate::launch::{
    AgyAuth, HeadlessLaunchRequest, HeadlessSession, HomeFile, LaunchError, LaunchProfile,
    LaunchSpec, OneShotLaunchRequest, OutputError, ProbeKind, ProbeLaunchRequest, ProbeReport,
    SignInLaunchRequest, UsageWindow,
};
use crate::time::Timestamp;

/// Subcommand flags every headless `agy acp` launch uses.
const ACP_FLAGS: &[&str] = &["acp", "--process-per-session"];

/// The flag that gives the TUI, `agy -p` and `agy usage` their home. They refuse the
/// `--gemini-dir` of `agy acp`.
const HOME_FLAG: &str = "--gemini_dir";

/// Settings file path relative to the agy profile's home directory.
const SETTINGS_PATH: &str = "antigravity-cli/settings.json";

/// Owner-only permissions for profile settings files.
const SETTINGS_MODE: u32 = 0o600;

/// Environment variable that `agy` 1.5–1.6 requires for Gemini API key authentication.
const GEMINI_API_KEY_ENV: &str = "GEMINI_API_KEY";

pub(super) fn headless(
    cwd: &Path,
    session_id: Option<&NativeSessionId>,
    fork: Option<(&NativeSessionId, Option<&Anchor>)>,
    capabilities: &Capabilities,
    request: &HeadlessLaunchRequest,
) -> Result<LaunchSpec, LaunchError> {
    let expected = match (fork, session_id) {
        (Some((parent, at)), _) => HeadlessSession::Fork {
            parent_session_id: parent.clone(),
            at: at.cloned(),
            session_id: None,
        },
        (None, None) => HeadlessSession::New { session_id: None },
        (None, Some(id)) => HeadlessSession::Resume {
            session_id: id.clone(),
        },
    };
    if request.session != expected || request.cwd != cwd {
        return Err(LaunchError::InvalidRequest(format!(
            "the adapter drives {expected:?} in {cwd:?}, not {:?} in {:?}",
            request.session, request.cwd
        )));
    }
    if let HeadlessSession::Fork { at: Some(_), .. } = &request.session {
        return Err(LaunchError::Unsupported(
            "forking an agy session at an earlier Turn; agy only supports session/fork at the \
             latest Turn"
                .to_owned(),
        ));
    }
    request.check_access_level(capabilities)?;
    request.check_settings(LaunchSettings::default())?;

    let profile = &request.profile;
    let mut spec = base_spec(profile, &request.cwd);
    spec.args.extend(ACP_FLAGS.iter().map(ToString::to_string));
    spec.args.extend(profile.extra_args.iter().cloned());
    add_home_and_settings(&mut spec, profile, "--gemini-dir")?;
    Ok(spec)
}

/// The TUI, for signing in. It takes its home as [`HOME_FLAG`]. It gets none of the profile's
/// arguments: they are `agy acp`'s, and it refuses to start with a flag it doesn't have.
pub(super) fn sign_in(request: &SignInLaunchRequest) -> Result<LaunchSpec, LaunchError> {
    let profile = &request.profile;
    let mut spec = base_spec(profile, &request.cwd);
    add_home_and_settings(&mut spec, profile, HOME_FLAG)?;
    Ok(spec)
}

/// Points `spec` at the profile's home with `flag`, and has the profile's settings written there.
fn add_home_and_settings(
    spec: &mut LaunchSpec,
    profile: &LaunchProfile,
    flag: &str,
) -> Result<(), LaunchError> {
    add_home(spec, profile, flag)?;
    if let Some(settings) = settings_object(profile)? {
        if profile.home_dir.is_none() {
            return Err(LaunchError::InvalidRequest(
                "agy profile settings require a home directory".to_owned(),
            ));
        }
        let text = serde_json::to_string_pretty(&Value::Object(settings))
            .map_err(|err| LaunchError::InvalidRequest(err.to_string()))?;
        spec.home_files
            .push(HomeFile::utf8(SETTINGS_PATH, format!("{text}\n")).with_mode(SETTINGS_MODE));
    }
    Ok(())
}

/// Points `spec` at the profile's home with `flag`, when the profile has one.
fn add_home(spec: &mut LaunchSpec, profile: &LaunchProfile, flag: &str) -> Result<(), LaunchError> {
    if let Some(home) = &profile.home_dir {
        spec.args.extend([flag.to_owned(), utf8(home)?.to_owned()]);
    }
    Ok(())
}

/// It takes the profile's settings inline, so it writes no file and needs no home for them. It
/// gets none of the profile's arguments, for the reason that [`sign_in`] gets none.
pub(super) fn one_shot(request: &OneShotLaunchRequest) -> Result<LaunchSpec, LaunchError> {
    let profile = &request.profile;
    let mut spec = base_spec(profile, &request.cwd);
    add_home(&mut spec, profile, HOME_FLAG)?;
    if let Some(mut settings) = settings_object(profile)? {
        strip_nulls(&mut settings);
        if !settings.is_empty() {
            let json = serde_json::to_string(&Value::Object(settings))
                .map_err(|err| LaunchError::InvalidRequest(err.to_string()))?;
            spec.args.extend(["--settings".to_owned(), json]);
        }
    }
    spec.args.extend([
        format!("-p={}", request.prompt),
        "--output-format".to_owned(),
        "json".to_owned(),
        "--model".to_owned(),
        request.model.clone(),
        "--disable-slash-commands".to_owned(),
    ]);
    Ok(spec)
}

/// It gets none of the profile's arguments, for the reason that [`sign_in`] gets none. `agy
/// usage` has no `--settings`, so it reads the profile's settings from its home. A profile with
/// no home still gets its usage asked, without them.
pub(super) fn probe(request: &ProbeLaunchRequest) -> Result<LaunchSpec, LaunchError> {
    let mut spec = base_spec(&request.profile, &request.cwd);
    match request.probe {
        ProbeKind::Version => spec.args.push("--version".to_owned()),
        ProbeKind::Usage => {
            if request.profile.home_dir.is_some() {
                add_home_and_settings(&mut spec, &request.profile, HOME_FLAG)?;
            }
            spec.args.extend([
                "usage".to_owned(),
                "--output-format".to_owned(),
                "json".to_owned(),
            ]);
        }
    }
    Ok(spec)
}

fn base_spec(profile: &LaunchProfile, cwd: &Path) -> LaunchSpec {
    let binary = profile.binary.clone().unwrap_or_else(|| "agy".into());
    let mut spec = LaunchSpec::new(binary, cwd.to_path_buf());
    spec.env.clone_from(&profile.env);
    if let Some(key) = &profile.api_key {
        spec.env.insert(GEMINI_API_KEY_ENV.to_owned(), key.clone());
    }
    spec
}

/// Builds the `antigravity-cli/settings.json` keys for `profile`, or `None` when the profile sets
/// no agy auth or GCP field.
///
/// Verified against `agy` 1.6.4:
/// - `auth.type` accepts `"oauth-personal"`, `"gemini-api-key"`, and `"agent-platform"`.
/// - `gcp.project` and `gcp.location` configure Agent Platform authentication.
/// - `modelProvider: "gemini"` enables direct Gemini API key mode for both `agy acp` and `agy -p`.
/// - `agy` ignores `apiKey`, `api_key`, and `auth.apiKey` in `settings.json`, so the API key is
///   passed through `GEMINI_API_KEY` in the process environment instead.
fn settings_object(profile: &LaunchProfile) -> Result<Option<Map<String, Value>>, LaunchError> {
    let mut root = Map::new();
    let mut auth = Map::new();
    match profile.auth_method {
        Some(AgyAuth::Personal) => {
            auth.insert(
                "type".to_owned(),
                Value::String("oauth-personal".to_owned()),
            );
            root.insert("modelProvider".to_owned(), Value::Null);
        }
        Some(AgyAuth::ApiKey) => {
            auth.insert(
                "type".to_owned(),
                Value::String("gemini-api-key".to_owned()),
            );
            root.insert(
                "modelProvider".to_owned(),
                Value::String("gemini".to_owned()),
            );
        }
        Some(AgyAuth::AgentPlatform) => {
            auth.insert(
                "type".to_owned(),
                Value::String("agent-platform".to_owned()),
            );
            root.insert("modelProvider".to_owned(), Value::Null);
        }
        Some(AgyAuth::Business) => {
            return Err(LaunchError::Unsupported(
                "the `business` auth method is not supported by agy 1.5-1.6".to_owned(),
            ));
        }
        None => {}
    }
    if profile.api_key.is_some() && matches!(profile.auth_method, None | Some(AgyAuth::ApiKey)) {
        root.entry("modelProvider".to_owned())
            .or_insert_with(|| Value::String("gemini".to_owned()));
        auth.entry("type".to_owned())
            .or_insert_with(|| Value::String("gemini-api-key".to_owned()));
    }
    if !auth.is_empty() {
        root.insert("auth".to_owned(), Value::Object(auth));
    }

    let project = non_empty(profile.gcp_project.as_deref());
    let location = non_empty(profile.gcp_location.as_deref());
    if root.is_empty() && project.is_none() && location.is_none() {
        return Ok(None);
    }
    // Emit `null` for unset Stead-managed GCP keys so RFC 7396 merge clears stale values when
    // switching auth modes or removing `gcp_project`/`gcp_location`.
    let mut gcp = Map::new();
    gcp.insert(
        "project".to_owned(),
        project.map_or(Value::Null, |p| Value::String(p.to_owned())),
    );
    gcp.insert(
        "location".to_owned(),
        location.map_or(Value::Null, |l| Value::String(l.to_owned())),
    );
    root.insert("gcp".to_owned(), Value::Object(gcp));
    Ok(Some(root))
}

fn strip_nulls(map: &mut Map<String, Value>) {
    map.retain(|_, value| match value {
        Value::Null => false,
        Value::Object(child) => {
            strip_nulls(child);
            !child.is_empty()
        }
        _ => true,
    });
}

#[derive(Deserialize)]
struct OneShotResult {
    status: String,
    response: Option<String>,
    error: Option<String>,
}

/// Extracts the generated text from `agy -p=... --output-format json` stdout.
pub(super) fn parse_one_shot(stdout: &[u8]) -> Result<String, OutputError> {
    let answer = serde_json::from_slice::<OneShotResult>(stdout)
        .ok()
        .or_else(|| {
            let mut lines = LineBuffer::default();
            let mut complete = lines.push(stdout);
            complete.push(lines.take());
            complete
                .iter()
                .rev()
                .filter_map(|line| OneShotResult::deserialize(jsonl::parse(line)?).ok())
                .next()
        })
        .ok_or_else(|| OutputError::Malformed("it has no JSON result".to_owned()))?;
    let response = answer.response.unwrap_or_default().trim().to_owned();
    if answer.status != "SUCCESS" {
        let error = answer
            .error
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty())
            .or_else(|| (!response.is_empty()).then_some(response))
            .unwrap_or(answer.status);
        return Err(OutputError::Failed(error));
    }
    if response.is_empty() {
        return Err(OutputError::Malformed("the answer has no text".to_owned()));
    }
    Ok(response)
}

#[derive(Deserialize)]
struct UsageEnvelope {
    status: Option<String>,
    error: Option<String>,
    command: Option<UsageCommand>,
}

#[derive(Deserialize)]
struct UsageCommand {
    status: Option<String>,
    error: Option<String>,
    data: Option<UsageData>,
}

#[derive(Deserialize)]
struct UsageData {
    groups: Vec<UsageGroup>,
}

#[derive(Deserialize)]
struct UsageGroup {
    id: Option<String>,
    name: Option<String>,
    #[serde(default)]
    buckets: Vec<UsageBucket>,
}

#[derive(Deserialize)]
struct UsageBucket {
    id: Option<String>,
    window: Option<String>,
    remaining_fraction: Option<f64>,
    reset_time: Option<String>,
}

/// Extracts account quota windows from `agy usage --output-format json` stdout.
pub(super) fn parse_usage(stdout: &[u8]) -> Result<ProbeReport, OutputError> {
    let text = std::str::from_utf8(stdout)
        .map_err(|err| OutputError::Malformed(format!("usage output is not UTF-8: {err}")))?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(OutputError::Malformed("usage output is empty".to_owned()));
    }
    let envelope: UsageEnvelope = serde_json::from_str(trimmed)
        .map_err(|err| OutputError::Malformed(format!("invalid usage JSON: {err}")))?;
    check_usage_status(envelope.status, envelope.error)?;
    let command = envelope
        .command
        .ok_or_else(|| OutputError::Malformed("missing `command` field".to_owned()))?;
    check_usage_status(command.status, command.error)?;
    let data = command
        .data
        .ok_or_else(|| OutputError::Malformed("missing `command.data` field".to_owned()))?;

    let mut windows = Vec::new();
    for group in data.groups {
        let group_label =
            non_empty(group.name.as_deref()).or_else(|| non_empty(group.id.as_deref()));
        for bucket in group.buckets {
            let Some(remaining) = bucket.remaining_fraction else {
                // Informational buckets carry no metered fraction.
                continue;
            };
            if !remaining.is_finite() {
                return Err(OutputError::Malformed(
                    "remaining_fraction is not finite".to_owned(),
                ));
            }
            let used = ((1.0 - remaining.clamp(0.0, 1.0)) * 100.0).round();
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "remaining is clamped to 0.0..=1.0 so used is in 0.0..=100.0"
            )]
            let used_percent = used as u8;
            let bucket_label =
                non_empty(bucket.window.as_deref()).or_else(|| non_empty(bucket.id.as_deref()));
            let name = match (group_label, bucket_label) {
                (Some(group), Some(bucket)) => format!("{group} ({bucket})"),
                (Some(label), None) | (None, Some(label)) => label.to_owned(),
                (None, None) => "quota".to_owned(),
            };
            let resets_at = bucket
                .reset_time
                .as_deref()
                .and_then(Timestamp::from_rfc3339)
                .filter(|ts| ts.0 > 0);
            windows.push(UsageWindow {
                name,
                used_percent,
                resets_at,
            });
        }
    }
    Ok(ProbeReport::Usage { windows })
}

fn check_usage_status(status: Option<String>, error: Option<String>) -> Result<(), OutputError> {
    if status
        .as_deref()
        .is_some_and(|status| !status.eq_ignore_ascii_case("success"))
    {
        let err = error
            .or(status)
            .unwrap_or_else(|| "usage probe failed".to_owned());
        return Err(OutputError::Failed(err));
    }
    Ok(())
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|text| !text.is_empty())
}

fn utf8(path: &Path) -> Result<&str, LaunchError> {
    path.to_str()
        .ok_or_else(|| LaunchError::InvalidRequest(format!("{path:?} is not valid UTF-8")))
}
