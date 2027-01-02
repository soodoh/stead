//! `stead project …`: the commands on Projects.
//!
//! With `--json`, `list` prints an array of Projects and `add`, `clone`, `rename` and `move`
//! print the Project in its wire shape. `remove` prints `{ project_id, removed }`, `delete`
//! prints `{ project_id, deleted, deleted_threads }`, and `trust` prints the `ProjectTrust`
//! record in its wire shape.

use std::io::Write;

use clap::builder::NonEmptyStringValueParser;
use clap::{Subcommand, ValueEnum};
use serde_json::json;
use stead_protocol::project::{
    Project, ProjectId, ProjectTrust, ProjectTrustDecision, ProjectTrustSource,
};
use stead_protocol::request::{RequestBody, ResponseBody};

use super::link::{Failure, Link, report_outcome, unexpected_response, write_json, write_line};
use super::thread::absolute;
use super::{Cli, ExitStatus, PROJECT_VARIABLE};
use crate::text::{counted, one_line};

/// Which Project a command acts on.
#[derive(Clone, Debug, PartialEq, Eq, clap::Args)]
pub struct ProjectTarget {
    /// The Project id.
    #[arg(
        long,
        env = PROJECT_VARIABLE,
        value_name = "ID",
        value_parser = NonEmptyStringValueParser::new()
    )]
    pub project: String,
}

impl ProjectTarget {
    fn id(&self) -> ProjectId {
        ProjectId::new(self.project.as_str())
    }
}

/// What to set a Project's pi project-trust decision to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum ProjectTrustArg {
    /// Trust project-level pi files (`--approve`).
    #[value(alias = "yes", alias = "allow", alias = "trust")]
    Trusted,
    /// Do not trust project-level pi files (`--no-approve`).
    #[value(alias = "no", alias = "deny")]
    Untrusted,
    /// Clear Stead's stored answer so any saved decision in pi's `trust.json` applies again.
    #[value(alias = "reset", alias = "unset")]
    Clear,
}

impl ProjectTrustArg {
    const fn into_decision(self) -> Option<ProjectTrustDecision> {
        match self {
            Self::Trusted => Some(ProjectTrustDecision::Trusted),
            Self::Untrusted => Some(ProjectTrustDecision::Untrusted),
            Self::Clear => None,
        }
    }
}

/// The verbs on Projects.
#[derive(Clone, Debug, PartialEq, Eq, Subcommand)]
pub enum ProjectCommand {
    /// List every Project.
    List,
    /// Add a git repository as a Project.
    Add {
        /// Path inside the git repository (made absolute before sending).
        #[arg(value_parser = NonEmptyStringValueParser::new())]
        path: String,
        /// Optional title for the Project.
        #[arg(long)]
        title: Option<String>,
    },
    /// Clone a repository by URL or `owner/repo` and add it as a Project.
    Clone {
        /// Git remote URL or GitHub `owner/repo` shorthand.
        #[arg(value_parser = NonEmptyStringValueParser::new())]
        source: String,
        /// Destination directory (made absolute before sending).
        #[arg(value_parser = NonEmptyStringValueParser::new())]
        destination: Option<String>,
        /// Optional title for the Project.
        #[arg(long)]
        title: Option<String>,
    },
    /// Rename a Project.
    Rename {
        /// The new title.
        #[arg(value_parser = NonEmptyStringValueParser::new())]
        title: String,
        /// The Project to act on.
        #[command(flatten)]
        target: ProjectTarget,
    },
    /// Move a Project to a new repository path.
    Move {
        /// New path to the repository (made absolute before sending).
        #[arg(value_parser = NonEmptyStringValueParser::new())]
        path: String,
        /// The Project to act on.
        #[command(flatten)]
        target: ProjectTarget,
    },
    /// Remove a Project from Steady without deleting its repository or Threads.
    Remove {
        /// The Project to act on.
        #[command(flatten)]
        target: ProjectTarget,
        /// Remove even while Threads belong to the Project.
        #[arg(long)]
        force: bool,
    },
    /// Permanently delete a Project and all of its Threads (requires `--yes`).
    Delete {
        /// The Project to act on.
        #[command(flatten)]
        target: ProjectTarget,
        /// Confirm permanent deletion of the Project and all of its Threads.
        #[arg(long)]
        yes: bool,
    },
    /// Show or change a Project's pi project-trust decision.
    Trust {
        /// New decision (`trusted`, `untrusted`, or `clear`). Omit to show the current decision.
        #[arg(value_enum)]
        decision: Option<ProjectTrustArg>,
        /// The Project to act on.
        #[command(flatten)]
        target: ProjectTarget,
    },
}

/// Runs `command` over a connected `link`.
pub(super) fn run(
    command: &ProjectCommand,
    cli: &Cli,
    link: &mut Link<'_>,
    stdout: &mut impl Write,
) -> Result<ExitStatus, Failure> {
    match command {
        ProjectCommand::List => {
            let ResponseBody::ProjectList { projects } =
                link.call(RequestBody::ProjectList, |_| {})?
            else {
                return Err(unexpected_response());
            };
            if cli.json {
                write_json(stdout, &projects)?;
            } else {
                for project in &projects {
                    print_project(cli, stdout, project)?;
                }
            }
            Ok(ExitStatus::Ok)
        }
        ProjectCommand::Add { path, title } => {
            let body = RequestBody::ProjectAdd {
                path: absolute(path)?,
                title: title.clone(),
            };
            let ResponseBody::ProjectAdded { project } = link.call(body, |_| {})? else {
                return Err(unexpected_response());
            };
            finish_project(cli, stdout, &project)
        }
        ProjectCommand::Clone {
            source,
            destination,
            title,
        } => {
            let destination = destination.as_deref().map(absolute).transpose()?;
            let body = RequestBody::ProjectClone {
                source: source.clone(),
                destination,
                title: title.clone(),
            };
            // `Link::call` waits with no short timeout while the connection stays up, so clones
            // that take minutes complete normally.
            let ResponseBody::ProjectCloned { project } = link.call(body, |_| {})? else {
                return Err(unexpected_response());
            };
            finish_project(cli, stdout, &project)
        }
        ProjectCommand::Rename { title, target } => {
            let body = RequestBody::ProjectRename {
                project_id: target.id(),
                title: Some(title.clone()),
            };
            let ResponseBody::ProjectRenamed { project } = link.call(body, |_| {})? else {
                return Err(unexpected_response());
            };
            finish_project(cli, stdout, &project)
        }
        ProjectCommand::Move { path, target } => {
            let body = RequestBody::ProjectMove {
                project_id: target.id(),
                path: absolute(path)?,
            };
            let ResponseBody::ProjectMoved { project } = link.call(body, |_| {})? else {
                return Err(unexpected_response());
            };
            finish_project(cli, stdout, &project)
        }
        ProjectCommand::Remove { target, force } => {
            let project_id = target.id();
            let body = RequestBody::ProjectRemove {
                project_id: project_id.clone(),
                force: *force,
            };
            let ResponseBody::ProjectRemoved = link.call(body, |_| {})? else {
                return Err(unexpected_response());
            };
            report_outcome(
                cli,
                stdout,
                &json!({ "project_id": project_id, "removed": true }),
                "removed",
            )?;
            Ok(ExitStatus::Ok)
        }
        ProjectCommand::Delete { target, yes } => {
            let project_id = target.id();
            if !yes {
                return Err(Failure::request(format!(
                    "refusing to delete Project `{project_id}` without --yes; this permanently \
                     deletes all of its Threads"
                )));
            }
            let body = RequestBody::ProjectDelete {
                project_id: project_id.clone(),
                confirm: true,
            };
            let ResponseBody::ProjectDeleted { deleted_threads } = link.call(body, |_| {})? else {
                return Err(unexpected_response());
            };
            let count = usize::try_from(deleted_threads).unwrap_or(usize::MAX);
            let plain = format!("deleted ({})", counted(count, "thread"));
            report_outcome(
                cli,
                stdout,
                &json!({
                    "project_id": project_id,
                    "deleted": true,
                    "deleted_threads": deleted_threads,
                }),
                &plain,
            )?;
            Ok(ExitStatus::Ok)
        }
        ProjectCommand::Trust { decision, target } => {
            let project_id = target.id();
            let trust = match decision {
                None => {
                    let ResponseBody::ProjectTrust { trust } =
                        link.call(RequestBody::ProjectTrust { project_id }, |_| {})?
                    else {
                        return Err(unexpected_response());
                    };
                    trust
                }
                Some(arg) => {
                    let body = RequestBody::ProjectSetTrust {
                        project_id,
                        decision: arg.into_decision(),
                    };
                    let ResponseBody::ProjectTrustSet { trust } = link.call(body, |_| {})? else {
                        return Err(unexpected_response());
                    };
                    trust
                }
            };
            finish_trust(cli, stdout, &trust)
        }
    }
}

fn finish_trust(
    cli: &Cli,
    stdout: &mut impl Write,
    trust: &ProjectTrust,
) -> Result<ExitStatus, Failure> {
    if cli.json {
        write_json(stdout, trust)?;
    } else if cli.quiet {
        write_line(stdout, trust_decision_label(trust.decision))?;
    } else {
        write_line(stdout, &trust_line(trust))?;
    }
    Ok(ExitStatus::Ok)
}

const fn trust_decision_label(decision: Option<ProjectTrustDecision>) -> &'static str {
    match decision {
        Some(ProjectTrustDecision::Trusted) => "trusted",
        Some(ProjectTrustDecision::Untrusted) => "untrusted",
        None => "undecided",
    }
}

fn trust_line(trust: &ProjectTrust) -> String {
    let label = trust_decision_label(trust.decision);
    match (trust.decision, trust.source) {
        (Some(_), Some(ProjectTrustSource::Stead)) => format!("{label} (stead)"),
        (Some(_), Some(ProjectTrustSource::PiTrustFile)) => format!("{label} (pi trust.json)"),
        _ => label.to_owned(),
    }
}

fn finish_project(
    cli: &Cli,
    stdout: &mut impl Write,
    project: &Project,
) -> Result<ExitStatus, Failure> {
    if cli.json {
        write_json(stdout, project)?;
    } else {
        print_project(cli, stdout, project)?;
    }
    Ok(ExitStatus::Ok)
}

fn print_project(cli: &Cli, stdout: &mut impl Write, project: &Project) -> Result<(), Failure> {
    if cli.quiet {
        write_line(stdout, project.id.as_str())
    } else {
        write_line(stdout, &project_line(project))
    }
}

fn project_line(project: &Project) -> String {
    let mut line = format!(
        "{}  {}",
        one_line(project.id.as_str()),
        one_line(&project.path)
    );
    if let Some(title) = &project.title {
        line.push_str("  ");
        line.push_str(&one_line(title));
    }
    if project.missing {
        line.push_str("  [missing]");
    }
    line
}
