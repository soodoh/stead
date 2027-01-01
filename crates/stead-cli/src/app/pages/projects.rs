//! Pure ordering and fuzzy ranking for the project picker.

use std::cmp::Reverse;

use crate::app::popover::fuzzy_match;
use crate::text::one_line;

/// One Project record as the project picker orders and matches it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectEntry {
    /// The Project's id.
    pub id: String,
    /// What the Project is called (its title if set, else the directory's name).
    pub name: String,
    /// The Project's directory path.
    pub path: String,
    /// Whether the Project has at least one active (non-archived, non-hidden) Thread.
    pub active: bool,
    /// Whether the repository's directory is currently missing from disk.
    pub missing: bool,
}

/// Orders Projects for the project picker and `A-H`/`A-L`.
///
/// With a blank query, active Projects come before inactive ones, each part sorted
/// alphabetically without regard to case (ties broken by id). With a non-empty query, every
/// matching row is ranked by fuzzy match against its name regardless of active status, with ties
/// broken alphabetically without regard to case (then by id).
pub fn picker_rows(projects: &[ProjectEntry], query: &str) -> Vec<ProjectEntry> {
    let query = query.trim();
    if query.is_empty() {
        let mut rows = projects.to_vec();
        rows.sort_by_cached_key(|entry| {
            (!entry.active, entry.name.to_lowercase(), entry.id.clone())
        });
        return rows;
    }
    let mut ranked: Vec<_> = projects
        .iter()
        .filter_map(|entry| {
            let (score, _) = fuzzy_match(query, &one_line(&entry.name))?;
            Some((
                Reverse(score),
                entry.name.to_lowercase(),
                entry.id.as_str(),
                entry,
            ))
        })
        .collect();
    ranked.sort_by(|(sa, na, ia, _), (sb, nb, ib, _)| (sa, na, ia).cmp(&(sb, nb, ib)));
    ranked
        .into_iter()
        .map(|(_, _, _, entry)| entry.clone())
        .collect()
}
