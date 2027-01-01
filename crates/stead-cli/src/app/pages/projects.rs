//! Pure ordering and fuzzy ranking for the Project picker.

use crate::text::one_line;

/// One Project record as the Project picker orders and matches it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectEntry {
    /// The Project's id.
    pub id: String,
    /// What the Project is called (its title if set, else the directory's name).
    pub name: String,
    /// Whether the Project has at least one active (non-archived, non-hidden) Thread.
    pub active: bool,
    /// Whether the repository's directory is currently missing from disk.
    pub missing: bool,
}

/// What the All Projects pseudo-Project is called in the picker and shell.
pub const ALL_PROJECTS_NAME: &str = "All Projects";

/// One row of the Project picker and one stop of `A-H`/`A-L`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PickerRow {
    /// The pseudo-Project spanning every Project across connected Environments.
    AllProjects,
    /// A concrete Project.
    Project(ProjectEntry),
}

/// Orders All Projects and concrete Projects for the Project picker and `A-H`/`A-L`.
///
/// With a blank query, All Projects comes first, then active Projects, then inactive ones, each
/// part sorted alphabetically without regard to case (ties broken by id). With a non-empty query,
/// every matching row (including All Projects) is ranked by fuzzy match against its name
/// regardless of active status, with ties broken alphabetically without regard to case, placing
/// All Projects before a concrete Project of the same name (then by id).
pub fn picker_rows(projects: &[ProjectEntry], query: &str) -> Vec<PickerRow> {
    let query = one_line(query);
    let query = query.trim();
    if query.is_empty() {
        let mut rows = projects.to_vec();
        rows.sort_by_cached_key(|entry| {
            (
                !entry.active,
                one_line(&entry.name).to_lowercase(),
                entry.id.clone(),
            )
        });
        return std::iter::once(PickerRow::AllProjects)
            .chain(rows.into_iter().map(PickerRow::Project))
            .collect();
    }
    let query_lower: Vec<char> = query.to_lowercase().chars().collect();
    let all_name = ALL_PROJECTS_NAME.to_lowercase();
    let mut ranked: Vec<_> = fuzzy_rank(&query_lower, &all_name)
        .map(|score| {
            (
                score,
                all_name.clone(),
                None::<&str>,
                PickerRow::AllProjects,
            )
        })
        .into_iter()
        .chain(projects.iter().filter_map(|entry| {
            let name_lower = one_line(&entry.name).to_lowercase();
            let score = fuzzy_rank(&query_lower, &name_lower)?;
            Some((
                score,
                name_lower,
                Some(entry.id.as_str()),
                PickerRow::Project(entry.clone()),
            ))
        }))
        .collect();
    ranked.sort_by(|(sa, na, ia, _), (sb, nb, ib, _)| (sa, na, ia).cmp(&(sb, nb, ib)));
    ranked.into_iter().map(|(_, _, _, row)| row).collect()
}

/// Ranks a case-insensitive match of `query` against `name_lower`: lower is better.
///
/// Tiers: prefix (0), word-boundary substring (1), substring (2), ordered subsequence (3).
/// Picks the best occurrence across `name_lower` for both contiguous matches and subsequence
/// spread.
fn fuzzy_rank(query: &[char], name_lower: &str) -> Option<(u8, usize)> {
    let (&first_char, rest) = query.split_first()?;
    let name_chars: Vec<char> = name_lower.chars().collect();
    if let Some(best) = name_chars
        .windows(query.len())
        .enumerate()
        .filter(|(_, window)| *window == query)
        .map(|(pos, _)| {
            if pos == 0 {
                (0, 0)
            } else if matches!(name_chars[pos - 1], '-' | '_' | '.' | '/' | ' ') {
                (1, pos)
            } else {
                (2, pos)
            }
        })
        .min()
    {
        return Some(best);
    }

    let mut best_spread: Option<usize> = None;
    for (start, &ch) in name_chars.iter().enumerate() {
        if ch != first_char {
            continue;
        }
        let mut from = start + 1;
        let mut last = start;
        let mut matched = true;
        for &wanted in rest {
            let Some(offset) = name_chars[from..].iter().position(|&c| c == wanted) else {
                matched = false;
                break;
            };
            last = from + offset;
            from = last + 1;
        }
        if matched {
            let spread = last - start;
            best_spread = Some(best_spread.map_or(spread, |best| best.min(spread)));
        }
    }
    best_spread.map(|spread| (3, spread))
}
