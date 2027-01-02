//! What a Turn used: its tokens, and its share of the session's running cost.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::event::{Cost, EventKind};

/// Tokens as [`EventKind::TurnUsage`] counts them.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct TokenUsage {
    input: u64,
    cache_read: u64,
    cache_write: u64,
    output: u64,
    model: Option<String>,
}

/// ACP's `Usage`. It is an unstable part of the protocol, whose place and types change
/// between releases of the official crate, so this names the fields they all share.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Usage {
    total_tokens: u64,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    thought_tokens: Option<u64>,
    cached_read_tokens: Option<u64>,
    cached_write_tokens: Option<u64>,
}

impl TokenUsage {
    /// Reads the `usage` of an answer or update, with the `model` beside it if there is one.
    ///
    /// Agents disagree on whether the input includes the cached tokens and the output the
    /// reasoning, but the total shows what was counted apart.
    pub(super) fn read(holder: &Value) -> Option<Self> {
        let usage = Usage::deserialize(holder.get("usage")?).ok()?;
        let mut input = usage.input_tokens?;
        let mut output = usage.output_tokens?;
        let cache_read = usage.cached_read_tokens.unwrap_or(0);
        let cache_write = usage.cached_write_tokens.unwrap_or(0);
        let cached = cache_read.saturating_add(cache_write);
        let thought = usage.thought_tokens.unwrap_or(0);
        let apart = usage
            .total_tokens
            .saturating_sub(input.saturating_add(output));
        let both = cached.saturating_add(thought);
        if apart != cached && apart != both {
            input = input.checked_sub(cached).unwrap_or(input);
        }
        if apart == thought || apart == both {
            output = output.saturating_add(thought);
        }
        Some(Self {
            input,
            cache_read,
            cache_write,
            output,
            model: holder["model"].as_str().map(str::to_owned),
        })
    }

    pub(super) fn add(&mut self, other: Self) {
        self.input = self.input.saturating_add(other.input);
        self.cache_read = self.cache_read.saturating_add(other.cache_read);
        self.cache_write = self.cache_write.saturating_add(other.cache_write);
        self.output = self.output.saturating_add(other.output);
        self.model = other.model.or(self.model.take());
    }
}

/// Keeps count of what the running Turn uses.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct Meter {
    /// What the agent reported while the Turn ran, if it does that.
    reported: Option<TokenUsage>,
    /// What the session has cost so far.
    session_cost: Option<Cost>,
    /// What it had cost when the Turn started, or `None` when that isn't known.
    cost_before: Option<Cost>,
    /// Whether the session is new and has had no Turn, so that it had cost nothing.
    is_unused: bool,
    /// Whether the agent reported a cost since the Turn started.
    cost_reported: bool,
    /// The model the session is set to.
    pub(super) model: Option<String>,
    /// The speed in force when the message was sent that starts the next Turn.
    sent_speed: Option<String>,
    /// The speed in force when the running Turn started.
    speed: Option<String>,
}

impl Meter {
    pub(super) fn new(is_new_session: bool) -> Self {
        Self {
            is_unused: is_new_session,
            ..Self::default()
        }
    }

    /// Takes note of the speed in force as a message is sent that starts a Turn, or `None` for
    /// one that never got there. A v1 Turn is only reported once the agent does something about it.
    pub(super) fn sent(&mut self, speed: Option<String>) {
        self.sent_speed = speed;
    }

    /// Starts a Turn, whose speed is `speed` unless a message was sent to start it.
    pub(super) fn start_turn(&mut self, speed: Option<String>) {
        self.speed = self.sent_speed.take().or(speed);
        self.reported = None;
        self.cost_reported = false;
        self.cost_before.clone_from(&self.session_cost);
    }

    pub(super) fn report(&mut self, usage: TokenUsage) {
        self.reported.get_or_insert_default().add(usage);
    }

    pub(super) fn set_cost(&mut self, cost: Option<Cost>) {
        self.cost_reported = true;
        self.session_cost = cost;
    }

    /// Ends the Turn. `total` is what the agent says about the whole Turn at its end, which
    /// counts only if it reported nothing while the Turn ran.
    pub(super) fn finish_turn(&mut self, total: Option<TokenUsage>) -> Option<EventKind> {
        let cost = self.turn_cost();
        self.is_unused = false;
        let usage = self.reported.take().or(total)?;
        Some(EventKind::TurnUsage {
            input_tokens: usage.input,
            cache_read_tokens: usage.cache_read,
            cache_write_tokens: usage.cache_write,
            output_tokens: usage.output,
            model: usage.model.or(self.model.clone()).unwrap_or_default(),
            cost,
            speed: self.speed.clone(),
        })
    }

    fn turn_cost(&self) -> Option<Cost> {
        let now = self.session_cost.as_ref().filter(|_| self.cost_reported)?;
        let before = match &self.cost_before {
            Some(before) if before.currency == now.currency => before.nanos,
            None if self.is_unused => 0,
            _ => return None,
        };
        Some(Cost {
            nanos: now.nanos.checked_sub(before)?,
            currency: now.currency.clone(),
        })
    }
}
