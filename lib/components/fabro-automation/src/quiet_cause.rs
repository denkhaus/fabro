//! The one quiet-cause door (denkhaus/work#1459, arch R1#3): "why is the
//! schedule quiet?" classified ONCE, server-side, where the trigger's
//! provider-window, breaker and skip facts meet the automation's run
//! history. Before the door, three classifiers answered with drifting
//! semantics — the scheduler's lag watchdog (blind to provider-window
//! holds), the CLI's drift flags, and the watchdog gear's hard-coded
//! stall windows. The verdict travels the automations read model as the
//! schedule trigger's `quiet_cause`; the CLI flag renderer, the watchdog
//! gear and the in-scheduler lag watchdog consume it instead of
//! re-deriving. Rendering (flag phrasing, table cells) stays
//! client-side; this module owns the classification only.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::{Automation, ProviderWindowKind, ScheduleTrigger, parse_schedule_expression};

/// The watchdog tick-window (ADR-0039 stage F, denkhaus/work#1107): how
/// many cron intervals of quiet before a schedule counts as stalled. The
/// GLOSSARY's prose constant ("3x its tick interval") is this parameter's
/// value — the door's default, not a number re-typed per consumer.
pub const TICK_WINDOW_INTERVALS: i64 = 3;

/// Why a schedule trigger's line is quiet. One arm per known cause; the
/// order of [`QuietCause::classify`] is the priority (known causes
/// suppress the drift arms, so a held or breaker-paused line is never
/// read as a stall — the work#1459 quiet-cause verdict).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, strum::Display, strum::EnumString,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum QuietCause {
    /// The trigger is disabled: the user's pause is authoritative and
    /// never a stall.
    Disabled,
    /// The provider-window gate is holding this trigger's fires: no run,
    /// no `last_error` — the quiet has a known cause (the work#1162
    /// contract).
    Held,
    /// A non-terminal lap of the gear holds this schedule's slots: the
    /// boundaries fold into the work#1435 coalesced catch-up holdover,
    /// and the overlap-held skip record (denkhaus/work#2064) makes the
    /// hold durable — naming the holding lap through `held_by_run`.
    HeldByLap,
    /// The trigger's breaker tripped and paused it after repeated
    /// same-signature failures.
    Breaker,
    /// The automation's recorded scheduler error explains the quiet; the
    /// line is already loud through the error path.
    LastError,
    /// The scheduler served the newest slot and skipped it on the
    /// workflow's declared fire condition (denkhaus/work#1716).
    Idle,
    /// Drift plus lag: no successful fire, no attempt and no fresh skip
    /// within the tick window — the silent stall the watchdog alarms on.
    DriftLag,
    /// Fires are being attempted within the window but none succeeded;
    /// the line is loud, not silent (rendered as fire drift).
    Drift,
}

/// The run-history facts one automation contributes to its verdicts.
/// Automation-level by design (a run names its automation, not the
/// trigger that fired it in the summary read).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuietCauseFacts {
    /// The evaluation instant.
    pub now:            DateTime<Utc>,
    /// Creation time of the automation's newest succeeded run, if any.
    pub last_success:   Option<DateTime<Utc>>,
    /// Creation time of the automation's newest run of ANY status (an
    /// attempt — a failed or running fire is activity, not silence).
    pub newest_attempt: Option<DateTime<Utc>>,
}

/// The door's threshold parameter: the quiet window is
/// `quiet_intervals` x the trigger's cron interval. Defaults to the
/// watchdog tick-window ([`TICK_WINDOW_INTERVALS`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuietCauseParams {
    pub quiet_intervals: i64,
}

impl Default for QuietCauseParams {
    fn default() -> Self {
        Self {
            quiet_intervals: TICK_WINDOW_INTERVALS,
        }
    }
}

impl QuietCause {
    /// Classify one schedule trigger's quiet. `None` means the trigger is
    /// not quiet at all (its line succeeded within the window).
    ///
    /// Priority (a known cause suppresses the drift arms): held, breaker,
    /// the fresh-skip arm (idle, or held_by_lap for an overlap-held
    /// record — work#2064), last_error, then drift; `last_error` sits
    /// below the per-trigger causes because a fresh skip or hold names
    /// the CURRENT quiet more precisely than a possibly-stale error
    /// record.
    #[must_use]
    pub fn classify(
        trigger: &ScheduleTrigger,
        automation_last_error: Option<&str>,
        facts: &QuietCauseFacts,
        params: &QuietCauseParams,
    ) -> Option<Self> {
        if !trigger.enabled {
            return Some(Self::Disabled);
        }
        if trigger.provider_window.as_ref().is_some_and(|window| {
            window
                .providers
                .iter()
                .any(|fact| fact.window == ProviderWindowKind::Closed)
        }) {
            return Some(Self::Held);
        }
        if trigger
            .breaker
            .as_ref()
            .is_some_and(|breaker| breaker.consecutive_count > 0)
        {
            return Some(Self::Breaker);
        }
        let window_seconds = match interval_seconds(&trigger.expression, facts.now) {
            Some(seconds) => seconds * params.quiet_intervals,
            // An unparseable expression is reconcile's loud problem, not a
            // quiet cause; the consumers stay silent for it.
            None => return None,
        };
        if let Some(skip) = trigger
            .skip
            .as_ref()
            .filter(|skip| (facts.now - skip.at).num_seconds() <= window_seconds)
        {
            // The fresh-skip arm is the reason's: a worklist-empty skip
            // is idle (the workflow chose to wait), an overlap-held skip
            // is a lap holding the line (denkhaus/work#2064 — the record
            // names the run in `held_by_run`).
            return Some(match skip.reason {
                crate::ScheduleSkipReason::WorklistEmpty => Self::Idle,
                crate::ScheduleSkipReason::OverlapHeld => Self::HeldByLap,
            });
        }
        if automation_last_error.is_some() {
            return Some(Self::LastError);
        }
        let no_success = facts
            .last_success
            .is_none_or(|success| (facts.now - success).num_seconds() > window_seconds);
        if !no_success {
            return None;
        }
        let quiet = facts
            .newest_attempt
            .is_none_or(|attempt| (facts.now - attempt).num_seconds() > window_seconds);
        Some(if quiet { Self::DriftLag } else { Self::Drift })
    }

    /// Stamp every schedule trigger of `automation` with its verdict
    /// (the read model's population step; input paths strip the field,
    /// the store never persists it).
    pub fn stamp_automation(
        automation: &mut Automation,
        facts: &QuietCauseFacts,
        params: &QuietCauseParams,
    ) {
        for trigger in &mut automation.triggers {
            let crate::AutomationTrigger::Schedule(schedule) = trigger else {
                continue;
            };
            schedule.quiet_cause =
                Self::classify(schedule, automation.last_error.as_deref(), facts, params);
        }
    }
}

/// Nominal fire interval of a cron expression in seconds, derived from
/// the gap between its next two occurrences (the same deterministic
/// derivation `fabro automations status` used client-side). Public for
/// the consumers that must derive a trigger's quiet window in seconds
/// from the same math the door uses (the scheduler's lag watchdog,
/// denkhaus/work#1949); shared with the health door (denkhaus/work#1931).
#[must_use]
pub fn interval_seconds(expression: &str, after: DateTime<Utc>) -> Option<i64> {
    let cron = parse_schedule_expression(expression).ok()?;
    let first = cron.find_next_occurrence(&after, false).ok()?;
    let second = cron
        .find_next_occurrence(&(first + chrono::Duration::seconds(1)), false)
        .ok()?;
    Some((second - first).num_seconds())
}

#[cfg(test)]
mod tests {
    use chrono::{DateTime, TimeZone, Utc};

    use super::{
        QuietCause, QuietCauseFacts, QuietCauseParams, TICK_WINDOW_INTERVALS, interval_seconds,
    };
    use crate::{
        Automation, AutomationTrigger, AutomationTriggerId, ProviderWindowFact, ProviderWindowKind,
        ProviderWindowState, ScheduleBreakerState, ScheduleSkipReason, ScheduleSkipState,
        ScheduleTrigger,
    };

    /// A quarter-past-the-hour evaluation instant.
    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 28, 9, 15, 0).unwrap()
    }

    fn facts(
        last_success_minutes_ago: Option<i64>,
        newest_attempt_minutes_ago: Option<i64>,
    ) -> QuietCauseFacts {
        let at = |minutes: i64| now() - chrono::Duration::minutes(minutes);
        QuietCauseFacts {
            now:            now(),
            last_success:   last_success_minutes_ago.map(at),
            newest_attempt: newest_attempt_minutes_ago.map(at),
        }
    }

    fn trigger(
        enabled: bool,
        provider_window: Option<ProviderWindowState>,
        breaker: Option<ScheduleBreakerState>,
        skip: Option<ScheduleSkipState>,
    ) -> ScheduleTrigger {
        ScheduleTrigger {
            id: AutomationTriggerId::new("schedule").unwrap(),
            enabled,
            expression: "*/15 * * * *".to_string(),
            breaker_threshold: None,
            breaker,
            provider_window,
            skip,
            quiet_cause: None,
            health_policy: None,
            enabled_at: None,
            health: None,
        }
    }

    fn closed_window() -> ProviderWindowState {
        ProviderWindowState {
            providers: vec![ProviderWindowFact {
                provider:      "zai".to_string(),
                window:        ProviderWindowKind::Closed,
                last_probe_at: now(),
                next_probe_at: now() + chrono::Duration::minutes(10),
            }],
        }
    }

    fn breaker(count: u32) -> ScheduleBreakerState {
        ScheduleBreakerState {
            signature:         "park|boundary".to_string(),
            consecutive_count: count,
            last_run_id:       "01M4KMWYRQDJ54ZSS08NJNH74N".to_string(),
            paused_at:         None,
        }
    }

    fn skip(minutes_ago: i64) -> ScheduleSkipState {
        skip_with_reason(minutes_ago, ScheduleSkipReason::WorklistEmpty)
    }

    fn skip_with_reason(minutes_ago: i64, reason: ScheduleSkipReason) -> ScheduleSkipState {
        ScheduleSkipState {
            at: now() - chrono::Duration::minutes(minutes_ago),
            reason,
            held_by_run: None,
        }
    }

    /// The window of a `*/15` trigger at the default tick-window: 45m.
    const WINDOW_MINUTES: i64 = 15 * TICK_WINDOW_INTERVALS;

    #[test]
    fn the_window_is_the_tick_window_times_the_interval() {
        assert_eq!(interval_seconds("*/15 * * * *", now()), Some(15 * 60));
        assert_eq!(interval_seconds("not a cron", now()), None);
    }

    /// A disabled trigger carries the pause verdict: the user's pause is
    /// authoritative, never a stall.
    #[test]
    fn a_disabled_trigger_is_disabled() {
        assert_eq!(
            QuietCause::classify(
                &trigger(false, None, None, None),
                None,
                &facts(None, None),
                &QuietCauseParams::default(),
            ),
            Some(QuietCause::Disabled)
        );
    }

    /// The work#1459 fix: a closed provider window is classified held —
    /// even with no run, no error and no skip — so the quiet is never
    /// read as drift+lag.
    #[test]
    fn a_closed_provider_window_is_held_even_when_fully_quiet() {
        assert_eq!(
            QuietCause::classify(
                &trigger(true, Some(closed_window()), None, None),
                None,
                &facts(None, None),
                &QuietCauseParams::default(),
            ),
            Some(QuietCause::Held)
        );
    }

    /// A tripped breaker pauses the trigger; the quiet is the breaker's.
    #[test]
    fn a_tripped_breaker_is_the_breaker_cause() {
        assert_eq!(
            QuietCause::classify(
                &trigger(true, None, Some(breaker(2)), None),
                None,
                &facts(None, None),
                &QuietCauseParams::default(),
            ),
            Some(QuietCause::Breaker)
        );
    }

    /// A fresh skip record is the idle cause (denkhaus/work#1716): the
    /// scheduler served the slot and the workflow declared no work.
    /// Exactly at the window the record is still fresh (the rule is
    /// strictly older-than), pinning the boundary.
    #[test]
    fn a_fresh_skip_record_is_idle_at_and_below_the_window() {
        for minutes_ago in [0, 10, WINDOW_MINUTES] {
            assert_eq!(
                QuietCause::classify(
                    &trigger(true, None, None, Some(skip(minutes_ago))),
                    None,
                    &facts(None, None),
                    &QuietCauseParams::default(),
                ),
                Some(QuietCause::Idle),
                "a skip {minutes_ago}m old (window {WINDOW_MINUTES}m) is idle"
            );
        }
    }

    /// A fresh overlap-held skip record is the held-by-lap cause
    /// (denkhaus/work#2064): a non-terminal lap holds the line, the
    /// boundaries fold into the coalesced holdover, and the record — not
    /// a run, not an error — is the durable signal naming it. Exactly at
    /// the window the record is still fresh (the rule is strictly
    /// older-than), pinning the boundary.
    #[test]
    fn a_fresh_overlap_held_skip_record_is_held_by_lap_at_and_below_the_window() {
        for minutes_ago in [0, 10, WINDOW_MINUTES] {
            assert_eq!(
                QuietCause::classify(
                    &trigger(
                        true,
                        None,
                        None,
                        Some(skip_with_reason(
                            minutes_ago,
                            ScheduleSkipReason::OverlapHeld
                        ))
                    ),
                    None,
                    &facts(None, None),
                    &QuietCauseParams::default(),
                ),
                Some(QuietCause::HeldByLap),
                "an overlap-held skip {minutes_ago}m old (window {WINDOW_MINUTES}m) is held_by_lap"
            );
        }
    }

    /// An overlap-held record older than the window means the holding lap
    /// terminalized (or the record stopped refreshing) and the catch-up
    /// has not landed either — the drift rule applies again, exactly like
    /// a stale worklist-empty record.
    #[test]
    fn a_stale_overlap_held_skip_record_falls_through_to_drift_lag() {
        assert_eq!(
            QuietCause::classify(
                &trigger(
                    true,
                    None,
                    None,
                    Some(skip_with_reason(
                        WINDOW_MINUTES + 1,
                        ScheduleSkipReason::OverlapHeld
                    )),
                ),
                None,
                &facts(None, None),
                &QuietCauseParams::default(),
            ),
            Some(QuietCause::DriftLag)
        );
    }

    /// The wire name of the new arm (the read model's vocabulary).
    #[test]
    fn held_by_lap_renders_snake_case() {
        assert_eq!(QuietCause::HeldByLap.to_string(), "held_by_lap");
    }

    /// A skip record older than the window means the scheduler stopped
    /// refreshing it — the drift rule applies again.
    #[test]
    fn a_stale_skip_record_falls_through_to_drift_lag() {
        assert_eq!(
            QuietCause::classify(
                &trigger(true, None, None, Some(skip(WINDOW_MINUTES + 1))),
                None,
                &facts(None, None),
                &QuietCauseParams::default(),
            ),
            Some(QuietCause::DriftLag)
        );
    }

    /// A recorded scheduler error explains the quiet (the lag watchdog's
    /// env-update arm): the line is already loud through the error path.
    #[test]
    fn a_scheduler_error_is_the_last_error_cause() {
        assert_eq!(
            QuietCause::classify(
                &trigger(true, None, None, None),
                Some("environment not runnable"),
                &facts(None, None),
                &QuietCauseParams::default(),
            ),
            Some(QuietCause::LastError)
        );
    }

    /// The silent stall (work#1459's drift+lag): no success, no attempt,
    /// no fresh skip within the window — the quiet with no known cause.
    #[test]
    fn a_silent_line_past_the_window_is_drift_lag() {
        for (success, attempt) in [(None, None), (None, Some(WINDOW_MINUTES + 1))] {
            assert_eq!(
                QuietCause::classify(
                    &trigger(true, None, None, None),
                    None,
                    &facts(success, attempt),
                    &QuietCauseParams::default(),
                ),
                Some(QuietCause::DriftLag),
                "success {success:?}, attempt {attempt:?}"
            );
        }
    }

    /// Attempts inside the window without a success are loud, not
    /// silent: fire drift, the watchdog stays quiet for it.
    #[test]
    fn an_attempted_line_without_success_is_drift_not_drift_lag() {
        assert_eq!(
            QuietCause::classify(
                &trigger(true, None, None, None),
                None,
                &facts(None, Some(WINDOW_MINUTES - 5)),
                &QuietCauseParams::default(),
            ),
            Some(QuietCause::Drift)
        );
    }

    /// A success inside the window means the line is not quiet at all.
    /// The boundary is strictly inside: a success exactly at the window
    /// edge still counts.
    #[test]
    fn a_success_within_the_window_is_not_quiet() {
        assert_eq!(
            QuietCause::classify(
                &trigger(true, None, None, None),
                None,
                &facts(Some(WINDOW_MINUTES - 5), Some(WINDOW_MINUTES - 5)),
                &QuietCauseParams::default(),
            ),
            None
        );
    }

    /// The parameter is the door's, not a per-consumer constant: a
    /// tighter window classifies a drift the default still tolerates.
    #[test]
    fn the_quiet_window_is_a_parameter() {
        let facts = facts(Some(31), Some(31));
        let params = QuietCauseParams { quiet_intervals: 2 };
        assert_eq!(
            QuietCause::classify(&trigger(true, None, None, None), None, &facts, &params),
            Some(QuietCause::DriftLag)
        );
        assert_eq!(
            QuietCause::classify(
                &trigger(true, None, None, None),
                None,
                &facts,
                &QuietCauseParams::default(),
            ),
            None
        );
    }

    /// The read-model stamp: every schedule trigger of the automation
    /// carries its verdict after one door call.
    #[test]
    fn stamp_automation_stamps_every_schedule_trigger() {
        let mut automation = serde_json::from_value::<Automation>(serde_json::json!({
            "id": "adjudicator",
            "revision": "1".repeat(64),
            "name": "Adjudicator",
            "description": null,
            "environment_id": "toolchain",
            "last_error": null,
            "target": { "kind": "git", "repo": "denkhaus/fabro", "branch": "denkhaus" },
            "workflow": "adjudicate",
            "triggers": [
                { "id": "manual", "type": "api", "enabled": true },
                { "id": "schedule", "type": "schedule", "enabled": true, "expression": "*/15 * * * *" }
            ]
        }))
        .unwrap();
        assert!(
            matches!(&automation.triggers[0], AutomationTrigger::Api(_)),
            "the manual trigger stays an api trigger"
        );
        QuietCause::stamp_automation(
            &mut automation,
            &facts(None, None),
            &QuietCauseParams::default(),
        );
        let AutomationTrigger::Schedule(schedule) = &automation.triggers[1] else {
            panic!("the fixture keeps its schedule trigger");
        };
        assert_eq!(schedule.quiet_cause, Some(QuietCause::DriftLag));
        assert_eq!(QuietCause::DriftLag.to_string(), "drift_lag");
    }
}
