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

/// Orders Projects for the Project picker and `A-H`/`A-L`.
///
/// With a blank query, active Projects come before inactive ones, each part sorted
/// alphabetically without regard to case (ties broken by id). With a non-empty query, every
/// matching row is ranked by fuzzy match against its name regardless of active status, with ties
/// broken alphabetically without regard to case (then by id).
pub fn picker_rows(projects: &[ProjectEntry], query: &str) -> Vec<ProjectEntry> {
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
        return rows;
    }
    let query_lower: Vec<char> = query.to_lowercase().chars().collect();
    let mut ranked: Vec<_> = projects
        .iter()
        .filter_map(|entry| {
            let name_lower = one_line(&entry.name).to_lowercase();
            let score = fuzzy_rank(&query_lower, &name_lower)?;
            Some((score, name_lower, entry.id.as_str(), entry))
        })
        .collect();
    ranked.sort_by(|(sa, na, ia, _), (sb, nb, ib, _)| (sa, na, ia).cmp(&(sb, nb, ib)));
    ranked
        .into_iter()
        .map(|(_, _, _, entry)| entry.clone())
        .collect()
}

/// Ranks a case-insensitive match of `query` against `name_lower`: lower is better.
///
/// Tiers: prefix (0), word-boundary substring (1), substring (2), ordered subsequence (3).
/// Picks the best occurrence across `name_lower` for both contiguous matches and subsequence
/// spread.
fn fuzzy_rank(query: &[char], name_lower: &str) -> Option<(u8, usize)> {
    let Some((&first_char, rest)) = query.split_first() else {
        return None;
    };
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
