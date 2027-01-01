//! The Harness homes that Migration reads: each profile's, and those of T3 Code's provider
//! instances.

use std::fs;
use std::path::{Path, PathBuf};

use stead_harness::agy::DATA_DIR_FLAG;
use stead_harness::{
    AgyReader, ClaudeReader, CodexReader, CopilotReader, GeminiReader, OpencodeReader, PiReader,
    SessionReader,
};
use stead_protocol::migration::MigrationSource;

use crate::profile::{ContinuationKey, HarnessProfile, Profiles, agy_data_dir};
use crate::t3_store::{self, Overlay, ProviderInstance};

/// The ids of the Harnesses whose sessions can be read.
pub(super) const HARNESSES: [&str; 7] = [
    "claude", "pi", "agy", "codex", "gemini", "opencode", "copilot",
];

/// The directory in the home of its own agy that T3 Code has it keep everything in.
const T3_AGY_DATA_DIR: &str = "antigravity-acp";

/// The profile that a home's new Threads run under.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SourceProfile {
    /// There is one.
    Known(String),
    /// One that is still to be made for an agy home of T3's, so that agy goes on in the same
    /// sessions.
    New {
        slug: String,
        home: String,
        args: Vec<String>,
    },
}

impl SourceProfile {
    pub(super) fn slug(&self) -> &str {
        match self {
            Self::Known(slug) | Self::New { slug, .. } => slug,
        }
    }
}

/// How a home is read.
pub(super) enum Reader {
    /// Claude's also says what a fork copied from another session.
    Claude(ClaudeReader),
    Other(Box<dyn SessionReader>),
}

impl Reader {
    pub(super) fn sessions(&self) -> &dyn SessionReader {
        match self {
            Self::Claude(reader) => reader,
            Self::Other(reader) => &**reader,
        }
    }
}

/// One Harness home.
pub(super) struct Source {
    pub(super) harness: &'static str,
    /// What its sessions' Threads must share with a profile to go on in them.
    pub(super) key: ContinuationKey,
    pub(super) profile: SourceProfile,
    pub(super) reader: Reader,
    /// The ids of T3's provider instances that use it.
    pub(super) instances: Vec<String>,
    pub(super) report: MigrationSource,
    /// The directories that tell it from the others: what it reads, with links resolved.
    identity: (PathBuf, Option<PathBuf>),
}

/// The home of a profile or provider instance, before it is known whether it is a new one.
struct Home {
    harness: &'static str,
    key_dir: PathBuf,
    /// The directory that the reader takes.
    dir: PathBuf,
    /// The home and the session directory that pi runs with, where they are known.
    pi: (Option<PathBuf>, Option<PathBuf>),
}

/// The id that Stead has a Harness of T3's under.
pub(super) fn harness_id(harness: t3_store::Harness) -> &'static str {
    match harness {
        t3_store::Harness::Claude => "claude",
        t3_store::Harness::Codex => "codex",
        t3_store::Harness::Agy => "agy",
        t3_store::Harness::Pi => "pi",
        t3_store::Harness::Opencode => "opencode",
        t3_store::Harness::GeminiCli => "gemini",
        t3_store::Harness::Copilot => "copilot",
    }
}

/// Every home of `harnesses`, each once: first the ones the Harnesses have by default, then the
/// other profiles', then T3's.
pub(super) fn all(
    profiles: &Profiles,
    harnesses: &[&'static str],
    overlay: Option<&Overlay>,
) -> Vec<Source> {
    let mut sources = Vec::new();
    let known = profiles.all();
    for &harness in harnesses {
        let of_harness = known
            .iter()
            .filter(|profile| profile.harness.id == harness)
            .collect::<Vec<_>>();
        let is_default = |profile: &&&HarnessProfile| profile.slug == harness;
        let others = of_harness.iter().filter(|profile| !is_default(profile));
        for profile in of_harness.iter().filter(is_default).chain(others) {
            let home = home_of_profile(profiles, harness, profile);
            let slug = SourceProfile::Known(profile.slug.clone());
            add(&mut sources, home, slug);
        }
        // Without one of its own, a session's Thread runs under the first profile there is, and a
        // Handoff takes it to that profile's home.
        let fallback = of_harness
            .iter()
            .find(is_default)
            .or(of_harness.first())
            .map_or(harness, |profile| profile.slug.as_str());
        let instances = overlay.map_or(&[][..], |overlay| &overlay.instances);
        for instance in instances {
            if harness_id(instance.harness) == harness {
                let home = home_of_instance(profiles, harness, instance);
                // T3 doesn't say where else an instance of pi keeps sessions. A profile's home in
                // the same directory has all of what is in there.
                let same_dir = |source: &&mut Source| {
                    source.harness == harness && source.identity.0 == resolved(&home.dir)
                };
                if let Some(source) = sources.iter_mut().find(same_dir) {
                    source.instances.push(instance.id.clone());
                    continue;
                }
                let profile = profile_for_instance(profiles, &sources, &home, instance, fallback);
                add(&mut sources, home, profile);
                let source = sources.last_mut().expect("the home was just added");
                source.instances.push(instance.id.clone());
            }
        }
    }
    sources
}

/// A directory with links resolved, as far as it is there.
fn resolved(dir: &Path) -> PathBuf {
    fs::canonicalize(dir).unwrap_or_else(|_| dir.to_owned())
}

/// Whether the home of `instance` for `harness` was read without error. When no home explicitly
/// lists `instance`, every home of `harness` has to have been read without error.
pub(super) fn was_read(sources: &[Source], harness: &str, instance: &str) -> bool {
    let mut of_harness = sources.iter().filter(|it| it.harness == harness).peekable();
    if of_harness.peek().is_none() {
        return false;
    }
    let has_instance = |source: &&Source| source.instances.iter().any(|known| known == instance);
    match of_harness.clone().find(has_instance) {
        Some(source) => source.report.failed.is_none(),
        None => of_harness.all(|source| source.report.failed.is_none()),
    }
}

/// Adds a home unless it is there already.
fn add(sources: &mut Vec<Source>, home: Home, profile: SourceProfile) {
    let identity = (resolved(&home.dir), home.pi.1.as_deref().map(resolved));
    let is_known = |source: &Source| source.harness == home.harness && source.identity == identity;
    if !sources.iter().any(is_known) {
        sources.push(Source {
            harness: home.harness,
            key: ContinuationKey {
                harness: home.harness.to_owned(),
                home_dir: home.key_dir.clone(),
            },
            report: MigrationSource {
                harness: home.harness.to_owned(),
                home: home.dir.to_string_lossy().into_owned(),
                profile: profile.slug().to_owned(),
                sessions: 0,
                new_threads: 0,
                new_projects: 0,
                records_appended: 0,
                duplicates_collapsed: 0,
                being_written: 0,
                empty: 0,
                flagged: Vec::new(),
                skipped: Vec::new(),
                missing_content: Vec::new(),
                failed: None,
            },
            profile,
            reader: reader(&home),
            instances: Vec::new(),
            identity,
        });
    }
}

fn home_of_profile(profiles: &Profiles, harness: &'static str, profile: &HarnessProfile) -> Home {
    let key_dir = profiles.continuation_key(profile).home_dir;
    let variable = |name| {
        let value = profiles.variable(profile, name);
        value.filter(|value| !value.is_empty()).map(PathBuf::from)
    };
    let dir = match harness {
        "agy" => agy_data_dir(&key_dir, Some(profile)),
        "opencode" => key_dir.join("opencode"),
        "gemini" => variable("GEMINI_CLI_HOME").unwrap_or_else(|| key_dir.clone()),
        _ => key_dir.clone(),
    };
    let pi = match harness {
        "pi" => (variable("HOME"), variable("PI_CODING_AGENT_SESSION_DIR")),
        _ => (None, None),
    };
    Home {
        harness,
        key_dir,
        dir,
        pi,
    }
}

fn home_of_instance(
    profiles: &Profiles,
    harness: &'static str,
    instance: &ProviderInstance,
) -> Home {
    let home = instance.home.clone();
    let parent = || home.parent().unwrap_or(&home).to_owned();
    let (key_dir, dir) = match harness {
        "agy" => {
            let of_t3 = home.join(T3_AGY_DATA_DIR);
            let is_t3s = of_t3.is_dir();
            let dir = if is_t3s {
                of_t3
            } else {
                agy_data_dir(&home, None)
            };
            (home, dir)
        }
        // T3 names the directory in the home that has the sessions.
        "opencode" => (parent(), home),
        "gemini" => (parent(), parent()),
        _ => (home.clone(), home),
    };
    Home {
        harness,
        key_dir,
        dir,
        pi: (Some(profiles.user_home()), None),
    }
}

/// The profile for the home of a T3 instance that none of the `sources` has.
fn profile_for_instance(
    profiles: &Profiles,
    sources: &[Source],
    home: &Home,
    instance: &ProviderInstance,
    fallback: &str,
) -> SourceProfile {
    if home.harness != "agy" {
        return SourceProfile::Known(fallback.to_owned());
    }
    let taken = |slug: &str| {
        profiles.is_configured(slug) || sources.iter().any(|it| it.profile.slug() == slug)
    };
    let base = format!("t3-{}", instance.id);
    let slug = (2..)
        .map(|n| format!("{base}-{n}"))
        .find(|slug| !taken(slug))
        .filter(|_| taken(&base))
        .unwrap_or(base);
    let args = if home.dir.ends_with(T3_AGY_DATA_DIR) {
        vec![DATA_DIR_FLAG.to_owned(), T3_AGY_DATA_DIR.to_owned()]
    } else {
        Vec::new()
    };
    SourceProfile::New {
        slug,
        home: home.key_dir.to_string_lossy().into_owned(),
        args,
    }
}

fn reader(home: &Home) -> Reader {
    let dir = &home.dir;
    Reader::Other(match home.harness {
        "claude" => return Reader::Claude(ClaudeReader::new(dir)),
        "agy" => Box::new(AgyReader::new(dir)),
        "codex" => Box::new(CodexReader::new(dir)),
        "copilot" => Box::new(CopilotReader::new(dir)),
        "gemini" => Box::new(GeminiReader::new(dir)),
        "opencode" => Box::new(OpencodeReader::new(dir)),
        "pi" => {
            let mut reader = PiReader::new(dir);
            if let Some(user_home) = &home.pi.0 {
                reader = reader.with_user_home(user_home);
            }
            if let Some(session_dir) = &home.pi.1 {
                reader = reader.with_session_dir(session_dir);
            }
            Box::new(reader)
        }
        other => unreachable!("Migration doesn't read {other}"),
    })
}
