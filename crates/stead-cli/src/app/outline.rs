//! The outline page (#52): tabs, foldable groups of rows, the detail inline under the selected
//! row or in a sheet of its own, and that row's keys on the bottom line. Needs you, Settings and
//! the pages of #132 are all one, drawn by [`render::outline`](crate::render::outline).
//!
//! A page builds an [`Outline`] of what it has now, and keeps the selected [`Target`] and the
//! folds itself. Keys and clicks move the selection, and come to an [`Outcome`] when the page has
//! something to do.

use ratatui::style::Color;
use ratatui::text::Span;

pub use super::filter_bar::FilterBar;

/// What a page shows now.
#[derive(Clone, Debug, Default)]
pub struct Outline {
    /// The tabs. With fewer than two, none show.
    pub tabs: Vec<TabLabel>,
    /// The tab that is open, from 0.
    pub tab: usize,
    /// What the rows are filtered by, over them.
    pub filter_bar: FilterBar,
    /// The groups of the open tab.
    pub groups: Vec<Group>,
    /// What a tab of figures shows in place of groups.
    pub figures: Option<Figures>,
    /// What it says when there are no groups.
    pub empty: String,
    /// The keys that fold and unfold a group, for the bottom line while one is selected.
    pub fold_hints: Vec<Hint>,
    /// The keys that act on the whole page, for the bottom line after the ones of what is
    /// selected.
    pub hints: Vec<Hint>,
    /// What a click selected, and where it keeps to.
    pub held: Option<Held>,
    /// Whether the screen is narrow. The tabs' names are the short ones then, and the detail
    /// isn't under its row but in a [`Sheet`].
    pub is_narrow: bool,
}

/// What a tab shows that has figures rather than rows. It scrolls as a whole.
#[derive(Clone, Debug, Default)]
pub struct Figures {
    /// Its parts, from the top, with an empty line between two.
    pub blocks: Vec<Block>,
    /// How many lines it is scrolled down, as far as there are that many.
    pub scroll: usize,
}

/// One part of [`Figures`].
#[derive(Clone, Debug)]
pub enum Block {
    /// Lines of text, each wrapped, and whether it stands out.
    Text(Vec<(String, Emphasis)>),
    /// A line for each share of a whole, with a bar as long as it is large.
    Shares(Vec<Portion>),
    /// Labels, each with its figure.
    Stats(Vec<(String, String)>),
    /// A title over one bar of a whole, split into its portions, with a legend.
    Whole(String, Vec<Portion>),
    /// A title over a braille line chart of series over shared buckets.
    Chart(Chart),
    /// A title over a table with aligned columns.
    Table(Table),
}

/// A table with aligned columns.
#[derive(Clone, Debug)]
pub struct Table {
    /// Its heading.
    pub title: String,
    /// Column headers, alignments, and active sort marker.
    pub columns: Vec<Column>,
    /// Data rows, each cell aligned with [`columns`](Self::columns).
    pub rows: Vec<Vec<String>>,
}

/// A column of a [`Table`].
#[derive(Clone, Debug)]
pub struct Column {
    /// Header text.
    pub header: String,
    /// Whether the header and cells align to the right edge.
    pub align_right: bool,
    /// Whether rows are sorted by this column.
    pub sorted: bool,
}

/// A braille line chart over shared buckets.
#[derive(Clone, Debug)]
pub struct Chart {
    /// Its heading.
    pub title: String,
    /// Horizontal-axis labels from left to right (2 or 3).
    pub x_labels: Vec<String>,
    /// Vertical-axis labels from bottom to top (2 or 3).
    pub y_labels: Vec<String>,
    /// Number of buckets on the horizontal axis.
    pub buckets: usize,
    /// Upper bound of the vertical axis (strictly positive).
    pub max_value: u64,
    /// One plotted line per series.
    pub series: Vec<Series>,
}

/// One line of a [`Chart`].
#[derive(Clone, Debug)]
pub struct Series {
    /// What it is called in the legend.
    pub name: String,
    /// Its color, if it has one of its own.
    pub color: Option<Color>,
    /// One value per bucket, aligned with the chart's horizontal axis.
    pub values: Vec<u64>,
}

/// How much a line of text stands out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Emphasis {
    /// Ordinary text.
    Plain,
    /// The most important one.
    Strong,
    /// An aside.
    Dim,
}

/// A portion of a whole.
#[derive(Clone, Debug)]
pub struct Portion {
    /// What it is called.
    pub name: String,
    /// What its bar is drawn with.
    pub glyph: char,
    /// The bar's color, if it has one of its own.
    pub color: Option<Color>,
    /// How large it is, in the whole's unit.
    pub value: u64,
    /// Its size as text.
    pub figure: String,
    /// Its share of the whole as text.
    pub percent: String,
}

/// What a tab is called.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabLabel {
    /// Its name.
    pub name: String,
    /// Its name on a narrow screen.
    pub short: String,
}

/// Rows that fold together.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Group {
    /// What the fold is kept under in the client state, which no other group may have.
    pub name: String,
    /// What it is called.
    pub title: String,
    /// Whether its rows are folded away.
    pub folded: bool,
    /// The rows.
    pub rows: Vec<Row>,
}

/// One row of a group.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Row {
    /// What it is, which no other row may have. The selection keeps to it as rows come and go.
    pub id: String,
    /// One column before the title, such as `◆`.
    pub mark: Span<'static>,
    /// Its line.
    pub title: String,
    /// What the line has at its right.
    pub right: String,
    /// What gives way on a line without room for all of it. Without this, `right` is cut at its
    /// start. With it, `right` is what matters most and stays whole, and the title is cut at its
    /// start, so that its end, which tells it from others, stays. These follow `right`, and are
    /// left out, the first of them first, where the title has no room to tell anything.
    pub after_right: Option<Vec<String>>,
    /// What shows under it while it is selected.
    pub detail: Vec<String>,
    /// Its web address, which its title links to and a key opens.
    pub url: Option<String>,
    /// The keys that act on it, for the bottom line.
    pub hints: Vec<Hint>,
    /// A line under it that always shows, unlike its detail.
    pub note: Option<String>,
    /// A line over it, which can't be selected, such as what the rows from here on are.
    pub heading: Option<String>,
    /// Whether it belongs to the row over it: it is set in further, and its group doesn't count
    /// it.
    pub nested: bool,
    /// Whether it is dimmed, as what it says may no longer be so.
    pub dim: bool,
}

impl Row {
    /// Everything for the right side.
    pub(crate) fn whole_right(&self) -> String {
        with_after(&self.right, self.after_right.as_deref().unwrap_or_default())
    }
}

/// `right` and what [follows it](Row::after_right), with a dot between.
pub(crate) fn with_after(right: &str, after: &[String]) -> String {
    let parts = std::iter::once(right).chain(after.iter().map(String::as_str));
    parts.collect::<Vec<_>>().join(" · ")
}

/// A key, and what it does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hint {
    /// The key, as the keymap writes it.
    pub key: String,
    /// What it does.
    pub label: String,
}

/// A row and its detail on a screen of their own, for a narrow one.
#[derive(Clone, Debug, Default)]
pub struct Sheet {
    /// What closing it goes back to.
    pub back: String,
    /// The row.
    pub row: Row,
    /// The keys for its bottom line.
    pub hints: Vec<Hint>,
    /// How many lines it is scrolled down.
    pub scroll: usize,
}

/// What can be selected: a group's own line, or a row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// The group with this name.
    Group(String),
    /// The row with this id.
    Row(String),
}

/// A row or a group's line that a click selected. While it is selected, it keeps to the line of
/// the screen that it was clicked on, so that a second click there is on it too.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Held {
    /// What was clicked.
    pub target: Target,
    /// The screen's line, from 0 at its top.
    pub line: u16,
}

/// A part of the page that can be clicked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Part {
    /// The tab at this place.
    Tab(usize),
    /// What the rows are filtered by.
    FilterBar,
    /// A group's own line.
    Group(String),
    /// A row, or the detail under it.
    Row(String),
}

/// Where the selection goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Move {
    /// One down.
    Next,
    /// One up.
    Previous,
    /// To the top.
    First,
    /// To the bottom.
    Last,
}

/// Something for the page to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Open the row with this id.
    Open(String),
    /// Fold or unfold the group with this name.
    Fold(String),
    /// Show the tab at this place.
    Tab(usize),
    /// Let the user change what the rows are filtered by.
    Filter,
}

impl Outline {
    /// Everything that can be selected, from the top.
    fn targets(&self) -> impl Iterator<Item = Target> {
        self.groups.iter().flat_map(|group| {
            let rows = group.rows.iter().filter(|_| !group.folded);
            let rows = rows.map(|row| Target::Row(row.id.clone()));
            std::iter::once(Target::Group(group.name.clone())).chain(rows)
        })
    }

    /// What is selected: `selection` if it is still there, or else the first row, or the first
    /// group when all of them are folded.
    pub fn selected(&self, selection: Option<&Target>) -> Option<Target> {
        let kept = selection.filter(|kept| self.targets().any(|it| it == **kept));
        kept.cloned()
            .or_else(|| self.targets().find(|it| matches!(it, Target::Row(_))))
            .or_else(|| self.targets().next())
    }

    /// The selected row, unless a group is selected.
    pub fn selected_row(&self, selection: Option<&Target>) -> Option<&Row> {
        let Target::Row(id) = self.selected(selection)? else {
            return None;
        };
        let mut rows = self.groups.iter().flat_map(|group| &group.rows);
        rows.find(|row| row.id == id)
    }

    /// Moves the selection.
    pub fn go(&self, selection: &mut Option<Target>, to: Move) {
        let targets: Vec<Target> = self.targets().collect();
        let selected = self.selected(selection.as_ref());
        let at = targets.iter().position(|it| Some(it) == selected.as_ref());
        let at = at.unwrap_or(0);
        let last = targets.len().saturating_sub(1);
        let to = match to {
            Move::Next => (at + 1).min(last),
            Move::Previous => at.saturating_sub(1),
            Move::First => 0,
            Move::Last => last,
        };
        *selection = targets.get(to).cloned();
    }

    /// Opens what is selected: a row, or a group, which folds or unfolds.
    pub fn open(&self, selection: &mut Option<Target>) -> Option<Outcome> {
        match self.selected(selection.as_ref())? {
            Target::Group(name) => Some(self.fold_group(selection, name)),
            Target::Row(id) => Some(Outcome::Open(id)),
        }
    }

    /// Folds or unfolds the selected group, or the group of the selected row.
    pub fn fold(&self, selection: &mut Option<Target>) -> Option<Outcome> {
        let name = match self.selected(selection.as_ref())? {
            Target::Group(name) => name,
            Target::Row(id) => {
                let has_it = |group: &&Group| group.rows.iter().any(|row| row.id == id);
                self.groups.iter().find(has_it)?.name.clone()
            }
        };
        Some(self.fold_group(selection, name))
    }

    /// The group's own line is what stays on screen, so it takes the selection.
    fn fold_group(&self, selection: &mut Option<Target>, name: String) -> Outcome {
        *selection = Some(Target::Group(name.clone()));
        Outcome::Fold(name)
    }

    /// Goes `by` tabs on, around the ends.
    pub fn turn(&self, by: isize) -> Option<Outcome> {
        let count = isize::try_from(self.tabs.len()).ok()?;
        let tab = isize::try_from(self.tab).ok()?;
        (count > 1).then(|| Outcome::Tab((tab + by).rem_euclid(count).unsigned_abs()))
    }

    /// Takes a click on a part that was drawn on the screen's line `line`. A first one on a row
    /// selects it, and one on the selected row opens it. One on a group's line folds or unfolds
    /// it. What it selects is held on that line.
    pub fn click(
        &self,
        selection: &mut Option<Target>,
        held: &mut Option<Held>,
        part: Part,
        line: u16,
    ) -> Option<Outcome> {
        match part {
            Part::Tab(tab) => (tab != self.tab).then_some(Outcome::Tab(tab)),
            Part::FilterBar => Some(Outcome::Filter),
            Part::Group(name) => {
                let target = Target::Group(name.clone());
                *held = Some(Held { target, line });
                Some(self.fold_group(selection, name))
            }
            Part::Row(id) => {
                let target = Target::Row(id.clone());
                if self.selected(selection.as_ref()).as_ref() == Some(&target) {
                    return Some(Outcome::Open(id));
                }
                *selection = Some(target.clone());
                *held = Some(Held { target, line });
                None
            }
        }
    }
}
