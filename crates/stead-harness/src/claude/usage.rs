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
use crate::time::Timestamp;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Usage {
    /// The model of the latest answer outside a Subagent, or of the Turn that started since.
    model: Option<String>,
    /// The model in force, by its full name. It answers from the next response on.
    selected: Option<String>,
    /// The session's cost so far, in billionths of a US dollar, if known.
    total_cost: Option<u64>,
    /// The size of each model's context window, as far as Claude has said.
    windows: BTreeMap<String, u64>,
    /// The tokens in the context as last reported, and the window reported with them.
    context: Option<(u64, Option<u64>)>,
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
        self.selected = Some(model);
    }

    /// Notes the model that the settings select, by its full name. A response that is still
    /// streaming comes from the one before.
    pub(super) fn select(&mut self, model: String) {
        self.selected = Some(model);
    }

    /// Notes the model that answers. `message_start` names it without the variant in brackets,
    /// such as `[1m]`, that its full name can have.
    pub(super) fn answered_by(&mut self, model: String) {
        let full = self.selected.as_ref().or(self.model.as_ref());
        let selected = full.filter(|selected| {
            let variant = selected.strip_prefix(&model);
            variant.is_some_and(|variant| variant.starts_with('['))
        });
        self.model = Some(selected.cloned().unwrap_or(model));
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
        if let Some(usage) = usage.and_then(|usage| wire::TokenUsage::deserialize(usage).ok()) {
            self.report_context(usage.counts().into_iter().sum());
        }
    }

    /// Takes the answer to the question what the session has cost. An answer that can't be read
    /// isn't passed on, because the rest of it is about the account.
    pub(super) fn record_cost_so_far(&mut self, answer: &Value) {
        if let Some(total) = answer["session"]["total_cost_usd"].as_f64() {
            self.usage.record_total(total);
        }
    }

    /// Starts counting again for a new conversation.
    pub(super) fn restart_usage(&mut self) {
        if let Some(selected) = self.usage.selected.clone() {
            self.usage.model = Some(selected);
        }
        self.usage.total_cost = Some(0);
        self.report_context(0);
    }

    /// Reports what the Turn that `result` ends used.
    pub(super) fn report_turn_usage(&mut self, result: &wire::TurnResult) {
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

        let usage = result.usage.as_ref();
        let usage = usage.and_then(|usage| wire::TokenUsage::deserialize(usage).ok());
        let tokens = usage.unwrap_or_default().counts();
        let [
            input_tokens,
            cache_read_tokens,
            cache_write_tokens,
            output_tokens,
        ] = tokens;
        let cost = self.usage.spend(result.total_cost_usd);
        // A Turn that no model answered, such as a slash command's, used nothing.
        if tokens == [0; 4] && cost.unwrap_or_default() == 0 {
            return;
        }
        let Some(model) = self.usage.model.clone() else {
            return;
        };
        let used = EventKind::TurnUsage {
            input_tokens,
            cache_read_tokens,
            cache_write_tokens,
            output_tokens,
            model,
            cost: cost.map(|nanos| Cost {
                nanos,
                currency: "USD".to_owned(),
            }),
        };
        self.emit(None, None, used);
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
