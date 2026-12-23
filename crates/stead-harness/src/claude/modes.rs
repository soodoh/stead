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
    /// The level that was set in plan mode and still has to be asked for.
    deferred: Option<AccessLevel>,
}

impl Modes {
    /// Sets the access level. Returns the mode to ask Claude for, unless plan mode has to end
    /// first.
    pub(super) fn set_access_level(&mut self, level: AccessLevel) -> Option<&'static str> {
        self.deferred = self.plan_mode.then_some(level);
        (!self.plan_mode).then(|| name(level))
    }

    /// Turns plan mode on or off. Returns the mode to ask Claude for.
    pub(super) fn set_plan_mode(&mut self, enabled: bool) -> &'static str {
        self.plan_mode = enabled;
        if enabled {
            return PLAN;
        }
        let level = self.deferred.take().or(self.level);
        name(level.unwrap_or(AccessLevel::Supervised))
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
        if is_plan {
            return None;
        }
        self.deferred
            .take()
            .filter(|&level| Some(level) != self.level)
            .map(name)
    }

    /// Records that Claude refused a mode and has none left to answer for.
    pub(super) fn refused(&mut self) {
        self.plan_mode = self.reported_plan_mode();
    }

    /// The event for what changed since the last one, if anything did. `plan_mode` is whether
    /// Claude is in plan mode now.
    pub(super) fn changed(&mut self, plan_mode: bool) -> Option<EventKind> {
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

    /// Whether the last event reported plan mode.
    pub(super) fn reported_plan_mode(&self) -> bool {
        self.reported.is_some_and(|(_, plan_mode)| plan_mode)
    }
}
