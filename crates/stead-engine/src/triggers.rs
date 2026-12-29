//! Trigger parsing, validation, and due-time calculation.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::Duration;

use jiff::Timestamp;
use jiff::civil::{Date, Time, Weekday as JiffWeekday};
use jiff::tz::{AmbiguousOffset, TimeZone};
use serde_json::{Value, json};

use crate::controls::{StartRejection, new_run, newest_workflow, put_new_run};
use crate::definition::TriggerSpec;
use crate::duration::parse_duration;
use crate::engine::{Engine, RunError};
use crate::host::WorkflowHost;
use crate::journal::{JournalStore, Timer, TimerTarget};
use crate::load::LoadedFolder;
use crate::run::{NewRun, RunId};

/// How late a `daily` Trigger may fire and still carry its original scheduled slot.
pub const DAILY_LATE_GRACE: Duration = Duration::from_mins(10);

const DAILY_LATE_GRACE_MS: i64 = DAILY_LATE_GRACE.as_millis() as i64;
const MINUTE_MS: i64 = 60 * 1000;

/// A weekday accepted by `daily(time, { weekdays })`, matching `@stead/workflow`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Weekday {
    /// Monday (`"mon"`).
    Mon,
    /// Tuesday (`"tue"`).
    Tue,
    /// Wednesday (`"wed"`).
    Wed,
    /// Thursday (`"thu"`).
    Thu,
    /// Friday (`"fri"`).
    Fri,
    /// Saturday (`"sat"`).
    Sat,
    /// Sunday (`"sun"`).
    Sun,
}

impl Weekday {
    /// Parses a lowercase 3-letter weekday name (`"mon"`..`"sun"`).
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "mon" => Some(Self::Mon),
            "tue" => Some(Self::Tue),
            "wed" => Some(Self::Wed),
            "thu" => Some(Self::Thu),
            "fri" => Some(Self::Fri),
            "sat" => Some(Self::Sat),
            "sun" => Some(Self::Sun),
            _ => None,
        }
    }

    const fn code(self) -> &'static str {
        match self {
            Self::Mon => "mon",
            Self::Tue => "tue",
            Self::Wed => "wed",
            Self::Thu => "thu",
            Self::Fri => "fri",
            Self::Sat => "sat",
            Self::Sun => "sun",
        }
    }

    fn from_jiff(day: JiffWeekday) -> Self {
        match day {
            JiffWeekday::Monday => Self::Mon,
            JiffWeekday::Tuesday => Self::Tue,
            JiffWeekday::Wednesday => Self::Wed,
            JiffWeekday::Thursday => Self::Thu,
            JiffWeekday::Friday => Self::Fri,
            JiffWeekday::Saturday => Self::Sat,
            JiffWeekday::Sunday => Self::Sun,
        }
    }
}

/// A validated Trigger parsed from a [`TriggerSpec`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedTrigger {
    /// Fires repeatedly at a strictly positive interval.
    Every {
        /// Interval between consecutive slots.
        interval: Duration,
    },
    /// Fires once per matching local calendar day at `hour:minute`.
    Daily {
        /// Local hour in `0..=23`.
        hour: u8,
        /// Local minute in `0..=59`.
        minute: u8,
        /// Optional non-empty set of allowed weekdays; `None` matches every day.
        weekdays: Option<BTreeSet<Weekday>>,
    },
}

impl ParsedTrigger {
    /// Parses and validates a [`TriggerSpec`].
    pub fn parse(spec: &TriggerSpec) -> Result<Self, TriggerError> {
        match spec {
            TriggerSpec::Every { interval } => {
                let parsed = parse_duration(interval)
                    .ok_or_else(|| TriggerError::InvalidInterval(interval.clone()))?;
                if parsed.is_zero() {
                    return Err(TriggerError::InvalidInterval(interval.clone()));
                }
                Ok(Self::Every { interval: parsed })
            }
            TriggerSpec::Daily { time, weekdays } => {
                let (hour, minute) = parse_daily_time(time)
                    .ok_or_else(|| TriggerError::InvalidTime(time.clone()))?;
                let parsed_days = match weekdays {
                    None => None,
                    Some(days) => {
                        if days.is_empty() {
                            return Err(TriggerError::EmptyWeekdays);
                        }
                        let mut set = BTreeSet::new();
                        for day in days {
                            let weekday = Weekday::parse(day)
                                .ok_or_else(|| TriggerError::InvalidWeekday(day.clone()))?;
                            set.insert(weekday);
                        }
                        Some(set)
                    }
                };
                Ok(Self::Daily {
                    hour,
                    minute,
                    weekdays: parsed_days,
                })
            }
        }
    }

    /// Returns the canonical rule key used to identify this Trigger in [`TimerTarget::Trigger`].
    ///
    /// Equivalent spellings share one key (e.g. `every("1 minute")` and `every("60s")` both map
    /// to `"every:60000"`, `daily("09:00", { weekdays: ["fri", "mon"] })` maps to
    /// `"daily:09:00:mon,fri"`, and an all-seven-days filter normalizes to `"daily:09:00"`).
    pub fn canonical_key(&self) -> Result<String, TriggerError> {
        match self {
            Self::Every { interval } => Ok(format!("every:{}", interval_millis(*interval)?)),
            Self::Daily {
                hour,
                minute,
                weekdays,
            } => {
                let mut key = format!("daily:{hour:02}:{minute:02}");
                if let Some(days) = weekdays
                    && days.len() < 7
                {
                    let list: Vec<&str> = days.iter().map(|day| day.code()).collect();
                    key.push(':');
                    key.push_str(&list.join(","));
                }
                Ok(key)
            }
        }
    }
}

/// Failure while parsing or evaluating a Trigger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TriggerError {
    /// An `every()` interval was malformed or zero.
    InvalidInterval(String),
    /// A `daily()` time was not strict 24-hour `"HH:MM"`.
    InvalidTime(String),
    /// A `daily()` weekday was not one of `"mon"`..`"sun"`.
    InvalidWeekday(String),
    /// A `daily()` trigger supplied an empty `weekdays` array.
    EmptyWeekdays,
    /// A timestamp or computed due time fell outside the representable range.
    TimestampOutOfRange,
}

impl fmt::Display for TriggerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInterval(text) => {
                write!(
                    f,
                    "trigger interval '{text}' must be a positive length of time, such as \"1 minute\" or \"5m\""
                )
            }
            Self::InvalidTime(text) => {
                write!(f, "daily trigger time '{text}' must be 24-hour \"HH:MM\"")
            }
            Self::InvalidWeekday(text) => {
                write!(
                    f,
                    "daily trigger weekday '{text}' must be one of mon, tue, wed, thu, fri, sat, sun"
                )
            }
            Self::EmptyWeekdays => f.write_str("daily trigger weekdays must not be empty"),
            Self::TimestampOutOfRange => {
                f.write_str("trigger timestamp is outside the representable range")
            }
        }
    }
}

impl std::error::Error for TriggerError {}

/// Mode under which Trigger due times are planned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerMode {
    /// Workflows are enabled: arm missing Triggers, keep future timers, and fire due ones once.
    Enabled,
    /// Workflows are disabled: never fire, and remove any armed Trigger timer.
    Disabled,
    /// Workflows were just re-enabled: never fire missed slots, and arm for the next future slot.
    ReEnabled,
}

/// Details of one Trigger firing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriggerFire {
    /// Workflow name.
    pub workflow: String,
    /// Canonical rule key identifying this Trigger in [`TimerTarget::Trigger`].
    pub trigger: String,
    /// Index of the Trigger in the Workflow's `triggers` array.
    pub index: u32,
    /// The armed timer `due_at` that triggered this fire, checked at commit to prevent races.
    pub expected_armed_at: i64,
    /// Effective scheduled timestamp (ms since Unix epoch) used in the key and payload.
    pub scheduled_at: i64,
    /// Deduplication Run key: `<workflow>/<formatted scheduled_at>`.
    pub key: String,
    /// Run payload: `{ "scheduledAt": "<formatted scheduled_at>" }`.
    pub payload: Value,
    /// Next future timer due time, strictly after `now`.
    pub next_due_at: i64,
}

/// Action to take for a single Trigger at `now`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TriggerPlan {
    /// Leave the existing future timer untouched.
    Keep {
        /// Existing due time, strictly after `now`.
        due_at: i64,
    },
    /// Set the Trigger's timer to its next future slot.
    Arm {
        /// Next due time, strictly after `now`.
        due_at: i64,
    },
    /// Fire the Trigger once and advance its timer to `next_due_at`.
    Fire(TriggerFire),
    /// Remove the Trigger's timer without firing.
    Disarm,
}

/// Formats a UTC millisecond timestamp for Trigger keys and `{ scheduledAt }` payloads.
pub fn format_due_time(millis: i64) -> Result<String, TriggerError> {
    let ts = Timestamp::from_millisecond(millis).map_err(|_| TriggerError::TimestampOutOfRange)?;
    Ok(ts.to_string())
}

/// Returns the next due time strictly after `now` (in ms since the Unix epoch).
pub fn next_due_after(
    trigger: &ParsedTrigger,
    now: i64,
    time_zone: &TimeZone,
) -> Result<i64, TriggerError> {
    match trigger {
        ParsedTrigger::Every { interval } => {
            let interval_ms = interval_millis(*interval)?;
            now.checked_add(interval_ms)
                .ok_or(TriggerError::TimestampOutOfRange)
        }
        ParsedTrigger::Daily {
            hour,
            minute,
            weekdays,
        } => next_daily_after(*hour, *minute, weekdays.as_ref(), now, time_zone),
    }
}

/// Plans what to do with a single Trigger given its currently armed timer, `now`, local timezone,
/// and whether workflows are enabled, disabled, or just re-enabled.
pub fn plan_trigger(
    workflow: &str,
    index: u32,
    trigger: &ParsedTrigger,
    armed_at: Option<i64>,
    now: i64,
    time_zone: &TimeZone,
    mode: TriggerMode,
) -> Result<TriggerPlan, TriggerError> {
    match mode {
        TriggerMode::Disabled => return Ok(TriggerPlan::Disarm),
        TriggerMode::ReEnabled => {
            return Ok(TriggerPlan::Arm {
                due_at: next_due_after(trigger, now, time_zone)?,
            });
        }
        TriggerMode::Enabled => {}
    }

    let canonical = trigger.canonical_key()?;
    let Some(due_at) = armed_at else {
        return Ok(TriggerPlan::Arm {
            due_at: next_due_after(trigger, now, time_zone)?,
        });
    };
    if due_at > now {
        if let ParsedTrigger::Daily {
            hour,
            minute,
            weekdays,
        } = trigger
            && !daily_matches_slot(due_at, *hour, *minute, weekdays.as_ref(), time_zone)?
        {
            return Ok(TriggerPlan::Arm {
                due_at: next_due_after(trigger, now, time_zone)?,
            });
        }
        return Ok(TriggerPlan::Keep { due_at });
    }

    let (scheduled_at, next_due_at) = match trigger {
        ParsedTrigger::Every { interval } => {
            let interval_ms = interval_millis(*interval)?;
            let next = next_every_slot(due_at, interval_ms, now)?;
            (due_at, next)
        }
        ParsedTrigger::Daily {
            hour,
            minute,
            weekdays,
        } => {
            let late_by = now.saturating_sub(due_at);
            let scheduled = if late_by > DAILY_LATE_GRACE_MS {
                now
            } else {
                due_at
            };
            let next = next_daily_after(*hour, *minute, weekdays.as_ref(), now, time_zone)?;
            (scheduled, next)
        }
    };

    let formatted = format_due_time(scheduled_at)?;
    Ok(TriggerPlan::Fire(TriggerFire {
        workflow: workflow.to_owned(),
        trigger: canonical,
        index,
        expected_armed_at: due_at,
        scheduled_at,
        key: format!("{workflow}/{formatted}"),
        payload: json!({ "scheduledAt": formatted }),
        next_due_at,
    }))
}

fn interval_millis(interval: Duration) -> Result<i64, TriggerError> {
    let millis =
        i64::try_from(interval.as_millis()).map_err(|_| TriggerError::TimestampOutOfRange)?;
    if millis <= 0 {
        return Err(TriggerError::InvalidInterval(format!("{millis}ms")));
    }
    Ok(millis)
}

fn next_every_slot(due_at: i64, interval_ms: i64, now: i64) -> Result<i64, TriggerError> {
    let elapsed = now
        .checked_sub(due_at)
        .ok_or(TriggerError::TimestampOutOfRange)?;
    let steps = elapsed
        .div_euclid(interval_ms)
        .checked_add(1)
        .ok_or(TriggerError::TimestampOutOfRange)?;
    let advance = steps
        .checked_mul(interval_ms)
        .ok_or(TriggerError::TimestampOutOfRange)?;
    due_at
        .checked_add(advance)
        .ok_or(TriggerError::TimestampOutOfRange)
}

fn daily_civil_time(hour: u8, minute: u8) -> Result<Time, TriggerError> {
    Time::new(
        i8::try_from(hour)
            .map_err(|_| TriggerError::InvalidTime(format!("{hour:02}:{minute:02}")))?,
        i8::try_from(minute)
            .map_err(|_| TriggerError::InvalidTime(format!("{hour:02}:{minute:02}")))?,
        0,
        0,
    )
    .map_err(|_| TriggerError::InvalidTime(format!("{hour:02}:{minute:02}")))
}

fn daily_matches_slot(
    due_at: i64,
    hour: u8,
    minute: u8,
    weekdays: Option<&BTreeSet<Weekday>>,
    time_zone: &TimeZone,
) -> Result<bool, TriggerError> {
    let instant =
        Timestamp::from_millisecond(due_at).map_err(|_| TriggerError::TimestampOutOfRange)?;
    let due_date = time_zone.to_datetime(instant).date();
    let time = daily_civil_time(hour, minute)?;
    // Also check the previous calendar date in case a DST gap pushed its slot across midnight.
    for date in [due_date, due_date.yesterday().unwrap_or(due_date)] {
        if weekdays_allow(weekdays, date) && daily_slot_on(date, time, time_zone)? == due_at {
            return Ok(true);
        }
    }
    Ok(false)
}

fn next_daily_after(
    hour: u8,
    minute: u8,
    weekdays: Option<&BTreeSet<Weekday>>,
    now: i64,
    time_zone: &TimeZone,
) -> Result<i64, TriggerError> {
    let instant =
        Timestamp::from_millisecond(now).map_err(|_| TriggerError::TimestampOutOfRange)?;
    let today = time_zone.to_datetime(instant).date();
    let time = daily_civil_time(hour, minute)?;

    // Start one day back in case a DST gap pushed the previous date's slot across midnight, and
    // scan forward 10 days so any single-weekday filter (at most 7 days ahead) always matches.
    let mut date = today.yesterday().unwrap_or(today);
    for _ in 0..10 {
        if weekdays_allow(weekdays, date) {
            let slot = daily_slot_on(date, time, time_zone)?;
            if slot > now {
                return Ok(slot);
            }
        }
        date = date
            .tomorrow()
            .map_err(|_| TriggerError::TimestampOutOfRange)?;
    }

    Err(TriggerError::TimestampOutOfRange)
}

fn weekdays_allow(weekdays: Option<&BTreeSet<Weekday>>, date: Date) -> bool {
    let Some(allowed) = weekdays else {
        return true;
    };
    allowed.contains(&Weekday::from_jiff(date.weekday()))
}

fn daily_slot_on(date: Date, time: Time, time_zone: &TimeZone) -> Result<i64, TriggerError> {
    let dt = date.to_datetime(time);
    let ambiguous = time_zone.to_ambiguous_timestamp(dt);
    let ts = match ambiguous.offset() {
        AmbiguousOffset::Unambiguous { offset } => offset
            .to_timestamp(dt)
            .map_err(|_| TriggerError::TimestampOutOfRange)?,
        // Repeated local times fire once, at the earlier occurrence.
        AmbiguousOffset::Fold { before, .. } => before
            .to_timestamp(dt)
            .map_err(|_| TriggerError::TimestampOutOfRange)?,
        // Nonexistent local times fire at the next valid minute after the gap.
        // Because a gap jumps forward, `after` is algebraically larger than `before`, so
        // `after.to_timestamp(dt)` lies strictly before the transition instant.
        AmbiguousOffset::Gap { after, .. } => {
            let before_transition = after
                .to_timestamp(dt)
                .map_err(|_| TriggerError::TimestampOutOfRange)?;
            let transition = match time_zone.following(before_transition).next() {
                Some(next) => next.timestamp(),
                None => ambiguous
                    .compatible()
                    .map_err(|_| TriggerError::TimestampOutOfRange)?,
            };
            ceil_to_minute(transition)?
        }
    };
    Ok(ts.as_millisecond())
}

fn ceil_to_minute(ts: Timestamp) -> Result<Timestamp, TriggerError> {
    let ms = ts.as_millisecond();
    let rem = ms.rem_euclid(MINUTE_MS);
    let rounded = if rem == 0 {
        ms
    } else {
        ms.checked_add(MINUTE_MS - rem)
            .ok_or(TriggerError::TimestampOutOfRange)?
    };
    Timestamp::from_millisecond(rounded).map_err(|_| TriggerError::TimestampOutOfRange)
}

fn parse_daily_time(text: &str) -> Option<(u8, u8)> {
    let bytes = text.as_bytes();
    if bytes.len() != 5 || bytes[2] != b':' {
        return None;
    }
    if !bytes[0].is_ascii_digit()
        || !bytes[1].is_ascii_digit()
        || !bytes[3].is_ascii_digit()
        || !bytes[4].is_ascii_digit()
    {
        return None;
    }
    let hour = (bytes[0] - b'0') * 10 + (bytes[1] - b'0');
    let minute = (bytes[3] - b'0') * 10 + (bytes[4] - b'0');
    (hour < 24 && minute < 60).then_some((hour, minute))
}

type TriggerKey = (String, String);

struct ActiveTrigger {
    workflow: String,
    trigger: String,
    index: u32,
    parsed: ParsedTrigger,
}

struct PlannedArm {
    key: TriggerKey,
    expected_armed_at: Option<i64>,
    due_at: i64,
}

struct PlannedTriggers {
    stale: Vec<TriggerKey>,
    to_arm: Vec<PlannedArm>,
    to_fire: Vec<TriggerFire>,
}

fn collect_active_triggers<E>(folder: &LoadedFolder) -> Result<Vec<ActiveTrigger>, RunError<E>> {
    let mut triggers = Vec::new();
    let mut seen = BTreeSet::new();
    for (name, registered) in folder.workflows() {
        for (idx, spec) in registered.definition.triggers.iter().enumerate() {
            let index = u32::try_from(idx).map_err(|_| RunError::InvalidTrigger {
                workflow: name.clone(),
                index: u32::MAX,
                error: TriggerError::TimestampOutOfRange,
            })?;
            let parsed = ParsedTrigger::parse(spec).map_err(|error| RunError::InvalidTrigger {
                workflow: name.clone(),
                index,
                error,
            })?;
            let trigger = parsed
                .canonical_key()
                .map_err(|error| RunError::InvalidTrigger {
                    workflow: name.clone(),
                    index,
                    error,
                })?;
            if seen.insert((name.clone(), trigger.clone())) {
                triggers.push(ActiveTrigger {
                    workflow: name.clone(),
                    trigger,
                    index,
                    parsed,
                });
            }
        }
    }
    Ok(triggers)
}

fn existing_trigger_timers<S: JournalStore>(
    tx: &mut S,
) -> Result<BTreeMap<TriggerKey, i64>, S::Error> {
    let mut timers = BTreeMap::new();
    for timer in tx.due_timers(i64::MAX)? {
        if let TimerTarget::Trigger { workflow, trigger } = timer.target {
            timers.insert((workflow, trigger), timer.due_at);
        }
    }
    Ok(timers)
}

fn trigger_target(workflow: String, trigger: String) -> TimerTarget {
    TimerTarget::Trigger { workflow, trigger }
}

fn plan_active_triggers<E>(
    active: &[ActiveTrigger],
    existing: &BTreeMap<TriggerKey, i64>,
    now: i64,
    time_zone: &TimeZone,
    mode: TriggerMode,
) -> Result<PlannedTriggers, RunError<E>> {
    let active_keys: BTreeSet<(&str, &str)> = active
        .iter()
        .map(|entry| (entry.workflow.as_str(), entry.trigger.as_str()))
        .collect();
    let stale: Vec<TriggerKey> = existing
        .keys()
        .filter(|(workflow, trigger)| !active_keys.contains(&(workflow.as_str(), trigger.as_str())))
        .cloned()
        .collect();

    let mut to_arm = Vec::new();
    let mut to_fire = Vec::new();
    for entry in active {
        let key = (entry.workflow.clone(), entry.trigger.clone());
        let armed_at = existing.get(&key).copied();
        let plan = plan_trigger(
            &entry.workflow,
            entry.index,
            &entry.parsed,
            armed_at,
            now,
            time_zone,
            mode,
        )
        .map_err(|error| RunError::InvalidTrigger {
            workflow: entry.workflow.clone(),
            index: entry.index,
            error,
        })?;
        match plan {
            TriggerPlan::Keep { .. } | TriggerPlan::Disarm => {}
            TriggerPlan::Arm { due_at } => {
                to_arm.push(PlannedArm {
                    key,
                    expected_armed_at: armed_at,
                    due_at,
                });
            }
            TriggerPlan::Fire(fire) => to_fire.push(fire),
        }
    }

    Ok(PlannedTriggers {
        stale,
        to_arm,
        to_fire,
    })
}

impl<H: WorkflowHost + 'static> Engine<H> {
    /// Reconciles stored Trigger timers with the active Workflows without firing any Trigger.
    ///
    /// When `enabled` is `false`, all Trigger timers are cleared so missed slots cannot fire. When
    /// `enabled` is `true`, stale timers (including Triggers that were removed, edited, or had a
    /// timezone change) are replaced and unarmed Triggers are armed for their next future slot,
    /// while matching timers (including past-due ones from downtime) are left intact for
    /// [`Self::fire_due_triggers`].
    pub async fn sync_triggers(&self, enabled: bool) -> Result<(), RunError<H::JournalError>> {
        if !enabled {
            return self.clear_triggers().await;
        }
        self.arm_triggers(TriggerMode::Enabled).await
    }

    /// Arms every active Trigger for its next future slot and removes stale timers, without firing
    /// any missed slot. Call when workflows are re-enabled after being disabled.
    pub async fn rearm_triggers(&self) -> Result<(), RunError<H::JournalError>> {
        self.arm_triggers(TriggerMode::ReEnabled).await
    }

    /// Evaluates active Triggers at the host's current clock and local time zone.
    ///
    /// When `enabled` is `false`, all Trigger timers are cleared and nothing fires. When `enabled`
    /// is `true`, stale timers are removed, unarmed or timezone-mismatched Triggers are armed for
    /// their next future slot, and each due Trigger fires at most once (with the 10-minute grace
    /// rule for `daily`). Each fired Run and its next timer commit together in one transaction,
    /// keyed by `<workflow>/<due time>` with payload `{ scheduledAt }`.
    ///
    /// Returns the newly started Run ids. Those not queued behind a Workflow `concurrency` cap have
    /// already been passed to [`WorkflowHost::wake`]; queued Runs are woken once a slot frees up.
    pub async fn fire_due_triggers(
        &self,
        enabled: bool,
    ) -> Result<Vec<RunId>, RunError<H::JournalError>> {
        if !enabled {
            self.clear_triggers().await?;
            return Ok(Vec::new());
        }

        let folder = self.host.workflows();
        let now = self.host.now();
        let time_zone = self.host.time_zone();
        let active = collect_active_triggers(&folder)?;
        let existing = self
            .host
            .transact(|tx| existing_trigger_timers(tx))
            .await
            .map_err(RunError::Journal)?;
        let planned =
            plan_active_triggers(&active, &existing, now, &time_zone, TriggerMode::Enabled)?;

        if planned.stale.is_empty() && planned.to_arm.is_empty() && planned.to_fire.is_empty() {
            return Ok(Vec::new());
        }

        let mut planned_fires = Vec::with_capacity(planned.to_fire.len());
        for fire in planned.to_fire {
            let Some(target) = newest_workflow(&folder, &fire.workflow) else {
                continue;
            };
            let run_id = self.host.new_run_id();
            planned_fires.push((fire, run_id, target));
        }

        let started = self
            .host
            .transact(move |tx| {
                let current = existing_trigger_timers(tx)?;
                for (workflow, trigger) in planned.stale {
                    if current.contains_key(&(workflow.clone(), trigger.clone())) {
                        tx.remove_timer(&trigger_target(workflow, trigger))?;
                    }
                }
                for arm in planned.to_arm {
                    if current.get(&arm.key).copied() == arm.expected_armed_at {
                        tx.put_timer(&Timer {
                            target: trigger_target(arm.key.0, arm.key.1),
                            due_at: arm.due_at,
                        })?;
                    }
                }
                let mut started = Vec::new();
                for (fire, run_id, target) in planned_fires {
                    let key = (fire.workflow.clone(), fire.trigger.clone());
                    if current.get(&key).copied() != Some(fire.expected_armed_at) {
                        continue;
                    }
                    let new = NewRun {
                        id: run_id.clone(),
                        workflow: fire.workflow.clone(),
                        key: Some(fire.key),
                        payload: fire.payload,
                        subject: None,
                    };
                    let run = new_run(new, &target.source, now);
                    let put = match put_new_run(tx, run, &target)? {
                        Ok(put) => Some(put),
                        Err(StartRejection::DeletedKey { .. }) => None,
                        Err(rejection) => return Ok(Err(RunError::from(rejection))),
                    };
                    tx.put_timer(&Timer {
                        target: trigger_target(fire.workflow, fire.trigger),
                        due_at: fire.next_due_at,
                    })?;
                    if let Some(put) = put
                        && put.id == run_id
                    {
                        started.push((put.id, put.wake));
                    }
                }
                Ok(Ok(started))
            })
            .await
            .map_err(RunError::Journal)??;

        let mut ids = Vec::with_capacity(started.len());
        for (id, wake) in started {
            if wake {
                self.host.wake(&id);
            }
            ids.push(id);
        }
        Ok(ids)
    }

    async fn clear_triggers(&self) -> Result<(), RunError<H::JournalError>> {
        self.host
            .transact(|tx| {
                for (workflow, trigger) in existing_trigger_timers(tx)?.into_keys() {
                    tx.remove_timer(&trigger_target(workflow, trigger))?;
                }
                Ok(())
            })
            .await
            .map_err(RunError::Journal)
    }

    async fn arm_triggers(&self, mode: TriggerMode) -> Result<(), RunError<H::JournalError>> {
        let folder = self.host.workflows();
        let now = self.host.now();
        let time_zone = self.host.time_zone();
        let active = collect_active_triggers(&folder)?;
        self.host
            .transact(move |tx| {
                let current = existing_trigger_timers(tx)?;
                let planned = match plan_active_triggers(&active, &current, now, &time_zone, mode) {
                    Ok(planned) => planned,
                    Err(err) => return Ok(Err(err)),
                };
                for (workflow, trigger) in planned.stale {
                    tx.remove_timer(&trigger_target(workflow, trigger))?;
                }
                for arm in planned.to_arm {
                    tx.put_timer(&Timer {
                        target: trigger_target(arm.key.0, arm.key.1),
                        due_at: arm.due_at,
                    })?;
                }
                Ok(Ok(()))
            })
            .await
            .map_err(RunError::Journal)?
    }
}
