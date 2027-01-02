//! `stead migrate`: run Migration for one or more Harnesses and print the report.

use std::io::Write;

use clap::builder::PossibleValuesParser;
use serde_json::json;
use stead_protocol::migration::{MigrationReport, MigrationSource, T3OverlayReport};
use stead_protocol::request::{RequestBody, ResponseBody};

use super::link::{Failure, Link, unexpected_response, write_json, write_line};
use super::{Cli, ExitStatus};
use crate::text::one_line;

/// The Harnesses whose sessions Steady can migrate.
pub const MIGRATION_HARNESSES: [&str; 7] = [
    "claude", "pi", "agy", "codex", "gemini", "opencode", "copilot",
];

/// Arguments for `stead migrate`.
#[derive(Clone, Debug, PartialEq, Eq, clap::Args)]
pub struct MigrateArgs {
    /// Harness id(s) to migrate (repeatable or comma-separated; omit for all supported Harnesses).
    #[arg(
        long = "harness",
        value_name = "HARNESS",
        value_delimiter = ',',
        value_parser = PossibleValuesParser::new(MIGRATION_HARNESSES)
    )]
    pub harnesses: Vec<String>,
    /// Skip reading T3 Code's local metadata store.
    #[arg(long)]
    pub no_t3: bool,
    /// Report what would be migrated without writing Threads or Projects.
    #[arg(long)]
    pub dry_run: bool,
}

/// Runs `stead migrate` over a connected `link`.
pub(super) fn run(
    args: &MigrateArgs,
    cli: &Cli,
    link: &mut Link<'_>,
    stdout: &mut impl Write,
) -> Result<ExitStatus, Failure> {
    let body = RequestBody::MigrationRun {
        harnesses: args.harnesses.clone(),
        t3_overlay: !args.no_t3,
        dry_run: args.dry_run,
    };
    // Large Harness session directories can take minutes; `Link::call` waits as long as the
    // connection stays up.
    let ResponseBody::MigrationRan { dry_run, report } = link.call(body, |_| {})? else {
        return Err(unexpected_response());
    };
    if cli.json {
        write_json(stdout, &json!({ "dry_run": dry_run, "report": report }))?;
    } else if !cli.quiet {
        print_report(stdout, dry_run, &report)?;
    }
    Ok(ExitStatus::Ok)
}

fn print_report(
    stdout: &mut impl Write,
    dry_run: bool,
    report: &MigrationReport,
) -> Result<(), Failure> {
    let heading = if dry_run {
        "Migration dry run"
    } else {
        "Migration report"
    };
    write_line(stdout, heading)?;
    match &report.overlay {
        T3OverlayReport::Used { problems } => {
            write_line(stdout, "T3 overlay: used")?;
            for problem in problems {
                write_line(
                    stdout,
                    &format!(
                        "  problem: {} ({})",
                        one_line(&problem.problem),
                        problem.count
                    ),
                )?;
            }
        }
        T3OverlayReport::Skipped { reason } => {
            write_line(
                stdout,
                &format!("T3 overlay: skipped ({})", one_line(reason)),
            )?;
        }
        T3OverlayReport::NotFound => {
            write_line(stdout, "T3 overlay: not found")?;
        }
    }
    for source in &report.sources {
        print_source(stdout, source)?;
    }
    if report.sources.len() > 1 {
        let sessions: u64 = report.sources.iter().map(|s| s.sessions).sum();
        let new_threads: u64 = report.sources.iter().map(|s| s.new_threads).sum();
        let new_projects: u64 = report.sources.iter().map(|s| s.new_projects).sum();
        let records_appended: u64 = report.sources.iter().map(|s| s.records_appended).sum();
        let duplicates_collapsed: u64 = report.sources.iter().map(|s| s.duplicates_collapsed).sum();
        let flagged: usize = report.sources.iter().map(|s| s.flagged.len()).sum();
        write_line(
            stdout,
            &format!(
                "Total: sessions {sessions} · new threads {new_threads} · new projects \
                 {new_projects} · records appended {records_appended} · duplicates collapsed \
                 {duplicates_collapsed} · flagged {flagged}"
            ),
        )?;
    }
    Ok(())
}

fn print_source(stdout: &mut impl Write, source: &MigrationSource) -> Result<(), Failure> {
    write_line(
        stdout,
        &format!(
            "{} ({})  {}",
            one_line(&source.harness),
            one_line(&source.profile),
            one_line(&source.home),
        ),
    )?;
    if let Some(failed) = &source.failed {
        write_line(stdout, &format!("  failed: {}", one_line(failed)))?;
        return Ok(());
    }
    write_line(
        stdout,
        &format!(
            "  sessions {} · new threads {} · new projects {} · records appended {} · duplicates \
             collapsed {} · being written {} · empty {}",
            source.sessions,
            source.new_threads,
            source.new_projects,
            source.records_appended,
            source.duplicates_collapsed,
            source.being_written,
            source.empty,
        ),
    )?;
    if !source.flagged.is_empty() {
        write_line(stdout, &format!("  flagged ({}):", source.flagged.len()))?;
        for entry in &source.flagged {
            write_line(
                stdout,
                &format!(
                    "    {}: {}",
                    one_line(&entry.session_id),
                    one_line(&entry.reason)
                ),
            )?;
        }
    }
    if !source.skipped.is_empty() {
        write_line(stdout, &format!("  skipped ({}):", source.skipped.len()))?;
        for entry in &source.skipped {
            write_line(
                stdout,
                &format!(
                    "    {}: {}",
                    one_line(&entry.session_id),
                    one_line(&entry.reason)
                ),
            )?;
        }
    }
    if !source.missing_content.is_empty() {
        write_line(
            stdout,
            &format!("  missing content ({}):", source.missing_content.len()),
        )?;
        for entry in &source.missing_content {
            write_line(
                stdout,
                &format!(
                    "    {}: {}",
                    one_line(&entry.thread_id),
                    one_line(&entry.title)
                ),
            )?;
        }
    }
    Ok(())
}
