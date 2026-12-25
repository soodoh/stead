//! Stead's access levels and plan mode on top of Claude's permission modes.
//!
//! Claude has one mode at a time and plan mode is one of them, while Stead keeps an access
//! level next to plan mode. A level set in plan mode therefore waits until plan mode ends.
//!
//! What Claude reports is the truth. It can refuse a mode that settings or the organization
//! turn off, start in another one than it was launched with, or change it on its own.

use serde::{Deserialize, Serialize};

use crate::capabilities::AccessLevel;
use crate::event::EventKind;

/// Claude's name for plan mode.
pub(super) const PLAN: &str = "plan";

/// Claude's name for the mode that matches an access level.
pub(super) const fn name(level: AccessLevel) -> &'static str {
    match level {
        AccessLevel::Supervised => "default",
        AccessLevel::AutoAcceptEdits => "acceptEdits",
        AccessLevel::Auto => "auto",
        AccessLevel::FullAccess => "bypassPermissions",
    }
}

/// The access level that a mode of Claude's matches, if any does.
pub(super) fn access_level(name: &str) -> Option<AccessLevel> {
    AccessLevel::ALL
        .into_iter()
        .find(|&level| self::name(level) == name)
}

/// What the adapter knows and wants of Claude's permission mode.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct Modes {
    /// The access level and plan mode that the last event reported.
    reported: Option<(Option<AccessLevel>, bool)>,
    /// Whether plan mode is on once Claude has carried out every request sent so far.
    plan_mode: bool,
    /// The level Claude last reported outside plan mode, which it returns to by itself.
    level: Option<AccessLevel>,
    /// The level last asked for, until Claude has answered every request.
    asked: Option<AccessLevel>,
    /// The level that was set in plan mode and still has to be asked for.
    deferred: Option<AccessLevel>,
}

impl Modes {
    /// Sets the access level. Returns the mode to ask Claude for, unless plan mode has to end
    /// first.
    pub(super) fn set_access_level(&mut self, level: AccessLevel) -> Option<&'static str> {
        if self.plan_mode {
            self.deferred = Some(level);
            return None;
        }
        Some(self.ask(level))
    }

    /// Turns plan mode on or off. Returns the mode to ask Claude for, if that takes one.
    pub(super) fn set_plan_mode(&mut self, enabled: bool) -> Option<&'static str> {
        if enabled {
            self.plan_mode = true;
            return Some(PLAN);
        }
        if !std::mem::take(&mut self.plan_mode) {
            return None;
        }
        let level = self.deferred.or(self.asked).or(self.level);
        Some(self.ask(level.unwrap_or(AccessLevel::Supervised)))
    }

    fn ask(&mut self, level: AccessLevel) -> &'static str {
        self.deferred = None;
        self.asked = Some(level);
        name(level)
    }

    /// Records that the user approved Claude's plan, which ends plan mode. Returns the mode to
    /// end it in, or `None` to let Claude go back to the one it was in before.
    ///
    /// Claude takes this mode without checking that it may be used, unlike one it is asked
    /// for. So a level that can be turned off is asked for afterwards, from `default`.
    pub(super) fn approve_plan(&mut self) -> Option<&'static str> {
        self.plan_mode = false;
        self.deferred.map(|level| match level {
            AccessLevel::Supervised | AccessLevel::AutoAcceptEdits => name(level),
            AccessLevel::Auto | AccessLevel::FullAccess => name(AccessLevel::Supervised),
        })
    }

    /// Takes in the mode Claude says it is in. `settled` tells whether it has answered every
    /// request for a mode. Returns the mode to ask Claude for next, if any.
    pub(super) fn observe(&mut self, mode: &str, settled: bool) -> Option<&'static str> {
        let is_plan = mode == PLAN;
        if !is_plan {
            self.level = access_level(mode);
        }
        if !settled {
            return None;
        }
        self.plan_mode = is_plan;
        self.asked = None;
        self.next()
    }

    /// Records that Claude refused a mode and has no other request for one left to answer.
    /// Returns the mode to ask Claude for next, if any.
    pub(super) fn refused(&mut self) -> Option<&'static str> {
        self.plan_mode = self.reported_plan_mode();
        self.asked = None;
        self.next()
    }

    /// Has the next [`report`](Self::report) say what holds even if it said so before, because
    /// a change that Claude was asked for didn't happen.
    pub(super) fn report_again(&mut self) {
        self.reported = None;
    }

    /// The mode for a level that waited for plan mode to end, once it has.
    fn next(&mut self) -> Option<&'static str> {
        if self.plan_mode {
            return None;
        }
        let level = self.deferred.take()?;
        (Some(level) != self.level).then(|| self.ask(level))
    }

    /// Takes note of the level and plan mode as they are now. Returns the event for them if
    /// they changed since the last one. `plan_mode` is whether Claude is in plan mode.
    pub(super) fn report(&mut self, plan_mode: bool) -> Option<EventKind> {
        let level = match self.deferred {
            Some(level) if plan_mode => Some(level),
            _ => self.level,
        };
        let now = (level, plan_mode);
        (self.reported.replace(now) != Some(now)).then_some(EventKind::ModeChanged {
            access_level: level,
            plan_mode,
        })
    }

    /// Whether plan mode is on, or will be once Claude has carried out what it was asked for.
    /// A mode that comes with an approval would then end it without an approved plan.
    pub(super) fn is_planning(&self) -> bool {
        self.plan_mode || self.reported_plan_mode()
    }

    /// Whether the last event reported plan mode.
    pub(super) fn reported_plan_mode(&self) -> bool {
        self.reported.is_some_and(|(_, plan_mode)| plan_mode)
    }
}
