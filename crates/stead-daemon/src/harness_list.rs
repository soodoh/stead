//! `harness_list`: every Harness that Stead knows, whether it is installed, and in which version.
//!
//! A Harness says its version when its binary is run, which can take a second or more. So
//! [`HarnessList`] asks all of them at once and keeps the answers for `KEPT_FOR`. It asks again at
//! once when a binary was replaced, and after a sign-in.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use stead_harness::LaunchSpec;
use stead_harness::capabilities::{TestedVersionRange, VersionCheck};
use stead_harness::catalogue;
use stead_harness::launch::{ProbeKind, ProbeLaunchRequest, ProbeReport};
use stead_protocol::Timestamp;
use stead_protocol::harness::{HarnessBinary, HarnessInfo, HarnessProfileInfo};

use crate::connections::Clock;
use crate::harnesses::adapter::{self, HarnessAdapter};
use crate::profile::{HarnessProfile, ProfileError, ProfileSource, Profiles};
use crate::projects::git;
use crate::upgrade::Upgrader;

/// How long a Harness may take to say its version.
const TIMEOUT: Duration = Duration::from_secs(10);

/// How long an answer is kept. It is short, because a binary that only starts another one, such as
/// a version manager's shim, stays the same when that one is upgraded.
const KEPT_FOR: Duration = Duration::from_secs(60);

/// Finds out about the Harnesses, and keeps their versions for a while.
pub struct HarnessList {
    profiles: ProfileSource,
    clock: Clock,
    upgrader: Arc<Upgrader>,
    /// By [`Probe::key`].
    versions: Mutex<BTreeMap<String, KeptVersion>>,
}

struct KeptVersion {
    version: String,
    asked_at: Timestamp,
}

/// How to ask a Harness for its version.
struct Probe {
    adapter: HarnessAdapter,
    spec: LaunchSpec,
    /// It is the same for two profiles that ask the same binary the same way. It is a hash, because
    /// a profile's environment can have secrets in it.
    key: String,
}

/// A profile's binary, and how to ask it for its version if the profile can be launched.
enum Looked {
    Found(PathBuf, Option<Probe>),
    Missing(Option<PathBuf>),
}

impl HarnessList {
    /// Finds the Harnesses with `profiles`. `upgrader` is held off while one is being started.
    pub fn new(profiles: ProfileSource, clock: Clock, upgrader: Arc<Upgrader>) -> Self {
        Self {
            profiles,
            clock,
            upgrader,
            versions: Mutex::default(),
        }
    }

    /// Every Harness that Stead knows. It takes as long as the slowest one that has to be asked for
    /// its version. Once `is_stopping`, it goes on without the versions.
    pub fn list(&self, is_stopping: &(dyn Fn() -> bool + Sync)) -> Vec<HarnessInfo> {
        let profiles = self.profiles.current();
        let look = |profile: &HarnessProfile| self.look(&profiles, profile);
        let all = profiles.all();
        let looked: Vec<_> = catalogue::HARNESSES
            .iter()
            .map(|harness| {
                let mut own: Vec<_> = all
                    .iter()
                    .filter(|profile| profile.harness == harness)
                    .map(|profile| (profile, look(profile)))
                    .collect();
                own.sort_by_key(|(profile, _)| profile.slug != harness.id);
                (harness, look(&HarnessProfile::own(harness)), own)
            })
            .collect();

        let versions = self.ask_all(
            looked.iter().flat_map(|(_, on_path, own)| {
                let own = own.iter().map(|(_, looked)| looked);
                std::iter::once(on_path).chain(own)
            }),
            is_stopping,
        );
        let binary = |looked: &Looked| match looked {
            Looked::Missing(looked_for) => HarnessBinary::Missing {
                looked_for: looked_for.as_deref().map(text),
            },
            Looked::Found(path, probe) => {
                let asked = probe.as_ref();
                let version = asked.and_then(|probe| versions.get(&probe.key)).cloned();
                HarnessBinary::Found {
                    path: text(path),
                    tested: asked.zip(version.as_ref()).is_some_and(|(probe, version)| {
                        let tested = probe.adapter.tested_versions();
                        tested.check_str(version) == VersionCheck::Tested
                    }),
                    version,
                }
            }
        };
        looked
            .iter()
            .map(|(harness, on_path, own)| {
                let mut found = std::iter::once(on_path)
                    .chain(own.iter().map(|(_, looked)| looked))
                    .filter(|looked| matches!(looked, Looked::Found(..)));
                let tested = adapter::tested_versions(harness);
                HarnessInfo {
                    id: harness.id.to_owned(),
                    name: harness.name.to_owned(),
                    binary: binary(found.next().unwrap_or(on_path)),
                    tested_versions: (tested != TestedVersionRange::Untested)
                        .then(|| tested.to_string()),
                    signs_in: adapter::signs_in(harness),
                    profiles: own
                        .iter()
                        .map(|(profile, looked)| HarnessProfileInfo {
                            slug: profile.slug.clone(),
                            name: profile.settings.name.clone(),
                            configured: profiles.is_configured(&profile.slug),
                            enabled: profile.settings.enabled,
                            binary: binary(looked),
                        })
                        .collect(),
                }
            })
            .collect()
    }

    /// Asks the Harness of the profile called `slug` for its version again, whatever it said
    /// before, unless `is_stopping`.
    pub fn ask_again(&self, slug: &str, is_stopping: &dyn Fn() -> bool) {
        let profiles = self.profiles.current();
        let asked = profiles
            .find(slug)
            .map_err(|error| error.to_string())
            .and_then(|profile| Probe::new(&profiles, &profile))
            .and_then(|probe| {
                // A list that is made meanwhile asks for itself.
                self.kept().remove(&probe.key);
                self.ask(&probe, is_stopping)
            });
        match asked {
            Ok(version) => tracing::info!(profile = slug, %version, "re-probed after a sign-in"),
            Err(error) => tracing::warn!(profile = slug, %error, "cannot re-probe after a sign-in"),
        }
    }

    fn look(&self, profiles: &Profiles, profile: &HarnessProfile) -> Looked {
        match profiles.binary(profile) {
            Ok(path) => {
                let probe = Probe::new(profiles, profile).inspect_err(|error| {
                    tracing::debug!(profile = profile.slug, %error, "cannot probe a Harness");
                });
                Looked::Found(path, probe.ok())
            }
            Err(ProfileError::MissingBinary { binary, .. }) => Looked::Missing(Some(binary)),
            Err(_) => Looked::Missing(None),
        }
    }

    /// The versions of the Harnesses that were `looked` for, by [`Probe::key`]. It asks each one
    /// whose version isn't kept, all at once.
    fn ask_all<'a>(
        &self,
        looked: impl Iterator<Item = &'a Looked>,
        is_stopping: &(dyn Fn() -> bool + Sync),
    ) -> BTreeMap<String, String> {
        let mut probes: BTreeMap<&str, &Probe> = looked
            .filter_map(|looked| match looked {
                Looked::Found(_, probe) => probe.as_ref(),
                Looked::Missing(_) => None,
            })
            .map(|probe| (&*probe.key, probe))
            .collect();
        let mut versions = BTreeMap::new();
        let now = (self.clock)();
        self.kept().retain(|key, kept| {
            let is_fresh = kept.is_fresh(now);
            if is_fresh && let Some(probe) = probes.remove(&**key) {
                versions.insert(probe.key.clone(), kept.version.clone());
            }
            is_fresh
        });
        thread::scope(|scope| {
            let asking: Vec<_> = probes
                .into_values()
                .map(|probe| (probe, scope.spawn(|| self.ask(probe, &|| is_stopping()))))
                .collect();
            for (probe, answer) in asking {
                match answer.join() {
                    Ok(Ok(version)) => {
                        versions.insert(probe.key.clone(), version);
                    }
                    Ok(Err(error)) => {
                        let binary = probe.spec.binary.display();
                        tracing::debug!(%binary, %error, "a Harness didn't say its version");
                    }
                    Err(_) => tracing::error!("a Harness's probe panicked"),
                }
            }
        });
        versions
    }

    /// Runs `probe`, and keeps the answer.
    fn ask(&self, probe: &Probe, is_stopping: &dyn Fn() -> bool) -> Result<String, String> {
        let asked_at = (self.clock)();
        let spec = &probe.spec;
        let mut command = Command::new(&spec.binary);
        command
            .args(&spec.args)
            .current_dir(&spec.cwd)
            .stdin(Stdio::null());
        for name in ["HOME", "PATH"] {
            if let Some(value) = (self.profiles.variables)(name).filter(|value| !value.is_empty()) {
                command.env(name, value);
            }
        }
        command.envs(&spec.env);
        let stdout = git::run_cancellable(
            command,
            &format!("{} {}", spec.binary.display(), spec.args.join(" ")),
            Some(Instant::now() + TIMEOUT),
            true,
            Some(&self.upgrader),
            is_stopping,
        )?;
        let version = match probe.adapter.parse_probe(ProbeKind::Version, &stdout) {
            Ok(ProbeReport::Version { version }) => version,
            Ok(other) => return Err(format!("it answered with {other:?}")),
            Err(error) => return Err(error.to_string()),
        };
        let mut kept = self.kept();
        // One that was asked later can have answered sooner.
        if kept
            .get(&probe.key)
            .is_none_or(|kept| kept.asked_at <= asked_at)
        {
            let version = version.clone();
            kept.insert(probe.key.clone(), KeptVersion { version, asked_at });
        }
        Ok(version)
    }

    fn kept(&self) -> MutexGuard<'_, BTreeMap<String, KeptVersion>> {
        self.versions.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl KeptVersion {
    fn is_fresh(&self, now: Timestamp) -> bool {
        let age = now.unix_millis() - self.asked_at.unix_millis();
        // The clock can have been set back.
        u128::try_from(age).is_ok_and(|age| age < KEPT_FOR.as_millis())
    }
}

impl Probe {
    /// How to ask the Harness of `profile` for its version, or why it can't be launched.
    fn new(profiles: &Profiles, profile: &HarnessProfile) -> Result<Self, String> {
        let adapter = HarnessAdapter::without_session(profile.harness);
        let mut launch = profiles
            .resolve(profile)
            .map_err(|error| error.to_string())?;
        // The Harness's own arguments come first. They start the mode that Stead drives it in, in
        // which it may not say its version.
        launch.extra_args.drain(..profile.harness.args.len());
        let spec = adapter
            .probe_launch_spec(&ProbeLaunchRequest {
                cwd: profiles.user_home(),
                probe: ProbeKind::Version,
                profile: launch,
            })
            .map_err(|error| error.to_string())?;
        let modified = fs::metadata(&spec.binary).and_then(|metadata| metadata.modified());
        let mut hash = Sha256::new();
        hash.update(serde_json::to_vec(&spec).map_err(|error| error.to_string())?);
        hash.update(format!("{:?}", modified.ok()));
        let key = hash.finalize();
        Ok(Self {
            adapter,
            spec,
            key: key.iter().map(|byte| format!("{byte:02x}")).collect(),
        })
    }
}

fn text(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().into_owned()
}
