use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use axum::body::to_bytes;
use axum::http::{HeaderMap, StatusCode};
use chrono::{DateTime, Utc};
use croner::errors::CronError;
use fabro_automation::{
    Automation, AutomationId, AutomationRevision, AutomationTriggerId, QuietCause, QuietCauseFacts,
    QuietCauseParams, parse_schedule_expression,
};
use fabro_types::{AutomationRef, Principal, RunId, SystemActorKind};
use fabro_util::error as error_util;
use tokio::time::{sleep, timeout};
use tracing::{Instrument, error, info, info_span, warn};

use super::automation_fire::{AutomationFireRecord, AutomationFireSource, emit_and_record};
use super::automation_health::check_automation_health;
use super::{AppState, handler};
use crate::automation_materializer::AutomationRunMaterializeInput;

const AUTOMATION_SCHEDULER_MAX_SLEEP: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ScheduleTriggerKey {
    automation_id: AutomationId,
    trigger_id:    AutomationTriggerId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ScheduleCursor {
    automation_revision: AutomationRevision,
    expression:          String,
    next_due_at:         DateTime<Utc>,
    /// work#1435 gear-fire holdover: the earliest slot the running lap
    /// overran — a due boundary that arrived while the automation still
    /// had a non-terminal run, so the fire could not start and the
    /// overlap guard would have eaten it after the cursor moved on.
    /// ONE coalesced slot per cursor (later missed boundaries fold into
    /// the earliest), fired once as a catch-up when the automation goes
    /// idle. In-memory scheduler state on purpose: a pause, a breaker
    /// trip, an expression change, or a restart drops the cursor and the
    /// holdover with it — no catch-up ever crosses those boundaries, and
    /// an unpause re-arms fresh (work#1411's separate contract).
    holdover:            Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DueScheduleTrigger {
    automation: Automation,
    trigger_id: AutomationTriggerId,
    due_at:     DateTime<Utc>,
    /// True when this entry is the coalesced catch-up fire for a slot a
    /// lap overran (work#1435) instead of the cursor's regular boundary.
    catch_up:   bool,
}

/// One boundary that folded into a holdover this tick (denkhaus/work
/// #2064): the scheduler writes the durable overlap-held marker for it —
/// a skip record naming the lap that holds the line. The FIRE contract
/// is untouched (still one coalesced catch-up, work#1435); the marker is
/// the signal that was missing: a held line used to write no run, no
/// skip, and no `last_error`, so an orphaned non-terminal lap kept the
/// line silent indefinitely.
#[derive(Debug, Clone, PartialEq, Eq)]
struct HeldScheduleBoundary {
    automation_id: AutomationId,
    trigger_id:    AutomationTriggerId,
    /// The boundary that folded into the coalesced holdover.
    due_at:        DateTime<Utc>,
    /// The non-terminal run holding the line — the lap the marker names.
    held_by:       RunId,
}

/// One planner tick's full outcome: the drains to fire and the
/// boundaries that folded into a holdover (work#2064's marker surface).
#[derive(Debug, Default)]
struct TickOutcome {
    due:  Vec<DueScheduleTrigger>,
    held: Vec<HeldScheduleBoundary>,
}

#[derive(Debug, Default)]
pub(crate) struct AutomationSchedulePlanner {
    cursors: HashMap<ScheduleTriggerKey, ScheduleCursor>,
}

fn next_occurrence(expression: &str, after: DateTime<Utc>) -> Result<DateTime<Utc>, CronError> {
    parse_schedule_expression(expression)?.find_next_occurrence(&after, false)
}

/// Advance a drained cursor past `now`. `Err` marks the cursor
/// unadvanceable: the caller drops it (invalid expression, already warned
/// about by reconcile).
fn advance_cursor(
    expression: &str,
    next_due_at: &mut DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<(), CronError> {
    *next_due_at = next_occurrence(expression, now)?;
    Ok(())
}

impl AutomationSchedulePlanner {
    fn reconcile(&mut self, automations: &[Automation], now: DateTime<Utc>) {
        let mut reconciled = HashMap::new();

        for automation in automations {
            for trigger in automation.enabled_schedule_triggers() {
                let key = ScheduleTriggerKey {
                    automation_id: automation.id.clone(),
                    trigger_id:    trigger.id.clone(),
                };
                if let Some(cursor) = self.cursors.get(&key).filter(|cursor| {
                    cursor.automation_revision == automation.revision
                        && cursor.expression == trigger.expression
                }) {
                    reconciled.insert(key, cursor.clone());
                    continue;
                }
                // fabro-b959: a revision-only change (environment flip, name,
                // overlap policy, ... — expression untouched) must not
                // disturb the cursor's timing. Recomputing from `now` here
                // dropped a pending due boundary whenever the update landed
                // between the last tick and that boundary, silently stopping
                // schedule evaluation until the following occurrence. The
                // stored `next_due_at` is never stale by more than one loop
                // sleep (<= 30s) while the trigger stays enabled, because a
                // disabled trigger's cursor is dropped by this same pass —
                // so preserving it is safe. A fresh cursor (new key, or an
                // expression change) still re-arms from `now`; a server
                // restart starts from an empty planner, which intentionally
                // re-arms everything the same way (no backfill).
                if let Some(cursor) = self
                    .cursors
                    .get(&key)
                    .filter(|cursor| cursor.expression == trigger.expression)
                {
                    reconciled.insert(key, ScheduleCursor {
                        automation_revision: automation.revision.clone(),
                        expression:          cursor.expression.clone(),
                        next_due_at:         cursor.next_due_at,
                        // work#1435: a revision-only change must not
                        // discard a pending catch-up either.
                        holdover:            cursor.holdover,
                    });
                    continue;
                }

                let next_due_at = match next_occurrence(&trigger.expression, now) {
                    Ok(next_due_at) => next_due_at,
                    Err(err) => {
                        warn!(
                            automation_id = %automation.id,
                            trigger_id = %trigger.id,
                            error = ?err,
                            "Skipping invalid automation schedule trigger",
                        );
                        continue;
                    }
                };
                reconciled.insert(key, ScheduleCursor {
                    automation_revision: automation.revision.clone(),
                    expression: trigger.expression.clone(),
                    next_due_at,
                    holdover: None,
                });
            }
        }

        self.cursors = reconciled;
    }

    /// Drain the cursors whose boundary has arrived. `active` maps an
    /// automation id to its non-terminal run — the caller's overlap
    /// snapshot for this tick (the same data fabro-09ea's guard reads): a
    /// due slot of a gear whose lap is still running cannot start, and
    /// letting the guard suppress it after this drain would silently eat
    /// the slot. Instead the boundary becomes the cursor's coalesced
    /// holdover and the cursor moves on (work#1435). Every folded
    /// boundary is reported in `held` so the caller can write the
    /// durable overlap-held marker (work#2064). `skip` excludes keys
    /// whose catch-up already fired this tick, so one tick never emits
    /// two fires for one trigger — the regular slot stays armed at its
    /// untouched `next_due_at` and is accounted on a later tick.
    fn take_due(
        &mut self,
        automations: &[Automation],
        active: &HashMap<AutomationId, RunId>,
        skip: &HashSet<ScheduleTriggerKey>,
        now: DateTime<Utc>,
        held: &mut Vec<HeldScheduleBoundary>,
    ) -> Vec<DueScheduleTrigger> {
        let mut due_keys = self
            .cursors
            .iter()
            .filter(|(key, cursor)| cursor.next_due_at <= now && !skip.contains(key))
            .map(|(key, cursor)| (key.clone(), cursor.next_due_at))
            .collect::<Vec<_>>();
        // Deterministic order for spawn scheduling, log output, and tests.
        due_keys.sort_by(|a, b| {
            a.0.automation_id
                .cmp(&b.0.automation_id)
                .then_with(|| a.0.trigger_id.cmp(&b.0.trigger_id))
        });
        if due_keys.is_empty() {
            return Vec::new();
        }
        let automations_by_id = automations
            .iter()
            .map(|automation| (&automation.id, automation))
            .collect::<HashMap<_, _>>();

        let mut due = Vec::with_capacity(due_keys.len());
        for (key, due_at) in due_keys {
            let Some(cursor) = self.cursors.get_mut(&key) else {
                continue;
            };
            // work#1435: the lap overran this boundary. Keep the EARLIEST
            // suppressed boundary as the cursor's single coalesced
            // holdover (never N pending fires), move the cursor past
            // `now`, and fire once when the gear goes idle. work#2064:
            // every folded boundary is REPORTED — the caller writes the
            // durable overlap-held marker (one skip record, refreshed
            // per boundary while the hold lasts), so a held line is
            // never signalless. The marker is signal only: the catch-up
            // count stays one, exactly as work#1435 pinned.
            if let Some(held_by) = active.get(&key.automation_id) {
                if cursor.holdover.is_none() {
                    cursor.holdover = Some(due_at);
                }
                held.push(HeldScheduleBoundary {
                    automation_id: key.automation_id.clone(),
                    trigger_id: key.trigger_id.clone(),
                    due_at,
                    held_by: *held_by,
                });
                let advance = advance_cursor(&cursor.expression, &mut cursor.next_due_at, now);
                if let Err(err) = advance {
                    warn!(
                        automation_id = %key.automation_id,
                        trigger_id = %key.trigger_id,
                        error = ?err,
                        "Removing automation schedule cursor after next occurrence failed",
                    );
                    self.cursors.remove(&key);
                }
                continue;
            }
            if let Err(err) = advance_cursor(&cursor.expression, &mut cursor.next_due_at, now) {
                warn!(
                    automation_id = %key.automation_id,
                    trigger_id = %key.trigger_id,
                    error = ?err,
                    "Removing automation schedule cursor after next occurrence failed",
                );
                self.cursors.remove(&key);
                continue;
            }

            let Some(automation) = automations_by_id.get(&key.automation_id) else {
                continue;
            };
            due.push(DueScheduleTrigger {
                automation: (*automation).clone(),
                trigger_id: key.trigger_id,
                due_at,
                catch_up: false,
            });
        }

        due
    }

    /// Reconcile cursors against the current automation set, resolve
    /// pending holdovers, then drain due triggers. Single entry point
    /// used by the production loop and tests. Returns the fires AND the
    /// boundaries that folded into a holdover (work#2064 — the overlap
    /// held marker's source).
    ///
    /// `active` is the caller's overlap snapshot for this tick (automation
    /// id -> its non-terminal run; see [`active_automation_runs`]). The
    /// holdover policy is COALESCED CATCH-UP (work#1435): a lap that
    /// overran its slot costs the schedule exactly ONE fire — the earliest
    /// missed boundary, fired as soon as the gear is idle again — never N
    /// fires and never a loop (the holdover clears when it fires; a new
    /// one only forms from a fresh suppressed boundary).
    fn tick(
        &mut self,
        automations: &[Automation],
        active: &HashMap<AutomationId, RunId>,
        now: DateTime<Utc>,
    ) -> TickOutcome {
        self.reconcile(automations, now);

        // Catch-up pass: a pending holdover of an idle automation fires
        // ONCE, on the first tick after the lap terminalized. The regular
        // boundary of this same tick stays armed (skipped in the drain
        // below): the catch-up's own run would overlap-suppress a second
        // fire, so the slot is accounted on a later tick instead of being
        // dropped.
        let mut catch_ups = Vec::new();
        let mut resolved = HashSet::new();
        let mut holdover_keys = self
            .cursors
            .iter()
            .filter(|(key, cursor)| {
                cursor.holdover.is_some() && !active.contains_key(&key.automation_id)
            })
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();
        holdover_keys.sort_by(|a, b| {
            a.automation_id
                .cmp(&b.automation_id)
                .then_with(|| a.trigger_id.cmp(&b.trigger_id))
        });
        if !holdover_keys.is_empty() {
            let automations_by_id = automations
                .iter()
                .map(|automation| (&automation.id, automation))
                .collect::<HashMap<_, _>>();
            for key in holdover_keys {
                let Some(automation) = automations_by_id.get(&key.automation_id) else {
                    continue;
                };
                let Some(missed_at) = self
                    .cursors
                    .get_mut(&key)
                    .and_then(|cursor| cursor.holdover.take())
                else {
                    continue;
                };
                resolved.insert(key.clone());
                catch_ups.push(DueScheduleTrigger {
                    automation: (*automation).clone(),
                    trigger_id: key.trigger_id,
                    due_at:     missed_at,
                    catch_up:   true,
                });
            }
        }

        let mut held = Vec::new();
        let mut due = self.take_due(automations, active, &resolved, now, &mut held);
        catch_ups.append(&mut due);
        TickOutcome {
            due: catch_ups,
            held,
        }
    }

    /// Put a coalesced slot back after its catch-up fire was withheld
    /// (work#1435 × fabro-986b): the provider-window holds must not
    /// consume the catch-up — re-arming keeps it owed so the first tick
    /// after the window reopens fires it once. Same minimum rule as the
    /// drain: the earliest boundary wins; an already-pending holdover is
    /// never overwritten.
    fn rearm_holdover(
        &mut self,
        automation_id: &AutomationId,
        trigger_id: &AutomationTriggerId,
        missed_at: DateTime<Utc>,
    ) {
        let key = ScheduleTriggerKey {
            automation_id: automation_id.clone(),
            trigger_id:    trigger_id.clone(),
        };
        if let Some(cursor) = self.cursors.get_mut(&key) {
            if cursor.holdover.is_none() {
                cursor.holdover = Some(missed_at);
            }
        }
    }

    fn sleep_duration(&self, now: DateTime<Utc>) -> Duration {
        let until_next_due = self
            .cursors
            .values()
            .map(|cursor| cursor.next_due_at)
            .min()
            .map_or(AUTOMATION_SCHEDULER_MAX_SLEEP, |next_due_at| {
                if next_due_at <= now {
                    Duration::ZERO
                } else {
                    (next_due_at - now).to_std().unwrap_or(Duration::ZERO)
                }
            });
        until_next_due.min(AUTOMATION_SCHEDULER_MAX_SLEEP)
    }
}

/// fabro-79d8: automation-lag watchdog. The scheduler's own ticks are INFO
/// (nothing ingests them), so a silent schedule stall — no automation-created
/// run for several slot intervals — is only visible by diffing
/// automation_runs against the trigger's cron. This watchdog runs inside the
/// scheduler loop and turns that lag into one WARN event per stall episode.
/// denkhaus/work#1459: the stall decision is the quiet-cause door's
/// `drift_lag` verdict — a held line (provider window closed), a tripped
/// breaker, a recorded scheduler error or a fresh skip are known causes the
/// watchdog stays silent for, exactly like the CLI's drift flags and the
/// watchdog gear read them.
#[derive(Debug, Default)]
struct AutomationLagWatchdog {
    /// Automations already alerted in the current stall episode. One alert
    /// per episode; the latch re-arms when the automation catches up (the
    /// verdict leaves `drift_lag`: a new run or skip refreshes the
    /// activity the door measures).
    alerted: std::collections::HashSet<AutomationId>,
}

/// A detected schedule stall, returned so tests can assert the warn path
/// without scraping log output.
#[derive(Debug, Clone, PartialEq)]
struct AutomationLagAlert {
    automation_id: AutomationId,
    trigger_id:    AutomationTriggerId,
    expression:    String,
    /// The lag anchor — the newest run or slot skip. `None` is the
    /// no-signal-at-all arm (denkhaus/work#1949): the line never recorded
    /// a run or a skip, so there is no anchor to measure from.
    newest_run_at: Option<DateTime<Utc>>,
    expected_at:   DateTime<Utc>,
    lag:           chrono::Duration,
    missed_slots:  u32,
}

impl AutomationLagWatchdog {
    /// Count the cron boundaries that should have produced a run since the
    /// anchor (the newest run or slot skip). Only the WARN payload's
    /// detail — the stall DECISION is the quiet-cause verdict.
    fn missed_slot_count(
        trigger_expression: &str,
        newest_run_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Option<u32> {
        let mut expected = newest_run_at;
        let mut missed = 0u32;
        // Bound the walk at the threshold plus one: the decision only needs
        // to know whether more than two slots were missed.
        while missed <= 3 {
            match next_occurrence(trigger_expression, expected) {
                Ok(next) if next <= now => {
                    expected = next;
                    missed += 1;
                }
                Ok(_) => break,
                // Invalid expressions are already warned about by reconcile.
                Err(_) => return None,
            }
        }
        Some(missed)
    }

    /// Pure decision pass over the current automation set. `newest_run_at`
    /// maps automation id -> the newest automation-created run or slot
    /// skip (the lag anchor); `facts` carries the run-history facts the
    /// quiet-cause door classifies on.
    fn check(
        &mut self,
        automations: &[Automation],
        newest_run_at: &HashMap<String, DateTime<Utc>>,
        facts: &HashMap<String, QuietCauseFacts>,
    ) -> Vec<AutomationLagAlert> {
        let params = QuietCauseParams::default();
        let mut alerts = Vec::new();
        for automation in automations {
            let Some(facts) = facts.get(automation.id.as_str()) else {
                continue;
            };
            let now = facts.now;
            for trigger in automation.enabled_schedule_triggers() {
                // One verdict per trigger, classified once at the door: the
                // known-cause arms (held, breaker, last_error, idle) and the
                // healthy case all re-arm the latch — only `drift_lag` is
                // the silent stall this watchdog reports.
                if QuietCause::classify(trigger, automation.last_error.as_deref(), facts, &params)
                    != Some(QuietCause::DriftLag)
                {
                    self.alerted.remove(&automation.id);
                    continue;
                }
                if !self.alerted.insert(automation.id.clone()) {
                    continue;
                }
                // The lag payload needs an anchor to measure from — the
                // newest run or slot skip. A line that never ran and never
                // skipped has none, and that line still alerts: the
                // no-signal-at-all arm (denkhaus/work#1949). The merger
                // incident's shape was exactly this — enabled, "ok" on
                // every observable, and slots that produced neither a run
                // nor a skip — and the pre-#1949 contract left a
                // never-fired quiet unalerted until some signal landed.
                // The measurable span for the anchorless arm is the door's
                // own quiet window; a fresh automation may earn one alert
                // before its first boundary (the episode latch bounds it,
                // and any fire or skip re-arms).
                let anchor = newest_run_at.get(automation.id.as_str()).copied();
                let Some(newest_run_at) = anchor else {
                    // No anchor at all: walk the boundaries inside the
                    // door's quiet window — the span the verdict itself
                    // already classified as silent.
                    let window_seconds =
                        match fabro_automation::schedule_interval_seconds(&trigger.expression, now)
                        {
                            Some(interval) => interval * params.quiet_intervals,
                            // An unparseable expression is reconcile's loud
                            // problem, not this watchdog's.
                            None => continue,
                        };
                    let window_start = now - chrono::Duration::seconds(window_seconds);
                    let mut expected_at = now;
                    let mut slot = window_start;
                    let mut missed = 0u32;
                    for _ in 0.. {
                        match next_occurrence(&trigger.expression, slot) {
                            Ok(next) if next <= now => {
                                slot = next;
                                expected_at = next;
                                missed += 1;
                            }
                            _ => break,
                        }
                    }
                    if missed == 0 {
                        continue;
                    }
                    alerts.push(AutomationLagAlert {
                        automation_id: automation.id.clone(),
                        trigger_id: trigger.id.clone(),
                        expression: trigger.expression.clone(),
                        newest_run_at: None,
                        expected_at,
                        lag: now - window_start,
                        missed_slots: missed,
                    });
                    continue;
                };
                // The most recent boundary the schedule missed: walk
                // forward from the first slot after the anchor.
                let mut expected_at = now;
                let mut slot = newest_run_at;
                for _ in 0.. {
                    match next_occurrence(&trigger.expression, slot) {
                        Ok(next) if next <= now => {
                            slot = next;
                            expected_at = next;
                        }
                        _ => break,
                    }
                }
                alerts.push(AutomationLagAlert {
                    automation_id: automation.id.clone(),
                    trigger_id: trigger.id.clone(),
                    expression: trigger.expression.clone(),
                    newest_run_at: Some(newest_run_at),
                    expected_at,
                    lag: now - newest_run_at,
                    missed_slots: Self::missed_slot_count(&trigger.expression, newest_run_at, now)
                        .unwrap_or_default(),
                });
            }
        }

        // Drop latches for automations that no longer exist.
        let live: std::collections::HashSet<&AutomationId> = automations
            .iter()
            .map(|automation| &automation.id)
            .collect();
        self.alerted.retain(|id| live.contains(id));
        alerts
    }
}

/// The newest moment each automation was visibly at work: its newest
/// automation-created run, or — later — the last slot its own workflow
/// definition declared idle (ADR-0052, denkhaus/work#1716). A skip record
/// is the scheduler saying "I ticked, and the workflow chose to wait":
/// an idle schedule is not a stalled one, so the record counts as activity
/// exactly like a run. A record that stops refreshing ages out on its
/// own, and the stall alert returns.
fn newest_activity_at(
    automations: &[Automation],
    newest_run_at: HashMap<String, DateTime<Utc>>,
) -> HashMap<String, DateTime<Utc>> {
    let mut newest = newest_run_at;
    for automation in automations {
        for trigger in automation.enabled_schedule_triggers() {
            let Some(skip) = &trigger.skip else {
                continue;
            };
            newest
                .entry(automation.id.to_string())
                .and_modify(|at| *at = (*at).max(skip.at))
                .or_insert(skip.at);
        }
    }
    newest
}

/// Drive one watchdog pass against the live stores: the run-history facts
/// (newest attempt, last success) plus the pure decision pass, emitting
/// one WARN per new stall episode so log-ingesting monitors
/// (rootprint-class) see it — unlike the INFO scheduler ticks.
async fn check_automation_lag(
    state: &AppState,
    watchdog: &mut AutomationLagWatchdog,
    automations: &[Automation],
    now: DateTime<Utc>,
) -> Vec<AutomationLagAlert> {
    let runs = match state.stores.run_summaries.list_all(now).await {
        Ok(runs) => runs,
        Err(err) => {
            warn!(error = ?err, "Automation lag watchdog could not list runs");
            return Vec::new();
        }
    };
    let mut newest_run_at: HashMap<String, DateTime<Utc>> = HashMap::new();
    let mut last_success: HashMap<String, DateTime<Utc>> = HashMap::new();
    for run in &runs {
        let Some(automation_ref) = &run.automation else {
            continue;
        };
        let created_at = run.timestamps.created_at;
        let entry = newest_run_at
            .entry(automation_ref.id.clone())
            .or_insert(created_at);
        if created_at > *entry {
            *entry = created_at;
        }
        if matches!(
            run.lifecycle.status,
            fabro_types::RunStatus::Succeeded { .. }
        ) {
            let success = last_success
                .entry(automation_ref.id.clone())
                .or_insert(created_at);
            if created_at > *success {
                *success = created_at;
            }
        }
    }
    let newest_activity_at = newest_activity_at(automations, newest_run_at.clone());
    // The door's facts: one per automation, from the same run history the
    // anchor map is built on.
    let facts: HashMap<String, QuietCauseFacts> = automations
        .iter()
        .map(|automation| {
            let key = automation.id.to_string();
            (key.clone(), QuietCauseFacts {
                now,
                last_success: last_success.get(&key).copied(),
                newest_attempt: newest_run_at.get(&key).copied(),
            })
        })
        .collect();
    let alerts = watchdog.check(automations, &newest_activity_at, &facts);
    for alert in &alerts {
        // The anchored stall and the no-signal-at-all arm (denkhaus/work#1949)
        // carry the same WARN weight: log monitors must see a line whose
        // slots produce neither runs nor skip records, anchored or not.
        match alert.newest_run_at {
            Some(newest_run_at) => {
                warn!(
                    automation_id = %alert.automation_id,
                    trigger_id = %alert.trigger_id,
                    expression = %alert.expression,
                    newest_run_at = %newest_run_at,
                    expected_at = %alert.expected_at,
                    lag_seconds = alert.lag.num_seconds(),
                    missed_slots = alert.missed_slots,
                    "Automation schedule stall: quiet-cause verdict drift_lag beyond the tick window (fabro-79d8 watchdog, denkhaus/work#1459)"
                );
            }
            None => {
                warn!(
                    automation_id = %alert.automation_id,
                    trigger_id = %alert.trigger_id,
                    expression = %alert.expression,
                    expected_at = %alert.expected_at,
                    lag_seconds = alert.lag.num_seconds(),
                    missed_slots = alert.missed_slots,
                    "Automation schedule stall: no run or skip ever recorded within the tick window — the no-signal-at-all arm (fabro-79d8 watchdog, denkhaus/work#1949)"
                );
            }
        }
    }
    alerts
}

/// Total bound for ONE scheduler tick evaluation (denkhaus/work#1510,
/// the #1143 wedge class). Every incident of this class — fork.30
/// (work#1143), fork.32, fork.44 (work#1510) — had the same shape: an
/// await inside the tick body (a credential refresh, a provider probe,
/// a store read) parked forever on a half-open connection or a stuck
/// resource, the loop never reached its trailing select, and every
/// automation fire-drifted together while the HTTP API kept serving.
/// Bounding individual awaits raced the class (the bounded refresh of
/// work#1143 did not stop the fork.32 recurrence); the tick itself is
/// the boundary. A tick that exceeds the bound is dropped (its fires
/// move on with the schedule, exactly like any other skipped slot) and
/// the loop continues — the NEXT tick re-lists and re-arms, so an
/// unpause's notify deterministically reaches a live select within one
/// bound at the very latest. The bound comfortably exceeds the slowest
/// legitimate tick (30s probes per distinct closed provider, shared
/// across automations); anything slower is a hang, not a slow tick.
const AUTOMATION_SCHEDULER_TICK_TIMEOUT: Duration = Duration::from_mins(10);

/// Run one tick evaluation under [`AUTOMATION_SCHEDULER_TICK_TIMEOUT`].
/// Returns `false` when the tick was dropped at the bound — the caller
/// logs and loops on; the scheduler can no longer park forever.
async fn bounded_scheduler_tick<F>(tick: F) -> bool
where
    F: std::future::Future<Output = ()>,
{
    bounded_scheduler_tick_with_bound(tick, AUTOMATION_SCHEDULER_TICK_TIMEOUT).await
}

/// The bound with an explicit deadline, so the regression pin can drive
/// a hanging tick with a short bound instead of the production ten
/// minutes (the `refresh_token_bounded` precedent).
async fn bounded_scheduler_tick_with_bound<F>(tick: F, bound: Duration) -> bool
where
    F: std::future::Future<Output = ()>,
{
    timeout(bound, tick).await.is_ok()
}

/// One full scheduler pass: reload automations, run the breaker and
/// provider-window gates, drain and spawn due fires, then the lag
/// watchdog. Extracted from the loop so the loop can bound the WHOLE
/// evaluation (work#1510): an unbounded await anywhere in here must
/// cost one dropped tick, never the scheduler.
async fn scheduler_tick(
    state: &Arc<AppState>,
    planner: &mut AutomationSchedulePlanner,
    lag_watchdog: &mut AutomationLagWatchdog,
    health_watchdog: &mut super::automation_health::AutomationHealthWatchdog,
) {
    let automations = match state.automation_store().list().await {
        Ok(automations) => automations,
        Err(err) => {
            // The loop's own error back-off (the trailing select) owns the
            // retry cadence; a failed tick is simply dropped.
            error!(error = ?err, "Failed to load automations for scheduler");
            return;
        }
    };
    let now = Utc::now();
    // Circuit breaker first (fabro-3d97): a trigger that just tripped
    // must not fire on this very tick, so reload when anything paused.
    let automations =
        if super::automation_breaker::update_automation_breakers(state.as_ref(), &automations, now)
            .await
        {
            match state.automation_store().list().await {
                Ok(automations) => automations,
                Err(err) => {
                    error!(error = ?err, "Failed to reload automations after breaker pause");
                    Vec::new()
                }
            }
        } else {
            automations
        };
    // Fork seam (fabro-986b, user decision 2026-09-14): the
    // provider window gate probes the LLM BEFORE any scheduled
    // fire (one basic completion) — closed windows create no runs;
    // closed lines poll on the fixed 10-minute cadence and fire
    // on reopen. No prose-parsed backoff.
    // Fork state (fabro-986b, shared since fabro-b869 step 4):
    // the provider window gate lives on the AppState, so the
    // run-create path and the scheduler feed the same probes.
    // The tick locks the shared gate internally, in short sections,
    // so a provider probe never blocks a concurrent create.
    let tick =
        super::fork_line_recovery::provider_gate_tick(Arc::clone(state), &automations, now).await;
    // The gate lock is released above; the trigger read model is
    // written here, in order, so a clear can never overtake a hold
    // (fabro-b869 step 5b).
    for write in &tick.fact_writes {
        let Some(automation_id) = fabro_automation::AutomationId::new(&write.automation_id).ok()
        else {
            continue;
        };
        if let Err(err) = state
            .automation_store()
            .apply_schedule_provider_window(&automation_id, &write.trigger_id, write.facts.as_ref())
            .await
        {
            warn!(
                automation_id = %write.automation_id,
                error = ?err,
                "line gate: writing provider window facts failed"
            );
        }
    }
    let held = tick.held;
    // work#1435: snapshot the overlap state BEFORE draining due
    // triggers, so a due slot of a gear whose lap overruns it is
    // held over (coalesced) by the planner instead of being
    // silently eaten by the overlap guard after the cursor moved
    // on. The snapshot is pre-tick: a run that starts between this
    // read and the spawn is still caught by the in-fire guard.
    let active = active_automation_runs(state.as_ref(), &automations).await;
    let plan = planner.tick(&automations, &active, now);
    // work#2064: the durable overlap-held marker. Every boundary that
    // folded into a holdover this tick becomes one skip record naming
    // the holding lap — a held line is visible in the read model (skip
    // record + quiet_cause `held_by_lap`) instead of silent. The write
    // precedes the fires so the marker never trails the drain it names.
    record_overlap_holds(state.as_ref(), &plan.held, now).await;
    for due in plan.due {
        if due.catch_up {
            info!(
                automation_id = %due.automation.id,
                trigger_id = %due.trigger_id,
                missed_slot = %due.due_at,
                "Scheduled catch-up fire: the previous lap overran the slot (work#1435 holdover)"
            );
        }
        if held.contains(due.automation.id.as_str()) {
            // A withheld catch-up stays owed (work#1435): re-arm
            // it so the first tick after the window reopens fires
            // it once. Regular slots keep their own fabro-986b
            // semantics (the boundary is past; the schedule moves
            // on).
            if due.catch_up {
                planner.rearm_holdover(&due.automation.id, &due.trigger_id, due.due_at);
            }
            info!(
                automation_id = %due.automation.id,
                trigger_id = %due.trigger_id,
                "Scheduled fire held: provider window closed (fabro-986b gate)"
            );
            continue;
        }
        if !super::fork_line_recovery::cron_fire_allowed(state.as_ref(), &due.automation, now).await
        {
            if due.catch_up {
                planner.rearm_holdover(&due.automation.id, &due.trigger_id, due.due_at);
            }
            continue;
        }
        let state = Arc::clone(state);
        let span = info_span!(
            "automation_run",
            automation_id = %due.automation.id,
            trigger_id = %due.trigger_id,
        );
        let source = if due.catch_up {
            AutomationFireSource::CatchUp
        } else {
            AutomationFireSource::Scheduled
        };
        tokio::spawn(
            fire_scheduled_automation_run(
                state,
                due.automation,
                due.trigger_id,
                source,
                due.due_at,
            )
            .instrument(span),
        );
    }
    // fabro-79d8 watchdog: after firing, turn a silent schedule
    // stall into one WARN per episode (ingestible by log monitors).
    check_automation_lag(state, lag_watchdog, &automations, now).await;
    // denkhaus/work#1931: the declared health policy's alarm pass — a
    // trip emits one event plus one aggregated notification (the
    // breaker's precedent); no auto-repair, needs-user (ADR-0019).
    check_automation_health(state, health_watchdog, &automations, now).await;
}

pub(crate) fn spawn_automation_scheduler(state: Arc<AppState>) {
    tokio::spawn(async move {
        let mut planner = AutomationSchedulePlanner::default();
        let mut lag_watchdog = AutomationLagWatchdog::default();
        let mut health_watchdog = super::automation_health::AutomationHealthWatchdog::default();
        let shutdown = state.shutdown_token();

        loop {
            if state.is_shutting_down() {
                break;
            }

            // work#1510: the WHOLE tick sits under one bound. A tick that
            // hits the bound is dropped and logged — the loop continues,
            // re-lists, and re-arms (an unpause's notify reaches the
            // select within one bound at the latest). The scheduler can
            // no longer park on any single unbounded await inside the
            // evaluation.
            if !Box::pin(bounded_scheduler_tick(scheduler_tick(
                &state,
                &mut planner,
                &mut lag_watchdog,
                &mut health_watchdog,
            )))
            .await
            {
                error!(
                    tick_bound_secs = AUTOMATION_SCHEDULER_TICK_TIMEOUT.as_secs(),
                    "Automation scheduler tick timed out and was dropped; the loop continues \
                     (work#1510, the #1143 wedge class — this line is the wedge made visible)"
                );
            }

            let sleep_duration = planner.sleep_duration(Utc::now());
            tokio::select! {
                () = shutdown.cancelled() => break,
                () = state.automation_scheduler_notified() => {},
                () = sleep(sleep_duration) => {},
            }
        }
    });
}

/// Write the durable overlap-held marker (denkhaus/work#2064): one skip
/// record per boundary that folded into a holdover, reason
/// `overlap_held`, `held_by_run` naming the non-terminal lap holding the
/// line. The record refreshes at every folded boundary, so it never ages
/// out while the hold lasts; the next served slot overwrites it (the
/// worklist-empty arm) or a fire clears it — exactly the skip record's
/// existing lifecycle (work#1716). This is the settled work#1435
/// contract change: the FIRE count stays one coalesced catch-up; only
/// the recording is new.
async fn record_overlap_holds(state: &AppState, held: &[HeldScheduleBoundary], now: DateTime<Utc>) {
    for hold in held {
        let record = fabro_automation::ScheduleSkipState {
            at:          now,
            reason:      fabro_automation::ScheduleSkipReason::OverlapHeld,
            held_by_run: Some(hold.held_by.to_string()),
        };
        match state
            .automation_store()
            .apply_schedule_skip(&hold.automation_id, &hold.trigger_id, Some(&record))
            .await
        {
            Ok(()) => info!(
                automation_id = %hold.automation_id,
                trigger_id = %hold.trigger_id,
                held_by_run = %hold.held_by,
                missed_slot = %hold.due_at,
                "Schedule slot held by a non-terminal lap: overlap-held marker written (work#2064)"
            ),
            Err(err) => warn!(
                automation_id = %hold.automation_id,
                trigger_id = %hold.trigger_id,
                error = ?err,
                "Overlap-held marker write failed (work#2064)"
            ),
        }
    }
}

/// The overlap snapshot the scheduler's holdover accounting reads
/// (work#1435): automation id -> the newest non-terminal run, for the
/// automations whose effective scheduled overlap policy can suppress a
/// fire (`skip`, the fabro-09ea/fabro-fb16 default). An explicit `fire`
/// policy overlaps on purpose, so its slots never hold over. A store
/// error reads as idle: the authoritative fail-safe stays the overlap
/// guard inside `fire_scheduled_automation_run`, which records
/// `last_error` and skips.
async fn active_automation_runs(
    state: &AppState,
    automations: &[Automation],
) -> HashMap<AutomationId, RunId> {
    let mut active = HashMap::new();
    for automation in automations {
        if automation.effective_scheduled_overlap_policy()
            != fabro_automation::AutomationOverlapPolicy::Skip
        {
            continue;
        }
        match state
            .stores
            .run_summaries
            .active_run_for_automation(automation.id.as_str())
            .await
        {
            Ok(Some(run_id)) => {
                active.insert(automation.id.clone(), run_id);
            }
            Ok(None) => {}
            Err(err) => {
                warn!(
                    automation_id = %automation.id,
                    error = ?err,
                    "Automation overlap snapshot failed; holdover accounting treats the gear as idle",
                );
            }
        }
    }
    active
}

/// Fork visibility seam (fabro-986b): the recheck probes in
/// `fork_line_recovery` fire through this same serialized path.
pub(crate) async fn fire_scheduled_automation_run(
    state: Arc<AppState>,
    automation: Automation,
    trigger_id: AutomationTriggerId,
    source: AutomationFireSource,
    due_at: DateTime<Utc>,
) {
    let automation_id = automation.id.clone();
    // fabro-f1a9 binding gate: a fire against a missing or unconfigured
    // work project would burn a run that dies at the claim stage (the
    // overnight tracker-binding outage class). Refuse here — one line,
    // nothing starts. The in-run tracker guard stays the backstop for
    // manual/API fires and for a binding that dies between this check and
    // the run's first claim.
    if let Err(refusal) = super::fork_work_registry::binding_ready(
        state.stores.work.as_ref(),
        automation.work_project.as_deref(),
    )
    .await
    {
        // work#1949: a silent refusal is the no-signal shape. The
        // incident's merger read "ok" on every observable while its slots
        // died at this gate with a WARN nothing ingests. The gate joins
        // the other refusal arms (environment, materialization, create):
        // record `last_error` so the quiet-cause door's `last_error` arm
        // and the drift display see the line is loud, and the next
        // successful fire clears it.
        record_scheduler_error(
            state.as_ref(),
            &automation_id,
            &format!("Scheduled fire refused: work-project binding not ready ({refusal})"),
        )
        .await;
        warn!(
            automation_id = %automation_id,
            trigger_id = %trigger_id,
            work_project = automation.work_project.as_deref().unwrap_or("<unset>"),
            %refusal,
            "Scheduled fire refused: work-project binding is not ready (fabro-f1a9)"
        );
        return;
    }
    // fabro-09ea overlap guard: an effective `skip` policy suppresses the
    // fire while a previous run of THIS automation is still non-terminal —
    // running, queued, or blocked at a gate that may wait indefinitely
    // (ADR-0011). Since fabro-fb16 the untagged (`None`) policy resolves
    // to `Skip` (fabro_automation::Automation::effective_scheduled_overlap_policy),
    // so overlapping scheduled passes are impossible by default; only an
    // explicit API-set `Fire` keeps firing. This is the only scheduled fire
    // decision point — manual/API-triggered runs (handler create_run) are
    // unconditional by design and never consult the policy.
    // A skip is healthy behavior: INFO only, no last_error, no run; the
    // next tick retries.
    if automation.effective_scheduled_overlap_policy()
        == fabro_automation::AutomationOverlapPolicy::Skip
    {
        match state
            .stores
            .run_summaries
            .active_run_for_automation(automation_id.as_str())
            .await
        {
            Ok(Some(active_run_id)) => {
                info!(
                    automation_id = %automation_id,
                    trigger_id = %trigger_id,
                    active_run_id = %active_run_id,
                    "Scheduled fire skipped: overlapping run still non-terminal (on_overlap=skip)"
                );
                return;
            }
            Ok(None) => {}
            Err(err) => {
                // The overlap check failing must not silently turn into a
                // fire (fabro-fb16 audit: this is the fail-safe arm of the
                // Skip default — an undecidable overlap state skips):
                // record it like other scheduler errors and skip.
                record_scheduler_error(
                    state.as_ref(),
                    &automation_id,
                    "Overlap check failed (see logs)",
                )
                .await;
                error!(
                    automation_id = %automation_id,
                    error = ?err,
                    "Scheduled fire skipped: overlap check failed",
                );
                return;
            }
        }
    }
    // The declared fire condition (ADR-0052, denkhaus/work#1716): the
    // workflow definition says which worklists must all be empty for this
    // slot to be skipped. The scheduler reads it here and asks nothing
    // else — it knows no workflow by name. Any undecided read fires.
    if let super::schedule_when_empty::FireCondition::Skip =
        super::schedule_when_empty::fire_condition(state.as_ref(), &automation, &trigger_id).await
    {
        return;
    }
    let run_id = RunId::new();
    let environment_id = match handler::automations::resolve_automation_environment(
        state.as_ref(),
        automation.environment_id.as_deref(),
        StatusCode::CONFLICT,
    ) {
        Ok(environment_id) => environment_id,
        Err(err) => {
            record_scheduler_error(state.as_ref(), &automation_id, err.detail()).await;
            error!(
                due_at = %due_at,
                error = ?err,
                "Scheduled automation environment is not runnable",
            );
            return;
        }
    };
    let Some(target) = automation.git_target().cloned() else {
        record_scheduler_error(
            state.as_ref(),
            &automation_id,
            "Stored automation target is not Git-backed",
        )
        .await;
        error!(
            automation_id = %automation_id,
            "Stored automation target is not Git-backed",
        );
        return;
    };
    let materialized = match state
        .materialize_automation_run(AutomationRunMaterializeInput {
            automation_id: automation_id.clone(),
            target,
            workflow_source: automation.workflow_source,
            workflow: automation.workflow,
            run_id,
            temp_root: state.automation_temp_root(),
        })
        .await
    {
        Ok(materialized) => materialized,
        Err(err) => {
            let message = error_util::collect_chain(&err).join(": ");
            record_scheduler_error(state.as_ref(), &automation_id, &message).await;
            error!(
                due_at = %due_at,
                error = ?err,
                "Failed to materialize scheduled automation run",
            );
            return;
        }
    };

    let actor = Principal::System {
        system_kind: SystemActorKind::Engine,
    };
    let automation_ref = AutomationRef {
        id:              automation_id.to_string(),
        name:            Some(automation.name.clone()),
        trigger_id:      Some(trigger_id.to_string()),
        workflow_source: materialized.workflow_source.clone(),
    };
    // RunIntent admission produces a large future; box it to keep our
    // stack frame small (matches handler/automations.rs).
    let response = Box::pin(handler::runs::create_run_from_intent(
        Arc::clone(&state),
        handler::runs::CreateRunFromIntentRequest {
            intent:          materialized.into_run_intent(environment_id),
            explicit_run_id: Some(run_id),
            actor:           actor.clone(),
            headers:         HeaderMap::new(),
            automation:      Some(automation_ref),
        },
    ))
    .await;

    let status = response.status();
    if !status.is_success() {
        // #1234's equivalence invariant (gap 3): the manual replay —
        // `fabro create --workflow-repo <repo> --workflow-ref <ref>
        // --environment <id> ...` — and this scheduled fire compile
        // through the SAME create-from-intent admission over the SAME
        // collected version. The replay IS the reproduction of the
        // scheduler's intent: reproduce a 422 here by replaying the
        // automation's coordinate, never by guessing at internals.
        // Read the body ONCE (bounded) and surface it: the create
        // response curates the refusal detail (the diagnostics the
        // admission logged), and discarding it cost the 2026-11-09
        // outage diagnosis hours — status-only errors named nothing to
        // fix (denkhaus/work#1234).
        let body = to_bytes(response.into_body(), 16 * 1024)
            .await
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default();
        // fabro-1162 (denkhaus/work#1162): a provider-window refusal from
        // the create path's gate is a HELD fire, never a create failure.
        // The scheduler-side gate fails open for a fire whose provider set
        // is not stored yet (no terminal run with models, no recorded
        // admission set); the create path's admission is then the only
        // consumer that knows the providers, and its refusal records them
        // on the automation (fabro-0611) — so both gates hold off the
        // same stored set from the next tick. Surface the hold exactly
        // like the tick's holds: log only, `last_error` stays empty, and
        // 409 stays reserved for genuine create conflicts.
        if status == StatusCode::CONFLICT
            && super::fork_line_recovery::create_refusal_is_provider_window(body.as_bytes())
        {
            state
                .provider_gate
                .lock()
                .await
                .note_held(automation_id.as_str());
            info!(
                automation_id = %automation_id,
                trigger_id = %trigger_id,
                run_id = %run_id,
                due_at = %due_at,
                "Scheduled fire held: provider window closed (fabro-986b gate)"
            );
            return;
        }
        let detail = refusal_body_detail(&body);
        record_scheduler_error(
            state.as_ref(),
            &automation_id,
            &format!("Failed to create scheduled automation run ({status}): {detail}"),
        )
        .await;
        warn!(
            run_id = %run_id,
            due_at = %due_at,
            status = %status,
            body = %body,
            "Failed to create scheduled automation run",
        );
        return;
    }

    // Fire-path observability (denkhaus/work#1948): the run exists —
    // emit the one structured record naming caller, source, automation
    // and run BEFORE the start queueing, so a fire whose start later
    // fails still names its actor in one log query. The same facts land
    // on the run's stream as an `automation.fired` platform record
    // (denkhaus/work#2224), so the attribution survives log rotation.
    emit_and_record(state.as_ref(), &AutomationFireRecord {
        automation_id: &automation_id,
        trigger_id: &trigger_id,
        run_id: &run_id,
        source,
        due_at: Some(due_at),
        caller: &actor,
    })
    .await;

    if let Err(err) =
        handler::lifecycle::queue_run_start(state.as_ref(), run_id, false, actor).await
    {
        record_scheduler_error(state.as_ref(), &automation_id, err.detail()).await;
        warn!(
            run_id = %run_id,
            due_at = %due_at,
            status = %err.status(),
            code = err.code().unwrap_or(""),
            "Created scheduled automation run but failed to start it",
        );
        return;
    }

    if automation.last_error.is_some() {
        set_scheduler_error(state.as_ref(), &automation_id, None).await;
    }
}

/// A compact, bounded extraction of a create refusal's body for the
/// automation's `last_error` (denkhaus/work#1234): `title: detail` of the
/// first error when the standard error shape parses, else the raw text —
/// truncated so a pathological body cannot bloat the stored error.
fn refusal_body_detail(body: &str) -> String {
    const MAX_LEN: usize = 500;
    let compact = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|value| {
            let error = value.get("errors")?.get(0)?;
            let title = error
                .get("title")
                .and_then(|title| title.as_str())
                .unwrap_or_default();
            let detail = error
                .get("detail")
                .and_then(|detail| detail.as_str())
                .unwrap_or_default();
            Some(if detail.is_empty() {
                title.to_owned()
            } else {
                format!("{title}: {detail}")
            })
        });
    let text = compact.unwrap_or_else(|| body.trim().to_owned());
    if text.len() <= MAX_LEN {
        return text;
    }
    let mut end = MAX_LEN;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

async fn record_scheduler_error(state: &AppState, id: &AutomationId, message: &str) {
    set_scheduler_error(state, id, Some(message)).await;
}

async fn set_scheduler_error(state: &AppState, id: &AutomationId, message: Option<&str>) {
    if let Err(err) = state.automation_store().set_last_error(id, message).await {
        error!(
            automation_id = %id,
            error = ?err,
            "Failed to persist automation scheduler status",
        );
    }
}

/// Drive one tick of the scheduler from a test. Boxed so the calling test
/// future stays small (clippy `large_futures`).
#[cfg(test)]
pub(crate) fn run_due_schedules_once<'a>(
    state: Arc<AppState>,
    planner: &'a mut AutomationSchedulePlanner,
    now: DateTime<Utc>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
    Box::pin(async move {
        tests::seed_work_project(state.as_ref()).await;
        let automations = state
            .automation_store()
            .list()
            .await
            .expect("test automations should load");
        // Mirror the production loop: the breaker runs before due triggers
        // fire, with a reload when anything paused (fabro-3d97). The
        // provider window gate (fabro-986b) runs in the production loop
        // only — its probe would hit the network; the gate's decision
        // logic is unit-tested in fork_line_recovery. The overlap snapshot
        // (work#1435) runs in BOTH paths so the holdover accounting
        // cannot drift between the loop and this harness.
        let automations = if super::automation_breaker::update_automation_breakers(
            state.as_ref(),
            &automations,
            now,
        )
        .await
        {
            state
                .automation_store()
                .list()
                .await
                .expect("test automations should reload after breaker pause")
        } else {
            automations
        };
        let active = active_automation_runs(state.as_ref(), &automations).await;
        let plan = planner.tick(&automations, &active, now);
        // Mirror the production loop (work#2064): the folded boundaries
        // become the durable overlap-held marker here too, so the
        // harness and the loop cannot drift on the write.
        record_overlap_holds(state.as_ref(), &plan.held, now).await;
        for trigger in plan.due {
            let source = if trigger.catch_up {
                AutomationFireSource::CatchUp
            } else {
                AutomationFireSource::Scheduled
            };
            Box::pin(fire_scheduled_automation_run(
                Arc::clone(&state),
                trigger.automation,
                trigger.trigger_id,
                source,
                trigger.due_at,
            ))
            .await;
        }
    })
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "scheduler tests stage checkout fixtures with sync std::fs writes"
)]
pub(crate) mod tests {
    use fabro_automation::{
        AutomationDraft, AutomationGitWorkflowSource, AutomationReplace, AutomationTrigger,
        ScheduleTrigger,
    };
    use fabro_static::EnvVars;
    use fabro_types::{GitRunTarget, ResolvedAutomationGitWorkflowSource, RunStatus, RunTarget};

    use super::super::automation_breaker;
    use super::*;
    use crate::server::fork_line_recovery;
    use crate::test_support::{TestAppStateBuilder, TestAutomationRunMaterializer};

    fn dt(value: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(value)
            .expect("test datetime should parse")
            .with_timezone(&Utc)
    }

    fn git_target() -> GitRunTarget {
        GitRunTarget {
            repo:   "fabro-sh/fabro".to_string(),
            branch: "main".to_string(),
            tag:    None,
            sha:    None,
        }
    }

    fn target() -> RunTarget {
        RunTarget::Git(git_target())
    }

    fn schedule_trigger(id: &str, expression: &str, enabled: bool) -> AutomationTrigger {
        AutomationTrigger::Schedule(ScheduleTrigger {
            id: AutomationTriggerId::new(id).expect("test trigger id should be valid"),
            enabled,
            expression: expression.to_string(),
            breaker_threshold: None,
            breaker: None,
            provider_window: None,
            skip: None,
            quiet_cause: None,
            health_policy: None,
            enabled_at: None,
            health: None,
        })
    }

    /// fabro-f1a9: a scheduled fire consults the work-project binding first,
    /// so a test world that expects runs registers its project and binds its
    /// automations to it. Refusal cases live in `fork_work_registry_tests`.
    pub(crate) async fn seed_work_project(state: &AppState) {
        state
            .stores
            .work
            .upsert_project(&fabro_work::WorkProject {
                project_id:               "fabro".to_owned(),
                display_name:             "Fabro".to_owned(),
                tracker_provider:         "github".to_owned(),
                tracker_repo:             "denkhaus/work".to_owned(),
                target_repo:              Some("fabro-sh/fabro".to_owned()),
                project_label:            "project:fabro".to_owned(),
                lane_labels:              std::collections::BTreeMap::new(),
                claim_label_prefix:       "fabro:run:".to_owned(),
                claim_comment_enabled:    false,
                backpressure_open_pr_cap: 0,
            })
            .await
            .expect("test work project upserts");
    }

    fn automation(id: &str, name: &str, triggers: Vec<AutomationTrigger>) -> Automation {
        Automation {
            on_overlap: None,
            id: AutomationId::new(id).expect("test automation id should be valid"),
            revision: AutomationRevision::from_bytes(format!("{id}:{name}").as_bytes()),
            name: name.to_string(),
            description: None,
            environment_id: Some("default".to_string()),
            last_error: None,
            model_providers: None,
            target: target(),
            workflow_source: None,
            workflow: "workflow.fabro".to_string(),
            work_project: Some("fabro".to_owned()),
            triggers,
        }
    }

    async fn create_automation(
        state: &AppState,
        id: &str,
        name: &str,
        triggers: Vec<AutomationTrigger>,
    ) -> Automation {
        create_automation_with_source(state, id, name, None, triggers).await
    }

    async fn create_automation_with_source(
        state: &AppState,
        id: &str,
        name: &str,
        workflow_source: Option<AutomationGitWorkflowSource>,
        triggers: Vec<AutomationTrigger>,
    ) -> Automation {
        create_automation_full(state, id, name, workflow_source, None, triggers).await
    }

    async fn create_automation_full(
        state: &AppState,
        id: &str,
        name: &str,
        workflow_source: Option<AutomationGitWorkflowSource>,
        on_overlap: Option<fabro_automation::AutomationOverlapPolicy>,
        triggers: Vec<AutomationTrigger>,
    ) -> Automation {
        seed_work_project(state).await;
        state
            .automation_store()
            .create(AutomationDraft {
                work_project: Some("fabro".to_owned()),
                on_overlap,
                id: AutomationId::new(id).expect("test automation id should be valid"),
                name: name.to_string(),
                description: None,
                environment_id: Some("default".to_string()),
                target: target(),
                workflow_source,
                workflow: "workflow.fabro".to_string(),
                triggers,
            })
            .await
            .expect("test automation should be created")
    }

    pub(crate) fn succeeding_materializer() -> TestAutomationRunMaterializer {
        let mut exact_target = git_target();
        exact_target.sha = Some("0123456789abcdef0123456789abcdef01234567".to_string());
        TestAutomationRunMaterializer::succeed(exact_target)
    }

    fn test_state_with_materializer(materializer: TestAutomationRunMaterializer) -> Arc<AppState> {
        TestAppStateBuilder::new()
            .env_lookup(|_| None)
            .vault_entries([(EnvVars::OPENAI_API_KEY, "test-openai-api-key")])
            .automation_materializer(materializer)
            .build()
    }

    async fn stored_runs(state: &AppState) -> Vec<fabro_types::Run> {
        state
            .stores
            .run_summaries
            .list_all(Utc::now())
            .await
            .expect("stored runs should list")
    }

    /// Stored runs oldest-first, so index `minute - 1` is the newest fire.
    pub(crate) async fn stored_runs_chronological(state: &AppState) -> Vec<fabro_types::Run> {
        let mut runs = stored_runs(state).await;
        runs.sort_by_key(|run| run.timestamps.created_at);
        runs
    }

    pub(crate) fn prime_time() -> DateTime<Utc> {
        dt("2026-05-29T00:00:30Z")
    }

    fn first_due_time() -> DateTime<Utc> {
        dt("2026-05-29T00:01:00Z")
    }

    fn second_due_time() -> DateTime<Utc> {
        dt("2026-05-29T00:02:00Z")
    }

    /// denkhaus/work#1716 (the work#1436 regression): the engine knows no
    /// workflow by name. A scheduled fire creates a run whatever the
    /// workflow is called and whatever the server-side queues hold — a
    /// project decides in its own workflow definition whether a lap is
    /// idle, the scheduler never does. The fixture is the shape the
    /// retired admission gate skipped: the workflow named `merger`, an
    /// empty store, and no session pull request waiting.
    #[tokio::test]
    async fn a_scheduled_fire_creates_a_run_whatever_the_workflow_name_and_worklist() {
        let materializer = succeeding_materializer();
        // The GitHub integration is configured but resolves no
        // credentials: the shape in which the retired gate answered
        // "positively empty" instead of failing open.
        let mut settings = crate::test_support::default_test_server_settings();
        settings.server.integrations.github.strategy =
            fabro_types::settings::server::GithubIntegrationStrategy::App;
        settings.server.integrations.github.app_id = None;
        let state = TestAppStateBuilder::new()
            .runtime_settings(settings, fabro_config::RunLayer::default())
            .env_lookup(|_| None)
            .vault_entries([(EnvVars::OPENAI_API_KEY, "test-openai-api-key")])
            .automation_materializer(materializer.clone())
            .build();
        seed_work_project(state.as_ref()).await;
        state
            .automation_store()
            .create(AutomationDraft {
                work_project:    Some("fabro".to_owned()),
                on_overlap:      None,
                id:              AutomationId::new("named-workflow")
                    .expect("test automation id should be valid"),
                name:            "named workflow".to_string(),
                description:     None,
                environment_id:  Some("default".to_string()),
                target:          target(),
                workflow_source: None,
                workflow:        "merger".to_string(),
                triggers:        vec![schedule_trigger("schedule", "* * * * *", true)],
            })
            .await
            .expect("test automation should be created");

        // Two ticks, the planner contract: the first arms the cursor at
        // the next boundary, the second fires it.
        let mut planner = AutomationSchedulePlanner::default();
        run_due_schedules_once(state.clone(), &mut planner, prime_time()).await;
        run_due_schedules_once(state.clone(), &mut planner, first_due_time()).await;
        // The tick spawns the fire; wait for its outcome with a bound.
        {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while materializer.captured_inputs().is_empty() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the spawned fire did not settle within the bound"
                );
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }

        assert_eq!(
            materializer.captured_inputs().len(),
            1,
            "the fire reaches the materializer whatever the workflow is called"
        );
        assert_eq!(
            materializer.captured_inputs().len(),
            1,
            "the fire reaches the materializer whatever the workflow is called"
        );
        assert_eq!(
            stored_runs(state.as_ref()).await.len(),
            1,
            "the empty queues hold nobody back — one run exists behind the fire"
        );
    }

    /// A full-replace request carrying the automation's current definition
    /// — the shape the CLI's `automations pause`/`unpause` verbs build from
    /// a fresh GET before their PUT.
    fn replace_request_from(current: &Automation) -> AutomationReplace {
        AutomationReplace {
            name:            current.name.clone(),
            description:     current.description.clone(),
            environment_id:  current.environment_id.clone(),
            target:          current.target.clone(),
            workflow:        current.workflow.clone(),
            workflow_source: current.workflow_source.clone(),
            on_overlap:      current.on_overlap,
            work_project:    current.work_project.clone(),
            triggers:        current.triggers.clone(),
        }
    }

    /// The pause/arm cycle as production performs it (denkhaus/work#1949):
    /// one full replace per step — the CLI round-trips the whole definition
    /// through PUT, so the pause flips every schedule trigger's `enabled`
    /// and the arm flips it back. Returns the replaced automation: arming
    /// restores the pre-pause content, so the content-hash revision returns
    /// to its pre-pause value (the caller pins that).
    async fn pause_or_arm_through_the_store(
        state: &AppState,
        id: &str,
        enabled: bool,
    ) -> Automation {
        let store = state.automation_store();
        let automation_id = AutomationId::new(id).expect("test automation id should be valid");
        let current = store
            .get(&automation_id)
            .await
            .expect("the automation reads")
            .expect("the automation exists");
        let mut request = replace_request_from(&current);
        for trigger in &mut request.triggers {
            if let AutomationTrigger::Schedule(schedule) = trigger {
                schedule.enabled = enabled;
            }
        }
        store
            .replace(&automation_id, &current.revision, request)
            .await
            .expect("the replace lands")
    }

    /// denkhaus/work#1949 demand 1: the pause/arm replace cycle must leave
    /// every schedule trigger firing. Variant A — the scheduler observes
    /// the pause: a tick while disabled drops the cursor, and the arm
    /// re-arms fresh at the first boundary after enablement (work#1411's
    /// contract). The lab reproduces the deploy-window timeline: pause,
    /// one tick, arm, then the next slot must fire.
    #[tokio::test]
    async fn pause_and_arm_through_the_store_leave_the_schedule_firing_seen_paused() {
        let materializer = succeeding_materializer();
        let state = TestAppStateBuilder::new()
            .env_lookup(|_| None)
            .vault_entries([(EnvVars::OPENAI_API_KEY, "test-openai-api-key")])
            .automation_materializer(materializer.clone())
            .build();
        seed_work_project(state.as_ref()).await;
        state
            .automation_store()
            .create(AutomationDraft {
                work_project:    Some("fabro".to_owned()),
                on_overlap:      None,
                id:              AutomationId::new("merger")
                    .expect("test automation id should be valid"),
                name:            "merger".to_string(),
                description:     None,
                environment_id:  Some("default".to_string()),
                target:          target(),
                workflow_source: None,
                workflow:        "workflow.fabro".to_string(),
                triggers:        vec![schedule_trigger("schedule", "* * * * *", true)],
            })
            .await
            .expect("test automation should be created");

        let mut planner = AutomationSchedulePlanner::default();
        // Arm the cursor at 00:01, then run the deploy-window cycle.
        run_due_schedules_once(state.clone(), &mut planner, prime_time()).await;
        let pre_pause_revision = state
            .automation_store()
            .get(&AutomationId::new("merger").expect("test automation id should be valid"))
            .await
            .expect("the automation reads")
            .expect("the automation exists")
            .revision;
        pause_or_arm_through_the_store(state.as_ref(), "merger", false).await;
        run_due_schedules_once(state.clone(), &mut planner, dt("2026-05-29T00:00:40Z")).await;
        let armed = pause_or_arm_through_the_store(state.as_ref(), "merger", true).await;
        assert_eq!(
            armed.revision, pre_pause_revision,
            "arming restores the pre-pause content, so the content-hash revision returns to it"
        );
        run_due_schedules_once(state.clone(), &mut planner, dt("2026-05-29T00:00:50Z")).await;
        run_due_schedules_once(state.clone(), &mut planner, first_due_time()).await;

        // The harness awaits the fire inline; the run store settles it.
        {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while stored_runs(state.as_ref()).await.is_empty() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the post-arm boundary did not fire within the bound"
                );
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }
        assert_eq!(
            stored_runs(state.as_ref()).await.len(),
            1,
            "the first boundary after the arm fired — the cycle left the trigger firing"
        );
    }

    /// Variant B — the scheduler never observes the pause: pause and arm
    /// land between two ticks, and the arm's replace restores the SAME
    /// content-hash revision the surviving cursor carries. Reconcile then
    /// matches on revision AND expression and preserves the armed
    /// boundary — the slot still fires.
    #[tokio::test]
    async fn pause_and_arm_between_ticks_leave_the_armed_boundary_firing() {
        let materializer = succeeding_materializer();
        let state = TestAppStateBuilder::new()
            .env_lookup(|_| None)
            .vault_entries([(EnvVars::OPENAI_API_KEY, "test-openai-api-key")])
            .automation_materializer(materializer.clone())
            .build();
        seed_work_project(state.as_ref()).await;
        state
            .automation_store()
            .create(AutomationDraft {
                work_project:    Some("fabro".to_owned()),
                on_overlap:      None,
                id:              AutomationId::new("merger")
                    .expect("test automation id should be valid"),
                name:            "merger".to_string(),
                description:     None,
                environment_id:  Some("default".to_string()),
                target:          target(),
                workflow_source: None,
                workflow:        "workflow.fabro".to_string(),
                triggers:        vec![schedule_trigger("schedule", "* * * * *", true)],
            })
            .await
            .expect("test automation should be created");

        let mut planner = AutomationSchedulePlanner::default();
        run_due_schedules_once(state.clone(), &mut planner, prime_time()).await;
        // Both replaces land inside one tick's shadow; no tick sees the
        // disabled state, and the arm returns the pre-pause revision.
        let pre_pause_revision = state
            .automation_store()
            .get(&AutomationId::new("merger").expect("test automation id should be valid"))
            .await
            .expect("the automation reads")
            .expect("the automation exists")
            .revision;
        pause_or_arm_through_the_store(state.as_ref(), "merger", false).await;
        let armed = pause_or_arm_through_the_store(state.as_ref(), "merger", true).await;
        assert_eq!(
            armed.revision, pre_pause_revision,
            "arming restores the pre-pause content, so the content-hash revision returns to it"
        );
        run_due_schedules_once(state.clone(), &mut planner, dt("2026-05-29T00:00:45Z")).await;
        run_due_schedules_once(state.clone(), &mut planner, first_due_time()).await;

        {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while stored_runs(state.as_ref()).await.is_empty() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the armed boundary did not fire within the bound"
                );
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }
        assert_eq!(
            stored_runs(state.as_ref()).await.len(),
            1,
            "the boundary the pre-pause cursor armed still fired — the same-revision arm kept the registration"
        );
    }

    /// work#1949: a binding refusal is loud. The gate used to WARN only —
    /// the incident's merger read "ok" while every slot died at the
    /// work-project gate with no run, no skip and no error. The refusal
    /// now records `last_error` like the other refusal arms, so the
    /// quiet-cause door classifies the line as `last_error` instead of
    /// healthy.
    #[tokio::test]
    async fn a_binding_refusal_records_last_error_instead_of_staying_silent() {
        let materializer = succeeding_materializer();
        let state = TestAppStateBuilder::new()
            .env_lookup(|_| None)
            .vault_entries([(EnvVars::OPENAI_API_KEY, "test-openai-api-key")])
            .automation_materializer(materializer.clone())
            .build();
        seed_work_project(state.as_ref()).await;
        let automation_id =
            AutomationId::new("unbound-gear").expect("test automation id should be valid");
        state
            .automation_store()
            .create(AutomationDraft {
                work_project:    Some("fabro".to_owned()),
                on_overlap:      None,
                id:              automation_id.clone(),
                name:            "unbound gear".to_string(),
                description:     None,
                environment_id:  Some("default".to_string()),
                target:          target(),
                workflow_source: None,
                workflow:        "workflow.fabro".to_string(),
                triggers:        vec![schedule_trigger("schedule", "* * * * *", true)],
            })
            .await
            .expect("test automation should be created");
        // Rebind to a project nobody registered: the store accepts the
        // write (the handler's registry door is the caller's), so the
        // next fire reaches the binding gate and is refused there.
        let current = state
            .automation_store()
            .get(&automation_id)
            .await
            .expect("the automation reads")
            .expect("the automation exists");
        let mut request = replace_request_from(&current);
        request.work_project = Some("absent".to_owned());
        state
            .automation_store()
            .replace(&automation_id, &current.revision, request)
            .await
            .expect("the rebind lands");

        let reloaded = state
            .automation_store()
            .get(&automation_id)
            .await
            .expect("the automation reads")
            .expect("the automation exists");
        let trigger_id = reloaded
            .enabled_schedule_triggers()
            .next()
            .expect("the schedule trigger exists")
            .id
            .clone();
        fire_scheduled_automation_run(
            state.clone(),
            reloaded,
            trigger_id,
            AutomationFireSource::Scheduled,
            first_due_time(),
        )
        .await;

        let after = state
            .automation_store()
            .get(&automation_id)
            .await
            .expect("the automation reads")
            .expect("the automation exists");
        assert!(
            after
                .last_error
                .as_deref()
                .is_some_and(|error| error.contains("work-project binding not ready")),
            "the refusal records last_error, got {:?}",
            after.last_error
        );
        assert!(
            materializer.captured_inputs().is_empty(),
            "the refused fire never reaches the materializer"
        );
        assert!(
            stored_runs(state.as_ref()).await.is_empty(),
            "the refused fire creates no run"
        );
    }

    /// The no-signal-at-all arm (denkhaus/work#1949): an enabled schedule
    /// that never recorded a run or a skip still alerts — the merger's
    /// shape, where every observable said healthy while no slot produced
    /// anything. One alert per episode; a signal or a known cause re-arms.
    #[test]
    fn a_never_fired_line_alerts_the_no_signal_arm() {
        let never = automation("never", "Never", vec![schedule_trigger(
            "schedule",
            "*/15 * * * *",
            true,
        )]);
        let mut watchdog = AutomationLagWatchdog::default();
        let now = dt("2026-05-29T00:30:00Z");
        let facts = HashMap::from([("never".to_string(), QuietCauseFacts {
            now,
            last_success: None,
            newest_attempt: None,
        })]);

        let alerts = watchdog.check(std::slice::from_ref(&never), &HashMap::new(), &facts);
        assert_eq!(alerts.len(), 1, "the anchorless quiet alerts");
        assert_eq!(alerts[0].newest_run_at, None, "no anchor exists to report");
        assert!(
            alerts[0].missed_slots >= 1,
            "the quiet window holds at least one unserved boundary"
        );

        // One alert per episode: the same quiet does not re-alert.
        let again = watchdog.check(std::slice::from_ref(&never), &HashMap::new(), &facts);
        assert!(again.is_empty(), "the episode latch holds");
    }

    /// The declared fire condition (ADR-0052, denkhaus/work#1716): the
    /// WORKFLOW DEFINITION says which worklists must all be empty for a
    /// scheduled fire to be skipped. The engine knows no workflow by name
    /// — `sweeper` is a name no engine table ever held.
    mod declared_fire_condition {
        use fabro_automation::{ScheduleSkipReason, ScheduleSkipState, ScheduleTrigger};
        use fabro_types::ObservationCategory;

        use super::*;
        use crate::automation_materializer::TestAutomationWorkflowDefinitionReader;

        fn definition(condition: &str) -> TestAutomationWorkflowDefinitionReader {
            TestAutomationWorkflowDefinitionReader::succeed(format!(
                "_version = 1\n\n[[schedule.when_empty]]\n{condition}"
            ))
        }

        const RUN_QUEUE: &str =
            "kind = \"run_queue\"\nfield = \"closable\"\nrequires = \"merge=enabled\"\n";
        const OBSERVATION_FEED: &str = "kind = \"observation_feed\"\ncategory = \"painpoint\"\n";

        struct World {
            state:        Arc<AppState>,
            planner:      AutomationSchedulePlanner,
            materializer: TestAutomationRunMaterializer,
        }

        /// A world with no forge: the store-backed conditions and the
        /// definition read are all a fire needs.
        async fn world(reader: TestAutomationWorkflowDefinitionReader) -> World {
            let materializer = succeeding_materializer();
            let state = TestAppStateBuilder::new()
                .env_lookup(|_| None)
                .vault_entries([(EnvVars::OPENAI_API_KEY, "test-openai-api-key")])
                .automation_materializer(materializer.clone())
                .automation_definition_reader(reader)
                .build();
            seed_work_project(state.as_ref()).await;
            state
                .automation_store()
                .create(AutomationDraft {
                    work_project:    Some("fabro".to_owned()),
                    on_overlap:      None,
                    id:              AutomationId::new("sweeper")
                        .expect("test automation id should be valid"),
                    name:            "sweeper".to_string(),
                    description:     None,
                    environment_id:  Some("default".to_string()),
                    target:          target(),
                    workflow_source: None,
                    workflow:        "sweeper".to_string(),
                    triggers:        vec![schedule_trigger("schedule", "* * * * *", true)],
                })
                .await
                .expect("test automation should be created");
            World {
                state,
                planner: AutomationSchedulePlanner::default(),
                materializer,
            }
        }

        /// Two ticks: the first arms the cursor, the second fires it.
        async fn run_one_slot(world: &mut World) {
            run_due_schedules_once(Arc::clone(&world.state), &mut world.planner, prime_time())
                .await;
            run_due_schedules_once(
                Arc::clone(&world.state),
                &mut world.planner,
                first_due_time(),
            )
            .await;
        }

        async fn skip_record(world: &World) -> Option<ScheduleSkipState> {
            let automation = world
                .state
                .automation_store()
                .list()
                .await
                .expect("automations list")
                .into_iter()
                .find(|automation| automation.id.as_str() == "sweeper")
                .expect("the sweeper automation exists");
            let Some(fabro_automation::AutomationTrigger::Schedule(ScheduleTrigger {
                skip, ..
            })) = automation.triggers.first()
            else {
                panic!("the sweeper automation carries a schedule trigger");
            };
            skip.clone()
        }

        /// The tick SPAWNS the fire; wait for its observable outcome with
        /// a bound instead of racing it.
        async fn eventually<F, Fut>(mut predicate: F)
        where
            F: FnMut() -> Fut,
            Fut: std::future::Future<Output = bool>,
        {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !predicate().await {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the spawned fire did not settle within the bound"
                );
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }

        async fn wait_for_the_fire(world: &World, runs: usize) {
            eventually(|| async { stored_runs(world.state.as_ref()).await.len() >= runs }).await;
        }

        async fn wait_for_the_skip(world: &World) -> ScheduleSkipState {
            eventually(|| async { skip_record(world).await.is_some() }).await;
            skip_record(world).await.expect("the skip is recorded")
        }

        fn assert_no_fire(world: &World) {
            assert!(
                world.materializer.captured_inputs().is_empty(),
                "the fire must not reach the materializer"
            );
        }

        #[tokio::test]
        async fn a_scheduled_fire_is_skipped_when_every_declared_worklist_is_empty() {
            let mut world = world(definition(RUN_QUEUE)).await;

            run_one_slot(&mut world).await;

            let record = wait_for_the_skip(&world).await;
            assert_eq!(record.reason, ScheduleSkipReason::WorklistEmpty);
            assert!(
                record.at <= chrono::Utc::now(),
                "the record carries the wall clock of the skip"
            );
            assert_no_fire(&world);
            assert!(
                stored_runs(world.state.as_ref()).await.is_empty(),
                "no run may exist behind the skipped fire"
            );
        }

        #[tokio::test]
        async fn a_scheduled_fire_proceeds_when_a_declared_worklist_holds_work() {
            use fabro_store::platform_records::{ObservationRecordedRecord, PlatformRecord};

            let mut world = world(definition(OBSERVATION_FEED)).await;
            // One untriaged painpoint: the declared feed holds work.
            world
                .state
                .stores
                .run_summaries
                .platform_records()
                .append(
                    &fabro_types::RunId::new(),
                    &PlatformRecord::ObservationRecorded(ObservationRecordedRecord {
                        category:  ObservationCategory::Painpoint,
                        text:      "the door refused a healthy run".to_owned(),
                        execution: 1,
                        firing:    1,
                    }),
                    None,
                )
                .await
                .expect("observation seed");

            run_one_slot(&mut world).await;
            wait_for_the_fire(&world, 1).await;

            assert_eq!(
                world.materializer.captured_inputs().len(),
                1,
                "an untriaged painpoint is work — the fire proceeds"
            );
            assert_eq!(stored_runs(world.state.as_ref()).await.len(), 1);
            assert!(
                skip_record(&world).await.is_none(),
                "a fire clears the skip record"
            );
        }

        /// Fail-open: a definition the scheduler cannot read never
        /// silences a gear.
        #[tokio::test]
        async fn a_scheduled_fire_proceeds_when_the_definition_cannot_be_read() {
            let mut world =
                world(TestAutomationWorkflowDefinitionReader::fail_invalid_target()).await;

            run_one_slot(&mut world).await;
            wait_for_the_fire(&world, 1).await;

            assert_eq!(
                world.materializer.captured_inputs().len(),
                1,
                "an unreadable declaration fires"
            );
            assert!(skip_record(&world).await.is_none());
        }

        #[tokio::test]
        async fn a_workflow_that_declares_no_condition_fires_at_every_slot() {
            let mut world = world(TestAutomationWorkflowDefinitionReader::succeed(
                "_version = 1\n",
            ))
            .await;

            run_one_slot(&mut world).await;
            wait_for_the_fire(&world, 1).await;

            assert_eq!(world.materializer.captured_inputs().len(), 1);
        }
    }

    /// ADR-0052: an idle schedule is not a stalled one. The skip record
    /// of an enabled trigger counts as activity; an older record than the
    /// newest run changes nothing; a disabled trigger's record counts not.
    #[test]
    fn a_skip_record_counts_as_activity_for_the_lag_watchdog() {
        use fabro_automation::{ScheduleSkipReason, ScheduleSkipState};

        let ran_at = dt("2026-05-29T00:01:00Z");
        let skipped_at = dt("2026-05-29T00:31:00Z");
        let mut idle = automation("idle", "Idle", vec![schedule_trigger(
            "schedule",
            "* * * * *",
            true,
        )]);
        let AutomationTrigger::Schedule(trigger) = &mut idle.triggers[0] else {
            panic!("a schedule trigger");
        };
        trigger.skip = Some(ScheduleSkipState {
            at:          skipped_at,
            reason:      ScheduleSkipReason::WorklistEmpty,
            held_by_run: None,
        });

        let newest = newest_activity_at(
            std::slice::from_ref(&idle),
            HashMap::from([("idle".to_string(), ran_at)]),
        );
        assert_eq!(
            newest.get("idle"),
            Some(&skipped_at),
            "the skip is the newest activity"
        );

        // End to end: a fresh record is no stall; a record nobody
        // refreshed for more than two slots is.
        let mut watchdog = AutomationLagWatchdog::default();
        let fresh = newest_activity_at(
            std::slice::from_ref(&idle),
            HashMap::from([("idle".to_string(), ran_at)]),
        );
        let facts_at = |now| {
            HashMap::from([("idle".to_string(), QuietCauseFacts {
                now,
                last_success: None,
                newest_attempt: Some(ran_at),
            })])
        };
        assert!(
            watchdog
                .check(
                    std::slice::from_ref(&idle),
                    &fresh,
                    &facts_at(skipped_at + chrono::Duration::minutes(1))
                )
                .is_empty(),
            "a freshly refreshed skip record is not a stall"
        );
        let stale = watchdog.check(
            std::slice::from_ref(&idle),
            &fresh,
            &facts_at(skipped_at + chrono::Duration::minutes(10)),
        );
        assert!(
            !stale.is_empty(),
            "a skip record nobody refreshed for ten slots is a stall again"
        );

        // A record older than the newest run does not move the marker back.
        let mut late_run = idle.clone();
        let AutomationTrigger::Schedule(trigger) = &mut late_run.triggers[0] else {
            panic!("a schedule trigger");
        };
        trigger.skip.as_mut().expect("the record").at = dt("2026-05-29T00:00:30Z");
        let newest = newest_activity_at(
            std::slice::from_ref(&late_run),
            HashMap::from([("idle".to_string(), ran_at)]),
        );
        assert_eq!(
            newest.get("idle"),
            Some(&ran_at),
            "the run stays the newest activity"
        );
    }

    #[test]
    fn new_cursor_starts_at_next_future_occurrence_without_backfill() {
        let now = dt("2026-05-29T00:00:30Z");
        let automation = automation("nightly", "Nightly", vec![schedule_trigger(
            "schedule",
            "* * * * *",
            true,
        )]);
        let mut planner = AutomationSchedulePlanner::default();

        planner.reconcile(&[automation], now);

        assert_eq!(planner.cursors.len(), 1);
        let cursor = planner.cursors.values().next().unwrap();
        assert_eq!(cursor.next_due_at, dt("2026-05-29T00:01:00Z"));
    }

    #[test]
    fn due_cursor_is_returned_once_and_advanced_beyond_now() {
        let automation = automation("nightly", "Nightly", vec![schedule_trigger(
            "schedule",
            "* * * * *",
            true,
        )]);
        let mut planner = AutomationSchedulePlanner::default();
        planner.reconcile(std::slice::from_ref(&automation), prime_time());

        let due = planner.take_due(
            std::slice::from_ref(&automation),
            &HashMap::new(),
            &HashSet::new(),
            first_due_time(),
            &mut Vec::new(),
        );
        let second_due = planner.take_due(
            std::slice::from_ref(&automation),
            &HashMap::new(),
            &HashSet::new(),
            first_due_time(),
            &mut Vec::new(),
        );

        assert_eq!(due.len(), 1);
        assert_eq!(due[0].trigger_id.as_str(), "schedule");
        assert_eq!(due[0].due_at, first_due_time());
        assert!(second_due.is_empty());
        let cursor = planner.cursors.values().next().unwrap();
        assert_eq!(cursor.next_due_at, second_due_time());
    }

    #[test]
    fn disabled_schedule_trigger_removes_cursor() {
        let mut automation = automation("nightly", "Nightly", vec![schedule_trigger(
            "schedule",
            "* * * * *",
            true,
        )]);
        let mut planner = AutomationSchedulePlanner::default();
        planner.reconcile(std::slice::from_ref(&automation), prime_time());
        assert_eq!(planner.cursors.len(), 1);

        automation.triggers = vec![schedule_trigger("schedule", "* * * * *", false)];
        planner.reconcile(std::slice::from_ref(&automation), first_due_time());
        assert!(planner.cursors.is_empty());
    }

    /// denkhaus/work#1411: production unpauses missed the first
    /// post-unpause slot. The planner contract the loop relies on: pause
    /// drops the cursor, and the unpause re-arm lands on the FIRST cron
    /// boundary after the unpause — no slot between unpause and the next
    /// boundary may be silently skipped.
    #[test]
    fn unpause_rearms_the_cursor_at_the_first_boundary_after_enablement() {
        let mut automation = automation("nightly", "Nightly", vec![schedule_trigger(
            "schedule",
            "* * * * *",
            true,
        )]);
        let mut planner = AutomationSchedulePlanner::default();
        planner.reconcile(std::slice::from_ref(&automation), prime_time());

        // Pause (a schedule replace with enabled = false): the next tick
        // drops the cursor, exactly as `disabled_schedule_trigger_removes_
        // cursor` pins. Ticks keep running while paused (the loop polls at
        // most every 30s).
        automation.triggers = vec![schedule_trigger("schedule", "* * * * *", false)];
        planner.reconcile(
            std::slice::from_ref(&automation),
            dt("2026-05-29T00:00:40Z"),
        );
        assert!(planner.cursors.is_empty());

        // Unpause at 00:03:10 (the replace path notifies the scheduler, so
        // this tick runs immediately, before the next boundary): the first
        // boundary after the unpause (00:04) must arm and fire.
        automation.triggers = vec![schedule_trigger("schedule", "* * * * *", true)];
        planner.reconcile(
            std::slice::from_ref(&automation),
            dt("2026-05-29T00:03:10Z"),
        );
        let due = planner.take_due(
            std::slice::from_ref(&automation),
            &HashMap::new(),
            &HashSet::new(),
            dt("2026-05-29T00:04:00Z"),
            &mut Vec::new(),
        );

        assert_eq!(due.len(), 1);
        assert_eq!(due[0].due_at, dt("2026-05-29T00:04:00Z"));
        // The cursor advanced past the fired boundary.
        assert_eq!(
            planner.cursors.values().next().unwrap().next_due_at,
            dt("2026-05-29T00:05:00Z")
        );
    }

    /// An active-lap snapshot for one automation, the way
    /// `active_automation_runs` builds it for the planner's holdover
    /// accounting (work#1435).
    fn active_runs(automation: &Automation) -> HashMap<AutomationId, RunId> {
        HashMap::from([(automation.id.clone(), RunId::new())])
    }

    /// work#1435, the planner contract: every boundary that arrives while
    /// the gear's lap is still running folds into ONE coalesced holdover
    /// (the earliest missed slot), which fires exactly once as a catch-up
    /// on the first tick after the gear goes idle — never N fires, and
    /// the next tick does not re-fire the catch-up.
    #[test]
    fn overran_slots_coalesce_into_one_catch_up_fire_on_idle() {
        let automation = automation("gear", "Gear", vec![schedule_trigger(
            "schedule",
            "* * * * *",
            true,
        )]);
        let mut planner = AutomationSchedulePlanner::default();
        planner.reconcile(std::slice::from_ref(&automation), prime_time());
        let active = active_runs(&automation);

        // Slot 00:01 arrives while the lap runs: held over, not fired, and
        // the cursor moved on past the boundary.
        let due = planner
            .tick(std::slice::from_ref(&automation), &active, first_due_time())
            .due;
        assert!(due.is_empty());
        let cursor = planner.cursors.values().next().unwrap();
        assert_eq!(cursor.holdover, Some(first_due_time()));
        assert_eq!(cursor.next_due_at, second_due_time());

        // Slots 00:02 and 00:03 also overrun: they fold into the SAME
        // earliest holdover — one pending slot, not three.
        let due = planner
            .tick(
                std::slice::from_ref(&automation),
                &active,
                second_due_time(),
            )
            .due;
        assert!(due.is_empty());
        let cursor = planner.cursors.values().next().unwrap();
        assert_eq!(cursor.holdover, Some(first_due_time()));
        assert_eq!(cursor.next_due_at, due_minute(3));

        let due = planner
            .tick(std::slice::from_ref(&automation), &active, due_minute(3))
            .due;
        assert!(due.is_empty());
        let cursor = planner.cursors.values().next().unwrap();
        assert_eq!(cursor.holdover, Some(first_due_time()));
        assert_eq!(cursor.next_due_at, due_minute(4));

        // The lap terminalizes: the very next tick fires the catch-up ONCE
        // — for the earliest missed slot — while the regular 00:04 slot
        // stays armed (one fire per tick per trigger).
        let idle = HashMap::new();
        let due = planner
            .tick(std::slice::from_ref(&automation), &idle, due_minute(4))
            .due;
        assert_eq!(due.len(), 1);
        assert!(due[0].catch_up);
        assert_eq!(due[0].due_at, first_due_time());
        let cursor = planner.cursors.values().next().unwrap();
        assert_eq!(cursor.holdover, None);
        assert_eq!(cursor.next_due_at, due_minute(4));

        // The next tick does not re-fire the catch-up: the armed regular
        // slot fires as itself.
        let due = planner
            .tick(std::slice::from_ref(&automation), &idle, due_minute(5))
            .due;
        assert_eq!(due.len(), 1);
        assert!(!due[0].catch_up);
        assert_eq!(due[0].due_at, due_minute(4));
    }

    /// work#2064: every boundary that folds into the holdover is REPORTED
    /// (the durable overlap-held marker's source) — naming the
    /// non-terminal lap that holds the line. Later boundaries fold into
    /// the SAME single holdover (the fire contract, work#1435) but each
    /// still reports, so the marker refreshes at every held slot and
    /// never ages out under a live lap.
    #[test]
    fn every_folded_boundary_reports_the_holding_lap() {
        let automation = automation("gear", "Gear", vec![schedule_trigger(
            "schedule",
            "* * * * *",
            true,
        )]);
        let mut planner = AutomationSchedulePlanner::default();
        planner.reconcile(std::slice::from_ref(&automation), prime_time());
        let holding_lap = RunId::new();
        let active = HashMap::from([(automation.id.clone(), holding_lap)]);

        // Slot 00:01 folds: one reported boundary, naming the lap.
        let outcome = planner.tick(std::slice::from_ref(&automation), &active, first_due_time());
        assert!(outcome.due.is_empty());
        assert_eq!(outcome.held.len(), 1);
        assert_eq!(outcome.held[0].automation_id, automation.id);
        assert_eq!(
            outcome.held[0].trigger_id,
            AutomationTriggerId::new("schedule").unwrap()
        );
        assert_eq!(outcome.held[0].due_at, first_due_time());
        assert_eq!(outcome.held[0].held_by, holding_lap);

        // Slot 00:02 folds into the SAME holdover — one pending fire, but
        // a SECOND reported boundary (the marker refreshes).
        let outcome = planner.tick(
            std::slice::from_ref(&automation),
            &active,
            second_due_time(),
        );
        assert!(outcome.due.is_empty());
        assert_eq!(outcome.held.len(), 1);
        assert_eq!(outcome.held[0].due_at, second_due_time());
        assert_eq!(outcome.held[0].held_by, holding_lap);
        assert_eq!(
            planner.cursors.values().next().unwrap().holdover,
            Some(first_due_time()),
            "the catch-up fire count stays one (work#1435 pinned)"
        );

        // An idle tick reports nothing held: the lap terminalized, the
        // catch-up FIRES instead — the marker source is silent exactly
        // when the hold ends.
        let outcome = planner.tick(
            std::slice::from_ref(&automation),
            &HashMap::new(),
            due_minute(3),
        );
        assert!(!outcome.due.is_empty());
        assert!(outcome.held.is_empty());
    }

    /// work#2064 end to end: the folded boundary becomes the DURABLE
    /// overlap-held marker in the store — reason `overlap_held`,
    /// `held_by_run` naming the holding lap — and the quiet-cause door
    /// classifies the held line `held_by_lap` from that record, so the
    /// read model answers "why is this line quiet" with the lap that
    /// holds it instead of silence.
    #[tokio::test]
    async fn a_folded_boundary_writes_the_durable_overlap_held_marker() {
        let state = TestAppStateBuilder::new()
            .env_lookup(|_| None)
            .vault_entries([(EnvVars::OPENAI_API_KEY, "test-openai-api-key")])
            .build();
        let automation = create_automation(state.as_ref(), "held-gear", "HeldGear", vec![
            schedule_trigger("schedule", "* * * * *", true),
        ])
        .await;
        let holding_lap = RunId::new();
        let now = Utc::now();

        record_overlap_holds(
            state.as_ref(),
            &[HeldScheduleBoundary {
                automation_id: automation.id.clone(),
                trigger_id:    AutomationTriggerId::new("schedule").unwrap(),
                due_at:        now,
                held_by:       holding_lap,
            }],
            now,
        )
        .await;

        let stored = state
            .automation_store()
            .list()
            .await
            .expect("automations list")
            .into_iter()
            .find(|stored| stored.id == automation.id)
            .expect("the held gear exists");
        let fabro_automation::AutomationTrigger::Schedule(schedule) = &stored.triggers[0] else {
            panic!("the held gear carries a schedule trigger");
        };
        let record = schedule.skip.as_ref().expect("the marker is written");
        assert_eq!(
            record.reason,
            fabro_automation::ScheduleSkipReason::OverlapHeld
        );
        assert_eq!(record.held_by_run, Some(holding_lap.to_string()));

        // The door reads the marker: the held line's quiet cause names
        // the hold, not a stall.
        assert_eq!(
            QuietCause::classify(
                schedule,
                None,
                &QuietCauseFacts {
                    now,
                    last_success: None,
                    newest_attempt: None,
                },
                &QuietCauseParams::default(),
            ),
            Some(QuietCause::HeldByLap)
        );
    }

    /// work#1435 × work#1411 boundary: a pending holdover must not cross a
    /// pause. Disabling the trigger drops the cursor (and the holdover
    /// with it); the unpause re-arms fresh at the first boundary — the
    /// catch-up never fires across the pause boundary.
    #[test]
    fn pause_drops_a_pending_holdover_and_unpause_rearms_fresh() {
        let mut automation = automation("nightly", "Nightly", vec![schedule_trigger(
            "schedule",
            "* * * * *",
            true,
        )]);
        let mut planner = AutomationSchedulePlanner::default();
        planner.reconcile(std::slice::from_ref(&automation), prime_time());

        // The 00:01 slot overruns; the holdover is pending when the gear
        // is paused at 00:01:10.
        let active = active_runs(&automation);
        let due = planner
            .tick(std::slice::from_ref(&automation), &active, first_due_time())
            .due;
        assert!(due.is_empty());
        assert_eq!(
            planner.cursors.values().next().unwrap().holdover,
            Some(first_due_time())
        );

        automation.triggers = vec![schedule_trigger("schedule", "* * * * *", false)];
        planner.reconcile(
            std::slice::from_ref(&automation),
            dt("2026-05-29T00:01:10Z"),
        );
        assert!(planner.cursors.is_empty());

        automation.triggers = vec![schedule_trigger("schedule", "* * * * *", true)];
        planner.reconcile(
            std::slice::from_ref(&automation),
            dt("2026-05-29T00:03:10Z"),
        );
        let due = planner
            .tick(
                std::slice::from_ref(&automation),
                &HashMap::new(),
                dt("2026-05-29T00:04:00Z"),
            )
            .due;
        assert_eq!(due.len(), 1);
        assert!(!due[0].catch_up, "no catch-up across the pause boundary");
        assert_eq!(due[0].due_at, dt("2026-05-29T00:04:00Z"));
    }

    /// work#1435 × fabro-986b: a catch-up fire withheld by a provider
    /// window hold must stay owed — the loop re-arms the holdover, and the
    /// next idle tick emits it once again. Clearing on emission is what
    /// keeps this from looping.
    #[test]
    fn withheld_catch_up_rearms_and_fires_once_after_the_window_reopens() {
        let automation = automation("gear", "Gear", vec![schedule_trigger(
            "schedule",
            "* * * * *",
            true,
        )]);
        let mut planner = AutomationSchedulePlanner::default();
        planner.reconcile(std::slice::from_ref(&automation), prime_time());

        // The 00:01 slot overruns (lap active), the lap terminalizes, and
        // the catch-up fires — but the provider window hold withholds it,
        // so the loop re-arms the holdover.
        let active = active_runs(&automation);
        let due = planner
            .tick(std::slice::from_ref(&automation), &active, first_due_time())
            .due;
        assert!(due.is_empty());
        let idle = HashMap::new();
        let due = planner
            .tick(std::slice::from_ref(&automation), &idle, second_due_time())
            .due;
        assert_eq!(due.len(), 1);
        assert!(due[0].catch_up);
        planner.rearm_holdover(&automation.id, &due[0].trigger_id, due[0].due_at);

        // Window reopens: the next tick emits the SAME catch-up once, and
        // the regular slot stays armed behind it.
        let due = planner
            .tick(std::slice::from_ref(&automation), &idle, due_minute(3))
            .due;
        assert_eq!(due.len(), 1);
        assert!(due[0].catch_up);
        assert_eq!(due[0].due_at, first_due_time());
        let cursor = planner.cursors.values().next().unwrap();
        assert_eq!(cursor.holdover, None);
        assert_eq!(cursor.next_due_at, second_due_time());

        // No re-arm this time: the schedule resumes at the regular slot.
        let due = planner
            .tick(std::slice::from_ref(&automation), &idle, due_minute(4))
            .due;
        assert_eq!(due.len(), 1);
        assert!(!due[0].catch_up);
        assert_eq!(due[0].due_at, second_due_time());
    }

    #[test]
    fn expression_change_resets_cursor_revision_only_change_preserves_timing() {
        let mut automation = automation("nightly", "Nightly", vec![schedule_trigger(
            "schedule",
            "* * * * *",
            true,
        )]);
        let mut planner = AutomationSchedulePlanner::default();
        planner.reconcile(std::slice::from_ref(&automation), prime_time());

        let original_due = planner.cursors.values().next().unwrap().next_due_at;
        automation.revision = AutomationRevision::from_bytes(b"new revision");
        planner.reconcile(std::slice::from_ref(&automation), first_due_time());
        let preserved_due = planner.cursors.values().next().unwrap().next_due_at;

        // fabro-b959: a revision-only change (e.g. an environment flip)
        // preserves the cursor's timing — including a boundary that is
        // already due — instead of re-arming from `now`, so metadata
        // updates never delay or drop the next scheduled fire.
        assert_eq!(original_due, first_due_time());
        assert_eq!(preserved_due, first_due_time());

        automation.triggers = vec![schedule_trigger("schedule", "*/5 * * * *", true)];
        planner.reconcile(std::slice::from_ref(&automation), second_due_time());
        let expression_reset_due = planner.cursors.values().next().unwrap().next_due_at;
        assert_eq!(expression_reset_due, dt("2026-05-29T00:05:00Z"));
    }

    #[test]
    fn multiple_schedule_triggers_on_one_automation_have_independent_cursors() {
        let automation = automation("nightly", "Nightly", vec![
            schedule_trigger("every_minute", "* * * * *", true),
            schedule_trigger("every_five", "*/5 * * * *", true),
        ]);
        let mut planner = AutomationSchedulePlanner::default();

        planner.reconcile(std::slice::from_ref(&automation), prime_time());
        let due = planner.take_due(
            std::slice::from_ref(&automation),
            &HashMap::new(),
            &HashSet::new(),
            first_due_time(),
            &mut Vec::new(),
        );

        assert_eq!(planner.cursors.len(), 2);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].trigger_id.as_str(), "every_minute");
        let five_minute_cursor = planner
            .cursors
            .iter()
            .find(|(key, _)| key.trigger_id.as_str() == "every_five")
            .map(|(_, cursor)| cursor)
            .unwrap();
        assert_eq!(five_minute_cursor.next_due_at, dt("2026-05-29T00:05:00Z"));
    }

    #[test]
    fn sleep_duration_uses_nearest_due_time_capped_at_thirty_seconds() {
        let automation = automation("nightly", "Nightly", vec![schedule_trigger(
            "schedule",
            "* * * * *",
            true,
        )]);
        let mut planner = AutomationSchedulePlanner::default();
        planner.reconcile(std::slice::from_ref(&automation), prime_time());

        assert_eq!(
            planner.sleep_duration(prime_time()),
            Duration::from_secs(30)
        );
        assert_eq!(
            planner.sleep_duration(dt("2026-05-29T00:00:45Z")),
            Duration::from_secs(15)
        );
    }

    #[tokio::test]
    async fn due_schedule_only_automation_creates_started_run_with_automation_metadata() {
        let materializer = succeeding_materializer();
        let state = test_state_with_materializer(materializer);
        let automation = create_automation(state.as_ref(), "nightly", "Nightly", vec![
            schedule_trigger("schedule", "* * * * *", true),
        ])
        .await;
        state
            .automation_store()
            .set_last_error(&automation.id, Some("old failure"))
            .await
            .unwrap();
        let mut planner = AutomationSchedulePlanner::default();

        run_due_schedules_once(Arc::clone(&state), &mut planner, prime_time()).await;
        run_due_schedules_once(Arc::clone(&state), &mut planner, first_due_time()).await;

        let runs = stored_runs(state.as_ref()).await;
        assert_eq!(runs.len(), 1);
        assert_eq!(
            state
                .automation_store()
                .get(&automation.id)
                .await
                .unwrap()
                .unwrap()
                .last_error,
            None,
        );
        let automation_ref = runs[0].automation.as_ref().unwrap();
        assert_eq!(automation_ref.id, "nightly");
        assert_eq!(automation_ref.name.as_deref(), Some("Nightly"));
        assert_eq!(automation_ref.trigger_id.as_deref(), Some("schedule"));
        let run_id = runs[0].id;
        let projection = super::super::run_records::projection(&state, run_id)
            .await
            .unwrap()
            .expect("the run projects");
        assert!(projection.spec.workflow_version_id.is_some());
        assert_eq!(
            projection.spec.target,
            Some(RunTarget::Git(fabro_types::GitRunTarget {
                repo:   "fabro-sh/fabro".to_string(),
                branch: "main".to_string(),
                tag:    None,
                sha:    Some("0123456789abcdef0123456789abcdef01234567".to_string()),
            }))
        );
        let start_requests = state
            .stores
            .run_summaries
            .platform_records()
            .read(&run_id)
            .await
            .unwrap()
            .into_iter()
            .filter(|stored| {
                matches!(
                    &stored.record,
                    fabro_store::platform_records::PlatformRecord::RunLifecycle(record)
                        if record.transition
                            == fabro_store::platform_records::RunLifecycleKind::StartRequested
                )
            })
            .count();
        assert_eq!(start_requests, 1);
        assert!(matches!(
            state
                .runs
                .lock()
                .expect("runs lock should not be poisoned")
                .get(&run_id)
                .map(|run| run.status),
            Some(RunStatus::Runnable)
        ));
    }

    #[tokio::test]
    async fn environment_only_update_preserves_schedule_evaluation() {
        let materializer = succeeding_materializer();
        let state = test_state_with_materializer(materializer.clone());
        let automation = create_automation_full(
            state.as_ref(),
            "env-flip",
            "Env flip",
            None,
            Some(fabro_automation::AutomationOverlapPolicy::Fire),
            vec![schedule_trigger("schedule", "* * * * *", true)],
        )
        .await;
        let mut planner = AutomationSchedulePlanner::default();

        run_due_schedules_once(Arc::clone(&state), &mut planner, prime_time()).await;
        run_due_schedules_once(Arc::clone(&state), &mut planner, first_due_time()).await;
        assert_eq!(stored_runs(state.as_ref()).await.len(), 1);

        // Seed the incident's target environment so the FK on
        // `automations.environment_id` is satisfiable (the production replace
        // path validates the environment exists before writing).
        state
            .environment_store()
            .create(fabro_environment::EnvironmentDraft {
                id:       fabro_environment::EnvironmentId::new("toolchain")
                    .expect("valid environment id"),
                settings: fabro_types::settings::run::EnvironmentSettings {
                    provider: fabro_types::SandboxProviderKind::DOCKER,
                    ..fabro_types::settings::run::EnvironmentSettings::default()
                },
            })
            .await
            .expect("toolchain environment should persist");

        // Environment-only update through the store's replace path — exactly
        // the incident shape (environment_id flip, trigger untouched, still
        // enabled; revision bumps because the environment is part of the
        // canonical bytes).
        let replaced = state
            .automation_store()
            .replace(&automation.id, &automation.revision, AutomationReplace {
                work_project:    automation.work_project.clone(),
                name:            automation.name.clone(),
                description:     automation.description.clone(),
                environment_id:  Some("toolchain".to_string()),
                target:          automation.target.clone(),
                workflow:        automation.workflow.clone(),
                workflow_source: automation.workflow_source.clone(),
                on_overlap:      automation.on_overlap,
                triggers:        automation.triggers.clone(),
            })
            .await
            .expect("environment-only replace should succeed");
        assert_eq!(replaced.environment_id.as_deref(), Some("toolchain"));
        assert_ne!(replaced.revision, automation.revision);

        // After the update, the next cron boundary must still fire.
        run_due_schedules_once(Arc::clone(&state), &mut planner, second_due_time()).await;
        assert_eq!(
            stored_runs(state.as_ref()).await.len(),
            2,
            "schedule evaluation must survive an environment-only update"
        );
        assert_eq!(materializer.captured_inputs().len(), 2);
    }

    #[tokio::test]
    async fn schedule_only_automation_fires_without_api_trigger() {
        let materializer = succeeding_materializer();
        let state = test_state_with_materializer(materializer);
        create_automation(state.as_ref(), "schedule-only", "Schedule only", vec![
            schedule_trigger("schedule", "* * * * *", true),
        ])
        .await;
        let mut planner = AutomationSchedulePlanner::default();

        run_due_schedules_once(Arc::clone(&state), &mut planner, prime_time()).await;
        run_due_schedules_once(Arc::clone(&state), &mut planner, first_due_time()).await;

        assert_eq!(stored_runs(state.as_ref()).await.len(), 1);
    }

    /// The 2026-11-09 incident's exact shape (denkhaus/work#1233 + #1234
    /// gap 3): a workflow.toml authoring
    /// `dockerfile = { path = "..." }`. Production materializes by
    /// collecting the repo fresh per fire; the collected bytes must carry
    /// the inline text, and the create path must ADMIT them — manual and
    /// scheduled compiles see the same source.
    #[tokio::test]
    async fn a_path_dockerfile_workflow_fires_green_on_the_scheduled_path() {
        let temp = tempfile::tempdir().unwrap();
        let workflow_dir = temp.path().join(".fabro/workflows/root");
        std::fs::create_dir_all(&workflow_dir).unwrap();
        std::fs::write(
            workflow_dir.join("workflow.toml"),
            r#"_version = 1

[workflow]
graph = "workflow.fabro"

[environments.toolchain]
provider = "docker"

[environments.toolchain.image]
dockerfile = { path = "Dockerfile" }
"#,
        )
        .unwrap();
        std::fs::write(
            workflow_dir.join("workflow.fabro"),
            r"digraph Root { start [shape=Mdiamond] exit [shape=Msquare] start -> exit }",
        )
        .unwrap();
        std::fs::write(workflow_dir.join("Dockerfile"), "FROM probe\n").unwrap();

        let closure =
            fabro_manifest::collect_workflow_versions(std::path::Path::new("root"), temp.path())
                .expect("the { path } workflow should collect");
        let root = closure
            .versions()
            .find(|(_, version)| {
                version.version().entrypoint().as_str() == ".fabro/workflows/root/workflow.fabro"
            })
            .expect("root version collected")
            .1;
        let version = fabro_workflow_version::ValidatedWorkflowVersion::new(
            fabro_types::WorkflowVersion::new(
                root.version().entrypoint().clone(),
                root.version().files().clone(),
                root.version().workflow_dependencies().clone(),
            )
            .expect("collected version reshapes"),
        )
        .expect("collected version revalidates");

        let materializer =
            TestAutomationRunMaterializer::succeed_with_version(git_target(), version);
        let state = test_state_with_materializer(materializer);
        // The launch must SELECT the environment: Petri parses an
        // environment's image only when a launch or `[run.environment]`
        // names it (the production fire carried `--environment
        // toolchain`).
        state
            .environment_store()
            .create(fabro_environment::EnvironmentDraft {
                id:       fabro_environment::EnvironmentId::new("toolchain")
                    .expect("valid environment id"),
                settings: fabro_types::settings::run::EnvironmentSettings {
                    provider: fabro_types::SandboxProviderKind::DOCKER,
                    ..fabro_types::settings::run::EnvironmentSettings::default()
                },
            })
            .await
            .expect("toolchain environment should persist");
        seed_work_project(state.as_ref()).await;
        state
            .automation_store()
            .create(AutomationDraft {
                work_project:    Some("fabro".to_owned()),
                on_overlap:      None,
                id:              AutomationId::new("path-form")
                    .expect("test automation id is valid"),
                name:            "Path form".to_string(),
                description:     None,
                environment_id:  Some("toolchain".to_string()),
                target:          target(),
                workflow_source: None,
                workflow:        "workflow.fabro".to_string(),
                triggers:        vec![schedule_trigger("schedule", "* * * * *", true)],
            })
            .await
            .expect("test automation should be created");
        let mut planner = AutomationSchedulePlanner::default();

        run_due_schedules_once(Arc::clone(&state), &mut planner, prime_time()).await;
        run_due_schedules_once(Arc::clone(&state), &mut planner, first_due_time()).await;

        assert_eq!(
            stored_runs(state.as_ref()).await.len(),
            1,
            "the {{ path }} dockerfile workflow creates — the collector's \
             persist-time inlining feeds Petri inline text"
        );
    }

    #[tokio::test]
    async fn scheduled_fire_is_refused_when_a_required_provider_has_no_stored_credential() {
        // Only openai carries a credential in this state; the automation's
        // workflow needs zai, so the fire is refused at admission and no
        // run is created (fabro-b46e): the miss is a scheduler error, not
        // a run that dies inside its first model stage.
        let mut exact_target = git_target();
        exact_target.sha = Some("0123456789abcdef0123456789abcdef01234567".to_string());
        let materializer = TestAutomationRunMaterializer::succeed_with_workflow(
            exact_target,
            "digraph Test { graph [goal=\"Test\"] start [shape=Mdiamond] work [shape=box, prompt=\"Do the work\", model=\"glm-4.7\", provider=\"zai\"] exit [shape=Msquare] start -> work -> exit }",
        );
        let state = TestAppStateBuilder::new()
            .env_lookup(|_| None)
            .vault_entries([(EnvVars::OPENAI_API_KEY, "test-openai-api-key")])
            .automation_materializer(materializer)
            .build();
        create_automation(state.as_ref(), "needs-zai", "Needs zai", vec![
            schedule_trigger("schedule", "* * * * *", true),
        ])
        .await;
        let mut planner = AutomationSchedulePlanner::default();

        run_due_schedules_once(Arc::clone(&state), &mut planner, prime_time()).await;
        run_due_schedules_once(Arc::clone(&state), &mut planner, first_due_time()).await;

        assert!(
            stored_runs(state.as_ref()).await.is_empty(),
            "a refused fire must create no run"
        );
        let automation = state
            .automation_store()
            .list()
            .await
            .expect("test automations should list")
            .into_iter()
            .find(|automation| automation.id.as_str() == "needs-zai")
            .expect("the automation should still exist");
        let last_error = automation.last_error.as_deref().unwrap_or_default();
        assert!(
            last_error.contains("Failed to create scheduled automation run"),
            "the refusal should surface as the automation's last error: {last_error}"
        );
        // Gap 1 (denkhaus/work#1234): the create response body carries the
        // curated refusal detail; the scheduler error must surface it, not
        // discard it — the 2026-11-09 outage diagnosis read status-only
        // errors for hours while the body named the `{ path }` defect.
        assert!(
            last_error.contains("zai"),
            "the last error carries the refusal body's detail (the missing \
             provider): {last_error}"
        );
    }

    #[tokio::test]
    async fn a_refused_first_fire_teaches_the_gate_the_model_providers() {
        // fabro-0611 (b869 step 3): an automation whose workflow never ran
        // has no run history to derive providers from. The FIRST fire still
        // pays admission — and its refusal records the admission's model
        // providers on the automation, so the NEXT tick can hold cleanly
        // instead of burning another materialization.
        let exact_target = git_target();
        let materializer = TestAutomationRunMaterializer::succeed_with_workflow(
            exact_target,
            "digraph Test { graph [goal=\"Test\"] start [shape=Mdiamond] work [shape=box, prompt=\"Do the work\", model=\"glm-4.7\", provider=\"zai\"] exit [shape=Msquare] start -> work -> exit }",
        );
        let state = TestAppStateBuilder::new()
            .env_lookup(|_| None)
            .vault_entries([(EnvVars::ZAI_API_KEY, "test-zai-key")])
            .automation_materializer(materializer)
            .build();
        create_automation(state.as_ref(), "needs-zai", "Needs zai", vec![
            schedule_trigger("schedule", "* * * * *", true),
        ])
        .await;
        // The gate knows zai's window is closed (probed just now, so the
        // fire's on-demand check reads the remembered answer, no network).
        {
            let mut gate = state.provider_gate.lock().await;
            gate.note_probe(
                "zai",
                fork_line_recovery::ProviderWindow::Closed,
                "zai/glm-4.7",
                chrono::Utc::now(),
            );
        }
        let mut planner = AutomationSchedulePlanner::default();

        run_due_schedules_once(Arc::clone(&state), &mut planner, prime_time()).await;
        run_due_schedules_once(Arc::clone(&state), &mut planner, first_due_time()).await;

        assert!(
            stored_runs(state.as_ref()).await.is_empty(),
            "a refused fire must create no run"
        );
        let automation = state
            .automation_store()
            .get(&fabro_automation::AutomationId::new("needs-zai").unwrap())
            .await
            .unwrap()
            .expect("the automation should still exist");
        let learned = automation
            .model_providers
            .as_ref()
            .expect("the refused fire records the admission's providers");
        assert_eq!(learned.len(), 1, "unexpected learned set: {learned:?}");
        assert_eq!(learned[0].provider, "zai");
        assert_eq!(learned[0].model.as_deref(), Some("glm-4.7"));

        // The learned set holds the NEXT due fire before materialization:
        // the tick holds the automation and writes the trigger facts.
        let automations = state.automation_store().list().await.unwrap();
        let tick = fork_line_recovery::provider_gate_tick(
            Arc::clone(&state),
            &automations,
            second_due_time(),
        )
        .await;
        assert!(
            tick.held.contains("needs-zai"),
            "the never-run automation is held off its learned providers"
        );
        assert!(
            !tick.fact_writes.is_empty(),
            "the hold is readable on the trigger (WINDOW column)"
        );
    }

    #[tokio::test]
    async fn a_provider_window_refused_scheduled_fire_is_a_hold_not_a_create_failure() {
        // fabro-1162 (denkhaus/work#1162): a first fire whose provider set
        // the automation has not stored yet sails through the
        // scheduler-side gate (fail-open) and is refused by the create
        // path's admission gate. That refusal must surface as a HELD fire
        // — the same observable state as every other held automation —
        // never as a create failure leaking "409 Conflict" onto
        // `last_error`. The admission records zai on the automation, and
        // the NEXT tick holds off that stored set: scheduler gate and
        // create-path gate agree on one provider resolution.
        let exact_target = git_target();
        let materializer = TestAutomationRunMaterializer::succeed_with_workflow(
            exact_target,
            "digraph Test { graph [goal=\"Test\"] start [shape=Mdiamond] work [shape=box, prompt=\"Do the work\", model=\"glm-4.7\", provider=\"zai\"] exit [shape=Msquare] start -> work -> exit }",
        );
        let state = TestAppStateBuilder::new()
            .env_lookup(|_| None)
            .vault_entries([(EnvVars::ZAI_API_KEY, "test-zai-key")])
            .automation_materializer(materializer)
            .build();
        create_automation(state.as_ref(), "needs-zai", "Needs zai", vec![
            schedule_trigger("schedule", "* * * * *", true),
        ])
        .await;
        // The gate knows zai's window is closed (probed just now, so the
        // create path's on-demand check reads the remembered answer, no
        // network).
        {
            let mut gate = state.provider_gate.lock().await;
            gate.note_probe(
                "zai",
                fork_line_recovery::ProviderWindow::Closed,
                "zai/glm-4.7",
                chrono::Utc::now(),
            );
        }
        let mut planner = AutomationSchedulePlanner::default();

        run_due_schedules_once(Arc::clone(&state), &mut planner, prime_time()).await;
        run_due_schedules_once(Arc::clone(&state), &mut planner, first_due_time()).await;

        assert!(
            stored_runs(state.as_ref()).await.is_empty(),
            "a refused fire must create no run"
        );
        let automation = state
            .automation_store()
            .get(&fabro_automation::AutomationId::new("needs-zai").unwrap())
            .await
            .unwrap()
            .expect("the automation should still exist");
        assert!(
            automation.last_error.is_none(),
            "a provider-window hold must leave the automation's last_error empty \
             (fabro-1162): {:?}",
            automation.last_error
        );
        // The hold is marked in the gate, so the reopen transition
        // (rewind-or-fire) owns recovery exactly like a tick hold.
        assert!(
            state.provider_gate.lock().await.is_held("needs-zai"),
            "the refused fire marks the automation held in the gate"
        );

        // Scheduler-gate/create-path agreement (fabro-1162): the create
        // path's admission recorded zai on the automation, and the next
        // tick holds off that stored admission set — no second 409.
        let automations = state.automation_store().list().await.unwrap();
        let tick = fork_line_recovery::provider_gate_tick(
            Arc::clone(&state),
            &automations,
            second_due_time(),
        )
        .await;
        assert!(
            tick.held.contains("needs-zai"),
            "the next tick holds the automation off the admission-recorded providers"
        );
    }

    #[tokio::test]
    async fn the_tick_holds_a_never_run_automation_off_its_stored_providers() {
        // The pure gate fallback (fabro-0611): without any run, the stored
        // admission set decides; with a closed window the automation is
        // held and `cron_fire_allowed` refuses — no materialization, no
        // scheduler error. A deterministic workflow (empty set) consults
        // nothing.
        let materializer = succeeding_materializer();
        let state = test_state_with_materializer(materializer);
        create_automation(state.as_ref(), "never-ran", "Never ran", vec![
            schedule_trigger("schedule", "* * * * *", true),
        ])
        .await;
        create_automation(state.as_ref(), "deterministic", "Deterministic", vec![
            schedule_trigger("schedule", "* * * * *", true),
        ])
        .await;
        let now = prime_time();
        state
            .automation_store()
            .set_model_providers(
                &fabro_automation::AutomationId::new("never-ran").unwrap(),
                Some(&[fabro_automation::ModelProviderRequirement {
                    provider: "zai".to_string(),
                    model:    Some("glm-4.7".to_string()),
                }]),
            )
            .await
            .unwrap();
        state
            .automation_store()
            .set_model_providers(
                &fabro_automation::AutomationId::new("deterministic").unwrap(),
                Some(&[]),
            )
            .await
            .unwrap();
        {
            let mut gate = state.provider_gate.lock().await;
            gate.note_probe(
                "zai",
                fork_line_recovery::ProviderWindow::Closed,
                "zai/glm-4.7",
                now,
            );
        }

        let automations = state.automation_store().list().await.unwrap();
        let tick =
            fork_line_recovery::provider_gate_tick(Arc::clone(&state), &automations, now).await;
        assert!(
            tick.held.contains("never-ran"),
            "a never-run workflow is gated off its stored providers"
        );
        assert!(
            !tick.held.contains("deterministic"),
            "a workflow with no model stages is never held"
        );
        assert_eq!(
            tick.fact_writes.len(),
            1,
            "only the held trigger carries facts"
        );

        let never_ran = automations
            .iter()
            .find(|automation| automation.id.as_str() == "never-ran")
            .unwrap();
        assert!(
            !fork_line_recovery::cron_fire_allowed(state.as_ref(), never_ran, now).await,
            "a due cron fire of the never-run automation is refused"
        );
        let deterministic = automations
            .iter()
            .find(|automation| automation.id.as_str() == "deterministic")
            .unwrap();
        assert!(
            fork_line_recovery::cron_fire_allowed(state.as_ref(), deterministic, now).await,
            "a deterministic workflow consults nothing and always fires"
        );
    }

    #[tokio::test]
    async fn scheduled_fire_skips_while_previous_run_is_non_terminal() {
        let materializer = succeeding_materializer();
        let state = test_state_with_materializer(materializer.clone());
        create_automation_full(
            state.as_ref(),
            "skip-on-overlap",
            "Skip on overlap",
            None,
            Some(fabro_automation::AutomationOverlapPolicy::Skip),
            vec![schedule_trigger("schedule", "* * * * *", true)],
        )
        .await;
        let mut planner = AutomationSchedulePlanner::default();

        // First due fire creates a run; it stays non-terminal in this test
        // state (submitted/runnable), exactly like a run blocked at a gate.
        run_due_schedules_once(Arc::clone(&state), &mut planner, prime_time()).await;
        run_due_schedules_once(Arc::clone(&state), &mut planner, first_due_time()).await;
        assert_eq!(stored_runs(state.as_ref()).await.len(), 1);

        // Second due fire: suppressed by on_overlap=skip — no second run,
        // and the materializer saw only the first request.
        run_due_schedules_once(Arc::clone(&state), &mut planner, second_due_time()).await;
        assert_eq!(stored_runs(state.as_ref()).await.len(), 1);
        assert_eq!(materializer.captured_inputs().len(), 1);
    }

    /// work#1435, end to end over the shared tick: a lap overruns slot X
    /// (the gear stays active), the next tick holds the slot over instead
    /// of eating it, the lap terminalizes, the catch-up fires ONCE, and
    /// the following tick does not re-fire (the catch-up's own lap is now
    /// the active run, so the next slot holds over instead).
    #[tokio::test]
    async fn overran_slot_fires_once_as_catch_up_after_the_lap_terminalizes() {
        let materializer = succeeding_materializer();
        let state = test_state_with_materializer(materializer.clone());
        create_automation(state.as_ref(), "overrun", "Overrun", vec![
            schedule_trigger("schedule", "* * * * *", true),
        ])
        .await;
        let mut planner = AutomationSchedulePlanner::default();

        // The 00:01 slot starts the lap (non-terminal in this test state,
        // like a run blocked at a gate).
        run_due_schedules_once(Arc::clone(&state), &mut planner, prime_time()).await;
        run_due_schedules_once(Arc::clone(&state), &mut planner, first_due_time()).await;
        assert_eq!(stored_runs(state.as_ref()).await.len(), 1);

        // Slot 00:02 arrives while the lap runs: no second run — the slot
        // is held over, not silently eaten by the overlap guard.
        run_due_schedules_once(Arc::clone(&state), &mut planner, second_due_time()).await;
        assert_eq!(stored_runs(state.as_ref()).await.len(), 1);
        assert_eq!(materializer.captured_inputs().len(), 1);

        // The lap terminalizes; the next tick fires the held-over slot as
        // ONE catch-up run.
        let lap = stored_runs_chronological(state.as_ref()).await.remove(0);
        seed_run_row(
            state.as_ref(),
            &lap.id,
            RunStatus::Succeeded {
                reason: fabro_types::SuccessReason::Completed,
            },
            lap.automation.clone(),
            None,
        )
        .await;
        run_due_schedules_once(Arc::clone(&state), &mut planner, due_minute(3)).await;
        let runs = stored_runs(state.as_ref()).await;
        assert_eq!(runs.len(), 2);
        assert_eq!(materializer.captured_inputs().len(), 2);

        // The next tick does not re-fire the catch-up: the catch-up's own
        // run is now the active lap, so the 00:03 slot holds over instead
        // of starting a third run.
        run_due_schedules_once(Arc::clone(&state), &mut planner, due_minute(4)).await;
        assert_eq!(stored_runs(state.as_ref()).await.len(), 2);
        assert_eq!(materializer.captured_inputs().len(), 2);
    }

    /// work#1435 scoping: the overlap snapshot covers only automations
    /// whose effective policy can suppress a fire. An explicit `fire`
    /// policy overlaps on purpose (fabro-09ea) — its slots must never
    /// hold over, so the snapshot excludes it and every boundary fires
    /// immediately.
    #[tokio::test]
    async fn overlap_snapshot_covers_only_skip_policy_automations() {
        let state = test_state_with_materializer(succeeding_materializer());
        create_automation_full(
            state.as_ref(),
            "fire-gear",
            "Fire gear",
            None,
            Some(fabro_automation::AutomationOverlapPolicy::Fire),
            vec![schedule_trigger("schedule", "* * * * *", true)],
        )
        .await;
        create_automation(state.as_ref(), "skip-gear", "Skip gear", vec![
            schedule_trigger("schedule", "* * * * *", true),
        ])
        .await;
        // One non-terminal run for each automation (runnable in this test
        // state), the way an overrunning lap would leave them.
        for (id, name) in [("fire-gear", "Fire gear"), ("skip-gear", "Skip gear")] {
            seed_run_row(
                state.as_ref(),
                &RunId::new(),
                RunStatus::Runnable,
                Some(AutomationRef {
                    id:              id.to_string(),
                    name:            Some(name.to_string()),
                    trigger_id:      Some("schedule".to_string()),
                    workflow_source: None,
                }),
                None,
            )
            .await;
        }

        let automations = state
            .automation_store()
            .list()
            .await
            .expect("test automations should load");
        let active = active_automation_runs(state.as_ref(), &automations).await;

        assert!(active.contains_key(
            &AutomationId::new("skip-gear").expect("test automation id should be valid")
        ));
        assert!(!active.contains_key(
            &AutomationId::new("fire-gear").expect("test automation id should be valid")
        ));
    }

    #[tokio::test]
    async fn scheduled_fire_without_overlap_policy_defaults_to_skip() {
        let materializer = succeeding_materializer();
        let state = test_state_with_materializer(materializer.clone());
        create_automation(
            state.as_ref(),
            "untagged-overlap",
            "Untagged overlap",
            vec![schedule_trigger("schedule", "* * * * *", true)],
        )
        .await;
        let mut planner = AutomationSchedulePlanner::default();

        // First due fire creates a run; it stays non-terminal in this test
        // state (submitted/runnable), exactly like a run blocked at a gate.
        run_due_schedules_once(Arc::clone(&state), &mut planner, prime_time()).await;
        run_due_schedules_once(Arc::clone(&state), &mut planner, first_due_time()).await;
        assert_eq!(stored_runs(state.as_ref()).await.len(), 1);

        // Untagged (`None`) policy resolves to Skip (fabro-fb16): the
        // second due fire is suppressed — no second run, and the
        // materializer saw only the first request.
        run_due_schedules_once(Arc::clone(&state), &mut planner, second_due_time()).await;
        assert_eq!(stored_runs(state.as_ref()).await.len(), 1);
        assert_eq!(materializer.captured_inputs().len(), 1);
    }

    #[tokio::test]
    async fn scheduled_fire_with_explicit_fire_policy_fires_despite_overlap() {
        let materializer = succeeding_materializer();
        let state = test_state_with_materializer(materializer.clone());
        create_automation_full(
            state.as_ref(),
            "fire-on-overlap",
            "Fire on overlap",
            None,
            Some(fabro_automation::AutomationOverlapPolicy::Fire),
            vec![schedule_trigger("schedule", "* * * * *", true)],
        )
        .await;
        let mut planner = AutomationSchedulePlanner::default();

        run_due_schedules_once(Arc::clone(&state), &mut planner, prime_time()).await;
        run_due_schedules_once(Arc::clone(&state), &mut planner, first_due_time()).await;
        run_due_schedules_once(Arc::clone(&state), &mut planner, second_due_time()).await;

        // An explicitly-set Fire policy is user intent: both fires created
        // runs even though run one is still non-terminal.
        assert_eq!(stored_runs(state.as_ref()).await.len(), 2);
    }

    #[tokio::test]
    async fn scheduled_run_passes_saved_workflow_source_to_materialization() {
        let materializer = succeeding_materializer();
        let state = test_state_with_materializer(materializer.clone());
        let workflow_source = AutomationGitWorkflowSource {
            repo:   "fabro-sh/workflows".to_string(),
            branch: "context-only".to_string(),
            tag:    Some("v1".to_string()),
            sha:    Some("0123456789abcdef0123456789abcdef01234567".to_string()),
        };
        create_automation_with_source(
            state.as_ref(),
            "scheduled-source",
            "scheduled-source",
            Some(workflow_source.clone()),
            vec![schedule_trigger("schedule", "* * * * *", true)],
        )
        .await;
        let mut planner = AutomationSchedulePlanner::default();

        run_due_schedules_once(Arc::clone(&state), &mut planner, prime_time()).await;
        run_due_schedules_once(Arc::clone(&state), &mut planner, first_due_time()).await;

        let captured = materializer.captured_inputs();
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].workflow_source, Some(workflow_source.clone()));
        let runs = stored_runs(state.as_ref()).await;
        assert_eq!(runs.len(), 1);
        assert_eq!(
            runs[0]
                .automation
                .as_ref()
                .and_then(|automation| automation.workflow_source.clone()),
            Some(Box::new(
                ResolvedAutomationGitWorkflowSource::from_requested(
                    workflow_source,
                    "ffffffffffffffffffffffffffffffffffffffff".to_string(),
                )
            ))
        );
    }

    #[tokio::test]
    async fn disabled_schedule_trigger_does_not_create_run() {
        let materializer = succeeding_materializer();
        let state = test_state_with_materializer(materializer);
        create_automation(
            state.as_ref(),
            "disabled-trigger",
            "Disabled trigger",
            vec![schedule_trigger("schedule", "* * * * *", false)],
        )
        .await;
        let mut planner = AutomationSchedulePlanner::default();

        run_due_schedules_once(Arc::clone(&state), &mut planner, prime_time()).await;
        run_due_schedules_once(Arc::clone(&state), &mut planner, first_due_time()).await;

        assert!(stored_runs(state.as_ref()).await.is_empty());
    }

    #[tokio::test]
    async fn multiple_due_triggers_create_multiple_runs() {
        let materializer = succeeding_materializer();
        let state = test_state_with_materializer(materializer);
        // Explicit Fire: both due triggers fire in the same tick even
        // though the first run is non-terminal (the Skip default would
        // suppress the second — see
        // scheduled_fire_without_overlap_policy_defaults_to_skip).
        create_automation_full(
            state.as_ref(),
            "nightly",
            "Nightly",
            None,
            Some(fabro_automation::AutomationOverlapPolicy::Fire),
            vec![
                schedule_trigger("first", "* * * * *", true),
                schedule_trigger("second", "* * * * *", true),
            ],
        )
        .await;
        let mut planner = AutomationSchedulePlanner::default();

        run_due_schedules_once(Arc::clone(&state), &mut planner, prime_time()).await;
        run_due_schedules_once(Arc::clone(&state), &mut planner, first_due_time()).await;

        let mut trigger_ids = stored_runs(state.as_ref())
            .await
            .into_iter()
            .map(|run| run.automation.unwrap().trigger_id.unwrap())
            .collect::<Vec<_>>();
        trigger_ids.sort();
        assert_eq!(trigger_ids, ["first", "second"]);
    }

    #[tokio::test]
    async fn queued_prior_run_does_not_suppress_new_due_run() {
        let materializer = succeeding_materializer();
        let state = test_state_with_materializer(materializer);
        // Explicit Fire: a merely queued (not yet started) prior run does
        // not suppress the next fire. Under the Skip default (untagged)
        // this fire would be suppressed — a queued run is non-terminal.
        create_automation_full(
            state.as_ref(),
            "nightly",
            "Nightly",
            None,
            Some(fabro_automation::AutomationOverlapPolicy::Fire),
            vec![schedule_trigger("schedule", "* * * * *", true)],
        )
        .await;
        let mut planner = AutomationSchedulePlanner::default();

        run_due_schedules_once(Arc::clone(&state), &mut planner, prime_time()).await;
        run_due_schedules_once(Arc::clone(&state), &mut planner, first_due_time()).await;
        assert_eq!(stored_runs(state.as_ref()).await.len(), 1);
        assert!(
            state
                .runs
                .lock()
                .expect("runs lock should not be poisoned")
                .values()
                .any(|run| run.status == RunStatus::Runnable)
        );

        run_due_schedules_once(Arc::clone(&state), &mut planner, second_due_time()).await;

        assert_eq!(stored_runs(state.as_ref()).await.len(), 2);
    }

    #[tokio::test]
    async fn failing_materializer_waits_until_next_cron_occurrence() {
        let materializer = TestAutomationRunMaterializer::fail_invalid_target();
        let state = test_state_with_materializer(materializer.clone());
        let automation = create_automation(state.as_ref(), "nightly", "Nightly", vec![
            schedule_trigger("schedule", "* * * * *", true),
        ])
        .await;
        let mut planner = AutomationSchedulePlanner::default();

        run_due_schedules_once(Arc::clone(&state), &mut planner, prime_time()).await;
        run_due_schedules_once(Arc::clone(&state), &mut planner, first_due_time()).await;
        run_due_schedules_once(Arc::clone(&state), &mut planner, first_due_time()).await;

        assert!(stored_runs(state.as_ref()).await.is_empty());
        assert_eq!(materializer.captured_inputs().len(), 1);
        assert!(
            state
                .automation_store()
                .get(&automation.id)
                .await
                .unwrap()
                .unwrap()
                .last_error
                .is_some()
        );

        run_due_schedules_once(Arc::clone(&state), &mut planner, second_due_time()).await;

        assert!(stored_runs(state.as_ref()).await.is_empty());
        assert_eq!(materializer.captured_inputs().len(), 2);
    }

    // --- fabro-3d97: automation circuit breaker integration tests ---

    /// Capturing sink for health-alarm notifications
    /// (denkhaus/work#1931).
    #[derive(Clone, Default)]
    pub(crate) struct CapturedHealthNotices(
        std::sync::Arc<std::sync::Mutex<Vec<crate::server::automation_health::HealthAlarmNotice>>>,
    );

    #[async_trait::async_trait]
    impl crate::server::automation_health::AutomationHealthNotifier for CapturedHealthNotices {
        async fn notify_health_alarm(
            &self,
            notice: &crate::server::automation_health::HealthAlarmNotice,
        ) {
            self.0
                .lock()
                .expect("captured health notices lock should not be poisoned")
                .push(notice.clone());
        }

        async fn notify_flow_plane_alarm(
            &self,
            _notice: &crate::server::line_health::FlowPlaneAlarmNotice,
        ) {
            // The flow plane's alarm is the line-health suite's
            // concern; the automation suite only drives the trigger
            // arms.
        }
    }

    /// denkhaus/work#1931: a declared policy with a tight stall window and
    /// a past-the-grace evaluation instant trips exactly ONE notification
    /// for the episode — the second pass stays silent, the wiring through
    /// the AppState notifier carries the trip.
    #[tokio::test]
    async fn a_stalled_declared_policy_trips_one_notification_per_episode() {
        let materializer = TestAutomationRunMaterializer::fail_invalid_target();
        let notices = CapturedHealthNotices::default();
        let state = TestAppStateBuilder::new()
            .env_lookup(|_| None)
            .vault_entries([(EnvVars::OPENAI_API_KEY, "test-openai-api-key")])
            .automation_materializer(materializer)
            .automation_health_notifier(std::sync::Arc::new(notices.clone()))
            .build();
        let mut trigger = schedule_trigger("schedule", "*/15 * * * *", true);
        let AutomationTrigger::Schedule(ref mut schedule) = trigger else {
            panic!("test trigger should be a schedule");
        };
        schedule.health_policy = Some(fabro_automation::ScheduleHealthPolicy {
            stall_intervals:     Some(1),
            grace_minutes:       Some(1),
            lap_latency_minutes: None,
        });
        create_automation(state.as_ref(), "stalled-line", "Stalled", vec![trigger]).await;

        let automations = state.automation_store().list().await.unwrap();
        // The evaluation instant sits past the one-minute grace the store
        // stamped at create — a dark line (no runs, no skips) reads
        // stalled under the declared 1x window.
        let now = Utc::now() + chrono::Duration::minutes(2);
        let mut watchdog = crate::server::automation_health::AutomationHealthWatchdog::default();
        let trips = crate::server::automation_health::check_automation_health(
            state.as_ref(),
            &mut watchdog,
            &automations,
            now,
        )
        .await;
        assert_eq!(trips.len(), 1, "the stalled line trips: {trips:?}");
        assert_eq!(trips[0].state, fabro_automation::ScheduleHealth::Stalled);
        assert_eq!(
            notices.0.lock().expect("notices lock").len(),
            1,
            "one aggregated notification for the episode"
        );

        // The same episode stays silent on the next pass.
        let second = crate::server::automation_health::check_automation_health(
            state.as_ref(),
            &mut watchdog,
            &automations,
            now + chrono::Duration::minutes(1),
        )
        .await;
        assert!(second.is_empty(), "one alarm per episode: {second:?}");
        assert_eq!(notices.0.lock().expect("notices lock").len(), 1);
    }

    /// Capturing sink for breaker-pause notifications.
    #[derive(Clone, Default)]
    pub(crate) struct CapturedBreakerNotices(
        std::sync::Arc<std::sync::Mutex<Vec<automation_breaker::BreakerPauseNotice>>>,
    );

    #[async_trait::async_trait]
    impl automation_breaker::AutomationBreakerNotifier for CapturedBreakerNotices {
        async fn notify_breaker_pause(&self, notice: &automation_breaker::BreakerPauseNotice) {
            self.0
                .lock()
                .expect("captured notices lock should not be poisoned")
                .push(notice.clone());
        }
    }

    /// Create an automation whose schedule trigger arms the breaker at
    /// `threshold` consecutive same-signature failures (fork, fabro-3d97).
    pub(crate) async fn create_breakable_automation(
        state: &AppState,
        id: &str,
        threshold: Option<u32>,
    ) {
        use fabro_automation::{AutomationId, AutomationTriggerId, ScheduleTrigger};

        let trigger = ScheduleTrigger {
            id:                AutomationTriggerId::new(id).expect("test trigger id should parse"),
            enabled:           true,
            expression:        "* * * * *".to_string(),
            breaker_threshold: threshold,
            breaker:           None,
            provider_window:   None,
            skip:              None,
            quiet_cause:       None,
            health_policy:     None,
            enabled_at:        None,
            health:            None,
        };
        seed_work_project(state).await;
        state
            .automation_store()
            .create(fabro_automation::AutomationDraft {
                work_project:    Some("fabro".to_owned()),
                on_overlap:      None,
                id:              AutomationId::new(id).expect("test automation id should parse"),
                name:            id.to_string(),
                description:     None,
                environment_id:  Some("default".to_string()),
                target:          target(),
                workflow:        "workflow.fabro".to_string(),
                workflow_source: None,
                triggers:        vec![fabro_automation::AutomationTrigger::Schedule(trigger)],
            })
            .await
            .expect("breakable automation should be created");
    }

    /// Seed a quota-park terminal run (fork, fabro-986b): blocked on the
    /// quota-rate-limit reason, concluded, with a rate_limit failure
    /// signature the breaker/gate classify through `is_quota_park`.
    pub(crate) async fn park_run_with_signature(state: &AppState, run_id: &RunId, signature: &str) {
        use fabro_types::outcome::{FailureCategory, FailureDetail};
        use fabro_types::{Conclusion, FailureReason, FailureSignature, RunFailure, RunStatus};

        // The parked row must stay attached to its automation for the
        // breaker/gate windows (`list_terminal_for_automation` keys on it).
        let automation = Some(fabro_types::AutomationRef {
            id:              "quota-recheck".to_string(),
            name:            Some("quota-recheck".to_string()),
            trigger_id:      Some("quota-recheck".to_string()),
            workflow_source: None,
        });

        // Fork park taxonomy (fabro-e566/986b): quota-class signatures end
        // as a resumable BLOCKED park; non-quota soft stops park too
        // (work#1995: a soft stop parks blocked(soft_stop) on the first
        // strike — non-terminal, never a breaker strike; the gear-wedge
        // protection rides the engine-side automation health, work#1931).
        let quota_park = signature.contains("rate_limit");
        let status = if quota_park {
            RunStatus::Blocked {
                blocked_reason: fabro_types::BlockedReason::QuotaRateLimit,
            }
        } else {
            RunStatus::Blocked {
                blocked_reason: fabro_types::BlockedReason::SoftStop,
            }
        };
        let _ = &automation; // used below
        seed_run_row(
            state,
            run_id,
            status,
            automation,
            Some(Conclusion {
                timestamp:            Utc::now(),
                status:               fabro_types::StageOutcome::Failed {
                    retry_requested: false,
                },
                timing:               fabro_types::RunTiming::default(),
                failure:              Some(RunFailure {
                    reason: FailureReason::SoftStop,
                    detail: {
                        let mut detail = FailureDetail::new(
                            format!("provider outage: {signature}"),
                            FailureCategory::TransientInfra,
                        );
                        detail.signature =
                            Some(FailureSignature(format!("api_transient|{signature}")));
                        detail
                    },
                }),
                final_git_commit_sha: None,
                stages:               Vec::new(),
                usage:                None,
                diff:                 fabro_types::RunDiff::default(),
                total_retries:        0,
            }),
        )
        .await;
    }

    /// Petri-native run-row seeding for breaker/gate tests: writes a
    /// projection-shaped runs row directly, the way the projector does.
    /// `conclusion` carries the terminal failure (reason + signature) the
    /// breaker reads; a terminal `status` with a conclusion marks the row
    /// terminal-with-completed for the quota-park visibility rule.
    pub(crate) async fn seed_run_row(
        state: &AppState,
        run_id: &RunId,
        status: fabro_types::RunStatus,
        automation: Option<fabro_types::AutomationRef>,
        conclusion: Option<fabro_types::Conclusion>,
    ) {
        use std::collections::HashMap;

        let mut projection = fabro_types::RunProjection::new(
            "breaker seed".to_string(),
            fabro_types::RunSpec {
                run_id: *run_id,
                settings: fabro_types::WorkflowSettings::default(),
                graph: fabro_types::RunGraph::new("test"),
                graph_source: None,
                workflow_slug: Some("test-workflow".to_string()),
                workflow_version_id: None,
                target: None,
                automation,
                source_directory: None,
                labels: HashMap::new(),
                provenance: fabro_types::test_support::test_run_provenance(),
                definition_blob: None,
                spec_blob: None,
                git: None,
                fork_source_ref: None,
                admission: fabro_types::PetriAdmission::default(),
            },
            Utc::now(),
        );
        projection.status = status;
        projection.conclusion = conclusion;
        let pool = state.stores.run_summaries.pool();
        let mut tx = pool.begin().await.expect("test tx should begin");
        fabro_store::RunSummaryStore::write_petri_run_row_on_connection(
            &mut tx,
            run_id,
            &projection,
        )
        .await
        .expect("seeded run row should write");
        tx.commit().await.expect("seed tx should commit");
    }

    pub(crate) fn breaker_test_state(
        materializer: TestAutomationRunMaterializer,
    ) -> (Arc<AppState>, CapturedBreakerNotices) {
        let notices = CapturedBreakerNotices::default();
        let state = TestAppStateBuilder::new()
            .env_lookup(|_| None)
            .vault_entries([(EnvVars::OPENAI_API_KEY, "test-openai-api-key")])
            .automation_materializer(materializer)
            .automation_breaker_notifier(std::sync::Arc::new(notices.clone()))
            .build();
        (state, notices)
    }

    /// Drive one terminal failure onto a fired run, with a failure-detail
    /// signature exactly like the run-level breaker records.
    /// Drive one terminal success onto a fired run.
    pub(crate) fn stored_breaker_trigger(
        automation: &Automation,
    ) -> fabro_automation::ScheduleTrigger {
        automation
            .triggers
            .iter()
            .find_map(|trigger| match trigger {
                AutomationTrigger::Schedule(trigger) => Some(trigger.clone()),
                AutomationTrigger::Api(_) => None,
            })
            .expect("automation should keep its schedule trigger")
    }

    pub(crate) fn due_minute(minute: u32) -> DateTime<Utc> {
        dt(&format!("2026-05-29T00:{minute:02}:00Z"))
    }

    #[tokio::test]
    async fn workflow_source_failure_creates_and_starts_no_scheduled_run() {
        let materializer = TestAutomationRunMaterializer::fail_invalid_workflow_source();
        let state = test_state_with_materializer(materializer.clone());
        create_automation_with_source(
            state.as_ref(),
            "failing-source",
            "failing-source",
            Some(AutomationGitWorkflowSource {
                repo:   "fabro-sh/workflows".to_string(),
                branch: "main".to_string(),
                tag:    None,
                sha:    None,
            }),
            vec![schedule_trigger("schedule", "* * * * *", true)],
        )
        .await;
        let mut planner = AutomationSchedulePlanner::default();

        run_due_schedules_once(Arc::clone(&state), &mut planner, prime_time()).await;
        run_due_schedules_once(Arc::clone(&state), &mut planner, first_due_time()).await;

        assert!(stored_runs(state.as_ref()).await.is_empty());
        assert_eq!(materializer.captured_inputs().len(), 1);
    }

    // --- fabro-79d8: automation-lag watchdog integration tests ---

    /// One enabled "* * * * *" automation with an explicit Fire overlap
    /// policy (so a follow-up fire is not suppressed by the non-terminal
    /// first run) and one fired run pinning the newest-run timestamp.
    async fn lag_watchdog_primed_state() -> (Arc<AppState>, AutomationSchedulePlanner) {
        let materializer = succeeding_materializer();
        let state = test_state_with_materializer(materializer);
        create_automation_full(
            state.as_ref(),
            "lagging",
            "Lagging",
            None,
            Some(fabro_automation::AutomationOverlapPolicy::Fire),
            vec![schedule_trigger("schedule", "* * * * *", true)],
        )
        .await;
        let mut planner = AutomationSchedulePlanner::default();
        run_due_schedules_once(Arc::clone(&state), &mut planner, prime_time()).await;
        run_due_schedules_once(Arc::clone(&state), &mut planner, first_due_time()).await;
        assert_eq!(stored_runs(state.as_ref()).await.len(), 1);
        (state, planner)
    }

    async fn newest_run_at(state: &AppState) -> DateTime<Utc> {
        stored_runs_chronological(state)
            .await
            .last()
            .expect("at least one stored run")
            .timestamps
            .created_at
    }

    async fn lag_watchdog_automations(state: &AppState) -> Vec<Automation> {
        state
            .automation_store()
            .list()
            .await
            .expect("test automations should load")
    }

    #[tokio::test]
    async fn automation_lag_watchdog_alerts_after_more_than_two_missed_slots() {
        let (state, _planner) = lag_watchdog_primed_state().await;
        let newest_run_at = newest_run_at(state.as_ref()).await;
        let mut watchdog = AutomationLagWatchdog::default();

        // At exactly two missed minute boundaries the threshold ("exceeds
        // 2 slot intervals") is not crossed yet.
        let two_slots = newest_run_at + chrono::Duration::minutes(2);
        let automations = lag_watchdog_automations(state.as_ref()).await;
        assert!(
            check_automation_lag(state.as_ref(), &mut watchdog, &automations, two_slots)
                .await
                .is_empty()
        );

        // Four missed boundaries: the warn path fires with the full lag
        // picture (automation id, expression, expected vs newest run time).
        let stalled = newest_run_at + chrono::Duration::minutes(4);
        let alerts =
            check_automation_lag(state.as_ref(), &mut watchdog, &automations, stalled).await;
        assert_eq!(alerts.len(), 1);
        let alert = &alerts[0];
        assert_eq!(alert.automation_id.as_str(), "lagging");
        assert_eq!(alert.trigger_id.as_str(), "schedule");
        assert_eq!(alert.expression, "* * * * *");
        assert_eq!(alert.newest_run_at, Some(newest_run_at));
        assert!(alert.expected_at <= stalled);
        assert!(alert.expected_at > newest_run_at);
        assert!(alert.lag >= chrono::Duration::minutes(3));
        assert!(alert.missed_slots > 2);
    }

    #[tokio::test]
    async fn automation_lag_watchdog_alerts_once_per_episode_and_rearms_after_a_fire() {
        let (state, mut planner) = lag_watchdog_primed_state().await;
        let first_run_at = newest_run_at(state.as_ref()).await;
        let mut watchdog = AutomationLagWatchdog::default();

        // Episode opens: one alert.
        let automations = lag_watchdog_automations(state.as_ref()).await;
        assert_eq!(
            check_automation_lag(
                state.as_ref(),
                &mut watchdog,
                &automations,
                first_run_at + chrono::Duration::minutes(4)
            )
            .await
            .len(),
            1
        );
        // Still stalled on the next tick: the latch suppresses repeats.
        assert!(
            check_automation_lag(
                state.as_ref(),
                &mut watchdog,
                &automations,
                first_run_at + chrono::Duration::minutes(5)
            )
            .await
            .is_empty()
        );

        // The automation catches up: a fresh fire moves the newest-run
        // timestamp, silently re-arming the latch.
        run_due_schedules_once(Arc::clone(&state), &mut planner, second_due_time()).await;
        assert_eq!(stored_runs(state.as_ref()).await.len(), 2);
        let second_run_at = newest_run_at(state.as_ref()).await;
        assert!(
            check_automation_lag(
                state.as_ref(),
                &mut watchdog,
                &automations,
                second_run_at + chrono::Duration::seconds(30)
            )
            .await
            .is_empty()
        );

        // A NEW stall after the catch-up alerts again (re-armed).
        assert_eq!(
            check_automation_lag(
                state.as_ref(),
                &mut watchdog,
                &automations,
                second_run_at + chrono::Duration::minutes(4)
            )
            .await
            .len(),
            1
        );
    }

    /// denkhaus/work#1459 (red-first): a held line — the provider-window
    /// gate closed — records no run and no `last_error` by design (the
    /// work#1162 contract), so the lag watchdog WARNs a schedule stall
    /// for a quiet whose cause is known. The quiet-cause verdict
    /// classifies the line `held` first, and the watchdog stays silent.
    #[tokio::test]
    async fn automation_lag_watchdog_stays_silent_for_a_provider_window_hold() {
        let (state, _planner) = lag_watchdog_primed_state().await;
        let newest_run_at = newest_run_at(state.as_ref()).await;
        state
            .automation_store()
            .apply_schedule_provider_window(
                &fabro_automation::AutomationId::new("lagging").unwrap(),
                &fabro_automation::AutomationTriggerId::new("schedule").unwrap(),
                Some(&fabro_automation::ProviderWindowState {
                    providers: vec![fabro_automation::ProviderWindowFact {
                        provider:      "zai".to_string(),
                        window:        fabro_automation::ProviderWindowKind::Closed,
                        last_probe_at: newest_run_at,
                        next_probe_at: newest_run_at + chrono::Duration::minutes(10),
                    }],
                }),
            )
            .await
            .unwrap();
        let mut watchdog = AutomationLagWatchdog::default();
        let automations = lag_watchdog_automations(state.as_ref()).await;

        // Four missed boundaries: the lag math alone would alert, but the
        // hold explains the quiet — the watchdog must not WARN.
        let alerts = check_automation_lag(
            state.as_ref(),
            &mut watchdog,
            &automations,
            newest_run_at + chrono::Duration::minutes(4),
        )
        .await;
        assert!(
            alerts.is_empty(),
            "a held line must not WARN a schedule stall: {alerts:?}"
        );
    }

    /// fabro-f1a9 fire gate: a scheduled fire whose work-project binding is
    /// missing, unknown, or unwired creates no run and never reaches the
    /// materializer — the overnight outage class (a run burning against a
    /// dead tracker binding) must be impossible. Binding the same
    /// automation fires on the next tick, so the gate refuses only dead
    /// bindings.
    #[tokio::test]
    async fn a_fire_with_a_dead_work_project_binding_creates_no_run() {
        let materializer = succeeding_materializer();
        let state = test_state_with_materializer(materializer.clone());
        seed_work_project(state.as_ref()).await;
        for (id, work_project) in [
            ("unbound", None),
            ("unknown", Some("absent".to_owned())),
            ("unwired", Some("blank".to_owned())),
        ] {
            state
                .automation_store()
                .create(AutomationDraft {
                    work_project,
                    on_overlap: None,
                    id: AutomationId::new(id).expect("test id is valid"),
                    name: id.to_owned(),
                    description: None,
                    environment_id: Some("default".to_owned()),
                    target: target(),
                    workflow: "workflow.fabro".to_owned(),
                    workflow_source: None,
                    triggers: vec![schedule_trigger("schedule", "* * * * *", true)],
                })
                .await
                .expect("test automation should be created");
        }
        state
            .stores
            .work
            .upsert_project(&fabro_work::WorkProject {
                project_id:               "blank".to_owned(),
                display_name:             "Blank".to_owned(),
                tracker_provider:         String::new(),
                tracker_repo:             String::new(),
                target_repo:              None,
                project_label:            "project:blank".to_owned(),
                lane_labels:              std::collections::BTreeMap::new(),
                claim_label_prefix:       "fabro:run:".to_owned(),
                claim_comment_enabled:    false,
                backpressure_open_pr_cap: 0,
            })
            .await
            .expect("blank project stores");

        let mut planner = AutomationSchedulePlanner::default();
        run_due_schedules_once(Arc::clone(&state), &mut planner, prime_time()).await;
        run_due_schedules_once(Arc::clone(&state), &mut planner, first_due_time()).await;

        assert!(stored_runs(state.as_ref()).await.is_empty());
        assert!(materializer.captured_inputs().is_empty());

        // Positive control: the same schedule bound to the wired project
        // fires on the next tick — the gate refuses dead bindings only.
        let bound = state
            .automation_store()
            .get(&AutomationId::new("unbound").expect("id is valid"))
            .await
            .expect("automations load")
            .expect("unbound automation exists");
        state
            .automation_store()
            .replace(&bound.id, &bound.revision, AutomationReplace {
                work_project:    Some("fabro".to_owned()),
                name:            bound.name.clone(),
                description:     bound.description.clone(),
                environment_id:  bound.environment_id.clone(),
                on_overlap:      bound.on_overlap,
                target:          bound.target.clone(),
                workflow:        bound.workflow.clone(),
                workflow_source: bound.workflow_source.clone(),
                triggers:        bound.triggers.clone(),
            })
            .await
            .expect("binding the automation replaces it");
        run_due_schedules_once(Arc::clone(&state), &mut planner, second_due_time()).await;

        assert_eq!(stored_runs(state.as_ref()).await.len(), 1);
        assert_eq!(materializer.captured_inputs().len(), 1);
    }

    /// denkhaus/work#1510 (the #1143 wedge class): a tick evaluation that
    /// hangs forever must be DROPPED at its bound, returning control to the
    /// loop — the fork.30/fork.32/fork.44 incidents all had the loop parked
    /// inside the body while the HTTP API kept serving. A never-resolving
    /// future under a short bound returns false instead of parking.
    #[tokio::test]
    async fn a_hanging_scheduler_tick_is_dropped_at_its_bound() {
        let started = std::time::Instant::now();
        let completed = bounded_scheduler_tick_with_bound(
            std::future::pending::<()>(),
            Duration::from_millis(50),
        )
        .await;
        assert!(
            !completed,
            "a hanging tick must be dropped at the bound, not park the loop"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the bound must actually release the caller"
        );
    }

    /// The completed-tick control for the pin above: a tick that finishes
    /// inside its bound reports completion.
    #[tokio::test]
    async fn a_completing_scheduler_tick_reports_completion() {
        let completed = bounded_scheduler_tick_with_bound(async {}, Duration::from_secs(5)).await;
        assert!(completed, "a completing tick must report completion");
    }

    /// Source-level pin (the fork_line_recovery scheduler-call pin
    /// precedent): the spawned loop must route its tick evaluation through
    /// the bound — an unbounded call of `scheduler_tick` would reintroduce
    /// the wedge class one refactor away.
    #[test]
    fn the_spawned_loop_bounds_the_whole_tick_evaluation() {
        let source = include_str!("automation_scheduler.rs");
        assert!(
            source.contains("bounded_scheduler_tick(scheduler_tick("),
            "spawn_automation_scheduler must run scheduler_tick under the \
             tick bound (work#1510): an unbounded tick body is the wedge class"
        );
        assert!(
            source.contains("const AUTOMATION_SCHEDULER_TICK_TIMEOUT"),
            "the tick bound must stay a named constant"
        );
    }
}
