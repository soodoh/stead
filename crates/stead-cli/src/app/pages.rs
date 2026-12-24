//! Stead's pages: Workflows, Pull requests, Issues and Usage. Each is an outline page that keeps
//! its tab, its folds and its filters on this Device, and that a [`PageRoute`] opens.
//!
//! This is what they have in common. Each page gets its content in a ticket of its own, and gives
//! it to [`App::list`].

pub mod route;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use stead_protocol::request::{Page, RequestBody, ViewedObject};

use super::filter_bar::{Filter, FilterBar, FilterOption};
use super::outline::{Group, Hint, Move, Outcome, Outline, Part, Sheet, TabLabel, Target};
use super::{App, Effect, Focus, Memory, Popup, ViewState};
use crate::config::{ClientState, Filters, View};
use crate::keymap::{Action, Context};
use crate::render;
use crate::text::{is_url, wire_name};
use route::{PageRoute, Tab};

/// The name of `page` in the client state.
pub(super) fn name(page: Page) -> String {
    wire_name(&page)
}

/// Where the keys of the page that `view` shows are looked up.
pub(super) fn context(view: Option<&View>) -> Context {
    let page = view.and_then(View::page);
    page.map_or(Context::Page, Context::OnPage)
}

/// The tab of `page` that was open last, or else its first.
fn tab_of(page: Page, state: &ClientState) -> Tab {
    let tabs = Tab::of(page);
    let last = state.page_tabs.get(&name(page));
    let last = last.and_then(|last| tabs.iter().find(|tab| tab.name() == last));
    *last.unwrap_or(&tabs[0])
}

/// The filters that `tab` offers, as far as their options are known without its content.
fn offered(tab: Tab) -> Vec<Filter> {
    match tab {
        Tab::Runs => vec![Filter::many(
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
        Tab::PullRequests => vec![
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
        Tab::Issues => vec![Filter::one(
            "involvement",
            "Involvement",
            &[
                ("authored", "Authored by me"),
                ("assigned", "Assigned to me"),
                ("mentioned", "Mentions me"),
            ],
        )],
        Tab::Workflows | Tab::Pools | Tab::Store | Tab::Quota | Tab::CostAndTokens => Vec::new(),
    }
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
        match self.view? {
            View::NeedsYou => Some(self.needs_you()),
            view => Some(self.page(view.page()?, is_narrow)),
        }
    }

    /// The tab that is open, on a page that has any.
    fn tab(&self) -> Option<Tab> {
        Some(tab_of(self.view?.page()?, self.remembered))
    }

    /// What `tab` is filtered by. A record that a route led to shows all the same, so until the
    /// user does something about the filters, there are none then.
    pub(crate) fn filters(&self, tab: Tab) -> Filters {
        let filters = self.remembered.page_filters.get(tab.name());
        let filters = filters.filter(|_| self.shown_record.is_none());
        filters.cloned().unwrap_or_default()
    }

    fn page(&self, page: Page, is_narrow: bool) -> Outline {
        let context = Context::OnPage(page);
        let hint = |action, label| self.hint(context, action, label);
        let tab = tab_of(page, self.remembered);
        let tabs = Tab::of(page);
        let filters = self.filters(tab);
        let offered = offered(tab);

        let list = self.lists.get(&tab);
        let mut groups = list.cloned().unwrap_or_default();
        for group in &mut groups {
            let has_record = |id| group.rows.iter().any(|row| row.id == id);
            group.folded = self.is_folded(&group.name, group.folded)
                && !self.shown_record.is_some_and(has_record);
            for row in &mut group.rows {
                // The keys are text then.
                if self.searching {
                    row.hints.clear();
                    continue;
                }
                if row.url.as_deref().is_some_and(is_url) {
                    row.hints.extend(hint(Action::OpenLink, "open link"));
                }
                if is_narrow {
                    row.hints.splice(..0, hint(Action::Open, "details"));
                }
            }
        }
        let empty = match list {
            None => "This page isn't built yet.",
            Some(_) if filters.is_empty() => "Nothing here.",
            Some(_) => "Nothing matches the search and the filters.",
        };
        let in_search = |action, label| self.hint(Context::Popup, action, label);
        let search_hints = [
            in_search(Action::Open, "keep"),
            in_search(Action::Close, "clear"),
            None,
        ];
        let page_hints = [
            hint(Action::SearchPage, "search"),
            hint(Action::FilterPage, "filter").filter(|_| !offered.is_empty()),
            hint(Action::NextPageTab, "next tab").filter(|_| tabs.len() > 1),
        ];
        let hints = if self.searching {
            search_hints
        } else {
            page_hints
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
            filter_bar: FilterBar::new(&offered, &filters, self.searching),
            groups,
            empty: empty.to_owned(),
            fold_hints: hint(Action::Fold, "fold or unfold").into_iter().collect(),
            hints: hints.into_iter().flatten().collect(),
            is_narrow,
        }
    }

    /// The sheet with the selected row's detail, if it is open. It takes the screen's place where
    /// that is narrow.
    pub(crate) fn sheet(&self) -> Option<Sheet> {
        let scroll = self.sheet_scroll.filter(|_| self.focus == Focus::Page)?;
        let context = context(self.view);
        // The detail is there already, so its key isn't among the row's.
        let outline = self.outline(false)?;
        let mut row = outline.selected_row(self.page_selection)?.clone();
        // Another row would stand in for one that is gone, or that isn't there yet.
        if matches!(self.page_selection, Some(Target::Row(id)) if *id != row.id) {
            return None;
        }
        let mut hints = std::mem::take(&mut row.hints);
        hints.extend(self.hint(context, Action::Close, "close"));
        Some(Sheet {
            back: self.tab()?.title().to_owned(),
            row,
            hints,
            scroll,
        })
    }

    /// The filters that the open page offers, and what is chosen of them.
    pub(crate) fn open_filters(&self) -> (Vec<Filter>, Filters) {
        let tab = self.tab();
        let filters = tab.map(|tab| (offered(tab), self.filters(tab)));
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
    pub fn list(&mut self, tab: Tab, groups: Vec<Group>) {
        self.lists.insert(tab, groups);
    }

    /// Opens what a link into a page leads to. The record it names is selected, or will be once
    /// the page lists it.
    pub fn open_route(&mut self, route: PageRoute) -> Vec<Effect> {
        let (view, tab, record) = route.into_parts();
        let mut effects = self.show(view);
        self.searching = false;
        if let Some(tab) = tab.filter(|tab| self.view().tab() != Some(*tab)) {
            effects.push(self.turn_to(tab));
        }
        self.shown_record = None;
        self.sheet_scroll = None;
        if let Some(record) = record {
            let id = record.row_id();
            self.page_selection = Some(Target::Row(id.clone()));
            self.shown_record = Some(id);
            self.sheet_scroll = render::is_narrow(self.size).then_some(0);
        }
        effects
    }

    /// Forgets what the user did on a page that is left, or on a tab of it.
    pub(super) fn reset_page(&mut self) {
        self.page_selection = None;
        self.shown_record = None;
        self.sheet_scroll = None;
        self.searching = false;
    }

    /// Tells Steady that the open View shows a page, if it does.
    // Other Views, and changes of the focus and the last input, are #244's.
    pub(super) fn view_activity(&self) -> Option<Effect> {
        let page = self.view.as_ref()?.page()?;
        Some(Effect::Request(RequestBody::ViewActivity {
            object: ViewedObject::Page { page },
            focused: self.focus == Focus::Page,
            last_input: self.last_input.or(self.now)?,
        }))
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
        match act(&page, &mut self.page_selection) {
            Some(outcome) => self.page_outcome(&page, outcome),
            None => Vec::new(),
        }
    }

    fn outline(&self) -> Option<Outline> {
        self.view().outline(render::is_narrow(self.size))
    }

    pub(super) fn turn_page(&mut self, by: isize) -> Vec<Effect> {
        self.on_page(|page, _| page.turn(by))
    }

    pub(super) fn move_on_page(&mut self, to: Move) {
        if let Some(page) = self.outline() {
            page.go(&mut self.page_selection, to);
        }
    }

    pub(super) fn click_page(&mut self, part: Part) -> Vec<Effect> {
        self.set_focus(Focus::Page);
        self.on_page(|page, selection| page.click(selection, part.clone()))
    }

    fn page_outcome(&mut self, page: &Outline, outcome: Outcome) -> Vec<Effect> {
        match outcome {
            // Opening never answers anything.
            Outcome::Open(id) if self.view == Some(View::NeedsYou) => {
                match self.index.needs_you_thread(&id).cloned() {
                    Some(thread) => self.open_thread_anywhere(&thread),
                    None => Vec::new(),
                }
            }
            // On a wide screen, the detail shows already. What else opening a row does comes with
            // each page.
            Outcome::Open(id) => {
                if render::is_narrow(self.size) && !self.shows_sheet() {
                    self.page_selection = Some(Target::Row(id));
                    self.sheet_scroll = Some(0);
                }
                Vec::new()
            }
            Outcome::Fold(group) => {
                let shown = page.groups.iter().find(|it| it.name == group);
                let folded = !shown.is_some_and(|it| it.folded);
                self.shown_record = None;
                vec![self.remember(Memory::Folded { group, folded })]
            }
            Outcome::Tab(at) => {
                let tabs = self.view.as_ref().and_then(View::page).map(Tab::of);
                let tab = tabs.and_then(|tabs| tabs.get(at));
                tab.map(|tab| self.turn_to(*tab)).into_iter().collect()
            }
            Outcome::Filter => {
                if self.view().open_filters().0.is_empty() {
                    self.start_search();
                } else {
                    self.open_filters();
                }
                Vec::new()
            }
        }
    }

    fn turn_to(&mut self, tab: Tab) -> Effect {
        self.reset_page();
        self.remember(Memory::Turned(tab))
    }

    /// Opens the selected row's web address.
    pub(super) fn open_link(&mut self) -> Option<Effect> {
        let page = self.outline().filter(|_| self.focus == Focus::Page)?;
        let row = page.selected_row(self.page_selection.as_ref());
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
        if let Some(scroll) = &mut self.sheet_scroll {
            *scroll = (*scroll).min(last).saturating_add_signed(by).min(last);
        }
    }

    /// Puts the cursor in the page's search.
    pub(super) fn start_search(&mut self) {
        if self.focus == Focus::Page && self.view().tab().is_some() {
            self.shown_record = None;
            self.sheet_scroll = None;
            self.searching = true;
        }
    }

    /// Changes the text that the open page is searched for.
    pub(super) fn write_search(&mut self, write: impl FnOnce(&mut String)) {
        let Some(tab) = self.view().tab() else {
            return;
        };
        let mut filters = self.view().filters(tab);
        write(&mut filters.text);
        // The rows follow at once, and the file once the user is done.
        Memory::Filtered { tab, filters }.apply(&mut self.state);
        self.unsaved_search = Some(tab);
    }

    /// Remembers what was searched for, once the user has left the search.
    pub(super) fn save_search(&mut self) -> Option<Effect> {
        let tab = self.unsaved_search.take_if(|_| !self.searching)?;
        let filters = self.state.page_filters.get(tab.name());
        let filters = filters.cloned().unwrap_or_default();
        Some(Effect::Remember(Memory::Filtered { tab, filters }))
    }

    /// Carries out an action while the user writes in the search. Enter leaves it, Esc also
    /// clears it, and any other but Up and Down leaves it first.
    pub(super) fn search_action(&mut self, action: Action) -> Vec<Effect> {
        match action {
            Action::SelectNext | Action::SelectPrevious => self.move_to(action),
            Action::Open => self.searching = false,
            Action::Close => self.clear_search(),
            action => {
                self.searching = false;
                return self.act(action, None);
            }
        }
        Vec::new()
    }

    /// Takes a key that isn't bound while the user writes in the search.
    pub(super) fn search_key(&mut self, key: KeyEvent) {
        match (key.code, key.modifiers) {
            (KeyCode::Char('c'), KeyModifiers::CONTROL) => self.clear_search(),
            (KeyCode::Char(typed), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                self.write_search(|search| search.push(typed));
            }
            (KeyCode::Backspace, _) => self.write_search(|search| {
                search.pop();
            }),
            _ => {}
        }
    }

    fn clear_search(&mut self) {
        self.write_search(String::clear);
        self.searching = false;
    }

    /// Opens the popup with the page's filters, or says that it has none.
    pub(super) fn open_filters(&mut self) {
        if self.focus != Focus::Page || self.view().tab().is_none() {
            return;
        }
        self.shown_record = None;
        if self.view().open_filters().0.is_empty() {
            self.inform("There are no filters here".to_owned());
        } else {
            self.sheet_scroll = None;
            self.open_popup(Popup::Filters { at: 0 });
        }
    }

    /// Chooses the option at this place in the filters popup, or takes the choice back.
    pub(super) fn toggle_filter(&mut self, at: usize) -> Option<Effect> {
        if let Some(Popup::Filters { at: selected }) = &mut self.popup {
            *selected = at;
        }
        let tab = self.view().tab()?;
        let (offered, mut filters) = self.view().open_filters();
        let (filter, option) = filter_options(&offered).nth(at)?;
        filter.toggle(&mut filters, &option.name);
        Some(self.remember(Memory::Filtered { tab, filters }))
    }
}
