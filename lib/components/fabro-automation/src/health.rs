//! Declared automation health (denkhaus/work#1931): the generic
//! scheduler-facility successor of the project watchdog gear. A schedule
//! trigger DECLARES its health policy (the stall window in tick
//! intervals, the grace window after a fresh enablement, the
//! lap-latency window for hung runs); the engine evaluates the declared
//! policy over the trigger's own facts — enablement, run history,
//! in-flight laps — and the read model carries the derived health state
//! next to the quiet-cause verdict. The engine references triggers
//! generically and never a project workflow name (ADR-0052).
//!
//! States (the operator wording of work#1928's requirement):
//! four BENIGN — `exempt` (disabled: the user's pause is
//! authoritative), `grace` (freshly enabled: the re-arm itself must
//! never read as a stall), `in_flight` (a lap is running), `healthy`
//! (a fresh pass, a fresh skip, or a quiet with a known cause) — and
//! two ALARM — `stalled` (enabled, past grace, and nothing produced in
//! the declared window: no run, no skip, no completion — the silent
//! stall) and `hung` (runs created but none terminating within the
//! declared lap-latency window, work#1438's demand generalized: the
//! hung-run signal the drift detector cannot see).
//!
//! The facility is deliberately read-only: it surfaces and notifies,
//! it never repairs. Any fire/reset action from a run stays
//! needs-user (ADR-0019).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::quiet_cause::interval_seconds;
use crate::{
    Automation, QuietCause, QuietCauseFacts, QuietCauseParams, ScheduleTrigger,
    TICK_WINDOW_INTERVALS,
};

/// Default stall window in cron tick intervals (the quiet-cause door's
/// tick-window, ADR-0039 stage F — the GLOSSARY's "3x its tick
/// interval"): a declared policy overriding `stall_intervals` replaces
/// this value, never a per-consumer constant.
pub const DEFAULT_STALL_INTERVALS: i64 = TICK_WINDOW_INTERVALS;

/// Default grace window after a fresh enablement, in minutes
/// (work#1928): the first ticks after a re-arm record neither passes
/// nor skips, so the whole pause window would otherwise read as a
/// stall on the first post-re-arm evaluation. One hour covers the
/// first slot of every gear cadence in the line that motivated the
/// rule while still alarming on a genuinely dead line soon after.
pub const DEFAULT_GRACE_MINUTES: i64 = 60;

/// Default lap-latency window in minutes (work#1438, generalized): a
/// fire whose run is still in flight after this long is a HUNG run —
/// the fire-to-terminal wall time the drift detector cannot see. Two
/// hours sits above the slowest legitimate gear lap (a develop pass
/// with a cold toolchain cook) and below the overnight silence a hung
/// run would otherwise cost.
pub const DEFAULT_LAP_LATENCY_MINUTES: i64 = 120;

/// The DECLARED health policy of one schedule trigger
/// (denkhaus/work#1931): input on create/replace, part of the
/// automation revision, referenced generically by the engine. Every
/// field is optional; `None` uses the engine default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduleHealthPolicy {
    /// Stall window in cron tick intervals. `None` uses
    /// [`DEFAULT_STALL_INTERVALS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stall_intervals:     Option<i64>,
    /// Grace window after a fresh enablement, in minutes. `None` uses
    /// [`DEFAULT_GRACE_MINUTES`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grace_minutes:       Option<i64>,
    /// Lap-latency window in minutes: a run in flight longer than this
    /// is hung. `None` uses [`DEFAULT_LAP_LATENCY_MINUTES`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lap_latency_minutes: Option<i64>,
}

impl ScheduleHealthPolicy {
    /// The effective stall window in tick intervals (the declared value
    /// or the engine default).
    #[must_use]
    pub fn effective_stall_intervals(&self) -> i64 {
        self.stall_intervals.unwrap_or(DEFAULT_STALL_INTERVALS)
    }

    /// The effective grace window in minutes.
    #[must_use]
    pub fn effective_grace_minutes(&self) -> i64 {
        self.grace_minutes.unwrap_or(DEFAULT_GRACE_MINUTES)
    }

    /// The effective lap-latency window in minutes.
    #[must_use]
    pub fn effective_lap_latency_minutes(&self) -> i64 {
        self.lap_latency_minutes
            .unwrap_or(DEFAULT_LAP_LATENCY_MINUTES)
    }
}

/// The derived health state of one schedule trigger (denkhaus/work#1931):
/// evaluated server-side over the declared policy, stamped on the read
/// model beside the quiet-cause verdict, and alarmed on the two `stalled`
/// / `hung` arms (one aggregated notification per episode, the breaker's
/// precedent). Read-only; input values are stripped; never persisted.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    strum::Display,
    strum::EnumString,
    strum::IntoStaticStr,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum ScheduleHealth {
    /// The trigger is disabled: the user's pause is authoritative and
    /// never a stall (exempt from evaluation).
    Exempt,
    /// The trigger was enabled within the declared grace window
    /// (work#1928): the re-arm itself must never read as a stall — the
    /// first post-re-arm ticks record neither passes nor skips.
    Grace,
    /// A lap of this trigger's automation is in flight: activity, not
    /// silence.
    InFlight,
    /// Healthy: a fresh pass or skip in the window, or a quiet with a
    /// known cause (held, breaker, last_error) — the quiet-cause
    /// verdict beside the health state names which.
    Healthy,
    /// ALARM: enabled, past grace, and nothing produced in the declared
    /// window — no run, no skip, no completion. The silent stall the
    /// retired watchdog gear alarmed on.
    Stalled,
    /// ALARM: a run was created but has not terminated within the
    /// declared lap-latency window (work#1438): the hung-run signal the
    /// drift detector cannot see. Gated laps (blocked/paused on a
    /// human) never read as hung — a waiting gate is a wait, not a
    /// hang (ADR-0045).
    Hung,
}

impl ScheduleHealth {
    /// Whether this state is one of the two alarm arms (the states a
    /// trip notifies on).
    #[must_use]
    pub fn is_alarm(self) -> bool {
        matches!(self, Self::Stalled | Self::Hung)
    }
}

/// The in-flight lap one automation contributes to health evaluation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveRunFact {
    pub run_id:     String,
    pub created_at: DateTime<Utc>,
    /// The lap waits on a human gate (blocked or paused): in flight,
    /// but never eligible for the hung alarm (ADR-0045 — parked runs
    /// are waiting states).
    pub gated:      bool,
}

/// The run-history facts one automation contributes to its health
/// verdicts (automation-level by design, like the quiet-cause facts: a
/// run names its automation, not the trigger that fired it in the
/// summary read).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthFacts {
    /// The evaluation instant.
    pub now:            DateTime<Utc>,
    /// The automation's in-flight lap, if any.
    pub active_run:     Option<ActiveRunFact>,
    /// Creation time of the automation's newest succeeded run, if any.
    pub last_success:   Option<DateTime<Utc>>,
    /// Creation time of the automation's newest run of ANY status (an
    /// attempt — a failed fire is activity, not silence).
    pub newest_attempt: Option<DateTime<Utc>>,
}

impl ScheduleHealth {
    /// Evaluate one schedule trigger's declared health. `None` means
    /// the trigger's expression cannot be parsed (reconcile's loud
    /// problem, not a health verdict — the consumers stay silent for
    /// it, exactly like the quiet-cause door).
    ///
    /// Priority: disabled is exempt; a non-gated in-flight lap past the
    /// lap-latency window is hung; any in-flight lap is activity; a
    /// fresh enablement is grace; then the quiet-cause classification
    /// decides — `drift_lag` (the silent stall) is the `stalled` alarm,
    /// every other verdict (success, fresh skip, held, breaker,
    /// last_error, attempted drift) is healthy or loud elsewhere.
    #[must_use]
    pub fn evaluate(
        trigger: &ScheduleTrigger,
        automation_last_error: Option<&str>,
        facts: &HealthFacts,
    ) -> Option<Self> {
        if !trigger.enabled {
            return Some(Self::Exempt);
        }
        // Unparseable expressions are reconcile's loud problem, not a
        // health verdict (the quiet-cause door's rule).
        interval_seconds(&trigger.expression, facts.now)?;
        // work#1438: the hung-run alarm. A gated lap (blocked/paused on
        // a human) is a wait, never a hang.
        if let Some(active) = &facts.active_run {
            if !active.gated {
                let lap_latency_seconds = trigger
                    .health_policy
                    .map_or(DEFAULT_LAP_LATENCY_MINUTES, |policy| {
                        policy.effective_lap_latency_minutes()
                    })
                    * 60;
                if (facts.now - active.created_at).num_seconds() > lap_latency_seconds {
                    return Some(Self::Hung);
                }
            }
            return Some(Self::InFlight);
        }
        // work#1928: the re-arm grace. The enablement timestamp is
        // stamped by the store on the false->true flip (and on create);
        // a trigger still inside its grace window is healthy-shaped no
        // matter what the pause window starved the history of.
        if trigger.enabled_at.is_some_and(|enabled_at| {
            let grace_seconds = trigger
                .health_policy
                .map_or(DEFAULT_GRACE_MINUTES, |policy| {
                    policy.effective_grace_minutes()
                })
                * 60;
            (facts.now - enabled_at).num_seconds() <= grace_seconds
        }) {
            return Some(Self::Grace);
        }
        // The silent stall is the quiet-cause door's `drift_lag`
        // verdict under the DECLARED stall window (the policy's
        // `stall_intervals` replaces the door's default parameter);
        // every other verdict is healthy-shaped (a fresh pass or skip)
        // or loud through its own channel (drift renders as fire drift,
        // held/breaker/last_error carry their own surfaces).
        let quiet_facts = QuietCauseFacts {
            now:            facts.now,
            last_success:   facts.last_success,
            newest_attempt: facts.newest_attempt,
        };
        let params = QuietCauseParams {
            quiet_intervals: trigger
                .health_policy
                .map_or(DEFAULT_STALL_INTERVALS, |policy| {
                    policy.effective_stall_intervals()
                }),
        };
        match QuietCause::classify(trigger, automation_last_error, &quiet_facts, &params) {
            Some(QuietCause::DriftLag) => Some(Self::Stalled),
            _ => Some(Self::Healthy),
        }
    }

    /// Stamp every schedule trigger of `automation` with its derived
    /// health state (the read model's population step, beside the
    /// quiet-cause stamp; input paths strip the field, the store never
    /// persists it).
    pub fn stamp_automation(automation: &mut Automation, facts: &HealthFacts) {
        for trigger in &mut automation.triggers {
            let crate::AutomationTrigger::Schedule(schedule) = trigger else {
                continue;
            };
            schedule.health = Self::evaluate(schedule, automation.last_error.as_deref(), facts);
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::{DateTime, TimeZone, Utc};

    use super::{
        ActiveRunFact, DEFAULT_GRACE_MINUTES, DEFAULT_LAP_LATENCY_MINUTES, DEFAULT_STALL_INTERVALS,
        HealthFacts, ScheduleHealth, ScheduleHealthPolicy,
    };
    use crate::{
        Automation, AutomationTrigger, AutomationTriggerId, ProviderWindowFact, ProviderWindowKind,
        ProviderWindowState, ScheduleBreakerState, ScheduleSkipReason, ScheduleSkipState,
        ScheduleTrigger,
    };

    /// A quarter-past-the-hour evaluation instant.
    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 7, 9, 15, 0).unwrap()
    }

    fn at(minutes_ago: i64) -> DateTime<Utc> {
        now() - chrono::Duration::minutes(minutes_ago)
    }

    fn facts(active_run: Option<ActiveRunFact>) -> HealthFacts {
        HealthFacts {
            now: now(),
            active_run,
            last_success: None,
            newest_attempt: None,
        }
    }

    fn active(minutes_ago: i64, gated: bool) -> ActiveRunFact {
        ActiveRunFact {
            run_id: "01M4KMWYRQDJ54ZSS08NJNH74N".to_string(),
            created_at: at(minutes_ago),
            gated,
        }
    }

    fn trigger(enabled: bool) -> ScheduleTrigger {
        ScheduleTrigger {
            id: AutomationTriggerId::new("schedule").unwrap(),
            enabled,
            expression: "*/15 * * * *".to_string(),
            breaker_threshold: None,
            breaker: None,
            provider_window: None,
            skip: None,
            quiet_cause: None,
            health_policy: None,
            enabled_at: None,
            health: None,
        }
    }

    fn policy(stall: Option<i64>, grace: Option<i64>, lap: Option<i64>) -> ScheduleHealthPolicy {
        ScheduleHealthPolicy {
            stall_intervals:     stall,
            grace_minutes:       grace,
            lap_latency_minutes: lap,
        }
    }

    /// The window of a `*/15` trigger at the default stall window: 45m.
    const WINDOW_MINUTES: i64 = 15 * DEFAULT_STALL_INTERVALS;

    /// BENIGN: disabled is exempt — the user's pause is authoritative.
    #[test]
    fn a_disabled_trigger_is_exempt() {
        assert_eq!(
            ScheduleHealth::evaluate(&trigger(false), None, &facts(None)),
            Some(ScheduleHealth::Exempt)
        );
    }

    /// BENIGN (work#1928): a fresh enablement is grace — the re-arm
    /// must never read as a stall even with no passes, no skips and no
    /// runs in the window. At the boundary the grace still holds (the
    /// rule is at-or-inside); past it the quiet classification decides.
    #[test]
    fn a_fresh_enablement_is_grace_even_fully_dark() {
        let mut schedule = trigger(true);
        schedule.enabled_at = Some(at(DEFAULT_GRACE_MINUTES));
        assert_eq!(
            ScheduleHealth::evaluate(&schedule, None, &facts(None)),
            Some(ScheduleHealth::Grace)
        );

        schedule.enabled_at = Some(at(DEFAULT_GRACE_MINUTES + 1));
        assert_eq!(
            ScheduleHealth::evaluate(&schedule, None, &facts(None)),
            Some(ScheduleHealth::Stalled)
        );

        // A trigger with no recorded enablement (legacy rows) skips the
        // grace arm: the quiet classification decides.
        let legacy = trigger(true);
        assert_eq!(
            ScheduleHealth::evaluate(&legacy, None, &facts(None)),
            Some(ScheduleHealth::Stalled)
        );
    }

    /// The grace window is a declaration, not a constant: a tighter
    /// policy drops the grace sooner.
    #[test]
    fn the_grace_window_is_declared() {
        let mut schedule = trigger(true);
        schedule.enabled_at = Some(at(30));
        schedule.health_policy = Some(policy(None, Some(10), None));
        assert_eq!(
            ScheduleHealth::evaluate(&schedule, None, &facts(None)),
            Some(ScheduleHealth::Stalled)
        );
    }

    /// BENIGN: a run in flight is healthy-shaped activity.
    #[test]
    fn an_in_flight_lap_is_in_flight() {
        assert_eq!(
            ScheduleHealth::evaluate(&trigger(true), None, &facts(Some(active(20, false)))),
            Some(ScheduleHealth::InFlight)
        );
    }

    /// ALARM (work#1438): a non-gated lap older than the lap-latency
    /// window is hung. At the boundary it is still in flight; past it
    /// it alarms. A GATED lap (blocked/paused on a human) never hangs —
    /// a waiting gate is a wait, not a hang.
    #[test]
    fn a_lap_past_lap_latency_is_hung_but_a_gated_lap_never_is() {
        let mut facts = facts(Some(active(DEFAULT_LAP_LATENCY_MINUTES, false)));
        assert_eq!(
            ScheduleHealth::evaluate(&trigger(true), None, &facts),
            Some(ScheduleHealth::InFlight)
        );

        facts.active_run = Some(active(DEFAULT_LAP_LATENCY_MINUTES + 1, false));
        assert_eq!(
            ScheduleHealth::evaluate(&trigger(true), None, &facts),
            Some(ScheduleHealth::Hung)
        );

        // The gated lap past the window stays in flight.
        facts.active_run = Some(active(DEFAULT_LAP_LATENCY_MINUTES + 1, true));
        assert_eq!(
            ScheduleHealth::evaluate(&trigger(true), None, &facts),
            Some(ScheduleHealth::InFlight)
        );

        // The lap-latency window is a declaration.
        let mut schedule = trigger(true);
        schedule.health_policy = Some(policy(None, None, Some(30)));
        facts.active_run = Some(active(31, false));
        assert_eq!(
            ScheduleHealth::evaluate(&schedule, None, &facts),
            Some(ScheduleHealth::Hung)
        );
    }

    /// A hung lap outranks the disabled-derived arms but not the pause:
    /// a disabled trigger is exempt even with an aged lap.
    #[test]
    fn a_disabled_trigger_is_exempt_even_with_an_aged_lap() {
        let facts = facts(Some(active(DEFAULT_LAP_LATENCY_MINUTES + 1, false)));
        assert_eq!(
            ScheduleHealth::evaluate(&trigger(false), None, &facts),
            Some(ScheduleHealth::Exempt)
        );
    }

    /// BENIGN: a fresh skip is healthy (the scheduler served the slot;
    /// the workflow declared no work — idle is health).
    #[test]
    fn a_fresh_skip_is_healthy() {
        let mut schedule = trigger(true);
        schedule.skip = Some(ScheduleSkipState {
            at:          at(10),
            reason:      ScheduleSkipReason::WorklistEmpty,
            held_by_run: None,
        });
        assert_eq!(
            ScheduleHealth::evaluate(&schedule, None, &facts(None)),
            Some(ScheduleHealth::Healthy)
        );
    }

    /// BENIGN: a fresh overlap-held skip (work#2064) is healthy — a lap
    /// holds the line, the marker names it; health never re-alarms a
    /// known hold. (In practice an in-flight lap short-circuits to
    /// `in_flight` first; this pins the classify arm in isolation.)
    #[test]
    fn a_fresh_overlap_held_skip_is_healthy() {
        let mut schedule = trigger(true);
        schedule.skip = Some(ScheduleSkipState {
            at:          at(10),
            reason:      ScheduleSkipReason::OverlapHeld,
            held_by_run: Some("01M9R6PEPB32W1R5GDE9H8HGNX".to_string()),
        });
        assert_eq!(
            ScheduleHealth::evaluate(&schedule, None, &facts(None)),
            Some(ScheduleHealth::Healthy)
        );
    }

    /// BENIGN: a known quiet cause (held, breaker, last_error) is
    /// healthy-shaped — the quiet-cause verdict beside the health state
    /// names the cause, health never re-alarms it.
    #[test]
    fn known_quiet_causes_are_healthy() {
        let mut held = trigger(true);
        held.provider_window = Some(ProviderWindowState {
            providers: vec![ProviderWindowFact {
                provider:      "zai".to_string(),
                window:        ProviderWindowKind::Closed,
                last_probe_at: now(),
                next_probe_at: now(),
            }],
        });
        assert_eq!(
            ScheduleHealth::evaluate(&held, None, &facts(None)),
            Some(ScheduleHealth::Healthy)
        );

        let mut paused = trigger(true);
        paused.breaker = Some(ScheduleBreakerState {
            signature:         "park|boundary".to_string(),
            consecutive_count: 2,
            last_run_id:       "01M4KMWYRQDJ54ZSS08NJNH74N".to_string(),
            paused_at:         None,
        });
        assert_eq!(
            ScheduleHealth::evaluate(&paused, None, &facts(None)),
            Some(ScheduleHealth::Healthy)
        );

        assert_eq!(
            ScheduleHealth::evaluate(&trigger(true), Some("scheduler failed"), &facts(None)),
            Some(ScheduleHealth::Healthy)
        );
    }

    /// BENIGN: a fresh success is healthy, and an attempted-but-failing
    /// line is healthy-shaped for this facility (the failure is loud
    /// through the drift/breaker surfaces, not a silent stall).
    #[test]
    fn fresh_success_and_attempted_drift_are_healthy() {
        let mut health_facts = facts(None);
        health_facts.last_success = Some(at(WINDOW_MINUTES - 5));
        assert_eq!(
            ScheduleHealth::evaluate(&trigger(true), None, &health_facts),
            Some(ScheduleHealth::Healthy)
        );

        let mut health_facts = facts(None);
        health_facts.newest_attempt = Some(at(WINDOW_MINUTES - 5));
        assert_eq!(
            ScheduleHealth::evaluate(&trigger(true), None, &health_facts),
            Some(ScheduleHealth::Healthy)
        );
    }

    /// ALARM: enabled, past grace, nothing produced in the declared
    /// window — the silent stall. The stall window is a declaration:
    /// a tighter policy stalls where the default still tolerates.
    #[test]
    fn a_silent_line_past_the_window_is_stalled_and_the_window_is_declared() {
        assert_eq!(
            ScheduleHealth::evaluate(&trigger(true), None, &facts(None)),
            Some(ScheduleHealth::Stalled)
        );

        let mut schedule = trigger(true);
        schedule.health_policy = Some(policy(Some(2), None, None));
        let mut health_facts = facts(None);
        health_facts.last_success = Some(at(31));
        // The declared 2x window (30m) stalls; the default 3x (45m)
        // would still tolerate a 31m-old success.
        assert_eq!(
            ScheduleHealth::evaluate(&schedule, None, &health_facts),
            Some(ScheduleHealth::Stalled)
        );
        assert_eq!(
            ScheduleHealth::evaluate(&trigger(true), None, &health_facts),
            Some(ScheduleHealth::Healthy)
        );
    }

    /// An unparseable expression yields no verdict (reconcile owns that
    /// loudness), matching the quiet-cause door's rule.
    #[test]
    fn an_unparseable_expression_yields_no_verdict() {
        let mut schedule = trigger(true);
        schedule.expression = "not a cron".to_string();
        assert_eq!(
            ScheduleHealth::evaluate(&schedule, None, &facts(None)),
            None
        );
    }

    /// The alarm predicate: exactly the two alarm arms.
    #[test]
    fn exactly_the_two_alarm_arms_are_alarms() {
        for (state, alarm) in [
            (ScheduleHealth::Exempt, false),
            (ScheduleHealth::Grace, false),
            (ScheduleHealth::InFlight, false),
            (ScheduleHealth::Healthy, false),
            (ScheduleHealth::Stalled, true),
            (ScheduleHealth::Hung, true),
        ] {
            assert_eq!(state.is_alarm(), alarm, "{state}");
        }
        assert_eq!(ScheduleHealth::Stalled.to_string(), "stalled");
        assert_eq!(ScheduleHealth::Hung.to_string(), "hung");
        assert_eq!(ScheduleHealth::InFlight.to_string(), "in_flight");
    }

    /// The read-model stamp: every schedule trigger of the automation
    /// carries its verdict after one door call; a disabled trigger
    /// stays unstamped-friendly (exempt), the api trigger untouched.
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
        ScheduleHealth::stamp_automation(&mut automation, &facts(None));
        let AutomationTrigger::Api(_) = &automation.triggers[0] else {
            panic!("the manual trigger stays an api trigger");
        };
        let AutomationTrigger::Schedule(schedule) = &automation.triggers[1] else {
            panic!("the fixture keeps its schedule trigger");
        };
        assert_eq!(schedule.health, Some(ScheduleHealth::Stalled));
    }
}
