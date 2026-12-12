//! Automation schedule-trigger health alarms (denkhaus/work#1931).
//!
//! Every scheduler pass, after firing, each schedule trigger's DECLARED
//! health policy is evaluated over the run history and the trigger's own
//! facts (the same evaluation the status door stamps the read model
//! with). A trigger entering one of the two ALARM states — `stalled`
//! (the silent stall) or `hung` (a run past the declared lap-latency
//! window, work#1438) — trips: one WARN event (log-ingesting monitors
//! see it) plus exactly ONE aggregated notification for the episode,
//! the breaker's precedent (fabro-3d97). The latch re-arms when the
//! trigger leaves the alarm.
//!
//! The facility is deliberately read-only: NO auto-repair actuator. Any
//! fire/reset action from a run remains needs-user (ADR-0019) — the
//! notification names the state and the facts, a human decides.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use fabro_automation::{
    ActiveRunFact, Automation, AutomationId, AutomationTriggerId, HealthFacts, ScheduleHealth,
};
use fabro_slack::blocks as slack_blocks;
use fabro_types::{Run, RunStatus};
use tracing::{error, warn};

use super::AppState;

/// Facts about one health alarm trip, for logging and the aggregated
/// notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HealthAlarmNotice {
    pub automation_id:   AutomationId,
    pub automation_name: String,
    pub trigger_id:      AutomationTriggerId,
    /// The alarm state (`stalled` or `hung`).
    pub state:           ScheduleHealth,
    /// For `stalled`: the creation time of the newest succeeded run,
    /// if any (the age the alarm names).
    pub last_success:    Option<DateTime<Utc>>,
    /// For `hung`: the in-flight lap's run id and creation time.
    pub active_run:      Option<ActiveRunFact>,
    pub detected_at:     DateTime<Utc>,
}

/// Sink for health-alarm notifications. The production implementation
/// posts one aggregated Slack lifecycle message; tests install a
/// capturing sink. Two facilities post through this one path: the
/// automation triggers' declared-policy alarms (denkhaus/work#1931)
/// and the flow plane's pass-age alarm (denkhaus/work#2170).
#[async_trait]
pub(crate) trait AutomationHealthNotifier: Send + Sync {
    async fn notify_health_alarm(&self, notice: &HealthAlarmNotice);

    /// The flow plane's pass-age alarm (denkhaus/work#2170): the same
    /// one-aggregated-message-per-episode discipline, for the server
    /// loop the trigger facility cannot see.
    async fn notify_flow_plane_alarm(&self, notice: &super::line_health::FlowPlaneAlarmNotice);
}

/// Episode-latched health evaluation over the automation set: one alarm
/// per trigger per episode — the latch re-arms when the trigger leaves
/// the alarm state (a new run, a fresh skip, a re-enable, a pause).
#[derive(Debug, Default)]
pub(crate) struct AutomationHealthWatchdog {
    /// The alarm state each trigger is currently latched in (empty for
    /// triggers not alarming).
    latched: HashMap<(AutomationId, AutomationTriggerId), ScheduleHealth>,
}

impl AutomationHealthWatchdog {
    /// Pure decision pass over the current automation set. `facts`
    /// carries the run-history facts per automation id.
    fn check(
        &mut self,
        automations: &[Automation],
        facts: &HashMap<String, HealthFacts>,
    ) -> Vec<HealthAlarmNotice> {
        let mut notices = Vec::new();
        for automation in automations {
            let Some(facts) = facts.get(automation.id.as_str()) else {
                continue;
            };
            for trigger in automation.enabled_schedule_triggers() {
                let key = (automation.id.clone(), trigger.id.clone());
                let state =
                    ScheduleHealth::evaluate(trigger, automation.last_error.as_deref(), facts);
                if !state.is_some_and(ScheduleHealth::is_alarm) {
                    self.latched.remove(&key);
                    continue;
                }
                let state = state.expect("the alarm predicate was just checked");
                // One alarm per episode: only a transition INTO the alarm
                // state trips (a latch flip between the two alarm arms —
                // stalled into hung — is a new episode too).
                if self.latched.get(&key) == Some(&state) {
                    continue;
                }
                self.latched.insert(key, state);
                notices.push(HealthAlarmNotice {
                    automation_id: automation.id.clone(),
                    automation_name: automation.name.clone(),
                    trigger_id: trigger.id.clone(),
                    state,
                    last_success: facts.last_success,
                    active_run: facts.active_run.clone(),
                    detected_at: facts.now,
                });
            }
        }
        // Drop latches for automations that no longer exist.
        let live: std::collections::HashSet<&AutomationId> = automations
            .iter()
            .map(|automation| &automation.id)
            .collect();
        self.latched.retain(|(id, _), _| live.contains(id));
        notices
    }
}

/// Whether a run summary counts as an in-flight lap for health facts:
/// the in-flight status kinds minus the concluded quota park (the same
/// set the overlap guard's `active_run_for_automation` excludes, a
/// blocked row with a conclusion is settled, not active).
fn run_is_active(run: &Run) -> bool {
    match run.lifecycle.status {
        RunStatus::Blocked { .. } => run.lifecycle.conclusion_failure.is_none(),
        status => status.kind().is_in_flight(),
    }
}

/// Whether an in-flight lap waits on a human gate (blocked or paused):
/// in flight, but never eligible for the hung alarm (ADR-0045 — parked
/// runs are waiting states).
fn run_is_gated(run: &Run) -> bool {
    matches!(
        run.lifecycle.status,
        RunStatus::Blocked { .. } | RunStatus::Paused { .. }
    )
}

/// Build the per-automation health facts from the run history (the same
/// `list_all` read the quiet-cause stamp and the lag watchdog use).
pub(crate) fn health_facts_from_runs(
    automations: &[Automation],
    runs: &[Run],
    now: DateTime<Utc>,
) -> HashMap<String, HealthFacts> {
    let mut last_success: HashMap<String, DateTime<Utc>> = HashMap::new();
    let mut newest_attempt: HashMap<String, DateTime<Utc>> = HashMap::new();
    let mut active_run: HashMap<String, ActiveRunFact> = HashMap::new();
    for run in runs {
        let Some(automation_ref) = &run.automation else {
            continue;
        };
        let created_at = run.timestamps.created_at;
        let attempt = newest_attempt
            .entry(automation_ref.id.clone())
            .or_insert(created_at);
        if created_at > *attempt {
            *attempt = created_at;
        }
        if matches!(run.lifecycle.status, RunStatus::Succeeded { .. }) {
            let success = last_success
                .entry(automation_ref.id.clone())
                .or_insert(created_at);
            if created_at > *success {
                *success = created_at;
            }
        }
        if run_is_active(run)
            && active_run
                .get(&automation_ref.id)
                .is_none_or(|current| created_at > current.created_at)
        {
            active_run.insert(automation_ref.id.clone(), ActiveRunFact {
                run_id: run.id.to_string(),
                created_at,
                gated: run_is_gated(run),
            });
        }
    }
    automations
        .iter()
        .map(|automation| {
            let key = automation.id.to_string();
            (key.clone(), HealthFacts {
                now,
                active_run: active_run.get(&key).cloned(),
                last_success: last_success.get(&key).copied(),
                newest_attempt: newest_attempt.get(&key).copied(),
            })
        })
        .collect()
}

/// Drive one health pass against the live stores: the run history, the
/// pure decision pass, one WARN event per trip plus one aggregated
/// notification per episode. Returns the trips so tests can assert
/// them without scraping log output.
pub(crate) async fn check_automation_health(
    state: &AppState,
    watchdog: &mut AutomationHealthWatchdog,
    automations: &[Automation],
    now: DateTime<Utc>,
) -> Vec<HealthAlarmNotice> {
    let runs = match state.stores.run_summaries.list_all(now).await {
        Ok(runs) => runs,
        Err(err) => {
            warn!(error = ?err, "Automation health watchdog could not list runs");
            return Vec::new();
        }
    };
    let facts = health_facts_from_runs(automations, &runs, now);
    let notices = watchdog.check(automations, &facts);
    for notice in &notices {
        warn!(
            automation_id = %notice.automation_id,
            trigger_id = %notice.trigger_id,
            state = %notice.state,
            last_success = ?notice.last_success,
            active_run = ?notice.active_run.as_ref().map(|run| run.run_id.as_str()),
            "Automation health alarm: declared policy tripped (denkhaus/work#1931 — no auto-repair, needs-user per ADR-0019)"
        );
        if let Some(notifier) = state.automation_health_notifier.as_ref() {
            notifier.notify_health_alarm(notice).await;
        }
    }
    notices
}

/// Production notifier: ONE aggregated Slack lifecycle message per trip
/// episode, posted to the configured default channel when the Slack
/// integration is enabled — the breaker's precedent.
pub(crate) struct SlackHealthNotifier {
    service: Arc<super::SlackService>,
}

impl SlackHealthNotifier {
    pub(super) fn new(service: Arc<super::SlackService>) -> Self {
        Self { service }
    }
}

#[async_trait]
impl AutomationHealthNotifier for SlackHealthNotifier {
    async fn notify_health_alarm(&self, notice: &HealthAlarmNotice) {
        let Some(channel) = self.service.default_channel.clone() else {
            tracing::info!(
                automation_id = %notice.automation_id,
                "Slack has no default channel; automation health alarm not posted",
            );
            return;
        };
        let blocks = slack_blocks::automation_health_alarm_blocks(
            &slack_blocks::AutomationHealthAlarmBlocks {
                automation_id:    notice.automation_id.as_str(),
                automation_label: &notice.automation_name,
                trigger_id:       notice.trigger_id.as_str(),
                state:            &notice.state.to_string(),
                last_success:     notice.last_success,
                active_run:       notice.active_run.as_ref().map(|run| run.run_id.as_str()),
                lap_age:          notice
                    .active_run
                    .as_ref()
                    .map(|run| (notice.detected_at - run.created_at).num_minutes()),
            },
        );
        if let Err(err) = self.service.post_breaker_message(&channel, &blocks).await {
            error!(
                automation_id = %notice.automation_id,
                error = ?err,
                "Failed to post automation health alarm notification",
            );
        }
    }

    async fn notify_flow_plane_alarm(&self, notice: &super::line_health::FlowPlaneAlarmNotice) {
        let Some(channel) = self.service.default_channel.clone() else {
            tracing::info!(
                component = notice.component,
                "Slack has no default channel; flow plane alarm not posted",
            );
            return;
        };
        let blocks = slack_blocks::flow_plane_alarm_blocks(&slack_blocks::FlowPlaneAlarmBlocks {
            component:            notice.component,
            state:                &notice.state.to_string(),
            last_pass:            notice.last_pass_at,
            pass_age:             notice.pass_age_minutes,
            stall_window_minutes: notice.stall_window_minutes,
        });
        if let Err(err) = self.service.post_breaker_message(&channel, &blocks).await {
            error!(
                component = notice.component,
                error = ?err,
                "Failed to post flow plane alarm notification",
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use fabro_automation::{
        ActiveRunFact, Automation, AutomationTrigger, AutomationTriggerId, ScheduleHealthPolicy,
        ScheduleTrigger,
    };

    use super::{AutomationHealthWatchdog, HealthFacts, ScheduleHealth};

    fn now() -> chrono::DateTime<chrono::Utc> {
        chrono::Utc.with_ymd_and_hms(2026, 12, 7, 9, 15, 0).unwrap()
    }

    fn trigger(id: &str, policy: Option<ScheduleHealthPolicy>) -> ScheduleTrigger {
        ScheduleTrigger {
            id:                AutomationTriggerId::new(id).unwrap(),
            enabled:           true,
            expression:        "*/15 * * * *".to_string(),
            breaker_threshold: None,
            breaker:           None,
            provider_window:   None,
            skip:              None,
            quiet_cause:       None,
            health_policy:     policy,
            enabled_at:        None,
            health:            None,
        }
    }

    fn automation(triggers: Vec<ScheduleTrigger>) -> Automation {
        serde_json::from_value::<Automation>(serde_json::json!({
            "id": "merger",
            "revision": "1".repeat(64),
            "name": "Merger",
            "description": null,
            "environment_id": "toolchain",
            "last_error": null,
            "target": { "kind": "git", "repo": "denkhaus/fabro", "branch": "denkhaus" },
            "workflow": "merge",
            "triggers": triggers
                .into_iter()
                .map(AutomationTrigger::Schedule)
                .collect::<Vec<_>>(),
        }))
        .unwrap()
    }

    /// A fully dark line (no runs) with a tight stall policy: the first
    /// pass trips, the second is silent (one alarm per episode), and a
    /// run appearing re-arms the latch so a later dark trip alarms
    /// again.
    #[test]
    fn one_alarm_per_stall_episode_and_the_latch_re_arms() {
        let automations = vec![automation(vec![trigger(
            "schedule",
            Some(ScheduleHealthPolicy {
                stall_intervals:     Some(1),
                grace_minutes:       Some(1),
                lap_latency_minutes: None,
            }),
        )])];
        let facts = |last_success: Option<chrono::DateTime<chrono::Utc>>| {
            std::iter::once(("merger".to_string(), HealthFacts {
                now: now(),
                active_run: None,
                last_success,
                newest_attempt: last_success,
            }))
            .collect()
        };

        let mut watchdog = AutomationHealthWatchdog::default();
        let dark = facts(None);
        let first = watchdog.check(&automations, &dark);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].state, ScheduleHealth::Stalled);

        // The same episode stays silent.
        let second = watchdog.check(&automations, &dark);
        assert!(second.is_empty(), "one alarm per episode: {second:?}");

        // Activity re-arms: a success, then dark again trips once more.
        let healthy = facts(Some(now() - chrono::Duration::minutes(5)));
        assert!(watchdog.check(&automations, &healthy).is_empty());
        let rearmed = watchdog.check(&automations, &dark);
        assert_eq!(rearmed.len(), 1, "the latch re-armed on activity");
    }

    /// The hung alarm: a run in flight past the declared lap latency
    /// trips; a gated lap never does (ADR-0045).
    #[test]
    fn a_hung_lap_trips_and_a_gated_lap_never_does() {
        let automations = vec![automation(vec![trigger(
            "schedule",
            Some(ScheduleHealthPolicy {
                stall_intervals:     None,
                grace_minutes:       Some(1),
                lap_latency_minutes: Some(30),
            }),
        )])];
        let facts = |run_id: &str, minutes: i64, gated: bool| {
            std::iter::once(("merger".to_string(), HealthFacts {
                now:            now(),
                active_run:     Some(ActiveRunFact {
                    run_id: run_id.to_string(),
                    created_at: now() - chrono::Duration::minutes(minutes),
                    gated,
                }),
                last_success:   None,
                newest_attempt: Some(now() - chrono::Duration::minutes(minutes)),
            }))
            .collect()
        };

        let mut watchdog = AutomationHealthWatchdog::default();
        let hung = watchdog.check(&automations, &facts("run-1", 31, false));
        assert_eq!(hung.len(), 1);
        assert_eq!(hung[0].state, ScheduleHealth::Hung);
        assert_eq!(
            hung[0].active_run.as_ref().map(|run| run.run_id.as_str()),
            Some("run-1")
        );

        assert!(
            watchdog
                .check(&automations, &facts("run-2", 31, true))
                .is_empty(),
            "a gated lap never trips the hung alarm"
        );
    }
}
