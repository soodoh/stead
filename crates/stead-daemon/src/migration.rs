//! Migration: brings the Harness sessions on this machine that Steady didn't start in as Threads
//! (ADR 0017), for the `migration_run` request.
//!
//! - `sources`: the Harness homes that are read;
//! - `discovery`: the sessions in them, each once, and which ones make up one Thread;
//! - `migrator`: making those Threads, and adding what is new to the ones from an earlier run;
//! - `events`: putting a session's records and its Subagents' in the order of the Thread log.
//!
//! A session is identified by its Harness and the Harness's own id for it. Every item comes from
//! the Harness's own files. T3 Code's store only says which sessions belong together, and the
//! titles, Projects and more of their Threads, which count when a Thread is made and never again.
//!
//! Each session is one transaction, so that Steady goes on with everything else in between. A run
//! that is cut short leaves whole sessions behind, and the next one goes on from there.

mod discovery;
mod events;
mod migrator;
mod sources;

use std::path::Path;
use std::sync::{Mutex, PoisonError};

use stead_protocol::Timestamp;
use stead_protocol::migration::{MigrationReport, T3OverlayReport, T3Problem};
use stead_protocol::request::{ErrorCode, Outcome, RequestError, ResponseBody};
use stead_protocol::server::DedupeKey;

use crate::attachments::AttachmentFiles;
use crate::database::{dedupe, migration as db_migration};
use crate::projects::ProjectContext;
use crate::t3_store::{self, Location, Overlay, T3Read};
use migrator::Migrator;

/// Held by the run under way. A second one would bring in what the first is about to.
static RUNNING: Mutex<()> = Mutex::new(());

/// What a `migration_run` asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MigrationRequest {
    /// The ids of the Harnesses to read, or none for all of them.
    pub harnesses: Vec<String>,
    /// Whether T3 Code's store shapes the Threads.
    pub t3_overlay: bool,
    /// Whether to change nothing.
    pub dry_run: bool,
}

/// Answers a `migration_run`. It reads files for as long as that takes, so no session waits for it.
pub fn run(
    ctx: &ProjectContext,
    attachment_files: &AttachmentFiles,
    key: DedupeKey,
    request: &MigrationRequest,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    // An upgrade would cut it short.
    let _holding_off = ctx.upgrader.hold_off();
    let _under_way = ctx.clones.begin(key);
    if let Some(recorded) = ctx
        .database
        .write(move |tx| dedupe::current(tx, &key, now))?
    {
        return Ok(recorded);
    }
    let _running = RUNNING.lock().unwrap_or_else(PoisonError::into_inner);
    let outcome = match wanted(&request.harnesses) {
        Ok(harnesses) => match migrate(ctx, attachment_files, &harnesses, request, now)? {
            Some(report) => Outcome::Result(ResponseBody::MigrationRan {
                dry_run: request.dry_run,
                report,
            }),
            // It isn't recorded, so the client's next try goes on.
            None => {
                let message = "Steady is stopping";
                return Ok(refusal(ErrorCode::MigrationStopped, message.to_owned()));
            }
        },
        Err(unknown) => refusal(
            ErrorCode::UnknownHarness,
            format!(
                "Steady can't read the sessions of `{unknown}`, only those of {}",
                sources::HARNESSES.join(", ")
            ),
        ),
    };
    ctx.database
        .write(move |tx| dedupe::once(tx, &key, now, |_| Ok(outcome)))
}

fn refusal(code: ErrorCode, message: String) -> Outcome {
    Outcome::Error(RequestError::new(code, message))
}

/// The Harnesses asked for, or the first that can't be read.
fn wanted(ids: &[String]) -> Result<Vec<&'static str>, &str> {
    if let Some(unknown) = ids
        .iter()
        .find(|id| !sources::HARNESSES.contains(&id.as_str()))
    {
        return Err(unknown);
    }
    let is_wanted = |known: &&str| ids.is_empty() || ids.iter().any(|id| id == known);
    Ok(sources::HARNESSES.into_iter().filter(is_wanted).collect())
}

/// Brings in everything, or nothing in a dry run. It is `None` when Steady stops first.
fn migrate(
    ctx: &ProjectContext,
    attachment_files: &AttachmentFiles,
    harnesses: &[&'static str],
    request: &MigrationRequest,
    now: Timestamp,
) -> rusqlite::Result<Option<MigrationReport>> {
    let is_stopping = || ctx.clones.is_stopping();
    // It can have waited for another run.
    if is_stopping() {
        return Ok(None);
    }
    let (overlay_report, overlay) = if request.t3_overlay {
        read_overlay(ctx)
    } else {
        let reason = "it was turned off for this run".to_owned();
        (T3OverlayReport::Skipped { reason }, None)
    };
    let mut sources = sources::all(&ctx.profiles.current(), harnesses, overlay.as_ref());
    let (attached, subagents) = ctx.database.read(|connection| {
        Ok((
            db_migration::attached(connection)?,
            db_migration::subagents(connection)?,
        ))
    })?;
    let overlay_ref = overlay.as_ref();
    let discovery = discovery::discover(
        &mut sources,
        overlay_ref,
        &attached,
        &subagents,
        &is_stopping,
    );
    let Some(discovery) = discovery else {
        return Ok(None);
    };
    let migrator = Migrator::new(
        ctx,
        attachment_files,
        sources,
        overlay,
        discovery,
        attached,
        subagents,
        request.dry_run,
        now,
    );
    Ok(migrator.run()?.map(|sources| MigrationReport {
        overlay: overlay_report,
        sources,
    }))
}

/// Reads T3 Code's store on this machine. Whatever is wrong with it, the Harnesses' files can still
/// be read.
fn read_overlay(ctx: &ProjectContext) -> (T3OverlayReport, Option<Overlay>) {
    let variables = &ctx.profiles.variables;
    let Some(location) = Location::resolve(|name| variables(name), Path::new("/")) else {
        return (T3OverlayReport::NotFound, None);
    };
    let skipped = |reason: String| {
        tracing::warn!(reason, "migrating without T3 Code's metadata");
        (T3OverlayReport::Skipped { reason }, None)
    };
    match t3_store::read(&location) {
        Ok(T3Read::NotFound) => (T3OverlayReport::NotFound, None),
        Ok(T3Read::Unsupported(unsupported)) => skipped(unsupported.to_string()),
        Ok(T3Read::Read(overlay)) => {
            let problems = overlay.problems.iter();
            let problems = problems.map(|(problem, count)| T3Problem {
                problem: (*problem).to_owned(),
                count: u64::try_from(*count).unwrap_or(u64::MAX),
            });
            let report = T3OverlayReport::Used {
                problems: problems.collect(),
            };
            (report, Some(overlay))
        }
        Err(error) => skipped(format!("T3's store can't be read: {error}")),
    }
}
