//! Capability declarations, tested Harness version ranges, and the native session
//! synthesis declaration seam (ADR 0005).
//!
//! Each adapter declares a static [`Capabilities`] set. Once a live Harness session
//! starts, its reported capabilities narrow the static set via [`Capabilities::narrow`]
//! (set intersection: a live session can only narrow static capabilities, never widen
//! them). Stead hides anything missing and never emulates it.

use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

use serde::de::{Deserializer, Error as _, Unexpected};
use serde::{Deserialize, Serialize, Serializer};

/// A discrete capability a Harness adapter and live Harness session may support.
///
/// A capability named after a [`CommandBody`](crate::command::CommandBody) means that the
/// adapter carries that command out. More capabilities can be added, so matches outside this
/// crate require a wildcard arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Capability {
    /// Streams assistant text deltas incrementally during a Turn.
    Streaming,
    /// Emits visible reasoning or thinking blocks.
    Reasoning,
    /// Interrupts or aborts a running Turn on demand.
    Interrupt,
    /// Resumes an existing native Harness session by id.
    Resume,
    /// Accepts file attachments referenced by path.
    PathAttachments,
    /// Accepts harness-native inline content blocks (such as images or PDFs).
    NativeAttachments,
    /// Takes a message into the running Turn.
    Steer,
    /// Takes back a steer that the agent hasn't read yet.
    WithdrawSteer,
    /// Says when the agent read a steer, with the
    /// [`UserMessage`](crate::event::EventKind::UserMessage) that names its command, or that the
    /// steer is over without the agent. Without this, nothing tells an unread steer from a read
    /// one while the Turn runs.
    ReportsSteerRead,
    /// Asks for approvals and takes their answers.
    Approvals,
    /// Asks questions, takes their answers and lets them be dismissed.
    Questions,
    /// Can be set to [`AccessLevel::Supervised`].
    SupervisedAccess,
    /// Can be set to [`AccessLevel::AutoAcceptEdits`].
    AutoAcceptEditsAccess,
    /// Can be set to [`AccessLevel::Auto`].
    AutoAccess,
    /// Can be set to [`AccessLevel::FullAccess`].
    FullAccess,
    /// Has a plan mode that can be turned on and off.
    PlanMode,
    /// Switches the model during a session.
    SetModel,
    /// Changes the model's effort during a session.
    SetEffort,
    /// Changes a [model option](crate::model_option) during a session. A live session that offers
    /// none may lack this.
    SetModelOption,
    /// Compacts the context on demand.
    Compact,
    /// Takes a new title for the session.
    Rename,
    /// Starts a Fresh session.
    FreshSession,
    /// Stops a single Subagent.
    StopSubagent,
    /// Moves a Subagent to the background.
    BackgroundSubagent,
    /// Stops a single entry of the Background work.
    StopBackgroundWork,
    /// Stopping a running Turn also ends the Harness's Background work.
    StopEndsBackgroundWork,
    /// Takes a message for a running Subagent.
    SteerSubagent,
    /// Rewinds a session natively.
    Rewind,
    /// Forks a session natively. A launch for an item it can't fork at returns
    /// [`LaunchError::Unsupported`](crate::launch::LaunchError::Unsupported).
    Fork,
    /// Takes instructions to add to its own when a session is opened, as an ACP agent does that
    /// advertises `sessionCapabilities.systemPrompt`.
    SystemPrompt,
    /// Offers a [Suggested reply](crate::event::EventKind::SuggestedReply) after a Turn.
    SuggestedReplies,
}

/// How much a Harness may do without asking. Each adapter maps these four portable levels to
/// its Harness's own modes, and declares the ones it supports as capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessLevel {
    /// Asks before it edits files or runs commands.
    Supervised,
    /// Edits files without asking, and asks before it runs commands.
    AutoAcceptEdits,
    /// Lets the Harness decide which actions need an approval.
    Auto,
    /// Never asks.
    FullAccess,
}

impl AccessLevel {
    /// Every level, from the most to the least supervised.
    pub const ALL: [Self; 4] = [
        Self::Supervised,
        Self::AutoAcceptEdits,
        Self::Auto,
        Self::FullAccess,
    ];

    /// The capability that a Harness needs to be set to this level.
    pub const fn capability(self) -> Capability {
        match self {
            Self::Supervised => Capability::SupervisedAccess,
            Self::AutoAcceptEdits => Capability::AutoAcceptEditsAccess,
            Self::Auto => Capability::AutoAccess,
            Self::FullAccess => Capability::FullAccess,
        }
    }
}

/// A canonical, ordered set of [`Capability`] flags.
///
/// Adapters declare a static [`Capabilities`] set and narrow it with
/// [`Capabilities::narrow`] using what a live Harness session advertises.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Capabilities(BTreeSet<Capability>);

impl Capabilities {
    /// Returns an empty capability set.
    pub fn empty() -> Self {
        Self(BTreeSet::new())
    }

    /// Returns `true` if `capability` is present in this set.
    pub fn supports(&self, capability: Capability) -> bool {
        self.0.contains(&capability)
    }

    /// Inserts `capability`, returning `true` if it was not already present.
    pub fn insert(&mut self, capability: Capability) -> bool {
        self.0.insert(capability)
    }

    /// Removes `capability`, returning `true` if it was present.
    pub fn remove(&mut self, capability: Capability) -> bool {
        self.0.remove(&capability)
    }

    /// Returns `true` if no capabilities are declared.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Returns the number of declared capabilities.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Narrows static capabilities to those also advertised by `live` (set intersection).
    ///
    /// A live session can only narrow an adapter's static capabilities; capabilities the
    /// adapter does not statically implement are never enabled.
    #[must_use]
    pub fn narrow(&self, live: &Self) -> Self {
        Self(self.0.intersection(&live.0).copied().collect())
    }

    /// Returns `true` if every capability in `self` is also in `other`.
    pub fn is_subset_of(&self, other: &Self) -> bool {
        self.0.is_subset(&other.0)
    }

    /// Iterates over the declared capabilities in canonical order.
    pub fn iter(&self) -> impl Iterator<Item = Capability> + '_ {
        self.0.iter().copied()
    }
}

impl FromIterator<Capability> for Capabilities {
    fn from_iter<T: IntoIterator<Item = Capability>>(iter: T) -> Self {
        Self(iter.into_iter().collect())
    }
}

impl IntoIterator for Capabilities {
    type Item = Capability;
    type IntoIter = std::collections::btree_set::IntoIter<Capability>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl<'a> IntoIterator for &'a Capabilities {
    type Item = &'a Capability;
    type IntoIter = std::collections::btree_set::Iter<'a, Capability>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

/// Error returned when a Harness version string is not valid `MAJOR.MINOR.PATCH[-PRERELEASE][+BUILD]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseVersionError {
    input: String,
}

impl fmt::Display for ParseVersionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid harness version {:?}: expected MAJOR.MINOR.PATCH[-PRERELEASE][+BUILD]",
            self.input
        )
    }
}

impl std::error::Error for ParseVersionError {}

/// Error returned when constructing a bounded [`TestedVersionRange`] whose minimum exceeds
/// its maximum.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidVersionRangeError {
    /// The minimum bound that was supplied.
    pub min: HarnessVersion,
    /// The maximum bound that was supplied.
    pub max: HarnessVersion,
}

impl fmt::Display for InvalidVersionRangeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid tested version range: min {} exceeds max {}",
            self.min, self.max
        )
    }
}

impl std::error::Error for InvalidVersionRangeError {}

/// A semantic Harness version (`MAJOR.MINOR.PATCH[-PRERELEASE]`), ordered by SemVer 2.0
/// precedence.
///
/// Build metadata (`+...`), if present on input, is ignored on parse so equality and
/// ordering remain consistent with SemVer precedence.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HarnessVersion {
    major: u64,
    minor: u64,
    patch: u64,
    prerelease: Option<String>,
}

impl HarnessVersion {
    /// Creates a release version without a prerelease suffix.
    pub const fn new(major: u64, minor: u64, patch: u64) -> Self {
        Self {
            major,
            minor,
            patch,
            prerelease: None,
        }
    }

    /// Parses a `MAJOR.MINOR.PATCH[-PRERELEASE][+BUILD]` version string.
    pub fn parse(text: &str) -> Result<Self, ParseVersionError> {
        let invalid = || ParseVersionError {
            input: text.to_owned(),
        };
        let without_build = match text.split_once('+') {
            Some((version, build)) => {
                if !build.split('.').all(is_valid_semver_ident) {
                    return Err(invalid());
                }
                version
            }
            None => text,
        };
        let (core, prerelease) = match without_build.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (without_build, None),
        };
        let mut parts = core.split('.');
        let major = parse_numeric_part(parts.next().ok_or_else(invalid)?).ok_or_else(invalid)?;
        let minor = parse_numeric_part(parts.next().ok_or_else(invalid)?).ok_or_else(invalid)?;
        let patch = parse_numeric_part(parts.next().ok_or_else(invalid)?).ok_or_else(invalid)?;
        if parts.next().is_some() {
            return Err(invalid());
        }
        if let Some(pre) = prerelease {
            let valid = pre.split('.').all(|id| {
                is_valid_semver_ident(id)
                    && !(id.bytes().all(|b| b.is_ascii_digit()) && has_leading_zero(id))
            });
            if !valid {
                return Err(invalid());
            }
        }
        Ok(Self {
            major,
            minor,
            patch,
            prerelease: prerelease.map(str::to_owned),
        })
    }

    /// Finds the first version in what a Harness prints, such as `2.1.348 (Claude Code)` or
    /// `pi v1.10.0`.
    pub fn find_in(output: &str) -> Option<Self> {
        output
            .split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+')))
            .map(|word| word.strip_prefix('v').unwrap_or(word).trim_end_matches('.'))
            .find_map(|word| Self::parse(word).ok())
    }

    /// Major version number.
    pub const fn major(&self) -> u64 {
        self.major
    }

    /// Minor version number.
    pub const fn minor(&self) -> u64 {
        self.minor
    }

    /// Patch version number.
    pub const fn patch(&self) -> u64 {
        self.patch
    }

    /// Optional prerelease suffix (without the leading `-`).
    pub fn prerelease(&self) -> Option<&str> {
        self.prerelease.as_deref()
    }
}

fn is_valid_semver_ident(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn has_leading_zero(part: &str) -> bool {
    part.len() > 1 && part.starts_with('0')
}

fn parse_numeric_part(part: &str) -> Option<u64> {
    if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) || has_leading_zero(part) {
        return None;
    }
    part.parse().ok()
}

impl Ord for HarnessVersion {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(
                || match (self.prerelease.as_deref(), other.prerelease.as_deref()) {
                    (None, None) => Ordering::Equal,
                    // A normal release has higher precedence than a prerelease.
                    (None, Some(_)) => Ordering::Greater,
                    (Some(_), None) => Ordering::Less,
                    (Some(ours), Some(theirs)) => {
                        let ours = ours.split('.').map(PrereleaseIdentifier::new);
                        let theirs = theirs.split('.').map(PrereleaseIdentifier::new);
                        ours.cmp(theirs)
                    }
                },
            )
    }
}

impl PartialOrd for HarnessVersion {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// One dot-separated SemVer prerelease identifier.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum PrereleaseIdentifier<'a> {
    Numeric(u64),
    Alphanumeric(&'a str),
}

impl<'a> PrereleaseIdentifier<'a> {
    fn new(text: &'a str) -> Self {
        parse_numeric_part(text).map_or(Self::Alphanumeric(text), Self::Numeric)
    }
}

impl fmt::Display for HarnessVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if let Some(pre) = &self.prerelease {
            write!(f, "-{pre}")?;
        }
        Ok(())
    }
}

impl FromStr for HarnessVersion {
    type Err = ParseVersionError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl Serialize for HarnessVersion {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for HarnessVersion {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(|_| {
            D::Error::invalid_value(
                Unexpected::Str(&text),
                &"a semantic version MAJOR.MINOR.PATCH[-PRERELEASE][+BUILD]",
            )
        })
    }
}

/// The outcome of checking a reported Harness version against a [`TestedVersionRange`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VersionCheck {
    /// The reported version lies within the adapter's tested range.
    Tested,
    /// The reported version is a valid SemVer string outside the adapter's tested range.
    OutsideRange,
    /// The adapter declares no tested version range at all.
    Untested,
    /// The reported version string could not be parsed as a semantic version.
    Unparseable,
}

/// The range of upstream Harness versions an adapter has been tested against.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TestedVersionRange {
    /// No version of this Harness has been tested against this adapter (for example, an
    /// unrecorded ACP catalogue entry or plain `acp` profile).
    #[default]
    Untested,
    /// Tested against versions from `min` (inclusive) up to optional `max` (inclusive).
    Range {
        /// Lowest tested Harness version (inclusive).
        min: HarnessVersion,
        /// Highest tested Harness version (inclusive), or `None` when unbounded above.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max: Option<HarnessVersion>,
    },
}

impl TestedVersionRange {
    /// Declares that no Harness version has been tested against this adapter.
    pub const fn untested() -> Self {
        Self::Untested
    }

    /// Declares an inclusive tested version range `[min, max]`, returning an error if
    /// `min > max`.
    pub fn bounded(
        min: HarnessVersion,
        max: HarnessVersion,
    ) -> Result<Self, InvalidVersionRangeError> {
        if min > max {
            return Err(InvalidVersionRangeError { min, max });
        }
        Ok(Self::Range {
            min,
            max: Some(max),
        })
    }

    /// Declares a tested version range bounded below by `min` (inclusive).
    pub const fn at_least(min: HarnessVersion) -> Self {
        Self::Range { min, max: None }
    }

    /// Evaluates a parsed [`HarnessVersion`] against this range.
    pub fn check(&self, version: &HarnessVersion) -> VersionCheck {
        match self {
            Self::Untested => VersionCheck::Untested,
            Self::Range { min, max } => {
                let above_min = version >= min;
                let below_max = max.as_ref().is_none_or(|upper| version <= upper);
                if above_min && below_max {
                    VersionCheck::Tested
                } else {
                    VersionCheck::OutsideRange
                }
            }
        }
    }

    /// Parses `reported` and evaluates it against this range.
    pub fn check_str(&self, reported: &str) -> VersionCheck {
        if matches!(self, Self::Untested) {
            return VersionCheck::Untested;
        }
        match HarnessVersion::parse(reported) {
            Ok(version) => self.check(&version),
            Err(_) => VersionCheck::Unparseable,
        }
    }
}

/// Shows the tested versions, such as `2.1.0 to 2.1.50`, `2.0.0 or later` or `none`.
impl fmt::Display for TestedVersionRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Untested => f.write_str("none"),
            Self::Range { min, max: None } => write!(f, "{min} or later"),
            Self::Range {
                min,
                max: Some(max),
            } if min == max => write!(f, "{min}"),
            Self::Range {
                min,
                max: Some(max),
            } => write!(f, "{min} to {max}"),
        }
    }
}

/// Declaration of whether an adapter accepts a native Harness session synthesized by Stead
/// in that Harness's own storage format (roadmap L2).
///
/// All v1 adapters report [`NativeSessionSynthesis::Unsupported`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum NativeSessionSynthesis {
    /// The adapter does not accept synthesized native sessions (the v1 default).
    #[default]
    Unsupported,
    /// The adapter accepts synthesized sessions in the named native storage format.
    Supported {
        /// Identifier of the native session format (for example `"claude-jsonl-v1"`).
        format: String,
    },
}

impl NativeSessionSynthesis {
    /// Returns `true` if the adapter declares support for native session synthesis.
    pub fn is_supported(&self) -> bool {
        matches!(self, Self::Supported { .. })
    }
}
