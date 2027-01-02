//! What Claude used: how full its context window is, the tokens and cost of each Turn, and the
//! account's usage limit.
//!
//! `result.usage` counts one Turn's tokens, without Subagents', except on `/compact` Turns and
//! those interrupted while Claude streams its answer (`aborted_streaming`), where Claude writes
//! all zeros while `model_usage_since_last_result` has the counts (including Subagents').
//! `total_cost_usd` is a running total of the whole session, Subagents included, which `--resume`
//! restores and a new conversation restarts. So the adapter asks for the total before the first
//! prompt, and each Turn's cost is what it added.
//! Because `turn_usage` reads `result.usage`, those Turns report zero tokens alongside their
//! cost. A Turn interrupted during a tool call (`aborted_tools`) has its counts.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{ClaudeAdapter, wire};
use crate::event::{Anchor, Cost, EventKind, SubagentScope};
use crate::launch::UsageWindow;
use crate::time::Timestamp;

/// The speed observed across the top-level replies of a Turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum TurnSpeed {
    Standard,
    Fast,
    Mixed,
}

impl TurnSpeed {
    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "standard" => Some(Self::Standard),
            "fast" => Some(Self::Fast),
            _ => None,
        }
    }

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Fast => "fast",
            Self::Mixed => "mixed",
        }
    }

    pub(super) fn includes_fast(self) -> bool {
        matches!(self, Self::Fast | Self::Mixed)
    }

    fn record(current: &mut Option<Self>, next: Self) {
        *current = Some(match *current {
            None => next,
            Some(prev) if prev == next => prev,
            Some(_) => Self::Mixed,
        });
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Usage {
    /// The model of the latest answer outside a Subagent, or of the Turn that started since.
    model: Option<String>,
    /// The model in force, by its full name. It answers from the next request on.
    selected: Option<String>,
    /// The model that the latest request outside a Subagent went to, by its full name. `None`
    /// if the answer to `get_settings` has yet to tell it.
    requested: Option<String>,
    /// The session's cost so far, in billionths of a US dollar, if known.
    total_cost: Option<u64>,
    /// The size of each model's context window, as far as Claude has said.
    windows: BTreeMap<String, u64>,
    /// The tokens in the context as last reported, and the window reported with them.
    context: Option<(u64, Option<u64>)>,
    /// Aggregated `usage.speed` across top-level replies in the running Turn.
    turn_speed: Option<TurnSpeed>,
}

impl Usage {
    /// Records the session's cost so far, unless a Turn has already told it.
    fn record_total(&mut self, total_cost_usd: f64) {
        if self.total_cost.is_none() {
            self.total_cost = nanos(total_cost_usd);
        }
    }

    /// Notes the model that `init` says a Turn starts with, by its full name.
    pub(super) fn start_turn(&mut self, model: String) {
        self.model = Some(model.clone());
        self.requested = Some(model.clone());
        self.selected = Some(model);
    }

    /// Notes the model that the settings select, by its full name. A request that Claude has
    /// already sent is still answered by the one before.
    pub(super) fn select(&mut self, model: String) {
        self.requested.get_or_insert_with(|| model.clone());
        self.selected = Some(model);
    }

    pub(super) fn selected_model(&self) -> Option<String> {
        self.selected.clone()
    }

    /// Records the `usage.speed` reported by a top-level reply in the current Turn.
    pub(super) fn record_speed(&mut self, usage: Option<&Value>) {
        if let Some(speed) = usage
            .and_then(|usage| usage.get("speed"))
            .and_then(Value::as_str)
            .and_then(TurnSpeed::parse)
        {
            TurnSpeed::record(&mut self.turn_speed, speed);
        }
    }

    pub(super) fn clear_turn_speed(&mut self) {
        self.turn_speed = None;
    }

    /// Notes that Claude sends a request. While it `is_switching`, the settings have changed but
    /// the answer to `get_settings` is still to come, and the request goes to the model it names.
    pub(super) fn send_request(&mut self, is_switching: bool) {
        self.requested = self.selected.clone().filter(|_| !is_switching);
    }

    /// Notes the model that answers. The full name that the request went to is kept if
    /// `message_start` means the same model, because `modelUsage` lists its window under it.
    pub(super) fn answered_by(&mut self, model: String) {
        let full = self.requested.as_ref().or(self.selected.as_ref());
        let requested = full.filter(|full| is_answer_of(full, &model));
        self.model = Some(requested.cloned().unwrap_or(model));
    }

    /// The window of the model that answered. Each variant has its own, so another one's says
    /// nothing about it.
    fn window(&self) -> Option<u64> {
        self.windows.get(self.model.as_deref()?).copied()
    }

    /// What a Turn added to the session's cost.
    fn spend(&mut self, total_cost_usd: Option<f64>) -> Option<u64> {
        let total = nanos(total_cost_usd?)?;
        let before = self.total_cost.replace(total)?;
        // A smaller total means that Claude started counting again.
        Some(total.checked_sub(before).unwrap_or(total))
    }
}

/// Whether `message_start` names the model `full` as `answer`: without the variant in brackets,
/// such as `[1m]`, and with the date of the snapshot (`-YYYYMMDD`) that an alias stands for.
fn is_answer_of(full: &str, answer: &str) -> bool {
    let base = full.split_once('[').map_or(full, |(base, _)| base);
    let is_date = |date: &str| date.len() == 8 && date.bytes().all(|byte| byte.is_ascii_digit());
    answer
        .strip_prefix(base)
        .is_some_and(|rest| rest.is_empty() || rest.strip_prefix('-').is_some_and(is_date))
}

fn nanos(amount: f64) -> Option<u64> {
    Cost::from_amount(amount, "USD").map(|cost| cost.nanos)
}

impl ClaudeAdapter {
    /// Reports how many tokens are in the context, with the window if it is known.
    pub(super) fn report_context(&mut self, used_tokens: u64) {
        let window_tokens = self.usage.window();
        self.usage.context = Some((used_tokens, window_tokens));
        let context = EventKind::ContextUsage {
            used_tokens,
            window_tokens,
        };
        self.emit(None, None, context);
    }

    /// A response's final count: what it read and what it wrote are both in the context now.
    pub(super) fn count_response(&mut self, usage: Option<Value>) {
        self.usage.record_speed(usage.as_ref());
        if let Some(usage) = usage.and_then(|usage| wire::TokenUsage::deserialize(usage).ok()) {
            self.report_context(usage.counts().into_iter().sum());
        }
    }

    /// Takes the answer to `get_usage`: the session's cost so far and any rate-limit windows
    /// reported for the account (unless `rate_limits_available` is explicitly `false`). An answer
    /// that can't be read isn't passed on, because the rest of it is about the account.
    pub(super) fn record_usage_answer(&mut self, answer: &Value) {
        if let Some(total) = answer["session"]["total_cost_usd"].as_f64() {
            self.usage.record_total(total);
        }
        if answer.get("rate_limits_available").and_then(Value::as_bool) != Some(false) {
            let windows = parse_get_usage_rate_limits(&answer["rate_limits"]);
            if !windows.is_empty() {
                self.emit(None, None, EventKind::RateLimits { windows });
            }
        }
    }

    /// Reports a rate-limit window from a Claude `rate_limit_event` line when it carries
    /// utilization (a `0.0..=1.0` fraction) or a `rejected` status for a named limit.
    pub(super) fn report_rate_limit_event(&mut self, info: &wire::RateLimitInfo) {
        let Some(name) = info
            .rate_limit_type
            .as_deref()
            .filter(|name| !name.is_empty())
        else {
            return;
        };
        let used_percent = match info.utilization {
            Some(fraction) if fraction.is_finite() && fraction >= 0.0 => {
                Some(percent_u8(fraction * 100.0))
            }
            None if info.status.as_deref() == Some("rejected") => Some(100),
            _ => None,
        };
        let Some(used_percent) = used_percent else {
            return;
        };
        let resets_at = info.resets_at.and_then(unix_seconds_to_timestamp);
        self.emit(
            None,
            None,
            EventKind::RateLimits {
                windows: vec![UsageWindow {
                    name: name.to_owned(),
                    used_percent,
                    resets_at,
                }],
            },
        );
    }

    /// Starts counting again for a new conversation.
    pub(super) fn restart_usage(&mut self) {
        if let Some(selected) = self.usage.selected.clone() {
            self.usage.model = Some(selected);
        }
        self.usage.total_cost = Some(0);
        self.usage.turn_speed = None;
        self.report_context(0);
    }

    /// Reports what the Turn that `result` ends used, and returns the Turn's speed if known.
    pub(super) fn report_turn_usage(&mut self, result: &wire::TurnResult) -> Option<TurnSpeed> {
        for (name, model) in &result.model_usage {
            if let Some(window) = model.context_window {
                self.usage.windows.insert(name.clone(), window);
            }
        }
        // The first Turn learns the window only now.
        if let Some((used, reported)) = self.usage.context
            && reported != self.usage.window()
        {
            self.report_context(used);
        }

        let usage = result
            .usage
            .as_ref()
            .and_then(|usage| wire::TokenUsage::deserialize(usage).ok());
        let turn_speed = self.usage.turn_speed.take().or_else(|| {
            usage
                .as_ref()
                .and_then(|usage| usage.speed.as_deref())
                .and_then(TurnSpeed::parse)
        });
        let tokens = usage.unwrap_or_default().counts();
        let [
            input_tokens,
            cache_read_tokens,
            cache_write_tokens,
            output_tokens,
        ] = tokens;
        // Always advance the running total so the following Turn bills only its own delta.
        let raw_cost = self.usage.spend(result.total_cost_usd);
        // A Turn that no model answered, such as a slash command's, used nothing.
        if tokens == [0; 4] && raw_cost.unwrap_or_default() == 0 {
            return turn_speed;
        }
        let Some(model) = self.usage.model.clone() else {
            return turn_speed;
        };
        // Fast and mixed Turns stay unpriced until `total_cost_usd` is verified to include the
        // fast-mode rate.
        let cost = if turn_speed.is_some_and(TurnSpeed::includes_fast) {
            None
        } else {
            raw_cost.map(|nanos| Cost {
                nanos,
                currency: "USD".to_owned(),
            })
        };
        let used = EventKind::TurnUsage {
            input_tokens,
            cache_read_tokens,
            cache_write_tokens,
            output_tokens,
            model,
            cost,
            speed: turn_speed.map(|speed| speed.as_str().to_owned()),
        };
        self.emit(None, None, used);
        turn_speed
    }

    /// Reports that Claude refused a request because of the account's usage limit.
    ///
    /// The refusal's message says so every time. `rate_limit_event` only comes when the
    /// account's state changes.
    pub(super) fn report_usage_limit(
        &mut self,
        error: &Value,
        scope: Option<&SubagentScope>,
        anchor: Option<&Anchor>,
    ) {
        let info = &error["rate_limit_info"];
        if info["status"] != "rejected" {
            return;
        }
        let resets_at = info["resetsAt"].as_i64();
        let limit = EventKind::UsageLimit {
            limit: info["rateLimitType"].as_str().map(str::to_owned),
            resets_at: resets_at
                .and_then(|seconds| seconds.checked_mul(1000))
                .map(Timestamp::from_unix_millis),
        };
        self.emit(scope, anchor, limit);
    }
}

/// Converts a finite non-negative percentage into `0..=100`.
fn percent_u8(percent: f64) -> u8 {
    let clamped = percent.round().clamp(0.0, 100.0);
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped to 0.0..=100.0"
    )]
    let value = clamped as u8;
    value
}

/// Converts Unix seconds (integer or float) into a [`Timestamp`].
fn unix_seconds_to_timestamp(seconds: f64) -> Option<Timestamp> {
    if !seconds.is_finite() {
        return None;
    }
    let millis = (seconds * 1000.0).round();
    if !millis.is_finite() || millis < (i64::MIN as f64) || millis >= (i64::MAX as f64) {
        return None;
    }
    #[expect(
        clippy::cast_possible_truncation,
        reason = "checked against i64 range above"
    )]
    Some(Timestamp::from_unix_millis(millis as i64))
}

/// Extracts [`UsageWindow`]s from `get_usage`'s `rate_limits` object (where `utilization` is
/// already a `0..=100` percentage and `resets_at` is an RFC 3339 string).
fn parse_get_usage_rate_limits(rate_limits: &Value) -> Vec<UsageWindow> {
    let Some(map) = rate_limits.as_object() else {
        return Vec::new();
    };
    let mut windows = Vec::new();
    for name in [
        "five_hour",
        "seven_day",
        "seven_day_oauth_apps",
        "seven_day_opus",
        "seven_day_sonnet",
    ] {
        if let Some(entry) = map.get(name)
            && let Some(used) = entry["utilization"]
                .as_f64()
                .filter(|u| u.is_finite() && *u >= 0.0)
        {
            let resets_at = entry["resets_at"]
                .as_str()
                .and_then(Timestamp::from_rfc3339);
            windows.push(UsageWindow {
                name: name.to_owned(),
                used_percent: percent_u8(used),
                resets_at,
            });
        }
    }
    if let Some(scoped) = map.get("model_scoped").and_then(Value::as_array) {
        for entry in scoped {
            let Some(name) = entry["display_name"]
                .as_str()
                .filter(|name| !name.is_empty())
            else {
                continue;
            };
            let Some(used) = entry["utilization"]
                .as_f64()
                .filter(|u| u.is_finite() && *u >= 0.0)
            else {
                continue;
            };
            let resets_at = entry["resets_at"]
                .as_str()
                .and_then(Timestamp::from_rfc3339);
            windows.push(UsageWindow {
                name: name.to_owned(),
                used_percent: percent_u8(used),
                resets_at,
            });
        }
    }
    if let Some(extra) = map.get("extra_usage")
        && extra["is_enabled"].as_bool() == Some(true)
        && let Some(used) = extra["utilization"]
            .as_f64()
            .filter(|u| u.is_finite() && *u >= 0.0)
    {
        windows.push(UsageWindow {
            name: "extra_usage".to_owned(),
            used_percent: percent_u8(used),
            resets_at: None,
        });
    }
    windows
}
