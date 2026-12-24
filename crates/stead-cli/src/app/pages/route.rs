//! A page route names a page, a tab of it and a record on that tab, as far as whoever links there
//! knows them.

use stead_protocol::Ulid;
use stead_protocol::request::Page;

use crate::config::View;

/// A tab of a page. A page with only one doesn't show it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Tab {
    /// The Workflows page's Runs.
    Runs,
    /// The Workflows page's Workflows.
    Workflows,
    /// The Workflows page's Pools.
    Pools,
    /// The Workflows page's Store.
    Store,
    /// All of the Pull requests page.
    PullRequests,
    /// All of the Issues page.
    Issues,
    /// The Usage page's Quota.
    Quota,
    /// The Usage page's Cost & tokens.
    CostAndTokens,
}

impl Tab {
    /// The tabs of `page`, from the left.
    pub fn of(page: Page) -> &'static [Self] {
        match page {
            Page::Workflows => &[Self::Runs, Self::Workflows, Self::Pools, Self::Store],
            Page::PullRequests => &[Self::PullRequests],
            Page::Issues => &[Self::Issues],
            Page::Usage => &[Self::Quota, Self::CostAndTokens],
        }
    }

    /// The page it is on.
    pub fn page(self) -> Page {
        match self {
            Self::Runs | Self::Workflows | Self::Pools | Self::Store => Page::Workflows,
            Self::PullRequests => Page::PullRequests,
            Self::Issues => Page::Issues,
            Self::Quota | Self::CostAndTokens => Page::Usage,
        }
    }

    /// Its name in the client state, which no other tab of any page has.
    pub fn name(self) -> &'static str {
        match self {
            Self::Runs => "runs",
            Self::Workflows => "workflows",
            Self::Pools => "pools",
            Self::Store => "store",
            Self::PullRequests => "pull_requests",
            Self::Issues => "issues",
            Self::Quota => "quota",
            Self::CostAndTokens => "cost_and_tokens",
        }
    }

    /// What it is called.
    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::Runs => "Runs",
            Self::Workflows => "Workflows",
            Self::Pools => "Pools",
            Self::Store => "Store",
            Self::PullRequests => "Pull requests",
            Self::Issues => "Issues",
            Self::Quota => "Quota",
            Self::CostAndTokens => "Cost & tokens",
        }
    }

    /// What it is called where there is little room.
    pub(crate) fn short_title(self) -> &'static str {
        match self {
            Self::Workflows => "Flows",
            Self::PullRequests => "PRs",
            Self::CostAndTokens => "Cost",
            tab => tab.title(),
        }
    }
}

/// Something that a page has a row for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Record {
    /// A Run on an Environment.
    Run {
        /// The Environment.
        environment_id: Ulid,
        /// The Run's id there.
        run_id: String,
    },
    /// The pull request or issue at this URL.
    Url(String),
}

impl Record {
    /// The id that its row has on the page.
    pub fn row_id(&self) -> String {
        match self {
            Self::Run {
                environment_id,
                run_id,
            } => format!("{environment_id}/{run_id}"),
            Self::Url(url) => url.clone(),
        }
    }
}

/// Where a link into a page leads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageRoute {
    page: Page,
    tab: Option<Tab>,
    record: Option<Record>,
}

impl PageRoute {
    /// To a page, on the tab that was open there last.
    pub fn page(page: Page) -> Self {
        Self {
            page,
            tab: None,
            record: None,
        }
    }

    /// To a tab.
    pub fn tab(tab: Tab) -> Self {
        Self {
            page: tab.page(),
            tab: Some(tab),
            record: None,
        }
    }

    fn record(tab: Tab, record: Record) -> Self {
        Self {
            record: Some(record),
            ..Self::tab(tab)
        }
    }

    /// To a Run.
    pub fn run(environment_id: Ulid, run_id: impl Into<String>) -> Self {
        let run_id = run_id.into();
        Self::record(
            Tab::Runs,
            Record::Run {
                environment_id,
                run_id,
            },
        )
    }

    /// To the pull request at `url`.
    pub fn pull_request(url: impl Into<String>) -> Self {
        Self::record(Tab::PullRequests, Record::Url(url.into()))
    }

    /// To the issue at `url`.
    pub fn issue(url: impl Into<String>) -> Self {
        Self::record(Tab::Issues, Record::Url(url.into()))
    }

    /// The View that it opens, the tab if it names one, and the record if it names one.
    pub(super) fn into_parts(self) -> (View, Option<Tab>, Option<Record>) {
        (View::of_page(self.page), self.tab, self.record)
    }

    /// What it is called in the Command Palette.
    pub(crate) fn title(&self) -> String {
        let page = View::of_page(self.page);
        let page = page.title();
        match self.tab {
            Some(tab) => format!("{page}: {}", tab.title()),
            None => page.to_owned(),
        }
    }

    /// Every page, each followed by its tabs if it shows them.
    pub(crate) fn all() -> Vec<Self> {
        let pages = [
            Page::Workflows,
            Page::PullRequests,
            Page::Issues,
            Page::Usage,
        ];
        pages
            .into_iter()
            .flat_map(|page| {
                let tabs = Some(Tab::of(page)).filter(|tabs| tabs.len() > 1);
                let tabs = tabs.unwrap_or_default().iter().copied().map(Self::tab);
                std::iter::once(Self::page(page)).chain(tabs)
            })
            .collect()
    }
}
