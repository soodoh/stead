//! The Usage page's two tabs.
//!
//! Quota has a row for each billing account, from the Environment index's quota records, with the
//! account's tightest window, tightest first, and under it the Threads that wait for its reset.
//! `%` writes `usage.show` to `config.toml`, which the statusline goes by too.
//!
//! Cost & tokens is what the Turns of a period came to, in money or in tokens. The tab asks
//! each connected Environment for a `usage_report` over the range and the Harnesses that its
//! filters have, merges the answers with [`cost`], and shows them as [`Figures`]. It asks again
//! when the filters change, when it is opened or reconnected, and every
//! [minute](REFRESH_MILLIS) while it shows.

use std::cmp::{Ordering, Reverse};
use std::collections::BTreeSet;

use ratatui::style::Color;
use ratatui::text::Span;
use stead_client::RequestId;
use stead_protocol::quota::{QuotaRecord, QuotaSource, QuotaWindow};
use stead_protocol::request::{Outcome, Page, RequestBody, ResponseBody};
use stead_protocol::thread_log::ThreadId;
use stead_protocol::usage_report::{
    UsageBucket, UsageBucketBoundary, UsageReport, UsageReportRequest,
};
use stead_protocol::{Timestamp, Ulid};

use super::cost::{self, apportion};
use super::route::PageTab;
use crate::app::filter_bar::Filter;
use crate::app::outline::{
    Block, Chart, Column, Emphasis, Figures, Group, Portion, Row, Series, Table,
};
use crate::app::{Activity, App, ConnectionState, Effect, Focus, ThreadRecord, ViewState};
use crate::config::{Edit, ProjectKey, UsageFigure, View};
use crate::keymap::{Action, Context};
use crate::render::age;
use crate::render::statusline::{is_measured, quota_source_icon, tightest_window, used_percent};
use crate::text::{duration, one_line};

/// What the fold of the billing accounts is kept under.
const ACCOUNTS: &str = "quota.accounts";

/// What the id of a waiting Thread's row starts with, before the Thread's id.
const WAITING: &str = "waiting:";

/// How many cells the bar of a window has.
const WINDOW_BAR: u32 = 16;

/// The name of the range filter in the client state.
const RANGE: &str = "range";

/// The name of the Harness filter in the client state.
const HARNESS: &str = "harness";

/// A range to choose: its name in the client state, its name in the filter, and its days.
const RANGES: [(&str, &str, i64); 4] = [
    ("24h", "Past 24h", 1),
    ("7d", "7 days", 7),
    ("30d", "30 days", 30),
    ("90d", "90 days", 90),
];

const DAY_MILLIS: i64 = 24 * 60 * 60 * 1000;

/// How old a report gets on an open tab before it is asked for again.
const REFRESH_MILLIS: i64 = 60_000;

/// The kinds of token, in the order of the bar: what each is called, and how it is drawn.
const KINDS: [(&str, char, Color); 5] = [
    ("Input", '█', Color::Blue),
    ("Cache read", '▓', Color::Green),
    ("Cache write", '▒', Color::Yellow),
    ("Output", '░', Color::Magenta),
    ("unsplit", '▚', Color::Gray),
];

/// What the tab has besides its filters.
#[derive(Debug)]
pub(crate) struct Usage {
    /// The IANA name of the time zone that days and hours are in.
    pub(crate) time_zone: String,
    /// Whether the figures are tokens rather than cost.
    in_tokens: bool,
    /// Whether the breakdown table groups by day rather than by model.
    by_day: bool,
    /// What was asked for last, while the tab shows.
    asked: Option<Asked>,
    /// The last answer, and what it answers. A refusal is its message.
    answer: Option<(Query, Result<UsageReport, String>)>,
    /// The Harnesses that reports have had, which the filter offers from then on, even while it
    /// leaves them out.
    harnesses: BTreeSet<String>,
}

impl Default for Usage {
    fn default() -> Self {
        Self {
            time_zone: "UTC".to_owned(),
            in_tokens: false,
            by_day: false,
            asked: None,
            answer: None,
            harnesses: BTreeSet::new(),
        }
    }
}

/// What a report is of.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Query {
    environment_id: Ulid,
    /// How many days up to now.
    days: i64,
    /// Only these, or every one if there are none.
    harnesses: Vec<String>,
}

#[derive(Debug)]
struct Asked {
    query: Query,
    at: Timestamp,
    /// The request's id, once it was sent.
    id: Option<RequestId>,
    is_answered: bool,
}

impl Usage {
    /// Records the id that a request was sent under.
    pub(crate) fn requested(&mut self, id: RequestId, body: &RequestBody) {
        if let (RequestBody::UsageReport(_), Some(asked)) = (body, &mut self.asked) {
            asked.id = Some(id);
        }
    }

    /// Takes the answer to a `usage_report`, unless something else was asked for since.
    pub(crate) fn answered(&mut self, id: RequestId, outcome: Outcome) {
        let Some(asked) = self.asked.as_mut().filter(|it| it.id == Some(id)) else {
            return;
        };
        let answer = match outcome {
            Outcome::Result(ResponseBody::UsageReport { report }) => Ok(*report),
            Outcome::Error(error) => Err(error.message),
            Outcome::Result(_) => return,
        };
        asked.is_answered = true;
        let answer = answer.map(|report| {
            let harnesses = report.by_harness.iter().map(|it| it.harness.clone());
            self.harnesses.extend(harnesses);
            // Merged on arrival (and across Environments once more connect) rather than per frame.
            cost::merge([&report])
        });
        self.answer = Some((asked.query.clone(), answer));
    }
}

impl ViewState<'_> {
    /// The tab's filters. Its Harnesses are the ones that `config.toml` has a look for, the ones
    /// that reports have had, and the ones that are chosen.
    pub(super) fn cost_filters(&self) -> Vec<Filter> {
        let ranges = RANGES.map(|(name, title, _)| (name, title));
        let range = Filter::one(RANGE, "Range", &ranges).with_default(RANGES[0].0);
        let looks = self.loaded.config.harness.keys();
        let filters = self.filters(PageTab::CostAndTokens);
        let chosen = filters.chosen.get(HARNESS);
        let harnesses: BTreeSet<&String> = looks
            .chain(&self.usage.harnesses)
            .chain(chosen.into_iter().flatten())
            .collect();
        let harnesses: Vec<(&str, String)> = harnesses
            .into_iter()
            .map(|harness| (harness.as_str(), self.harness_name(harness)))
            .collect();
        let harnesses: Vec<(&str, &str)> = harnesses
            .iter()
            .map(|(harness, name)| (*harness, name.as_str()))
            .collect();
        vec![range, Filter::many(HARNESS, "Harness", &harnesses)]
    }

    fn harness_color(&self, harness: &str) -> Option<Color> {
        let look = self.loaded.config.harness.get(harness);
        look.and_then(|look| look.color).map(|color| color.0)
    }

    fn harness_name(&self, harness: &str) -> String {
        let look = self.loaded.config.harness.get(harness);
        let label = look.and_then(|look| look.label.as_deref());
        one_line(label.filter(|label| !label.is_empty()).unwrap_or(harness))
    }

    /// What to ask the open Environment for.
    fn usage_query(&self) -> Option<Query> {
        let filters = self.filters(PageTab::CostAndTokens);
        let range = filters.chosen.get(RANGE);
        let range =
            range.and_then(|chosen| RANGES.iter().find(|(name, ..)| chosen.contains(*name)));
        let harnesses = filters.chosen.get(HARNESS);
        Some(Query {
            environment_id: self.environment_id?,
            days: range.unwrap_or(&RANGES[0]).2,
            harnesses: harnesses.into_iter().flatten().cloned().collect(),
        })
    }

    /// What the key that switches the unit switches to.
    pub(super) fn other_unit(&self) -> &'static str {
        if self.usage.in_tokens {
            "cost"
        } else {
            "tokens"
        }
    }

    /// What the key that switches the breakdown table switches to.
    pub(super) fn other_breakdown(&self) -> &'static str {
        if self.usage.by_day {
            "by model"
        } else {
            "by day"
        }
    }

    /// The tab's figures, or what it says while it has none.
    pub(super) fn cost_figures(&self) -> Result<Figures, String> {
        let query = self.usage_query();
        let answer = self.usage.answer.as_ref();
        let Some((query, answer)) = answer.filter(|(it, _)| Some(it) == query.as_ref()) else {
            return Err("Loading…".to_owned());
        };
        let scroll = self.page_state.scroll;
        let report = match answer {
            Ok(report) => report,
            Err(why) => {
                let title = "Steady couldn't report usage:".to_owned();
                let text = vec![(title, Emphasis::Strong), (one_line(why), Emphasis::Plain)];
                return Ok(Figures {
                    blocks: vec![Block::Text(text)],
                    scroll,
                });
            }
        };
        let period = match query.days {
            1 => "24h".to_owned(),
            days => format!("{days} days"),
        };
        if report.totals.turns == 0 {
            return Err(format!("No Turns in the past {period}."));
        }
        Ok(Figures {
            blocks: self.cost_blocks(report, &period),
            scroll,
        })
    }

    fn cost_blocks(&self, report: &UsageReport, period: &str) -> Vec<Block> {
        let in_tokens = self.usage.in_tokens;
        let figure = |value| {
            if in_tokens {
                count(value)
            } else {
                money(value)
            }
        };
        let (tokens, cost) = (&report.tokens_by_type, &report.cost_by_type);
        let total = if in_tokens {
            report.totals.tokens
        } else {
            report.totals.cost_nanos
        };
        let kind = if in_tokens { "tokens" } else { "API estimate" };
        let mut head = vec![
            (format!("Past {period} · {kind}"), Emphasis::Dim),
            (figure(total), Emphasis::Strong),
        ];
        match report.unpriced_turns {
            0 => {}
            1 => head.push(("1 Turn had no price".to_owned(), Emphasis::Dim)),
            turns => head.push((format!("{turns} Turns had no price"), Emphasis::Dim)),
        }

        let harnesses = report.by_harness.iter().map(|it| {
            let value = if in_tokens { it.tokens } else { it.cost_nanos };
            Portion {
                name: self.harness_name(&it.harness),
                glyph: '█',
                color: self.harness_color(&it.harness),
                value,
                figure: figure(value),
                percent: String::new(),
            }
        });

        let stats = if in_tokens {
            [
                tokens.input.saturating_add(tokens.cache_write),
                tokens.cache_read,
                tokens.output,
            ]
        } else {
            [
                cost.input_nanos.saturating_add(cost.cache_write_nanos),
                cost.cache_read_nanos,
                cost.output_nanos,
            ]
        };
        let [uncached, cached, output] = stats.map(figure);
        let processed = if in_tokens {
            "Processed tokens"
        } else {
            "Processed"
        };
        let stats = [
            (processed, figure(total)),
            ("Cached input", cached),
            ("Uncached input", uncached),
            ("Output", output),
            // Money in either unit: no count of tokens was saved.
            ("Cache savings", money(report.cache_savings_nanos)),
        ];

        let by_kind = if in_tokens {
            let it = tokens;
            vec![it.input, it.cache_read, it.cache_write, it.output]
        } else {
            let it = cost;
            let mut values = vec![
                it.input_nanos,
                it.cache_read_nanos,
                it.cache_write_nanos,
                it.output_nanos,
            ];
            // Only a cost that couldn't be split is there to show.
            if it.unsplit_nanos > 0 {
                values.push(it.unsplit_nanos);
            }
            values
        };
        let by_kind = by_kind.into_iter().zip(KINDS);
        let by_kind = by_kind.map(|(value, (name, glyph, color))| Portion {
            name: name.to_owned(),
            glyph,
            color: Some(color),
            value,
            figure: figure(value),
            percent: String::new(),
        });
        let title = if in_tokens { "Tokens" } else { "Cost" };

        let mut blocks = vec![
            Block::Text(head),
            Block::Shares(with_percents(harnesses.collect())),
        ];
        if let Some(chart) = self.cost_chart(report, figure) {
            blocks.push(Block::Chart(chart));
        }
        blocks.push(Block::Stats(
            stats
                .map(|(label, figure)| (label.to_owned(), figure))
                .into(),
        ));
        blocks.push(Block::Whole(
            format!("{title} by type"),
            with_percents(by_kind.collect()),
        ));
        if let Some(table) = self.cost_table(report) {
            blocks.push(Block::Table(table));
        }
        blocks
    }

    fn cost_table(&self, report: &UsageReport) -> Option<Table> {
        let in_tokens = self.usage.in_tokens;
        let [tokens_col, cost_col] = unit_columns(in_tokens);
        if self.usage.by_day {
            if report.by_day.is_empty() {
                return None;
            }
            let mut rows: Vec<_> = report.by_day.iter().collect();
            rows.sort_by_key(|row| {
                let (primary, secondary) = unit_key(in_tokens, row.tokens, row.cost_nanos);
                (primary, secondary, Reverse(row.day.as_str()))
            });
            return Some(Table {
                title: "By day".to_owned(),
                columns: vec![column("Day", false), tokens_col, cost_col],
                rows: rows
                    .into_iter()
                    .map(|row| vec![row.day.clone(), count(row.tokens), money(row.cost_nanos)])
                    .collect(),
            });
        }
        if report.by_model.is_empty() {
            return None;
        }
        let mut rows: Vec<_> = report.by_model.iter().collect();
        rows.sort_by_key(|row| {
            let (primary, secondary) = unit_key(in_tokens, row.tokens, row.cost_nanos);
            (primary, secondary, row.model.as_str(), row.harness.as_str())
        });
        Some(Table {
            title: "By model".to_owned(),
            columns: vec![
                column("Model", false),
                column("Harness", false),
                column("Turns", true),
                tokens_col,
                cost_col,
            ],
            rows: rows
                .into_iter()
                .map(|row| {
                    let model = if row.model.is_empty() {
                        "unknown".to_owned()
                    } else {
                        one_line(&row.model)
                    };
                    vec![
                        model,
                        self.harness_name(&row.harness),
                        row.turns.to_string(),
                        count(row.tokens),
                        money(row.cost_nanos),
                    ]
                })
                .collect(),
        })
    }

    fn cost_chart(&self, report: &UsageReport, figure: impl Fn(u64) -> String) -> Option<Chart> {
        let buckets = &report.buckets;
        if buckets.is_empty() || report.series.is_empty() {
            return None;
        }
        let in_tokens = self.usage.in_tokens;
        let is_hourly = buckets.first().is_some_and(|b| b.local_hour.is_some());
        let title = if is_hourly {
            "Hourly timeline"
        } else {
            "Daily timeline"
        };
        let x_labels = match buckets.as_slice() {
            [only] => vec![bucket_label(only), String::new()],
            [first, last] => vec![bucket_label(first), bucket_label(last)],
            [first, .., last] => vec![
                bucket_label(first),
                bucket_label(&buckets[buckets.len() / 2]),
                bucket_label(last),
            ],
            [] => return None,
        };
        let series: Vec<Series> = report
            .series
            .iter()
            .map(|it| Series {
                name: self.harness_name(&it.harness),
                color: self.harness_color(&it.harness),
                values: it
                    .points
                    .iter()
                    .map(|p| if in_tokens { p.tokens } else { p.cost_nanos })
                    .collect(),
            })
            .collect();
        let max_raw = series
            .iter()
            .flat_map(|s| &s.values)
            .copied()
            .max()
            .unwrap_or(0);
        let max_value = if max_raw > 0 { max_raw } else { 1 };
        let y_labels = if max_raw == 0 {
            vec![figure(0), String::new()]
        } else if (in_tokens && max_value < 2) || (!in_tokens && max_raw < 10_000_000) {
            vec![figure(0), figure(max_value)]
        } else {
            vec![figure(0), figure(max_value / 2), figure(max_value)]
        };
        Some(Chart {
            title: title.to_owned(),
            x_labels,
            y_labels,
            buckets: buckets.len(),
            max_value,
            series,
        })
    }
}

impl ViewState<'_> {
    /// The quota of the account that `profile` bills to, if Steady has any.
    pub(crate) fn quota_of_profile(&self, profile: &str) -> Option<&QuotaRecord> {
        let account = self.settings.profile_billing_account(profile);
        account
            .and_then(|account| self.index.quota_for_account(account))
            .or_else(|| self.index.quota_for_profile(profile))
    }

    /// Whether the Quota tab, if it shows, shows something else from `now` on: an age, the time
    /// to a reset, or that a reading is stale.
    pub(crate) fn quota_changes(&self, now: Timestamp) -> bool {
        let is_shown = self.tab() == Some(PageTab::Quota);
        let mut next = *self;
        next.now = Some(now);
        is_shown && self.quota_groups() != next.quota_groups()
    }

    /// The Quota tab's rows that come through its search.
    pub(super) fn quota_groups(&self) -> Vec<Group> {
        let search = self.filters(PageTab::Quota).text.to_lowercase();
        let matches = |text: &str| text.to_lowercase().contains(&search);
        let mut accounts: Vec<&QuotaRecord> = self.index.quotas().collect();
        accounts.sort_by(|a, b| by_tightness(a, b).then_with(|| a.account.cmp(&b.account)));
        let waiting: Vec<_> = self
            .index
            .threads_of(&ProjectKey::All)
            .into_iter()
            .filter(|(_, it)| it.state == Activity::WaitingForReset && !it.archived)
            .collect();
        let mut rows = Vec::new();
        for record in accounts {
            let account_matches = matches(&record.account);
            let threads: Vec<Row> = waiting
                .iter()
                .filter(|(_, it)| {
                    let billed = self.quota_of_profile(&it.profile);
                    billed.is_some_and(|billed| billed.account == record.account)
                })
                .filter(|(_, it)| account_matches || matches(it.name()))
                .map(|(id, thread)| self.waiting_row(id, thread))
                .collect();
            if account_matches || !threads.is_empty() {
                rows.push(self.account_row(record));
                let mut threads = threads.into_iter();
                rows.extend(threads.next().map(|first| Row {
                    heading: Some("Waiting for a reset".to_owned()),
                    ..first
                }));
                rows.extend(threads);
            }
        }
        if rows.is_empty() {
            return Vec::new();
        }
        vec![Group {
            name: ACCOUNTS.to_owned(),
            title: "Billing accounts".to_owned(),
            folded: false,
            rows,
        }]
    }

    /// A billing account's line, with its windows and where they are from for its detail.
    fn account_row(&self, record: &QuotaRecord) -> Row {
        let is_stale = record.stale || self.is_outdated(record);
        let age = age(Some(record.updated_at), self.now);
        let mut right = match tightest_window(&record.windows) {
            Some(window) => {
                let mut right = format!("{} {}", one_line(&window.name), self.figure(window));
                if let Some(resets_at) = window.resets_at {
                    right = format!("{right} · {}", self.time_to(resets_at));
                }
                right
            }
            None => "no windows".to_owned(),
        };
        if is_stale {
            // Read within the last minute, there is no age to tell.
            let old = match age.as_str() {
                "now" => "stale".to_owned(),
                age => format!("{age} old"),
            };
            right = format!("{right} · {old}");
        }
        let widest = record.windows.iter().map(|it| one_line(&it.name).len());
        let widest = widest.max().unwrap_or(0);
        let mut detail = Vec::new();
        for window in &record.windows {
            let name = one_line(&window.name);
            if is_measured(window) {
                let cells = (self.shown_percent(window) * WINDOW_BAR + 50) / 100;
                let full = "█".repeat(cells as usize);
                let empty = "░".repeat((WINDOW_BAR - cells) as usize);
                let figure = self.figure(window);
                detail.push(format!("{name:<widest$}  {full}{empty}  {figure}"));
            } else {
                detail.push(format!("{name:<widest$}  unknown"));
            }
            detail.push(match window.resets_at {
                Some(resets_at) => format!("resets {}", self.format_reset_time(resets_at)),
                None => "reset unknown".to_owned(),
            });
        }
        detail.push(format!("Source: {}", source_name(&record.source)));
        let stale = if is_stale { " (stale)" } else { "" };
        detail.push(format!("Age: {age}{stale}"));
        let profiles = match record.profiles.as_slice() {
            [] => "none".to_owned(),
            profiles => one_line(&profiles.join(", ")),
        };
        detail.push(format!("Profiles: {profiles}"));
        Row {
            id: format!("account:{}", record.account),
            mark: Span::raw(quota_source_icon(&self.loaded.config, &record.source)),
            title: one_line(&record.account),
            right,
            detail,
            dim: is_stale,
            ..Row::default()
        }
    }

    /// The line of a Thread that waits for its account's reset.
    fn waiting_row(&self, id: &ThreadId, thread: &ThreadRecord) -> Row {
        // Where a Workflow started it, on a line of its own, which no screen cuts short.
        let origin = thread.run_id.as_ref().zip(thread.step.as_ref());
        let origin = origin.map(|(run_id, step)| {
            let run_id = one_line(run_id.as_str());
            format!("Run: {run_id} · step {}", one_line(step))
        });
        let open = self.hint(
            Context::OnPage(Page::Usage),
            Action::Open,
            "open its Thread",
        );
        Row {
            id: format!("{WAITING}{}", id.as_str()),
            mark: Span::raw("↳"),
            title: one_line(thread.name()),
            right: thread
                .resets_at
                .map(|resets_at| self.time_to(resets_at))
                .unwrap_or_default(),
            note: origin,
            hints: open.into_iter().collect(),
            nested: true,
            ..Row::default()
        }
    }

    /// Whether a reading is older than it stays good for. Steady says so too, but it may not be
    /// reached.
    fn is_outdated(&self, record: &QuotaRecord) -> bool {
        self.now.is_some_and(|now| {
            let age = now.unix_millis() - record.updated_at.unix_millis();
            u64::try_from(age).is_ok_and(|age| age / 1000 >= record.stale_after_secs)
        })
    }

    /// The percentage of a window that `usage.show` has shown.
    fn shown_percent(&self, window: &QuotaWindow) -> u32 {
        match self.loaded.config.usage.show {
            UsageFigure::Left => 100_u32.saturating_sub(used_percent(window)),
            UsageFigure::Used => used_percent(window),
        }
    }

    /// The same as text, with which of the two it is.
    fn figure(&self, window: &QuotaWindow) -> String {
        let label = match self.loaded.config.usage.show {
            UsageFigure::Left => "left",
            UsageFigure::Used => "used",
        };
        format!("{}% {label}", self.shown_percent(window))
    }

    /// How long it is until `then`.
    fn time_to(&self, then: Timestamp) -> String {
        let left = self.now.map(|now| then.unix_millis() - now.unix_millis());
        match left {
            Some(left) if left > 0 => format!("in {}", duration(left)),
            _ => "reset due".to_owned(),
        }
    }

    /// What the key that switches the figure switches to.
    pub(super) fn other_figure(&self) -> &'static str {
        match self.loaded.config.usage.show {
            UsageFigure::Left => "show used",
            UsageFigure::Used => "show left",
        }
    }
}

impl App {
    /// Has `config.toml` show the other of left and used, if the Quota tab has the focus.
    pub(crate) fn toggle_usage_show(&mut self) -> Option<Effect> {
        if self.focus != Focus::Page || self.view().tab() != Some(PageTab::Quota) {
            return None;
        }
        let other = match self.loaded.config.usage.show {
            UsageFigure::Left => "used",
            UsageFigure::Used => "left",
        };
        Some(Effect::Configure {
            base: Some(self.settings.device_revision()),
            edits: vec![Edit::set(["usage", "show"], other)],
        })
    }

    /// Opens the Thread of the Quota tab's row with this id, if it is a waiting Thread's.
    pub(super) fn open_waiting_thread(&mut self, row: &str) -> Option<Vec<Effect>> {
        let view = self.view();
        if view.view.and_then(View::page) != Some(Page::Usage) {
            return None;
        }
        let id = ThreadId::new(row.strip_prefix(WAITING)?);
        Some(self.open_thread_anywhere(&id))
    }

    /// Asks for the report that the tab needs and doesn't have or await.
    pub(crate) fn sync_usage(&mut self) -> Option<Effect> {
        let view = self.view();
        let is_shown = view.view.and_then(View::page) == Some(Page::Usage)
            && view.tab() == Some(PageTab::CostAndTokens)
            && view.connection == ConnectionState::Connected;
        let query = view.usage_query().zip(view.now).filter(|_| is_shown);
        let Some((query, now)) = query else {
            // Coming back, it asks anew.
            self.usage.asked = None;
            return None;
        };
        let is_current = self.usage.asked.as_ref().is_some_and(|asked| {
            let age = now.unix_millis().abs_diff(asked.at.unix_millis());
            let is_fresh = !asked.is_answered || age < REFRESH_MILLIS.unsigned_abs();
            asked.query == query && is_fresh
        });
        if is_current {
            return None;
        }
        let start = now.unix_millis() - query.days * DAY_MILLIS;
        let request = UsageReportRequest {
            start: Timestamp::from_unix_millis(start)?,
            end: now,
            bucket: if query.days == 1 {
                UsageBucket::Hour
            } else {
                UsageBucket::Day
            },
            time_zone: self.usage.time_zone.clone(),
            harnesses: query.harnesses.clone(),
            profiles: Vec::new(),
            models: Vec::new(),
        };
        self.usage.asked = Some(Asked {
            query,
            at: now,
            id: None,
            is_answered: false,
        });
        Some(Effect::Request(RequestBody::UsageReport(Box::new(request))))
    }

    /// Switches the tab between cost and tokens, if it has the focus.
    pub(crate) fn toggle_usage_unit(&mut self) {
        if self.focus == Focus::Page && self.view().tab() == Some(PageTab::CostAndTokens) {
            self.usage.in_tokens = !self.usage.in_tokens;
        }
    }

    /// Switches the breakdown table between Model and Day, if the tab has the focus.
    pub(crate) fn toggle_usage_breakdown(&mut self) {
        if self.focus == Focus::Page && self.view().tab() == Some(PageTab::CostAndTokens) {
            self.usage.by_day = !self.usage.by_day;
        }
    }
}

/// The account with the least left in its tightest window comes first, then the one whose window
/// resets sooner. One without any window that says comes last.
fn by_tightness(a: &QuotaRecord, b: &QuotaRecord) -> Ordering {
    let tightest = |record: &QuotaRecord| {
        tightest_window(&record.windows).map(|window| {
            let used = (window.used / window.limit).clamp(0.0, 1.0);
            (used, window.resets_at)
        })
    };
    match (tightest(a), tightest(b)) {
        (Some((a, a_resets)), Some((b, b_resets))) => b.total_cmp(&a).then_with(|| {
            let never = |at: Option<Timestamp>| at.map_or(i64::MAX, Timestamp::unix_millis);
            never(a_resets).cmp(&never(b_resets))
        }),
        (a, b) => b.is_some().cmp(&a.is_some()),
    }
}

/// Where a reading came from.
fn source_name(source: &QuotaSource) -> String {
    match source {
        QuotaSource::Harness { harness } => format!("{} harness", one_line(harness)),
        QuotaSource::AgyUsage => "agy usage".to_owned(),
        QuotaSource::Http { id } => format!("HTTP source {}", one_line(id)),
        _ => "unknown".to_owned(),
    }
}

fn column(header: &str, align_right: bool) -> Column {
    Column {
        header: header.to_owned(),
        align_right,
        sorted: false,
    }
}

fn unit_columns(in_tokens: bool) -> [Column; 2] {
    [
        Column {
            sorted: in_tokens,
            ..column("Tokens", true)
        },
        Column {
            sorted: !in_tokens,
            ..column("Cost", true)
        },
    ]
}

fn unit_key(in_tokens: bool, tokens: u64, cost_nanos: u64) -> (Reverse<u64>, Reverse<u64>) {
    if in_tokens {
        (Reverse(tokens), Reverse(cost_nanos))
    } else {
        (Reverse(cost_nanos), Reverse(tokens))
    }
}

/// Formats a bucket boundary for the timeline's horizontal axis.
fn bucket_label(bucket: &UsageBucketBoundary) -> String {
    match bucket.local_hour {
        Some(hour) => format!("{hour:02}:00"),
        None => bucket
            .local_date
            .get(5..)
            .unwrap_or(&bucket.local_date)
            .to_owned(),
    }
}

/// `portions` with each one's share of them all in percent. The shares add up to 100.
fn with_percents(mut portions: Vec<Portion>) -> Vec<Portion> {
    let values: Vec<u64> = portions.iter().map(|it| it.value).collect();
    for (portion, percent) in portions.iter_mut().zip(apportion(&values, 100)) {
        portion.percent = match percent {
            0 if portion.value > 0 => "<1%".to_owned(),
            percent => format!("{percent}%"),
        };
    }
    portions
}

/// Billionths of a US dollar as dollars and cents.
fn money(nanos: u64) -> String {
    let cents = nanos.saturating_add(5_000_000) / 10_000_000;
    if cents == 0 && nanos > 0 {
        return "<$0.01".to_owned();
    }
    let mut dollars = (cents / 100).to_string();
    let mut at = dollars.len();
    while at > 3 {
        at -= 3;
        dollars.insert(at, ',');
    }
    format!("${dollars}.{:02}", cents % 100)
}

/// A count of tokens in at most one decimal of thousands, millions or billions.
fn count(tokens: u64) -> String {
    if tokens < 1000 {
        return tokens.to_string();
    }
    let mut size = 1000_u128;
    for suffix in ["k", "M", "B"] {
        let tenths = (u128::from(tokens) * 10 + size / 2) / size;
        if tenths < 10_000 || suffix == "B" {
            let (whole, tenth) = (tenths / 10, tenths % 10);
            return match tenth {
                0 => format!("{whole}{suffix}"),
                tenth => format!("{whole}.{tenth}{suffix}"),
            };
        }
        size *= 1000;
    }
    unreachable!("billions take whatever is left")
}
