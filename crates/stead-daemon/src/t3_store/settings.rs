//! The provider instances in T3's `settings.json`, and where each one's Harness keeps its
//! files, as T3 0.1 lays them out.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{Harness, Location, Problems, ProviderInstance, count};

/// The drivers T3 has an instance of, under the driver's name, without being told.
const DEFAULT_INSTANCES: [&str; 3] = ["antigravity", "claudeAgent", "codex"];

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Settings {
    provider_instances: BTreeMap<String, Instance>,
    project_settings_overrides: BTreeMap<String, ProjectOverrides>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct ProjectOverrides {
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

/// The instances whose Harness Stead has, by id.
pub(super) fn instances(
    location: &Location,
    problems: &mut Problems,
) -> io::Result<Vec<ProviderInstance>> {
    let settings = match fs::read(location.userdata.join("settings.json")) {
        Ok(json) => serde_json::from_slice(&json).unwrap_or_else(|_| {
            count(problems, "T3's settings are not in the expected shape");
            Settings::default()
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Settings::default(),
        Err(error) => return Err(error),
    };

    // A Project's settings can add an instance, but not change one the settings already have.
    let mut all = settings.provider_instances;
    for overrides in settings.project_settings_overrides.into_values() {
        for (id, instance) in overrides.provider_instances {
            all.entry(id).or_insert(instance);
        }
    }
    for driver in DEFAULT_INSTANCES {
        all.entry(driver.to_owned()).or_insert_with(|| Instance {
            driver: driver.to_owned(),
            ..Instance::default()
        });
    }

    let mut instances = Vec::new();
    for (id, instance) in all {
        let Some(harness) = harness(&instance) else {
            continue;
        };
        match home(location, &id, harness, &instance) {
            Ok(home) => instances.push(ProviderInstance { id, harness, home }),
            Err(Secret) => count(problems, "a provider instance's home is stored as a secret"),
        }
    }
    Ok(instances)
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
        "agy" | "antigravity" => Some(Harness::Agy),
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

    // T3 expands `~` to its own user's home, in settings and variables alike.
    let expand = |path: &str| match path.strip_prefix('~') {
        Some("") => location.user_home.clone(),
        Some(rest) if rest.starts_with('/') => location.user_home.join(&rest[1..]),
        _ => location.user_home.join(path),
    };
    let variable = |name: &str| match instance.environment.iter().rfind(|v| v.name == name) {
        Some(variable) if variable.sensitive && variable.value.is_empty() => Err(Secret),
        Some(variable) if !variable.value.trim().is_empty() => {
            Ok(Some(expand(variable.value.trim())))
        }
        _ => Ok(None),
    };
    let setting = |field: &str| {
        let value = instance.config.get(field).and_then(Value::as_str);
        value.map(str::trim).filter(|value| !value.is_empty())
    };
    let user_home = || Ok(variable("HOME")?.unwrap_or_else(|| location.user_home.clone()));
    // What the settings say, or else the variable, or else the usual place.
    let first_of = |setting: Option<&str>, name: &str, usual: &str| match setting {
        Some(path) => Ok(expand(path)),
        None => match variable(name)? {
            Some(path) => Ok(path),
            None => Ok(user_home()?.join(usual)),
        },
    };

    match harness {
        Harness::Claude => first_of(setting("homePath"), "CLAUDE_CONFIG_DIR", ".claude"),
        // With a shadow home, T3 shares the sessions of the home the settings name.
        Harness::Codex if setting("shadowHomePath").is_some() => match setting("homePath") {
            Some(path) => Ok(expand(path)),
            None => Ok(user_home()?.join(".codex")),
        },
        Harness::Codex => first_of(setting("homePath"), "CODEX_HOME", ".codex"),
        Harness::Agy => first_of(None, "GEMINI_HOME", ".gemini"),
        Harness::Pi => first_of(None, "PI_CODING_AGENT_DIR", ".pi/agent"),
        Harness::Opencode => match variable("XDG_DATA_HOME")? {
            Some(data) => Ok(data.join("opencode")),
            None => Ok(user_home()?.join(".local/share/opencode")),
        },
        // `GEMINI_CLI_HOME` stands in for the user's home, not for `.gemini`.
        Harness::GeminiCli => match variable("GEMINI_CLI_HOME")? {
            Some(home) => Ok(home.join(".gemini")),
            None => Ok(user_home()?.join(".gemini")),
        },
        Harness::Copilot => first_of(None, "COPILOT_HOME", ".copilot"),
    }
}
