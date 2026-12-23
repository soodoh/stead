//! What a read found, as counts alone, for checking the reader against a real store.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use super::{Harness, Overlay, T3Read, T3Thread};

const HARNESSES: [(Harness, &str); 7] = [
    (Harness::Claude, "Claude"),
    (Harness::Codex, "Codex"),
    (Harness::Agy, "agy"),
    (Harness::Pi, "pi"),
    (Harness::Opencode, "opencode"),
    (Harness::GeminiCli, "Gemini CLI"),
    (Harness::Copilot, "Copilot"),
];

impl T3Read {
    /// What was found, as counts and schema problems. It holds nothing from the store but its
    /// schema version, so it can be shared.
    pub fn summary(&self) -> String {
        match self {
            Self::NotFound => "T3 store: not found\n".to_owned(),
            Self::Unsupported(unsupported) => format!("T3 store: unsupported: {unsupported}\n"),
            Self::Read(overlay) => counts(overlay),
        }
    }
}

fn counts(overlay: &Overlay) -> String {
    let threads = &overlay.threads;
    let number = |counted: fn(&T3Thread) -> bool| threads.iter().filter(|t| counted(t)).count();
    let instances: Vec<String> = HARNESSES
        .iter()
        .filter_map(|(harness, name)| {
            let of_it = overlay.instances.iter().filter(|i| i.harness == *harness);
            let count = of_it.count();
            (count > 0).then(|| format!("{name} {count}"))
        })
        .collect();
    let projects: BTreeSet<_> = threads
        .iter()
        .filter_map(|thread| thread.project.as_ref())
        .map(|project| (&project.root, &project.title))
        .collect();
    let sessions = || threads.iter().flat_map(|thread| &thread.sessions);

    let mut text = format!(
        "T3 store: read at schema version {}
provider instances: {} ({})
Projects: {}
threads: {}
  pinned: {}
  archived: {}
  in a Worktree: {}
  with PR links: {} ({} links)
  Forks: {}
  Subagent threads: {} ({} with no native session)
  workflow threads: {} ({} with an ended Run)
native sessions: {}
  threads with more than one: {}
  of no Harness Stead has: {}
",
        overlay.schema_version,
        overlay.instances.len(),
        instances.join(", "),
        projects.len(),
        threads.len(),
        number(|t| t.pinned),
        number(|t| t.archived),
        number(|t| t.worktree.is_some()),
        number(|t| !t.pull_requests.is_empty()),
        threads.iter().map(|t| t.pull_requests.len()).sum::<usize>(),
        number(|t| t.forked_from.is_some()),
        number(|t| t.subagent_of.is_some()),
        number(|t| t.subagent_of.is_some() && t.sessions.is_empty()),
        number(|t| t.workflow_run_ended.is_some()),
        number(|t| t.workflow_run_ended == Some(true)),
        sessions().count(),
        number(|t| t.sessions.len() > 1),
        sessions().filter(|s| s.harness.is_none()).count(),
    );
    if overlay.problems.is_empty() {
        text.push_str("problems: none\n");
    } else {
        text.push_str("problems:\n");
        for (problem, count) in &overlay.problems {
            let _ = writeln!(text, "  {count} × {problem}");
        }
    }
    text
}
