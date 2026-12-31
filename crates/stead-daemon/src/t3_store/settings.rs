//! The provider instances in T3's `settings.json`, and where each one's Harness keeps its
//! files, as T3 0.1 lays them out.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{Harness, Location, Problems, ProviderInstance, count, expand_home};

/// The drivers Stead has a Harness for that T3 has an instance of, under the driver's name,
/// without being told.
const DEFAULT_INSTANCES: [&str; 6] = [
    "antigravity",
    "claudeAgent",
    "codex",
    "githubCopilot",
    "opencode",
    "pi",
];

/// A Project's settings only turn these instances on or off, so they aren't read.
#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Settings {
    provider_instances: BTreeMap<String, Instance>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Instance {
    driver: String,
    environment: Vec<Variable>,
    /// Each driver has its own fields.
    config: Value,
}

#[derive(Deserialize)]
struct Variable {
    name: String,
    #[serde(default)]
    value: String,
    #[serde(default)]
    sensitive: bool,
}

/// Why an instance's home isn't known.
struct Secret;

/// What the settings say of the instances whose Harness Stead has.
pub(super) struct Providers {
    /// Those whose home is known, by id.
    pub(super) instances: Vec<ProviderInstance>,
    /// The Harness each one runs, by id.
    pub(super) harnesses: BTreeMap<String, Harness>,
}

pub(super) fn providers(location: &Location, problems: &mut Problems) -> io::Result<Providers> {
    let settings = match fs::read(location.userdata.join("settings.json")) {
        Ok(json) => serde_json::from_slice(&json).unwrap_or_else(|_| {
            count(problems, "T3's settings are not in the expected shape");
            Settings::default()
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Settings::default(),
        Err(error) => return Err(error),
    };

    let mut all = settings.provider_instances;
    for driver in DEFAULT_INSTANCES {
        all.entry(driver.to_owned()).or_insert_with(|| Instance {
            driver: driver.to_owned(),
            ..Instance::default()
        });
    }

    let mut providers = Providers {
        instances: Vec::new(),
        harnesses: BTreeMap::new(),
    };
    for (id, instance) in all {
        let Some(harness) = harness(&instance) else {
            continue;
        };
        providers.harnesses.insert(id.clone(), harness);
        match home(location, &id, harness, &instance) {
            Ok(home) if home.is_absolute() => {
                providers
                    .instances
                    .push(ProviderInstance { id, harness, home })
            }
            // The Harness takes it from whatever directory it runs in.
            Ok(_) => count(
                problems,
                "a provider instance's home is not an absolute path",
            ),
            Err(Secret) => count(problems, "a provider instance's home is stored as a secret"),
        }
    }
    Ok(providers)
}

/// The Harness an instance runs, if Stead has it.
fn harness(instance: &Instance) -> Option<Harness> {
    if instance.driver != "acpRegistry" {
        return Harness::of_driver(&instance.driver);
    }
    let config = |field: &str| instance.config.get(field).and_then(Value::as_str);
    // A local agent is named by its command, and one from the ACP registry by its id.
    let agent = match config("source") {
        Some("local") => Path::new(config("commandPath")?).file_name()?.to_str()?,
        _ => config("agentId")?,
    };
    match agent {
        "claude-acp" | "claude-agent-acp" => Some(Harness::Claude),
        "codex-acp" => Some(Harness::Codex),
        "agy" | "antigravity" | "antigravity-acp" => Some(Harness::Agy),
        "copilot" | "github-copilot-cli" => Some(Harness::Copilot),
        "gemini" => Some(Harness::GeminiCli),
        "opencode" | "opencode-v2" => Some(Harness::Opencode),
        "pi-acp" => Some(Harness::Pi),
        _ => None,
    }
}

fn home(
    location: &Location,
    id: &str,
    harness: Harness,
    instance: &Instance,
) -> Result<PathBuf, Secret> {
    // T3 runs its own agy instances in a home of its own, whatever their environment says.
    if instance.driver == "antigravity" {
        let name: String = Sha256::digest(id)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        return Ok(location.userdata.join("providers/antigravity").join(name));
    }

    // T3 expands `~` to its own user's home in its settings, and in only some variables.
    let expand = |path: &str| expand_home(path, &location.user_home, &location.user_home);
    let variable = |name: &str| match instance.environment.iter().rfind(|v| v.name == name) {
        Some(variable) if variable.sensitive && variable.value.is_empty() => Err(Secret),
        Some(variable) if !variable.value.trim().is_empty() => {
            let value = variable.value.trim();
            Ok(Some(match name {
                "CLAUDE_CONFIG_DIR" | "CODEX_HOME" => expand(value),
                _ => PathBuf::from(value),
            }))
        }
        _ => Ok(None),
    };
    let setting = |field: &str| {
        let value = instance.config.get(field).and_then(Value::as_str);
        value.map(str::trim).filter(|value| !value.is_empty())
    };
    let user_home = || Ok(variable("HOME")?.unwrap_or_else(|| location.user_home.clone()));
    // What the settings say, or else the variable, or else the usual place.
    let configured = |setting: Option<&str>, name: &str, usual: &str| match setting {
        Some(path) => Ok(expand(path)),
        None => match variable(name)? {
            Some(path) => Ok(path),
            None => Ok(user_home()?.join(usual)),
        },
    };

    match harness {
        Harness::Claude => configured(setting("homePath"), "CLAUDE_CONFIG_DIR", ".claude"),
        // A shadow home only holds its account's credentials. The sessions are in the home it
        // shares, which `homePath` or `CODEX_HOME` names as it does without a shadow home.
        Harness::Codex => {
            // T3 ignores `CODEX_HOME` for a Codex it manages.
            let managed = setting("setupMode") == Some("managed");
            let named = match setting("homePath") {
                Some(path) => Some(expand(path)),
                None if managed => None,
                None => variable("CODEX_HOME")?,
            };
            match named {
                Some(path) => Ok(path),
                // T3 finds a shared or managed home itself, under its own user's home.
                None if managed || setting("shadowHomePath").is_some() => {
                    Ok(location.user_home.join(".codex"))
                }
                None => Ok(user_home()?.join(".codex")),
            }
        }
        Harness::Agy => configured(None, "GEMINI_HOME", ".gemini"),
        Harness::Pi => {
            let path = configured(None, "PI_CODING_AGENT_DIR", ".pi/agent")?;
            // pi expands `~` itself, so to the home its instance runs in.
            match path.strip_prefix("~") {
                Ok(rest) => Ok(user_home()?.join(rest)),
                Err(_) => Ok(path),
            }
        }
        // A relative `XDG_DATA_HOME` counts for nothing.
        Harness::Opencode => match variable("XDG_DATA_HOME")?.filter(|data| data.is_absolute()) {
            Some(data) => Ok(data.join("opencode")),
            None => Ok(user_home()?.join(".local/share/opencode")),
        },
        // `GEMINI_CLI_HOME` stands in for the user's home, not for `.gemini`.
        Harness::GeminiCli => match variable("GEMINI_CLI_HOME")? {
            Some(home) => Ok(home.join(".gemini")),
            None => Ok(user_home()?.join(".gemini")),
        },
        Harness::Copilot => configured(None, "COPILOT_HOME", ".copilot"),
    }
}
