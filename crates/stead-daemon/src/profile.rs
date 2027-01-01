//! The Harness profiles: the ones in `[profiles.<slug>]`, and one for every Harness that Stead
//! knows, whose slug is the Harness's id.
//!
//! A profile in `steady.toml` with a Harness's id as its slug takes the place of that Harness's
//! own. The others are offered for Threads while their binary is on PATH.
//!
//! [`Profiles`] is all of them at one moment. The settings can change at any time, so ask
//! [`ProfileSource`] again for later ones. A profile's secrets are looked up when a Harness is
//! launched, so a new value of one applies from the next launch on. It doesn't replace a process
//! that runs, because the settings that refer to it stay the same.

use std::collections::BTreeMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use stead_harness::catalogue::{self, Harness, Protocol};
use stead_harness::launch::LaunchProfile;
use stead_harness::{AgyReader, ClaudeReader, GrowthCheck, PiReader};
use stead_protocol::request::{ErrorCode, RequestError};

use crate::settings::Settings;
use crate::settings::files::SettingsFiles;
use crate::settings::secrets::UnresolvedSecret;
use crate::settings::sections::{AgyAuth, Profile, Threads};
use crate::settings::watch::LiveSettings;

/// The slug of the profile that a Thread runs under when neither the user nor the settings name
/// one.
pub const IMPLICIT_CLAUDE: &str = "claude";

/// Looks up a variable of Steady's environment. Tests have an environment of their own.
pub type Variables = Arc<dyn Fn(&str) -> Option<OsString> + Send + Sync>;

/// The variables of the environment that this process runs in.
pub fn process_variables() -> Variables {
    Arc::new(|name| env::var_os(name))
}

/// Where the profiles come from.
#[derive(Clone)]
pub struct ProfileSource {
    /// The settings that apply.
    pub settings: LiveSettings,
    /// Their files, for the secret store.
    pub files: Arc<SettingsFiles>,
    /// Steady's environment.
    pub variables: Variables,
}

impl ProfileSource {
    /// The profiles now.
    pub fn current(&self) -> Profiles {
        Profiles {
            settings: self.settings.current(),
            files: Arc::clone(&self.files),
            variables: Arc::clone(&self.variables),
        }
    }
}

/// The Harness profiles at one moment.
pub struct Profiles {
    settings: Arc<Settings>,
    files: Arc<SettingsFiles>,
    variables: Variables,
}

impl Profiles {
    /// Builds [`Profiles`] directly from loaded settings, files, and environment variables (used
    /// for offline operations such as `steady stop --all` when Steady is not running).
    pub(crate) fn from_settings(
        settings: Arc<Settings>,
        files: Arc<SettingsFiles>,
        variables: Variables,
    ) -> Self {
        Self {
            settings,
            files,
            variables,
        }
    }
}

/// A Harness profile, with the Harness it runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HarnessProfile {
    /// Its slug.
    pub slug: String,
    /// The Harness.
    pub harness: &'static Harness,
    /// What the settings say about it.
    pub settings: Profile,
}

/// What two profiles must share for a Thread to switch between them and keep its Harness
/// session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContinuationKey {
    /// The Harness's id.
    pub harness: String,
    /// The directory that the Harness keeps its sessions in.
    pub home_dir: PathBuf,
}

impl fmt::Display for ContinuationKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}:{}",
            self.harness,
            self.home_dir.components().collect::<PathBuf>().display()
        )
    }
}

impl Profiles {
    /// All the settings.
    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// What the settings say about Threads.
    pub fn threads(&self) -> &Threads {
        self.settings.get()
    }

    /// What the settings say about Threads, with any overrides for the Project at `project_path`.
    pub fn threads_for(&self, project_path: Option<&str>) -> &Threads {
        match project_path {
            Some(path) => self.settings.for_project(path),
            None => self.settings.get(),
        }
    }

    /// The profile with this slug, whether or not it can run a Thread.
    pub fn find(&self, slug: &str) -> Result<HarnessProfile, ProfileError> {
        let settings = self.settings.profiles().get(slug).cloned();
        let id = match &settings {
            Some(settings) => settings.harness.as_deref().unwrap_or(slug),
            None => slug,
        };
        let Some(harness) = catalogue::harness(id) else {
            return Err(match settings {
                Some(_) => ProfileError::UnknownHarness {
                    slug: slug.to_owned(),
                    harness: id.to_owned(),
                },
                None => ProfileError::Unknown(slug.to_owned()),
            });
        };
        Ok(HarnessProfile {
            slug: slug.to_owned(),
            harness,
            settings: settings.unwrap_or_default(),
        })
    }

    /// The profile with this slug, if a Thread can run under it.
    pub fn offered(&self, slug: &str) -> Result<HarnessProfile, ProfileError> {
        let profile = self.find(slug)?;
        if !profile.settings.enabled {
            return Err(ProfileError::TurnedOff(slug.to_owned()));
        }
        self.check_home(&profile)?;
        self.binary(&profile)?;
        Ok(profile)
    }

    /// Every profile that a Thread can run under: the ones in the settings by their slugs, then
    /// the Harnesses' own.
    pub fn all_offered(&self) -> Vec<HarnessProfile> {
        let all = self.all().into_iter();
        all.filter_map(|profile| self.offered(&profile.slug).ok())
            .collect()
    }

    /// Every profile whose Harness Stead knows, whether or not it can run a Thread, in the order of
    /// [`all_offered`](Self::all_offered).
    pub fn all(&self) -> Vec<HarnessProfile> {
        let configured = self.settings.profiles();
        let own = catalogue::HARNESSES.iter().map(|harness| harness.id);
        let own = own.filter(|id| !configured.contains_key(*id));
        configured
            .keys()
            .map(String::as_str)
            .chain(own)
            .filter_map(|slug| self.find(slug).ok())
            .collect()
    }

    /// Whether the profile with this slug is in the settings.
    pub fn is_configured(&self, slug: &str) -> bool {
        self.settings.profiles().contains_key(slug)
    }

    /// Whether `profile` is enabled and either configured in `steady.toml` or offered on PATH.
    pub fn is_active(&self, profile: &HarnessProfile) -> bool {
        profile.settings.enabled
            && (self.is_configured(&profile.slug) || self.offered(&profile.slug).is_ok())
    }

    /// The user's home directory, to launch what belongs to no Thread in, or the root directory
    /// without one.
    pub fn user_home(&self) -> PathBuf {
        (self.variables)("HOME")
            .map(PathBuf::from)
            .filter(|home| home.is_absolute() && home.is_dir())
            .unwrap_or_else(|| "/".into())
    }

    /// The Continuation key of a profile.
    pub fn continuation_key(&self, profile: &HarnessProfile) -> ContinuationKey {
        ContinuationKey {
            harness: profile.harness.id.to_owned(),
            home_dir: self.home_dir(profile),
        }
    }

    /// The Continuation key of the only sessions that Steady started before it kept the keys:
    /// Claude's, in Claude's own home.
    pub fn first_continuation_key(&self) -> ContinuationKey {
        let harness = catalogue::harness(IMPLICIT_CLAUDE).expect("Stead knows Claude");
        self.continuation_key(&HarnessProfile::own(harness))
    }

    /// Whose usage a profile counts as.
    pub fn billing_account(&self, profile: &HarnessProfile) -> String {
        match &profile.settings.usage.account {
            Some(account) => account.clone(),
            None => self.continuation_key(profile).to_string(),
        }
    }

    /// The session reader that can check a session with this Continuation key for external
    /// writes, if Stead has one for its Harness. `profile_slug` supplies any profile-specific
    /// environment variables (such as `HOME` or `PI_CODING_AGENT_SESSION_DIR`) when it shares
    /// `key`.
    pub fn growth_reader(
        &self,
        key: &ContinuationKey,
        profile_slug: &str,
    ) -> Option<Box<dyn GrowthCheck>> {
        let matching = self
            .find(profile_slug)
            .ok()
            .filter(|profile| self.continuation_key(profile) == *key);
        let env_var = |name: &str| {
            let value = match &matching {
                Some(profile) => self.variable(profile, name),
                None => (self.variables)(name),
            };
            value.filter(|value| !value.is_empty()).map(PathBuf::from)
        };
        match key.harness.as_str() {
            "agy" => Some(Box::new(AgyReader::new(agy_data_dir(
                &key.home_dir,
                matching.as_ref(),
            )))),
            "claude" => Some(Box::new(ClaudeReader::new(&key.home_dir))),
            "pi" => {
                let mut reader = PiReader::new(&key.home_dir);
                if let Some(user_home) = env_var("HOME") {
                    reader = reader.with_user_home(user_home);
                }
                if let Some(session_dir) = env_var("PI_CODING_AGENT_SESSION_DIR") {
                    reader = reader.with_session_dir(session_dir);
                }
                Some(Box::new(reader))
            }
            _ => None,
        }
    }

    /// What a profile sets for everything it launches, with its secrets looked up.
    pub fn resolve(&self, profile: &HarnessProfile) -> Result<LaunchProfile, ProfileError> {
        let HarnessProfile {
            slug,
            harness,
            settings,
        } = profile;
        let secret = |setting: String, value| {
            let secrets = self.files.secrets();
            secrets
                .resolve(value)
                .map_err(|error| ProfileError::Secret {
                    setting: format!("profiles.{slug}.{setting}"),
                    error,
                })
        };
        let mut env: BTreeMap<String, String> = harness
            .env
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        for (name, value) in &settings.env {
            env.insert(name.clone(), secret(format!("env.{name}"), value)?);
        }
        let api_key = settings
            .api_key
            .as_ref()
            .map(|key| secret("api_key".to_owned(), key))
            .transpose()?;
        let auth_method = settings.auth_method.map(|auth| match auth {
            AgyAuth::Personal => stead_harness::AgyAuth::Personal,
            AgyAuth::Business => stead_harness::AgyAuth::Business,
            AgyAuth::ApiKey => stead_harness::AgyAuth::ApiKey,
            AgyAuth::AgentPlatform => stead_harness::AgyAuth::AgentPlatform,
        });
        let gcp_project = settings.gcp_project.clone();
        let gcp_location = settings.gcp_location.clone();
        self.check_home(profile)?;
        let needs_agy_settings = harness.id == "agy"
            && (auth_method.is_some()
                || gcp_project.as_deref().is_some_and(|s| !s.trim().is_empty())
                || gcp_location
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty())
                || api_key.is_some());
        let mut home_dir =
            (settings.home.is_some() || needs_agy_settings).then(|| self.home_dir(profile));
        if harness.protocol == Protocol::Acp
            && let Some(home) = &harness.home
            && let Some(variable) = home.variable
            && let Some(dir) = home_dir.take()
        {
            // Generic ACP has no way of its own to tell an agent its home, so its adapter takes
            // none. Harnesses with `variable: None` (such as `agy`) receive `home_dir` directly.
            let dir = dir.into_os_string().into_string();
            let dir = dir.map_err(|_| ProfileError::RelativeHome(slug.clone()))?;
            env.insert(variable.to_owned(), dir);
        }
        let own_args = harness.args.iter().map(|arg| (*arg).to_owned());
        Ok(LaunchProfile {
            binary: Some(self.binary(profile)?),
            extra_args: own_args.chain(settings.args.iter().cloned()).collect(),
            env,
            home_dir,
            api_key,
            auth_method,
            gcp_project,
            gcp_location,
        })
    }

    /// Refuses a home that a profile's Harness can't have.
    fn check_home(&self, profile: &HarnessProfile) -> Result<(), ProfileError> {
        if profile.settings.home.is_none() {
            return Ok(());
        }
        if profile.harness.home.is_none() {
            return Err(ProfileError::UnsupportedHome(profile.slug.clone()));
        }
        if !self.home_dir(profile).is_absolute() {
            return Err(ProfileError::RelativeHome(profile.slug.clone()));
        }
        Ok(())
    }

    /// The directory that a profile's Harness keeps its sessions in. Where Stead doesn't know it,
    /// this is the user's home directory, which is what the Harness finds its own by.
    fn home_dir(&self, profile: &HarnessProfile) -> PathBuf {
        if let Some(home) = &profile.settings.home {
            return self.expand(home);
        }
        let user_home = PathBuf::from(self.variable(profile, "HOME").unwrap_or_default());
        match &profile.harness.home {
            Some(home) => match home.variable.and_then(|var| self.variable(profile, var)) {
                Some(dir) if !dir.is_empty() => dir.into(),
                _ => user_home.join(home.default),
            },
            None => user_home,
        }
    }

    /// Steady's environment variables.
    pub(crate) fn variables(&self) -> &Variables {
        &self.variables
    }

    /// A variable of the environment that a profile's Harness gets. One whose secret can't be
    /// found counts as Steady's own: nothing is launched without the secret.
    pub(crate) fn variable(&self, profile: &HarnessProfile, name: &str) -> Option<OsString> {
        let own = profile.settings.env.get(name);
        own.and_then(|value| self.files.secrets().resolve(value).ok())
            .map(OsString::from)
            .or_else(|| (self.variables)(name))
    }

    /// The binary a profile runs.
    pub fn binary(&self, profile: &HarnessProfile) -> Result<PathBuf, ProfileError> {
        let binary = match (&profile.settings.binary_path, profile.harness.binary) {
            (Some(path), _) => self.expand(path),
            (None, Some(name)) => name.into(),
            (None, None) => return Err(ProfileError::NoBinary(profile.slug.clone())),
        };
        let found = if binary.components().count() > 1 {
            Some(binary.clone()).filter(|path| path.is_absolute() && is_executable(path))
        } else {
            let path = self.variable(profile, "PATH").unwrap_or_default();
            find_on_path(&binary, &path)
        };
        found.ok_or_else(|| ProfileError::MissingBinary {
            slug: profile.slug.clone(),
            binary,
        })
    }

    /// A path from the settings, where `~` is the user's home directory.
    fn expand(&self, path: &str) -> PathBuf {
        expand_home(path, &self.variables)
    }
}

/// The directory in the agy home `home` that `profile` has agy keep its conversations in, which is
/// agy's own unless the profile's arguments name another. T3 Code names one. A Continuation key has
/// only the home, so profiles that share a home have to name the same directory for a Thread to go
/// on in its session under either.
pub(crate) fn agy_data_dir(home: &Path, profile: Option<&HarnessProfile>) -> PathBuf {
    let args = profile.map_or(&[][..], |profile| &profile.settings.args);
    home.join(stead_harness::agy::data_dir(args))
}

/// The program called `name` in the first directory of `path`, a PATH, that has it.
pub(crate) fn find_on_path(name: impl AsRef<Path>, path: &OsStr) -> Option<PathBuf> {
    env::split_paths(path)
        .map(|dir| dir.join(&name))
        .find(|path| path.is_absolute() && is_executable(path))
}

/// `path`, where `~` is the home directory that `variables` name.
pub(crate) fn expand_home(path: &str, variables: &Variables) -> PathBuf {
    let home = || PathBuf::from(variables("HOME").unwrap_or_default());
    match path.strip_prefix('~') {
        Some("") => home(),
        Some(rest) if rest.starts_with('/') => home().join(&rest[1..]),
        _ => path.into(),
    }
}

impl HarnessProfile {
    /// The profile that a Harness has unless the settings have one with its id.
    pub fn own(harness: &'static Harness) -> Self {
        Self {
            slug: harness.id.to_owned(),
            harness,
            settings: Profile::default(),
        }
    }

    /// Stead's fixed instructions text for this profile, or `None` when `instructions.stead` is
    /// turned off.
    pub fn stead_instructions(&self) -> Option<String> {
        self.settings
            .instructions
            .stead
            .then(stead_harness::instructions::build)
    }

    /// A fingerprint of the settings that a running process has to be replaced for when they
    /// change: all of them, but not the name and the color, which only the user sees.
    ///
    /// It covers whatever settings a profile has. One that has its default leaves no trace, so a
    /// Steady that knows more settings gives the same fingerprint.
    pub fn fingerprint(&self) -> String {
        let shown = ["name", "color"];
        let default = fields(&Profile::default());
        let mut changed = fields(&self.settings);
        changed.retain(|name, value| {
            !shown.contains(&name.as_str()) && default.get(name) != Some(value)
        });
        // Without it, the slug names the Harness.
        changed.insert("harness".to_owned(), self.harness.id.into());
        let text = serde_json::to_vec(&changed).expect("settings are JSON");
        let hash = Sha256::digest(&text);
        hash.iter().map(|byte| format!("{byte:02x}")).collect()
    }
}

fn fields(profile: &Profile) -> BTreeMap<String, Value> {
    let Ok(Value::Object(fields)) = serde_json::to_value(profile) else {
        unreachable!("a profile is a table");
    };
    fields.into_iter().collect()
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

/// Why a profile can't run a Thread. What it displays as never has a secret in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProfileError {
    /// There is none with this slug.
    Unknown(String),
    /// Stead doesn't know its Harness.
    UnknownHarness {
        /// Its slug.
        slug: String,
        /// What the settings call the Harness.
        harness: String,
    },
    /// The settings turn it off.
    TurnedOff(String),
    /// It has no `binary_path`, and its Harness has no binary of its own.
    NoBinary(String),
    /// Its binary isn't there.
    MissingBinary {
        /// Its slug.
        slug: String,
        /// The binary: a name to find on PATH, or a path.
        binary: PathBuf,
    },
    /// It has a `home`, and Stead doesn't know how to give its Harness one.
    UnsupportedHome(String),
    /// Its `home` isn't an absolute path.
    RelativeHome(String),
    /// One of its secrets can't be looked up.
    Secret {
        /// The setting that refers to it.
        setting: String,
        /// Why not.
        error: UnresolvedSecret,
    },
}

impl fmt::Display for ProfileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unknown(slug) => write!(f, "there is no Harness profile `{slug}`"),
            Self::UnknownHarness { slug, harness } => write!(
                f,
                "the Harness profile `{slug}` is for `{harness}`, which Stead doesn't know"
            ),
            Self::TurnedOff(slug) => write!(f, "the Harness profile `{slug}` is turned off"),
            Self::NoBinary(slug) => {
                write!(f, "the Harness profile `{slug}` needs a `binary_path`")
            }
            Self::MissingBinary { slug, binary } => {
                let binary_name = binary.display();
                write!(f, "the Harness profile `{slug}` runs `{binary_name}`, ")?;
                if binary.components().count() > 1 {
                    f.write_str("which isn't the absolute path of a program")
                } else {
                    f.write_str("which isn't on Steady's PATH")
                }
            }
            Self::UnsupportedHome(slug) => write!(
                f,
                "Stead can't give the Harness of the profile `{slug}` a `home`; set the variable \
                 it goes by in `profiles.{slug}.env`"
            ),
            Self::RelativeHome(slug) => {
                write!(f, "`profiles.{slug}.home` has to be an absolute path")
            }
            Self::Secret { setting, error } => write!(f, "`{setting}` has no value: {error}"),
        }
    }
}

impl std::error::Error for ProfileError {}

impl From<ProfileError> for RequestError {
    fn from(error: ProfileError) -> Self {
        let code = match error {
            ProfileError::Unknown(_) => ErrorCode::UnknownProfile,
            _ => ErrorCode::ProfileUnavailable,
        };
        Self::new(code, error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::random;
    use crate::settings::registry;

    /// A scratch directory with a `bin` that is all of PATH.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let root = env::temp_dir().join(format!("stead-profiles-{}", random::uuid().unwrap()));
            fs::create_dir_all(root.join("bin")).unwrap();
            Self(root)
        }

        fn install(&self, name: &str) -> PathBuf {
            let path = self.0.join("bin").join(name);
            fs::write(&path, "").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            path
        }

        /// The profiles with `text` as the `steady.toml`.
        fn profiles(&self, text: &str) -> Profiles {
            let file = |name| self.0.join(name);
            let files = SettingsFiles::new(file("steady.toml"), file("secrets.json"), registry());
            let bin = file("bin");
            Profiles {
                settings: Arc::new(registry().load(text, &Default::default()).unwrap()),
                files: Arc::new(files),
                variables: Arc::new(move |name| match name {
                    "PATH" => Some(bin.clone().into()),
                    "HOME" => Some("/home/dev".into()),
                    _ => None,
                }),
            }
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn slugs(profiles: &Profiles) -> Vec<String> {
        let offered = profiles.all_offered().into_iter();
        offered.map(|profile| profile.slug).collect()
    }

    #[test]
    fn a_harness_has_a_profile_of_its_own_while_its_binary_is_on_path() {
        let scratch = Scratch::new();
        assert_eq!(slugs(&scratch.profiles("")), Vec::<String>::new());
        let muse = scratch.install("muse");
        scratch.install("claude");
        // Not a program.
        fs::write(scratch.0.join("bin/pi"), "").unwrap();
        fs::create_dir(scratch.0.join("bin/kimi")).unwrap();
        let profiles = scratch.profiles("");
        assert_eq!(slugs(&profiles), ["claude", "muse"]);

        let muse_profile = profiles.offered("muse").unwrap();
        let launch = profiles.resolve(&muse_profile).unwrap();
        assert_eq!(launch.binary, Some(muse));
        assert_eq!(launch.extra_args, ["acp"]);
        assert_eq!(launch.env["MUSE_EXPERIMENTAL_ACP"], "on");
        assert_eq!(
            profiles.offered("nobody"),
            Err(ProfileError::Unknown("nobody".to_owned()))
        );
        assert_eq!(
            profiles.offered("pi").unwrap_err().to_string(),
            "the Harness profile `pi` runs `pi`, which isn't on Steady's PATH"
        );
    }

    #[test]
    fn a_configured_profile_sets_how_its_harness_is_launched() {
        let scratch = Scratch::new();
        scratch.install("claude");
        let own = scratch.install("own-claude");
        let profiles = scratch.profiles(&format!(
            r#"
            [profiles.work]
            harness = "claude"
            binary_path = "{}"
            args = ["--verbose"]
            home = "~/.claude-work"
            api_key = {{ secret = "key" }}
            env = {{ TOKEN = {{ secret = "token" }}, PLAIN = "text" }}

            [profiles.claude]
            enabled = false

            [profiles.agent]
            harness = "acp"

            [profiles.odd]
            harness = "nobody"
            "#,
            own.display()
        ));
        assert_eq!(slugs(&profiles), ["work"]);
        let work = profiles.offered("work").unwrap();
        assert_eq!(
            profiles.resolve(&work).unwrap_err().to_string(),
            "`profiles.work.env.TOKEN` has no value: the secret store has no secret `token`"
        );
        for (name, value) in [("token", "t0k3n"), ("key", "k3y")] {
            profiles.files.secrets().set(name, value).unwrap();
        }
        assert_eq!(
            profiles.resolve(&work).unwrap(),
            LaunchProfile {
                binary: Some(own),
                extra_args: vec!["--verbose".to_owned()],
                env: [("PLAIN", "text"), ("TOKEN", "t0k3n")]
                    .map(|(name, value)| (name.to_owned(), value.to_owned()))
                    .into(),
                home_dir: Some("/home/dev/.claude-work".into()),
                api_key: Some("k3y".to_owned()),
                auth_method: None,
                gcp_project: None,
                gcp_location: None,
            }
        );
        for (slug, problem) in [
            ("claude", "the Harness profile `claude` is turned off"),
            ("agent", "the Harness profile `agent` needs a `binary_path`"),
            (
                "odd",
                "the Harness profile `odd` is for `nobody`, which Stead doesn't know",
            ),
        ] {
            assert_eq!(profiles.offered(slug).unwrap_err().to_string(), problem);
        }
    }

    #[test]
    fn profiles_share_a_continuation_key_with_the_same_harness_and_home() {
        let scratch = Scratch::new();
        let profiles = scratch.profiles(
            r#"
            [profiles.same]
            harness = "claude"
            home = "~/.claude/"
            args = ["--verbose"]

            [profiles.variable]
            harness = "claude"
            env.CLAUDE_CONFIG_DIR = "/home/dev/.claude"

            [profiles.work]
            harness = "claude"
            home = "/home/dev/.claude-work"
            usage.account = "work"

            [profiles.elsewhere]
            harness = "claude"
            env.HOME = "/home/other"

            [profiles.codex-work]
            harness = "codex"
            env.CODEX_HOME = "/home/dev/.codex-work"
            "#,
        );
        let key = |slug| profiles.continuation_key(&profiles.find(slug).unwrap());
        assert_eq!(key("claude"), profiles.first_continuation_key());
        for (slug, home) in [
            ("claude", "/home/dev/.claude"),
            ("same", "/home/dev/.claude"),
            ("variable", "/home/dev/.claude"),
            ("work", "/home/dev/.claude-work"),
            ("elsewhere", "/home/other/.claude"),
            ("pi", "/home/dev/.pi/agent"),
            ("codex", "/home/dev/.codex"),
            ("codex-work", "/home/dev/.codex-work"),
        ] {
            assert_eq!(key(slug).home_dir, Path::new(home), "{slug}");
        }
        assert_ne!(key("gemini"), key("opencode"));

        let account = |slug| profiles.billing_account(&profiles.find(slug).unwrap());
        assert_eq!(account("claude"), "claude:/home/dev/.claude");
        assert_eq!(account("work"), "work");
    }

    #[test]
    fn a_home_is_set_the_way_its_harness_takes_it() {
        let scratch = Scratch::new();
        for name in ["codex-acp", "gemini"] {
            scratch.install(name);
        }
        let profiles = scratch.profiles(
            r#"
            [profiles.work]
            harness = "codex"
            home = "~/.codex-work"

            [profiles.relative]
            harness = "codex"
            home = "here"

            [profiles.gemini]
            home = "~/.gemini-work"
            "#,
        );
        let launch = profiles
            .resolve(&profiles.offered("work").unwrap())
            .unwrap();
        assert_eq!(launch.env["CODEX_HOME"], "/home/dev/.codex-work");
        assert_eq!(launch.home_dir, None);
        for (slug, problem) in [
            (
                "relative",
                ProfileError::RelativeHome("relative".to_owned()),
            ),
            ("gemini", ProfileError::UnsupportedHome("gemini".to_owned())),
        ] {
            assert_eq!(profiles.offered(slug), Err(problem));
        }
    }

    #[test]
    fn a_fingerprint_changes_with_every_setting_but_the_name_and_the_color() {
        let scratch = Scratch::new();
        let fingerprint = |settings: &str| {
            let profiles = scratch.profiles(&format!("[profiles.claude]\n{settings}"));
            profiles.find("claude").unwrap().fingerprint()
        };
        let plain = scratch.profiles("").find("claude").unwrap().fingerprint();
        for same in [
            "",
            "name = \"Mine\"\ncolor = \"blue\"",
            "enabled = true\nharness = \"claude\"\nargs = []\nmcp.stead = true\ninstructions.stead = true",
        ] {
            assert_eq!(fingerprint(same), plain, "{same}");
        }
        let mut others = vec![plain];
        for other in [
            "args = [\"--verbose\"]",
            "home = \"/elsewhere\"",
            "env.TOKEN = \"a\"",
            "env.TOKEN = { secret = \"a\" }",
            "favorite_models = [\"opus\"]",
            "usage.account = \"work\"",
            "mcp.stead = false",
            "instructions.stead = false",
            "harness = \"pi\"",
        ] {
            let other = fingerprint(other);
            assert!(!others.contains(&other));
            others.push(other);
        }
    }

    #[test]
    fn every_catalogue_acp_harness_activates_on_path_with_its_own_continuation_key() {
        let harnesses = [
            ("gemini", "gemini", &["--acp"][..], None),
            ("opencode", "opencode", &["acp"][..], None),
            ("copilot", "copilot", &["--acp"][..], None),
            ("grok", "grok", &["agent", "stdio"][..], None),
            ("freehand", "freehand", &["acp"][..], None),
            ("amp", "amp-acp", &[][..], None),
            ("codex", "codex-acp", &[][..], None),
            ("cursor", "cursor-agent", &["acp"][..], None),
            (
                "muse",
                "muse",
                &["acp"][..],
                Some(("MUSE_EXPERIMENTAL_ACP", "on")),
            ),
            ("kiro", "kiro-cli", &["acp"][..], None),
            ("fx", "fx", &["acp"][..], None),
            ("devin", "devin", &["acp"][..], None),
            (
                "droid",
                "droid",
                &["exec", "--output-format", "acp-daemon"][..],
                None,
            ),
            ("kimi", "kimi", &["acp"][..], None),
            ("omp", "omp", &["acp"][..], None),
        ];
        let scratch = Scratch::new();
        assert!(slugs(&scratch.profiles("")).is_empty());

        for (_, binary, _, _) in harnesses {
            scratch.install(binary);
        }
        let profiles = scratch.profiles("");
        let offered = slugs(&profiles);
        let mut keys = Vec::new();
        for (id, binary, args, env) in harnesses {
            assert!(offered.contains(&id.to_owned()), "missing {id}");
            let profile = profiles.offered(id).unwrap();
            let launch = profiles.resolve(&profile).unwrap();
            assert_eq!(
                launch.binary,
                Some(scratch.0.join("bin").join(binary)),
                "{id}"
            );
            assert_eq!(launch.extra_args, args, "{id}");
            if let Some((var, value)) = env {
                assert_eq!(launch.env.get(var).map(String::as_str), Some(value), "{id}");
            } else {
                assert!(launch.env.is_empty(), "{id}: {:?}", launch.env);
            }
            let key = profiles.continuation_key(&profile);
            assert!(!keys.contains(&key), "duplicate continuation key for {id}");
            keys.push(key);
        }
        // Plain `acp` has no built-in binary and is never offered implicitly.
        assert!(!offered.contains(&"acp".to_owned()));
    }

    #[test]
    fn plain_acp_profile_supplies_its_own_binary_args_and_env() {
        let scratch = Scratch::new();
        let binary = scratch.install("my-acp-agent");
        let profiles = scratch.profiles(&format!(
            r#"
            [profiles.custom]
            harness = "acp"
            binary_path = "{}"
            args = ["--stdio", "--quiet"]
            env = {{ CUSTOM_FLAG = "yes" }}
            "#,
            binary.display()
        ));
        let profile = profiles.offered("custom").unwrap();
        let launch = profiles.resolve(&profile).unwrap();
        assert_eq!(launch.binary, Some(binary));
        assert_eq!(launch.extra_args, ["--stdio", "--quiet"]);
        assert_eq!(launch.env["CUSTOM_FLAG"], "yes");
        assert_eq!(launch.home_dir, None);
    }

    #[test]
    fn fx_home_maps_into_fx_home_env_and_separates_continuation_keys() {
        let scratch = Scratch::new();
        scratch.install("fx");
        let profiles = scratch.profiles(
            r#"
            [profiles.fx-work]
            harness = "fx"
            home = "~/.fx-work"
            "#,
        );
        let default_key = profiles.continuation_key(&profiles.offered("fx").unwrap());
        let work_profile = profiles.offered("fx-work").unwrap();
        let work_key = profiles.continuation_key(&work_profile);
        let launch = profiles.resolve(&work_profile).unwrap();
        assert_eq!(launch.env["FX_HOME"], "/home/dev/.fx-work");
        assert_eq!(launch.home_dir, None);
        assert_eq!(default_key.home_dir, Path::new("/home/dev/.fx"));
        assert_eq!(work_key.home_dir, Path::new("/home/dev/.fx-work"));
        assert_ne!(default_key, work_key);
    }

    #[test]
    fn agy_profile_keeps_home_dir_and_passes_auth_gcp_and_api_key() {
        let scratch = Scratch::new();
        scratch.install("agy");
        let profiles = scratch.profiles(
            r#"
            [profiles.agy-work]
            harness = "agy"
            home = "~/.gemini-work"
            auth_method = "api_key"
            gcp_project = "proj-1"
            gcp_location = "us-central1"
            api_key = { secret = "agy_key" }

            [profiles.agy-default-auth]
            harness = "agy"
            auth_method = "personal"
            "#,
        );
        profiles.files.secrets().set("agy_key", "k-agy").unwrap();
        let work = profiles.offered("agy-work").unwrap();
        let launch = profiles.resolve(&work).unwrap();
        assert_eq!(launch.home_dir, Some("/home/dev/.gemini-work".into()));
        assert!(!launch.env.contains_key("GEMINI_HOME"));
        assert_eq!(launch.auth_method, Some(stead_harness::AgyAuth::ApiKey));
        assert_eq!(launch.gcp_project.as_deref(), Some("proj-1"));
        assert_eq!(launch.gcp_location.as_deref(), Some("us-central1"));
        assert_eq!(launch.api_key.as_deref(), Some("k-agy"));
        assert!(launch.extra_args.is_empty());

        let default_auth = profiles.offered("agy-default-auth").unwrap();
        let default_launch = profiles.resolve(&default_auth).unwrap();
        assert_eq!(default_launch.home_dir, Some("/home/dev/.gemini".into()));
        assert_eq!(
            default_launch.auth_method,
            Some(stead_harness::AgyAuth::Personal)
        );

        // `GEMINI_HOME` is ignored by agy and must not divert `home_dir` or `continuation_key`.
        let mut with_gemini_home = scratch.profiles(
            r#"
            [profiles.agy-plain]
            harness = "agy"

            [profiles.agy-auth]
            harness = "agy"
            auth_method = "personal"
            "#,
        );
        let bin = scratch.0.join("bin");
        with_gemini_home.variables = Arc::new(move |name| match name {
            "PATH" => Some(bin.clone().into()),
            "HOME" => Some("/home/dev".into()),
            "GEMINI_HOME" => Some("/custom/gemini".into()),
            _ => None,
        });
        let plain = with_gemini_home.offered("agy-plain").unwrap();
        let auth = with_gemini_home.offered("agy-auth").unwrap();
        assert_eq!(
            with_gemini_home.continuation_key(&plain).home_dir,
            Path::new("/home/dev/.gemini")
        );
        assert_eq!(
            with_gemini_home.continuation_key(&auth).home_dir,
            Path::new("/home/dev/.gemini")
        );
        assert_eq!(
            with_gemini_home.resolve(&auth).unwrap().home_dir,
            Some("/home/dev/.gemini".into())
        );
    }

    #[test]
    fn growth_reader_covers_agy_claude_and_pi_with_their_configured_homes() {
        let scratch = Scratch::new();
        let pi_sessions = scratch.0.join("custom-pi-sessions");
        let profiles = scratch.profiles(&format!(
            r#"
            [profiles.pi-custom]
            harness = "pi"
            env.PI_CODING_AGENT_SESSION_DIR = "{}"
            "#,
            pi_sessions.display()
        ));
        for slug in ["agy", "claude", "pi", "pi-custom"] {
            let key = profiles.continuation_key(&profiles.find(slug).unwrap());
            assert!(
                profiles.growth_reader(&key, slug).is_some(),
                "expected a GrowthCheck reader for {slug}"
            );
        }
        for slug in ["gemini", "codex", "opencode", "copilot"] {
            let key = profiles.continuation_key(&profiles.find(slug).unwrap());
            assert!(
                profiles.growth_reader(&key, slug).is_none(),
                "unexpected GrowthCheck reader for {slug}"
            );
        }
    }

    #[test]
    fn agy_keeps_its_conversations_where_its_arguments_say() {
        let dir = |args: &[&str]| {
            let mut profile = HarnessProfile::own(catalogue::harness("agy").unwrap());
            profile.settings.args = args.iter().map(|arg| (*arg).to_owned()).collect();
            agy_data_dir(Path::new("/home/agy"), Some(&profile))
        };
        assert_eq!(dir(&[]), Path::new("/home/agy/antigravity-cli"));
        assert_eq!(dir(&["--sandbox"]), Path::new("/home/agy/antigravity-cli"));
        for args in [
            &["--sandbox", "--app-data-dir", "antigravity-acp"][..],
            &["--app-data-dir=antigravity-acp"],
            &["--app-data-dir", "other", "--app-data-dir=antigravity-acp"],
            &["--app-data-dir=antigravity-acp", "--app-data-dir="],
        ] {
            assert_eq!(dir(args), Path::new("/home/agy/antigravity-acp"));
        }
        assert_eq!(
            dir(&["--app-data-dir=/elsewhere"]),
            Path::new("/home/agy/antigravity-cli")
        );
        let unknown = agy_data_dir(Path::new("/home/agy"), None);
        assert_eq!(unknown, Path::new("/home/agy/antigravity-cli"));
    }
}
