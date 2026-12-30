//! The Usage page's Cost & tokens tab: what the Turns of a period came to, in money or in tokens.
//!
//! The tab asks each connected Environment for a `usage_report` over the range and the Harnesses
//! that its filters have, merges the answers with [`cost`], and shows them as [`Figures`]. It asks
//! again when the filters change, when it is opened or reconnected, and every
//! [minute](REFRESH_MILLIS) while it shows.

use std::collections::BTreeSet;

use ratatui::style::Color;
use stead_client::RequestId;
use stead_protocol::request::{Outcome, Page, RequestBody, ResponseBody};
use stead_protocol::usage_report::{UsageBucket, UsageReport, UsageReportRequest};
use stead_protocol::{Timestamp, Ulid};

use super::cost;
use super::route::PageTab;
use crate::app::filter_bar::Filter;
use crate::app::outline::{Block, Emphasis, Figures, Portion};
use crate::app::{App, ConnectionState, Effect, Focus, ViewState};
use crate::config::View;
use crate::text::one_line;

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
        if let Ok(report) = &answer {
            let harnesses = report.by_harness.iter().map(|it| it.harness.clone());
            self.harnesses.extend(harnesses);
        }
        self.answer = Some((asked.query.clone(), answer));
    }
}

impl ViewState<'_> {
    /// The tab's filters. Its Harnesses are the ones that `config.toml` has a look for, the ones
    /// that reports have had, and the ones that are chosen.
    pub(super) fn cost_filters(&self) -> Vec<Filter> {
        let ranges = RANGES.map(|(name, title, _)| (name, title));
        let range = Filter::one(RANGE, "Range", &ranges).or_else_it_is(RANGES[0].0);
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

    /// The tab's figures, or what it says while it has none.
    pub(super) fn cost_figures(&self) -> Result<Figures, String> {
        let query = self.usage_query();
        let answer = self.usage.answer.as_ref();
        let Some((query, answer)) = answer.filter(|(it, _)| Some(it) == query.as_ref()) else {
            return Err("Loading…".to_owned());
        };
        let scroll = self.page_state.scroll;
        let report = match answer {
            // Merged even while there is only the one, as more Environments connect.
            Ok(report) => cost::merge([report]),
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
            blocks: self.cost_blocks(&report, &period),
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
            let look = self.loaded.config.harness.get(&it.harness);
            Portion {
                name: self.harness_name(&it.harness),
                glyph: '█',
                color: look.and_then(|look| look.color).map(|color| color.0),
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
        let stats = [
            ("Processed tokens", figure(total)),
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

        vec![
            Block::Text(head),
            Block::Shares(with_percents(harnesses.collect())),
            Block::Stats(
                stats
                    .map(|(label, figure)| (label.to_owned(), figure))
                    .into(),
            ),
            Block::Whole(format!("{title} by type"), with_percents(by_kind.collect())),
        ]
    }
}

impl App {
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

/// Splits `units` in proportion to `values`, so that the parts add up to `units`: each gets its
/// whole units, and the ones with the largest remainders one more. Of nothing, all get none.
pub(crate) fn apportion(values: &[u64], units: u64) -> Vec<u64> {
    let total: u128 = values.iter().map(|it| u128::from(*it)).sum();
    if total == 0 {
        return vec![0; values.len()];
    }
    let exact = values.iter().map(|it| u128::from(*it) * u128::from(units));
    let (mut parts, remainders): (Vec<u64>, Vec<u128>) = exact
        .map(|it| (u64::try_from(it / total).unwrap_or(units), it % total))
        .unzip();
    let left = units.saturating_sub(parts.iter().sum());
    let mut largest: Vec<usize> = (0..values.len()).collect();
    largest.sort_by_key(|at| std::cmp::Reverse(remainders[*at]));
    for at in largest.into_iter().take(usize::try_from(left).unwrap_or(0)) {
        parts[at] += 1;
    }
    parts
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
