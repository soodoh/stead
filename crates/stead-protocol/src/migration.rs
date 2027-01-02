//! What a Migration found and did, in the answer to a
//! [`MigrationRun`](crate::request::RequestBody::MigrationRun).

use serde::{Deserialize, Serialize};

/// The path of the one missing [`Project`](crate::project::Project) that holds the migrated
/// Threads whose directory is gone. Nothing is ever there, so the Project stays missing.
pub const MISSING_PROJECT_PATH: &str = "/migrated-missing";

/// The title that Project starts with.
pub const MISSING_PROJECT_TITLE: &str = "Migrated (missing)";

/// What a Migration found and did. A dry run's says what a real one would do.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct MigrationReport {
    /// What came of T3 Code's metadata.
    pub overlay: T3OverlayReport,
    /// Each Harness home that was read.
    pub sources: Vec<MigrationSource>,
}

/// What came of T3 Code's metadata in a Migration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum T3OverlayReport {
    /// T3's store shaped the new Threads.
    Used {
        /// What in it couldn't be made sense of. Each text is fixed and quotes nothing.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[cfg_attr(feature = "ts", ts(optional = nullable, as = "Option<Vec<T3Problem>>"))]
        problems: Vec<T3Problem>,
    },
    /// The Harnesses' files were read alone.
    Skipped {
        /// Why, for the user.
        reason: String,
    },
    /// This machine has no T3 store.
    NotFound,
}

/// Something in T3's store that couldn't be made sense of.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct T3Problem {
    /// What is wrong.
    pub problem: String,
    /// How many times.
    pub count: u64,
}

/// What a Migration found and did in one Harness home.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct MigrationSource {
    /// The Harness's id.
    pub harness: String,
    /// The directory that was read.
    pub home: String,
    /// The slug of the Harness profile that its new Threads run under.
    pub profile: String,
    /// The sessions found in this Harness home (including duplicates, empty, being written,
    /// flagged, and skipped sessions).
    #[serde(default)]
    pub sessions: u64,
    /// The Threads made for its sessions.
    pub new_threads: u64,
    /// The Projects created for its sessions (or that would be created in a dry run).
    #[serde(default)]
    pub new_projects: u64,
    /// The Thread log items that its sessions' new records came to, in Threads there were already.
    pub records_appended: u64,
    /// How often a session turned up once more: in this home after another, or in T3's store as
    /// well as in this home. Each session still counts once.
    pub duplicates_collapsed: u64,
    /// The sessions left for a later run, because a program is writing to them.
    pub being_written: u64,
    /// The sessions left out because nothing was said in them, or nothing yet since they were
    /// forked.
    pub empty: u64,
    /// The sessions whose conversation can't be read, such as agy's without a transcript.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(optional = nullable, as = "Option<Vec<LeftOutSession>>"))]
    pub flagged: Vec<LeftOutSession>,
    /// The sessions that weren't brought in, or not to their end, for another reason. A later run
    /// tries again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(optional = nullable, as = "Option<Vec<LeftOutSession>>"))]
    pub skipped: Vec<LeftOutSession>,
    /// The T3 threads none of whose sessions were found, where the homes of all their Harnesses were
    /// read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(optional = nullable, as = "Option<Vec<MissingContent>>"))]
    pub missing_content: Vec<MissingContent>,
    /// Why nothing of this home was brought in, if it couldn't be read, or if its Harness profile
    /// couldn't be made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<String>,
}

/// A Harness session that a Migration left out.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct LeftOutSession {
    /// The Harness's own id for it.
    pub session_id: String,
    /// Why, for the user.
    pub reason: String,
}

/// A T3 thread whose Harness sessions weren't found. T3's own copy of them is never read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct MissingContent {
    /// T3's id for the thread.
    pub thread_id: String,
    /// Its title in T3.
    pub title: String,
}
