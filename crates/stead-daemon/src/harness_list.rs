//! `harness_list`: every Harness that Stead knows, whether it is installed, and in which version.
//!
//! A Harness says its version when its binary is run, which can take a second or more. So [`list`]
//! asks all of them at once. It asks each time, and keeps no answer: nothing tells Steady when a
//! binary that only starts another one, such as a version manager's shim, starts a newer one.

use std::iter;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use stead_harness::LaunchSpec;
use stead_harness::capabilities::{TestedVersionRange, VersionCheck};
use stead_harness::catalogue;
use stead_harness::launch::{ProbeKind, ProbeLaunchRequest, ProbeReport};
use stead_protocol::harness::{HarnessBinary, HarnessInfo, HarnessProfileInfo};

use crate::harnesses::adapter::{self, HarnessAdapter};
use crate::harnesses::{direct_command, home_variable};
use crate::profile::{HarnessProfile, ProfileError, ProfileSource, Profiles, Variables};
use crate::projects::git;
use crate::upgrade::Upgrader;

/// How long a Harness may take to say its version.
const TIMEOUT: Duration = Duration::from_secs(10);

/// Every Harness that Stead knows. It takes as long as the slowest one that is installed takes to
/// say its version. Once `is_stopping`, it goes on without the versions. `upgrader` is held off
/// while a Harness is being started.
pub fn list(
    source: &ProfileSource,
    upgrader: &Upgrader,
    is_stopping: &(dyn Fn() -> bool + Sync),
) -> Vec<HarnessInfo> {
    let profiles = source.current();
    let all = profiles.all();
    let harnesses: Vec<_> = catalogue::HARNESSES
        .iter()
        .map(|harness| {
            let mut its_profiles: Vec<_> = all
                .iter()
                .filter(|profile| profile.harness == harness)
                .map(|profile| (profile, BinaryLookup::new(&profiles, profile)))
                .collect();
            its_profiles.sort_by_key(|(profile, _)| profile.slug != harness.id);
            let on_path = BinaryLookup::new(&profiles, &HarnessProfile::own(harness));
            (harness, on_path, its_profiles)
        })
        .collect();

    // Most Harnesses' own profile runs what is on PATH, so only different launches are asked.
    let mut probes: Vec<&Probe> = Vec::new();
    for (_, on_path, its_profiles) in &harnesses {
        let lookups = iter::once(on_path).chain(its_profiles.iter().map(|(_, lookup)| lookup));
        for probe in lookups.filter_map(BinaryLookup::probe) {
            if !probes
                .iter()
                .any(|other| other.spec == probe.spec && other.home_var == probe.home_var)
            {
                probes.push(probe);
            }
        }
    }
    let versions = ask_all(&probes, &source.variables, upgrader, is_stopping);

    harnesses
        .iter()
        .map(|(harness, on_path, its_profiles)| {
            let tested = adapter::tested_versions(harness);
            let binary = |lookup: &BinaryLookup| lookup.to_wire(&versions, &tested);
            let mut found = iter::once(on_path)
                .chain(its_profiles.iter().map(|(_, lookup)| lookup))
                .filter(|lookup| matches!(lookup, BinaryLookup::Found { .. }));
            HarnessInfo {
                id: harness.id.to_owned(),
                name: harness.name.to_owned(),
                binary: binary(found.next().unwrap_or(on_path)),
                tested_versions: (tested != TestedVersionRange::Untested)
                    .then(|| tested.to_string()),
                signs_in: adapter::signs_in(harness),
                profiles: its_profiles
                    .iter()
                    .map(|(profile, lookup)| {
                        let key = profiles.continuation_key(profile);
                        HarnessProfileInfo {
                            slug: profile.slug.clone(),
                            name: profile.settings.name.clone(),
                            configured: profiles.is_configured(&profile.slug),
                            enabled: profile.settings.enabled,
                            binary: binary(lookup),
                            instructions: profile.stead_instructions(),
                            continuation_key: Some(key.to_string()),
                            billing_account: Some(profiles.billing_account(profile)),
                        }
                    })
                    .collect(),
            }
        })
        .collect()
}

/// The ids of the Harnesses whose own binary isn't on the PATH that `profiles` find it on.
pub fn missing_from_path(profiles: &Profiles) -> Vec<String> {
    catalogue::HARNESSES
        .iter()
        // The plain `acp` one has none until a profile names it.
        .filter(|harness| harness.binary.is_some())
        .filter(|harness| profiles.binary(&HarnessProfile::own(harness)).is_err())
        .map(|harness| harness.id.to_owned())
        .collect()
}

/// Asks the Harness of the profile called `slug` for its version again, after a sign-in, unless
/// `is_stopping`. The answer goes to the log. A [`list`] asks for itself.
pub fn reprobe(
    source: &ProfileSource,
    upgrader: &Upgrader,
    slug: &str,
    is_stopping: &dyn Fn() -> bool,
) {
    let profiles = source.current();
    let answer = profiles
        .find(slug)
        .map_err(|error| error.to_string())
        .and_then(|profile| Probe::new(&profiles, &profile))
        .and_then(|probe| probe.ask(&source.variables, upgrader, is_stopping));
    match answer {
        Ok(version) => tracing::info!(profile = slug, %version, "re-probed after a sign-in"),
        Err(error) => tracing::warn!(profile = slug, %error, "cannot re-probe after a sign-in"),
    }
}

/// Where a profile's binary is.
enum BinaryLookup {
    Found {
        path: PathBuf,
        /// It is `None` when the profile can't be launched, such as without one of its secrets.
        probe: Option<Probe>,
    },
    Missing {
        looked_for: Option<PathBuf>,
    },
}

impl BinaryLookup {
    fn new(profiles: &Profiles, profile: &HarnessProfile) -> Self {
        match profiles.binary(profile) {
            Ok(path) => {
                let probe = Probe::new(profiles, profile).inspect_err(|error| {
                    tracing::debug!(profile = profile.slug, %error, "cannot probe a Harness");
                });
                let probe = probe.ok();
                Self::Found { path, probe }
            }
            Err(error) => Self::Missing {
                looked_for: match error {
                    ProfileError::MissingBinary { binary, .. } => Some(binary),
                    _ => None,
                },
            },
        }
    }

    fn probe(&self) -> Option<&Probe> {
        match self {
            Self::Found { probe, .. } => probe.as_ref(),
            Self::Missing { .. } => None,
        }
    }

    fn to_wire(&self, versions: &[Version<'_>], tested: &TestedVersionRange) -> HarnessBinary {
        let text = |path: &Path| path.to_string_lossy().into_owned();
        match self {
            Self::Found { path, probe } => {
                let version = probe.as_ref().and_then(|probe| {
                    let mut answers = versions.iter();
                    answers.find(|answer| {
                        answer.probe.spec == probe.spec && answer.probe.home_var == probe.home_var
                    })
                });
                let version = version.map(|answer| answer.version.clone());
                HarnessBinary::Found {
                    path: text(path),
                    tested: version
                        .as_ref()
                        .is_some_and(|it| tested.check_str(it) == VersionCheck::Tested),
                    version,
                }
            }
            Self::Missing { looked_for } => HarnessBinary::Missing {
                looked_for: looked_for.as_deref().map(text),
            },
        }
    }
}

/// The version that a Harness said it is when it was launched with `probe`.
struct Version<'a> {
    probe: &'a Probe,
    version: String,
}

/// Asks with every probe at once, and returns the answers that came.
fn ask_all<'a>(
    probes: &[&'a Probe],
    variables: &Variables,
    upgrader: &Upgrader,
    is_stopping: &(dyn Fn() -> bool + Sync),
) -> Vec<Version<'a>> {
    thread::scope(|scope| {
        let asking: Vec<_> = probes
            .iter()
            .map(|probe| {
                let ask = || probe.ask(variables, upgrader, &|| is_stopping());
                (*probe, scope.spawn(ask))
            })
            .collect();
        let answers = asking.into_iter().filter_map(|(probe, answer)| {
            let spec = &probe.spec;
            match answer.join() {
                Ok(Ok(version)) => Some(Version { probe, version }),
                Ok(Err(error)) => {
                    let binary = spec.binary.display();
                    tracing::debug!(%binary, %error, "a Harness didn't say its version");
                    None
                }
                Err(_) => {
                    tracing::error!("a Harness's probe panicked");
                    None
                }
            }
        });
        answers.collect()
    })
}

/// How to ask a Harness for its version.
struct Probe {
    adapter: HarnessAdapter,
    spec: LaunchSpec,
    home_dir: Option<PathBuf>,
    home_var: Option<&'static str>,
}

impl Probe {
    /// How to ask the Harness of `profile`, or why the profile can't be launched.
    fn new(profiles: &Profiles, profile: &HarnessProfile) -> Result<Self, String> {
        let adapter = HarnessAdapter::without_session(profile.harness);
        let mut launch = profiles
            .resolve(profile)
            .map_err(|error| error.to_string())?;
        // The catalogue's arguments start the mode that Stead drives the Harness in, in which it
        // may not say its version. So only the profile's own are left.
        launch.extra_args.clone_from(&profile.settings.args);
        let home_dir = launch.home_dir.clone();
        let request = ProbeLaunchRequest {
            cwd: profiles.user_home(),
            probe: ProbeKind::Version,
            profile: launch,
        };
        let spec = adapter
            .probe_launch_spec(&request)
            .map_err(|error| error.to_string())?;
        Ok(Self {
            adapter,
            spec,
            home_dir,
            home_var: home_variable(profile.harness),
        })
    }

    fn ask(
        &self,
        variables: &Variables,
        upgrader: &Upgrader,
        is_stopping: &dyn Fn() -> bool,
    ) -> Result<String, String> {
        let spec = &self.spec;
        let command = direct_command(spec, self.home_dir.as_deref(), self.home_var, variables)
            .map_err(|error| error.to_string())?;
        let stdout = git::run_cancellable(
            command,
            // Not its arguments, which go to the log then: a profile's can have a credential.
            &spec.binary.display().to_string(),
            Some(Instant::now() + TIMEOUT),
            true,
            Some(upgrader),
            is_stopping,
        )?;
        match self.adapter.parse_probe(ProbeKind::Version, &stdout) {
            Ok(ProbeReport::Version { version }) => Ok(version),
            Ok(other) => Err(format!("it answered with {other:?}")),
            Err(error) => Err(error.to_string()),
        }
    }
}
