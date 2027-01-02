//! Stead's pages: Workflows, Pull requests, Issues and Usage. Each is an outline page that keeps
//! its tab, its folds and its filters on this Device, and that a [`PageRoute`] opens.
//!
//! This is what they have in common. Each page gets its content in a ticket of its own, and gives
//! its rows to [`App::list`]. Usage's tabs build theirs themselves: Quota its rows, from the
//! Environment index, and Cost & tokens figures in place of rows.

pub mod cost;
pub mod projects;
pub mod route;
pub mod schema_form;
pub(super) mod usage;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use stead_protocol::request::Page;

use super::filter_bar::{Filter, FilterBar, FilterOption};
use super::outline::{Group, Held, Hint, Move, Outcome, Outline, Part, Sheet, TabLabel, Target};
use super::{App, Effect, Focus, Memory, Popup, ViewState};
use crate::config::{ClientState, Filters, View};
use crate::keymap::{Action, Context};
use crate::render;
use crate::text::{is_url, wire_name};
use route::{PageRoute, PageTab};

/// What a page without any content yet says.
const NOT_BUILT: &str = "This page isn't built yet.";

/// What the user is doing on the open page. Leaving the page, or a tab of it, forgets it.
#[derive(Clone, Debug, Default)]
pub(crate) struct PageState {
    /// What the user moved to.
    pub(crate) selection: Option<Target>,
    /// What a click selected, until the keys, the wheel, the search, the filters or a resize of
    /// the screen let go of it.
    held: Option<Held>,
    /// The row that a page route led to. Until the user folds or filters something, it shows
    /// whatever is folded or filtered.
    pub(super) shown_record: Option<String>,
    /// Whether the user is writing in the search, which holds only while the page has the focus.
    pub(super) is_searching: bool,
    /// The sheet that was opened. It only shows on a narrow screen.
    pub(super) sheet: Option<OpenSheet>,
    /// How many lines a tab of figures is scrolled down.
    scroll: usize,
}

/// A sheet with a row's detail.
#[derive(Clone, Debug)]
pub(super) struct OpenSheet {
    /// The row's id.
    row: String,
    /// How many lines it is scrolled down.
    scroll: usize,
}

impl OpenSheet {
    fn new(row: String) -> Self {
        Self { row, scroll: 0 }
    }
}

/// The name of `page` in the client state.
pub(super) fn name(page: Page) -> String {
    wire_name(&page)
}

/// Where the keys of the page that `view` shows are looked up.
pub(super) fn context(view: Option<&View>) -> Context {
    match view {
        Some(View::Settings) => Context::Settings,
        view => view
            .and_then(View::page)
            .map_or(Context::Page, Context::OnPage),
    }
}

/// The tab of `page` that was open last, or else its first.
fn tab_of(page: Page, state: &ClientState) -> PageTab {
    let tabs = PageTab::of(page);
    let last = state.page_tabs.get(&name(page));
    let last = last.and_then(|last| tabs.iter().find(|tab| tab.name() == last));
    *last.unwrap_or(&tabs[0])
}

/// The filters that `tab` offers, as far as their options are known without its content.
fn offered(tab: PageTab) -> Vec<Filter> {
    match tab {
        PageTab::Runs => vec![Filter::many(
            "state",
            "State",
            &[
                ("held", "Held"),
                ("running", "Running"),
                ("waiting", "Waiting"),
                ("paused", "Paused"),
                ("suspended", "Suspended"),
                ("completed", "Completed"),
                ("stopped", "Stopped"),
                ("skipped", "Skipped"),
                ("cancelled", "Cancelled"),
            ],
        )],
        PageTab::PullRequests => vec![
            Filter::many(
                "state",
                "State",
                &[
                    ("open", "Open"),
                    ("draft", "Draft"),
                    ("recently_closed", "Recently closed"),
                ],
            ),
            Filter::one(
                "involvement",
                "Involvement",
                &[
                    ("authored", "Authored by me"),
                    ("review_requested", "Review requested from me"),
                    ("assigned", "Assigned to me"),
                ],
            ),
            Filter::one(
                "checks",
                "Checks",
                &[
                    ("passing", "Passing"),
                    ("failing", "Failing"),
                    ("pending", "Pending"),
                ],
            ),
        ],
        PageTab::Issues => vec![Filter::one(
            "involvement",
            "Involvement",
            &[
                ("authored", "Authored by me"),
                ("assigned", "Assigned to me"),
                ("mentioned", "Mentions me"),
            ],
        )],
        PageTab::Workflows
        | PageTab::Pools
        | PageTab::Store
        | PageTab::Quota
        | PageTab::CostAndTokens => Vec::new(),
    }
}

/// Whether there is anything on `tab` to search.
fn is_searchable(tab: PageTab) -> bool {
    tab != PageTab::CostAndTokens
}

impl ViewState<'_> {
    /// The key that does `action` in `context` and what it does, for a page's bottom line.
    pub(super) fn hint(&self, context: Context, action: Action, label: &str) -> Option<Hint> {
        let key = self.loaded.keymap.key_for(context, action)?;
        Some(Hint {
            key,
            label: label.to_owned(),
        })
    }

    /// Whether the group is folded, which without a choice of the user's is as it comes.
    pub(super) fn is_folded(&self, group: &str, comes_folded: bool) -> bool {
        let folds = &self.remembered.folds;
        folds.get(group).copied().unwrap_or(comes_folded)
    }

    /// The outline page that is open, if the View is one.
    pub(crate) fn outline(&self, is_narrow: bool) -> Option<Outline> {
        let mut outline = match self.view? {
            View::Thread { .. } => return None,
            View::NeedsYou => self.needs_you(),
            View::Settings => self.settings_page(),
            view => self.page(view.page()?, is_narrow),
        };
        outline.held.clone_from(&self.page_state.held);
        Some(outline)
    }

    /// The tab that is open, on a page that has any.
    fn tab(&self) -> Option<PageTab> {
        Some(tab_of(self.view?.page()?, self.remembered))
    }

    /// What `tab` is filtered by. A record that a page route led to shows all the same, so until
    /// the user does something about the filters, there are none then.
    pub(crate) fn filters(&self, tab: PageTab) -> Filters {
        let filters = self.remembered.page_filters.get(tab.name());
        let filters = filters.filter(|_| self.page_state.shown_record.is_none());
        let mut filters = filters.cloned().unwrap_or_default();
        if !is_searchable(tab) {
            filters.text.clear();
        }
        filters
    }

    /// The filters that `tab` offers.
    fn offers(&self, tab: PageTab) -> Vec<Filter> {
        match tab {
            PageTab::CostAndTokens => self.cost_filters(),
            tab => offered(tab),
        }
    }

    fn page(&self, page: Page, is_narrow: bool) -> Outline {
        let context = Context::OnPage(page);
        let hint = |action, label| self.hint(context, action, label);
        let tab = tab_of(page, self.remembered);
        let tabs = PageTab::of(page);
        let filters = self.filters(tab);
        let offered = self.offers(tab);

        let is_searching = self.page_state.is_searching;
        let shown_record = self.page_state.shown_record.as_ref();
        // Quota's rows are made from the Environment index, and the other tabs' are given.
        let list = match tab {
            PageTab::Quota => Some(self.quota_groups()),
            tab => self.lists.get(&tab).cloned(),
        };
        let is_built = list.is_some();
        let mut groups = list.unwrap_or_default();
        for group in &mut groups {
            let has_record = |id: &String| group.rows.iter().any(|row| row.id == *id);
            group.folded =
                self.is_folded(&group.name, group.folded) && !shown_record.is_some_and(has_record);
            for row in &mut group.rows {
                // The keys are text then.
                if is_searching {
                    row.hints.clear();
                    continue;
                }
                if row.url.as_deref().is_some_and(is_url) {
                    row.hints.extend(hint(Action::OpenLink, "open link"));
                }
                // A nested row has no sheet: Enter opens what it is of.
                if is_narrow && !row.nested {
                    row.hints.splice(..0, hint(Action::Open, "details"));
                }
            }
        }
        let mut empty = match tab {
            _ if !is_built => NOT_BUILT,
            PageTab::Quota if filters.is_empty() => "No quota has been reported.",
            _ if filters.is_empty() => "Nothing here.",
            _ => "Nothing matches the search and the filters.",
        }
        .to_owned();
        let mut figures = None;
        if tab == PageTab::CostAndTokens {
            match self.cost_figures() {
                Ok(it) => figures = Some(it),
                Err(why) => empty = why,
            }
        }
        let in_search = |action, label| self.hint(Context::Popup, action, label);
        let search_hints = [
            in_search(Action::Open, "keep"),
            in_search(Action::Close, "clear"),
            None,
            None,
        ];
        let page_hints = [
            hint(Action::SearchPage, "search").filter(|_| is_searchable(tab)),
            hint(Action::FilterPage, "filter").filter(|_| !offered.is_empty()),
            hint(Action::ToggleUsageShow, self.other_figure()).filter(|_| tab == PageTab::Quota),
            hint(Action::ToggleUsageUnit, self.other_unit())
                .filter(|_| tab == PageTab::CostAndTokens),
            hint(Action::ToggleUsageBreakdown, self.other_breakdown())
                .filter(|_| tab == PageTab::CostAndTokens),
            hint(Action::NextPageTab, "next tab").filter(|_| tabs.len() > 1),
            hint(Action::Fold, "fold").filter(|_| !groups.is_empty()),
        ];
        let hints: Vec<Hint> = if is_searching {
            search_hints.into_iter().flatten().collect()
        } else {
            page_hints.into_iter().flatten().collect()
        };
        Outline {
            tabs: tabs
                .iter()
                .map(|tab| TabLabel {
                    name: tab.title().to_owned(),
                    short: tab.short_title().to_owned(),
                })
                .collect(),
            tab: tabs.iter().position(|it| *it == tab).unwrap_or(0),
            filter_bar: FilterBar::new(&offered, &filters, is_searching),
            groups,
            figures,
            empty,
            // It is among the page's.
            fold_hints: Vec::new(),
            hints,
            held: None,
            is_narrow,
        }
    }

    /// The sheet with the selected row's detail, if it is open. It takes the screen's place where
    /// that is narrow.
    pub(crate) fn sheet(&self) -> Option<Sheet> {
        let open = self.page_state.sheet.as_ref();
        let open = open.filter(|_| self.focus == Focus::Page)?;
        // The detail is there already, so its key isn't among the row's.
        let outline = self.outline(false)?;
        let row = outline.selected_row(self.page_state.selection.as_ref());
        // Another row is selected while this one isn't listed.
        let mut row = row.filter(|row| row.id == open.row)?.clone();
        let mut hints = std::mem::take(&mut row.hints);
        hints.extend(self.hint(context(self.view), Action::Close, "close"));
        Some(Sheet {
            back: self.tab()?.title().to_owned(),
            row,
            hints,
            scroll: open.scroll,
        })
    }

    /// The filters that the open page offers, and what is chosen of them.
    pub(crate) fn offered_filters(&self) -> (Vec<Filter>, Filters) {
        let tab = self.tab();
        let filters = tab.map(|tab| (self.offers(tab), self.filters(tab)));
        filters.unwrap_or_default()
    }
}

/// Every option of `filters`, in the order they show, each with its filter.
pub(crate) fn filter_options(filters: &[Filter]) -> impl Iterator<Item = (&Filter, &FilterOption)> {
    filters
        .iter()
        .flat_map(|filter| filter.options.iter().map(move |option| (filter, option)))
}

impl App {
    /// Sets what `tab` lists. Its rows are what comes through [its filters](Filters), and the
    /// row of a record that a [`PageRoute`] leads to has [`Record::row_id`](route::Record::row_id)
    /// for its id. A group's `folded` is how it comes, before the user folds or unfolds it.
    pub fn list(&mut self, tab: PageTab, groups: Vec<Group>) {
        self.lists.insert(tab, groups);
    }

    /// Opens what a link into a page leads to. The record it names is selected, or will be once
    /// the page lists it.
    pub fn open_page(&mut self, route: PageRoute) -> Vec<Effect> {
        let (view, tab, record) = route.into_parts();
        let mut effects = self.show(view);
        if let Some(tab) = tab.filter(|tab| self.view().tab() != Some(*tab)) {
            effects.push(self.turn_to(tab));
        }
        if let Some(record) = record {
            let id = record.row_id();
            self.page_state = PageState {
                selection: Some(Target::Row(id.clone())),
                held: None,
                shown_record: Some(id.clone()),
                sheet: render::is_narrow(self.size).then(|| OpenSheet::new(id)),
                is_searching: false,
                scroll: 0,
            };
        } else {
            self.page_state = PageState {
                selection: self.page_state.selection.take(),
                ..PageState::default()
            };
        }
        effects.extend(self.sync_usage());
        effects.extend(self.sync_activity());
        effects
    }

    /// Selects a specific Needs you item row (unfolding its group if needed) without answering it.
    pub(super) fn select_needs_you_item(&mut self, item_id: Option<&str>) {
        if let Some(id) = item_id {
            let id = id.to_owned();
            self.page_state.selection = Some(Target::Row(id.clone()));
            self.page_state.shown_record = Some(id);
            self.page_state.held = None;
            self.page_state.is_searching = false;
        }
    }

    /// Has the outline page that has the focus act on its selection.
    pub(super) fn on_page(
        &mut self,
        act: impl Fn(&Outline, &mut Option<Target>) -> Option<Outcome>,
    ) -> Vec<Effect> {
        let page = self.outline().filter(|_| self.focus == Focus::Page);
        let Some(page) = page else {
            return Vec::new();
        };
        match act(&page, &mut self.page_state.selection) {
            Some(outcome) => self.page_outcome(&page, outcome),
            None => Vec::new(),
        }
    }

    pub(super) fn outline(&self) -> Option<Outline> {
        self.view().outline(render::is_narrow(self.size))
    }

    pub(super) fn turn_page(&mut self, by: isize) -> Vec<Effect> {
        self.on_page(|page, _| page.turn(by))
    }

    /// Lets go of what clicks hold in place, as the screen's lines are no longer the same ones.
    pub(super) fn let_go_of_held(&mut self) {
        self.page_state.held = None;
        self.settings.held_over_conversation = None;
    }

    pub(super) fn move_on_page(&mut self, to: Move) {
        if let Some(page) = self.outline() {
            if page.figures.is_some() {
                self.scroll_figures(match to {
                    Move::Next => 1,
                    Move::Previous => -1,
                    Move::First => isize::MIN,
                    Move::Last => isize::MAX,
                });
                return;
            }
            self.page_state.sheet = None;
            self.page_state.held = None;
            page.go(&mut self.page_state.selection, to);
        }
    }

    /// Takes a click on the page, on the screen's line `line`.
    pub(super) fn click_page(&mut self, part: Part, line: u16) -> Vec<Effect> {
        self.set_focus(Focus::Page);
        self.page_state.sheet = None;
        let Some(page) = self.outline() else {
            return Vec::new();
        };
        let PageState {
            selection, held, ..
        } = &mut self.page_state;
        match page.click(selection, held, part, line) {
            Some(outcome) => self.page_outcome(&page, outcome),
            None => Vec::new(),
        }
    }

    fn page_outcome(&mut self, page: &Outline, outcome: Outcome) -> Vec<Effect> {
        match outcome {
            // Opening never answers anything.
            Outcome::Open(id) if self.view == Some(View::NeedsYou) => self.open_needs_you(&id),
            Outcome::Open(id) if self.view == Some(View::Settings) => self.open_setting(&id),
            // On a wide screen, the detail shows already. What else opening a row does comes with
            // each page.
            Outcome::Open(id) => {
                if let Some(effects) = self.open_waiting_thread(&id) {
                    return effects;
                }
                if render::is_narrow(self.size) && !self.shows_sheet() {
                    self.page_state.sheet = Some(OpenSheet::new(id));
                }
                Vec::new()
            }
            Outcome::Fold(group) => {
                let shown = page.groups.iter().find(|it| it.name == group);
                let folded = !shown.is_some_and(|it| it.folded);
                self.page_state.shown_record = None;
                vec![self.remember(Memory::Folded { group, folded })]
            }
            Outcome::Tab(at) if self.view == Some(View::Settings) => {
                self.turn_settings(at).into_iter().collect()
            }
            Outcome::Tab(at) => {
                let tabs = self.view.as_ref().and_then(View::page).map(PageTab::of);
                let tab = tabs.and_then(|tabs| tabs.get(at));
                tab.map(|tab| self.turn_to(*tab)).into_iter().collect()
            }
            Outcome::Filter => {
                if self.view().offered_filters().0.is_empty() {
                    self.start_search();
                } else {
                    self.open_filters();
                }
                Vec::new()
            }
        }
    }

    fn turn_to(&mut self, tab: PageTab) -> Effect {
        self.page_state = PageState::default();
        self.remember(Memory::Turned(tab))
    }

    /// Opens the selected row's web address.
    pub(super) fn open_link(&mut self) -> Option<Effect> {
        let page = self.outline().filter(|_| self.focus == Focus::Page)?;
        let row = page.selected_row(self.page_state.selection.as_ref());
        match row
            .and_then(|row| row.url.clone())
            .filter(|url| is_url(url))
        {
            Some(url) => Some(Effect::OpenUrl(url)),
            None => {
                self.inform("There is no link to open here".to_owned());
                None
            }
        }
    }

    /// Whether a sheet shows instead of the page.
    pub(super) fn shows_sheet(&self) -> bool {
        render::is_narrow(self.size) && self.view().sheet().is_some()
    }

    pub(super) fn scroll_sheet(&mut self, by: isize) {
        let last = render::sheet_max_scroll(&self.view(), self.size);
        if let Some(OpenSheet { scroll, .. }) = &mut self.page_state.sheet {
            *scroll = (*scroll).min(last).saturating_add_signed(by).min(last);
        }
    }

    /// Scrolls a tab of figures.
    pub(super) fn scroll_figures(&mut self, by: isize) {
        let last = render::page_max_scroll(&self.view(), self.size);
        let scroll = &mut self.page_state.scroll;
        *scroll = (*scroll).min(last).saturating_add_signed(by).min(last);
    }

    /// Puts the cursor in the page's search.
    pub(super) fn start_search(&mut self) {
        if self.focus == Focus::Page && self.view().tab().is_some_and(is_searchable) {
            self.page_state.shown_record = None;
            self.page_state.sheet = None;
            self.page_state.is_searching = true;
        }
    }

    /// Changes the text that the open page is searched for.
    pub(super) fn write_search(&mut self, write: impl FnOnce(&mut String)) {
        let Some(tab) = self.view().tab() else {
            return;
        };
        let mut filters = self.view().filters(tab);
        write(&mut filters.text);
        self.page_state.held = None;
        // The rows follow at once, and the file once the user is done.
        Memory::Filtered { tab, filters }.apply(&mut self.state);
        self.unsaved_search = Some(tab);
    }

    /// Remembers what was searched for, once the user has left the search.
    pub(super) fn save_search(&mut self) -> Option<Effect> {
        let tab = self
            .unsaved_search
            .take_if(|_| !self.page_state.is_searching)?;
        let filters = self.state.page_filters.get(tab.name());
        let filters = filters.cloned().unwrap_or_default();
        Some(Effect::Remember(Memory::Filtered { tab, filters }))
    }

    /// Carries out an action while the user writes in the search. Enter leaves it, Esc also
    /// clears it, and any other but Up and Down leaves it first.
    pub(super) fn search_action(&mut self, action: Action) -> Vec<Effect> {
        match action {
            Action::SelectNext | Action::SelectPrevious => self.move_to(action),
            Action::Open => self.page_state.is_searching = false,
            Action::Close => self.clear_search(),
            action => {
                self.page_state.is_searching = false;
                return self.act(action, None);
            }
        }
        Vec::new()
    }

    /// Takes a key that is neither bound nor text while the user writes in the search.
    pub(super) fn search_key(&mut self, key: KeyEvent) {
        match (key.code, key.modifiers) {
            (KeyCode::Char('c'), KeyModifiers::CONTROL) => self.clear_search(),
            (KeyCode::Backspace, _) => self.write_search(|search| {
                search.pop();
            }),
            _ => {}
        }
    }

    fn clear_search(&mut self) {
        self.write_search(String::clear);
        self.page_state.is_searching = false;
    }

    /// Opens the popup with the page's filters, or says that it has none.
    pub(super) fn open_filters(&mut self) {
        if self.focus != Focus::Page || self.view().tab().is_none() {
            return;
        }
        self.page_state.shown_record = None;
        if self.view().offered_filters().0.is_empty() {
            self.inform("There are no filters here".to_owned());
        } else {
            self.page_state.sheet = None;
            self.open_popup(Popup::Filters { at: 0 });
        }
    }

    /// Chooses the option at this place in the filters popup, or takes the choice back.
    pub(super) fn toggle_filter(&mut self, at: usize) -> Option<Effect> {
        if let Some(Popup::Filters { at: selected }) = &mut self.popup {
            *selected = at;
        }
        let tab = self.view().tab()?;
        let (offered, mut filters) = self.view().offered_filters();
        let (filter, option) = filter_options(&offered).nth(at)?;
        filter.toggle(&mut filters, &option.name);
        self.page_state.held = None;
        Some(self.remember(Memory::Filtered { tab, filters }))
    }
}
