//! What a Step wrote to `console`, capped per Step.

use serde::{Deserialize, Serialize};

/// How many bytes of `console` output the journal keeps for one Step. Each line counts its text and
/// one byte for its end.
pub const STEP_CONSOLE_CAP: usize = 64 * 1024;

/// The `console` method a line was written with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConsoleLevel {
    /// `console.trace`
    Trace,
    /// `console.debug`
    Debug,
    /// `console.log`
    Log,
    /// `console.info`
    Info,
    /// `console.warn`
    Warn,
    /// `console.error`
    Error,
}

/// One `console` call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsoleLine {
    /// The method that was called.
    pub level: ConsoleLevel,
    /// Its arguments as text, separated by spaces.
    pub text: String,
}

/// A Step's captured `console` output, in the order it was written.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsoleLog {
    /// The lines that fit. The last one is cut short if it crossed [`STEP_CONSOLE_CAP`].
    pub lines: Vec<ConsoleLine>,
    /// Whether output was left out because the Step wrote more than [`STEP_CONSOLE_CAP`].
    pub truncated: bool,
}

/// Captures a running Step's `console` output.
#[derive(Debug, Default)]
pub(crate) struct ConsoleCapture {
    pub(crate) log: ConsoleLog,
    used: usize,
}

impl ConsoleCapture {
    /// Goes on after what an earlier attempt of the Step wrote.
    pub(crate) fn after(log: ConsoleLog) -> Self {
        let used = log.lines.iter().map(|line| line.text.len() + 1).sum();
        Self { log, used }
    }

    pub(crate) fn push(&mut self, level: ConsoleLevel, mut text: String) {
        if self.log.truncated {
            return;
        }
        let room = STEP_CONSOLE_CAP - self.used;
        if text.len() >= room {
            self.log.truncated = true;
            if room <= 1 {
                return;
            }
            text.truncate(text.floor_char_boundary(room - 1));
        }
        self.used += text.len() + 1;
        self.log.lines.push(ConsoleLine { level, text });
    }
}
