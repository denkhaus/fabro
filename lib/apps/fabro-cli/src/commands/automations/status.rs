use std::time::Duration;

use anyhow::Result;
use chrono::{DateTime, Utc};
use cli_table::format::{Border, Separator};
use cli_table::{Cell, CellStruct, Style, Table};
use fabro_api::types;
use fabro_automation::{
    ProviderWindowKind, QuietCause, ScheduleSkipReason, ScheduleSkipState, ScheduleTrigger,
    TICK_WINDOW_INTERVALS,
};
use fabro_types::{Run, RunStatus};
use fabro_util::terminal::Styles;
use tokio::time::sleep;

use super::{cron_interval, schedule_triggers};
use crate::args::AutomationsStatusArgs;
use crate::command_context::CommandContext;
use crate::shared::print_json_pretty;

/// Re-check interval for `--watch`.
const WATCH_INTERVAL_SECS: u64 = 30;

pub(super) async fn status_command(
    args: &AutomationsStatusArgs,
    ctx: &CommandContext,
) -> Result<()> {
    loop {
        let drift = status_snapshot(ctx).await?;
        if ctx.json_output() {
            let rows: Vec<serde_json::Value> = drift
                .iter()
                .map(|row| {
                    serde_json::json!({
                        "id": row.id,
                        "schedule": row.schedule,
                        "enabled": row.enabled,
                        "last_success": row.last_success,
                        "drift": row.flags,
                        // denkhaus/work#1931: the declared policy's
                        // derived health state per schedule trigger, as
                        // the server stamped it.
                        "health": row.health,
                        // denkhaus/work#2330: every schedule trigger's
                        // runtime read model, as the server stamped it —
                        // the skip record (why the newest slot produced no
                        // run), the breaker, the quiet-cause verdict, the
                        // health state and the enablement. The generated
                        // types serialize themselves; no twin shape.
                        "triggers": row.triggers,
                    })
                })
                .collect();
            print_json_pretty(&rows)?;
        } else {
            render_table(ctx, &drift)?;
        }
        // The wedge alarm rides stderr in BOTH modes so the JSON stream
        // stays parseable while an exterior probe still sees the line.
        if let Some(warning) = wedge_warning(&drift) {
            fabro_util::printerr!(ctx.printer(), "{warning}");
        }

        if !args.watch {
            return Ok(());
        }
        fabro_util::printerr!(
            ctx.printer(),
            "Watching for fire drift; re-checking in {WATCH_INTERVAL_SECS}s (Ctrl-C to exit)."
        );
        sleep(Duration::from_secs(WATCH_INTERVAL_SECS)).await;
    }
}

/// One automation's drift summary row.
#[derive(Clone)]
struct StatusRow {
    id:           String,
    schedule:     String,
    enabled:      bool,
    last_success: Option<DateTime<Utc>>,
    flags:        Vec<String>,
    /// Structured drift signal, derived ONCE beside the flag rendering —
    /// consumers never re-grep the prose (a reword would silently disarm
    /// them).
    fire_drift:   bool,
    /// The derived health state per schedule trigger
    /// (denkhaus/work#1931), as the server stamped it on the read
    /// model: (trigger expression, state name). Rendered as flags for
    /// the two ALARM arms, carried in full for the JSON stream.
    health:       Vec<(String, String)>,
    /// Every schedule trigger's runtime read model
    /// (denkhaus/work#2330): the skip record, the breaker, the
    /// quiet-cause verdict, the health state and the enablement, each
    /// the server's own typed field serialized. Carried for the JSON
    /// stream only.
    triggers:     Vec<serde_json::Value>,
    /// The skip state of every ENABLED schedule trigger that carries a
    /// skip record (denkhaus/work#2330): `idle (worklist_empty, ..)` or
    /// `held by lap (overlap_held, ..)`. Rendered in the status cell
    /// when the drift flags are empty — the record itself names the
    /// state, so an idle schedule never reads as a blank `ok` when the
    /// server's quiet-cause verdict is absent.
    states:       Vec<String>,
}

/// One schedule trigger's runtime read model for the JSON stream
/// (denkhaus/work#2330). The values are the generated types' own
/// fields; absent ones serialize as `null` so the shape is stable.
fn trigger_read_model(schedule: &ScheduleTrigger) -> serde_json::Value {
    serde_json::json!({
        "id": schedule.id,
        "expression": schedule.expression,
        "enabled": schedule.enabled,
        "skip": schedule.skip,
        "breaker": schedule.breaker,
        "quiet_cause": schedule.quiet_cause,
        "health": schedule.health,
        "enabled_at": schedule.enabled_at,
    })
}

/// The state a trigger's skip record names (denkhaus/work#2330):
/// a worklist-empty skip is `idle`, an overlap-held skip is
/// `held by lap` naming the holding run. `None` without a record.
pub(super) fn skip_state(schedule: &ScheduleTrigger) -> Option<String> {
    let skip = schedule.skip.as_ref()?;
    Some(match skip.reason {
        ScheduleSkipReason::WorklistEmpty => {
            format!("idle (worklist_empty, {})", skip.at.to_rfc3339())
        }
        ScheduleSkipReason::OverlapHeld => format!(
            "held by lap (overlap_held, {}, {})",
            skip.held_by_run.as_deref().unwrap_or("<unnamed lap>"),
            skip.at.to_rfc3339()
        ),
    })
}

async fn status_snapshot(ctx: &CommandContext) -> Result<Vec<StatusRow>> {
    let client = ctx.server().await?;
    let automations = client.list_automations().await?;
    let now = Utc::now();
    let mut rows = Vec::new();
    for automation in &automations {
        let schedules: Vec<_> = schedule_triggers(automation).collect();
        let schedule = schedules
            .iter()
            .map(|schedule| schedule.expression.clone())
            .collect::<Vec<_>>()
            .join(" | ");
        let enabled = schedules.iter().any(|schedule| schedule.enabled);

        let runs = if enabled {
            client.list_automation_runs(automation.id.as_str()).await?
        } else {
            Vec::new()
        };

        let flags = drift_flags(automation, &runs, now);
        // The single derivation site: the structured signal is taken from
        // the same flags the table renders.
        let fire_drift = flags.iter().any(|flag| flag.starts_with("fire drift"));
        // The server's derived health states per schedule trigger
        // (denkhaus/work#1931); alarm arms render as flags in
        // `drift_flags`, the full list rides the row.
        let health = schedule_triggers(automation)
            .map(|schedule| {
                (
                    schedule.expression.clone(),
                    schedule
                        .health
                        .map_or_else(|| "unknown".to_string(), |health| health.to_string()),
                )
            })
            .collect::<Vec<_>>();
        // denkhaus/work#2330: the runtime read model rides the row for
        // the JSON stream; the skip state of the enabled triggers
        // renders in the cell when no flag does. A disabled schedule
        // contributes no state — its old record is not its present.
        let triggers = schedule_triggers(automation)
            .map(trigger_read_model)
            .collect::<Vec<_>>();
        let states = schedule_triggers(automation)
            .filter(|schedule| schedule.enabled)
            .filter_map(skip_state)
            .collect::<Vec<_>>();
        rows.push(StatusRow {
            id: automation.id.to_string(),
            schedule,
            enabled,
            last_success: last_success(&runs),
            flags,
            fire_drift,
            health,
            triggers,
            states,
        });
    }
    Ok(rows)
}

/// The drift flag renderer (denkhaus/work#1459): the QUIET-CAUSE
/// CLASSIFICATION is the server-side door's verdict on each schedule
/// trigger (`quiet_cause`) — this renderer only phrases the trigger's own
/// facts per arm. A `held` line (provider window closed), an `idle`
/// line (fresh skip record) and a `held_by_lap` line (a non-terminal
/// lap holds the slots, work#2064) are their own states, never `fire
/// drift` (a held or idle line never counts toward the
/// scheduler-wedge signature);
/// `drift`/`drift_lag` lines render as fire drift, with the
/// attempted-and-failed detail taken from the runs. Breaker counts and
/// `last_error` render additively from their own fields.
fn drift_flags(automation: &types::Automation, runs: &[Run], now: DateTime<Utc>) -> Vec<String> {
    let mut flags = Vec::new();

    for schedule in schedule_triggers(automation).filter(|schedule| schedule.enabled) {
        match schedule.quiet_cause {
            // Provider-window hold (denkhaus/work#1411): fires were never
            // attempted, no run, no error — a known cause, never drift.
            Some(QuietCause::Held) => {
                if let Some(held) = closed_provider_window_flag(schedule) {
                    flags.push(held);
                }
            }
            // Idle (denkhaus/work#1716): the scheduler served the slot and
            // the workflow's declared worklist was empty — a known cause.
            Some(QuietCause::Idle) => {
                if let Some(idle) = idle_flag(schedule) {
                    flags.push(idle);
                }
            }
            // Held by a non-terminal lap (denkhaus/work#2064): the slots
            // fold into the coalesced catch-up holdover (work#1435) — a
            // known cause, never drift; the skip record names the run.
            Some(QuietCause::HeldByLap) => {
                if let Some(held) = overlap_held_flag(schedule) {
                    flags.push(held);
                }
            }
            // Fire drift: `drift` attempts are failing inside the window,
            // `drift_lag` is the never-attempted silent quiet — both count
            // toward the wedge signature.
            Some(QuietCause::Drift | QuietCause::DriftLag) => {
                if let Ok(Some(interval)) = cron_interval(&schedule.expression, now) {
                    flags.push(stalled_fire_flag(
                        schedule,
                        runs,
                        now,
                        interval * TICK_WINDOW_INTERVALS,
                        last_success(runs),
                    ));
                }
            }
            // `disabled` never reaches here (the filter keeps enabled
            // triggers); `breaker`/`last_error` render additively below;
            // `None` is a healthy line.
            Some(QuietCause::Disabled | QuietCause::Breaker | QuietCause::LastError) | None => {}
        }
    }

    // The declared policy's ALARM arms (denkhaus/work#1931): the
    // derived health state rides the trigger read model; `stalled` and
    // `hung` render as their own flags beside fire drift. Benign arms
    // (exempt, grace, in_flight, healthy) stay silent — the `ok` cell
    // already says healthy, and the quiet-cause flags name the known
    // causes.
    for schedule in schedule_triggers(automation) {
        if schedule
            .health
            .is_some_and(fabro_automation::ScheduleHealth::is_alarm)
        {
            flags.push(health_alarm_flag(schedule));
        }
    }

    for schedule in schedule_triggers(automation).filter_map(|schedule| {
        schedule
            .breaker
            .as_ref()
            .filter(|breaker| breaker.consecutive_count > 0)
    }) {
        flags.push(format!(
            "breaker count {} (signature {})",
            schedule.consecutive_count, schedule.signature
        ));
    }

    if let Some(last_error) = &automation.last_error {
        flags.push(format!("last_error: {last_error}"));
    }

    flags
}

/// One ALARM health state's flag (denkhaus/work#1931): `stalled` names
/// the declared window the line produced nothing in; `hung` names the
/// run past the declared lap-latency window. Surfaced beside fire
/// drift — a hung line can look like a healthy in-flight lap to every
/// other signal.
fn health_alarm_flag(schedule: &ScheduleTrigger) -> String {
    match schedule.health {
        Some(fabro_automation::ScheduleHealth::Stalled) => format!(
            "health: stalled — schedule {} enabled but nothing produced within the declared stall \
             window (no run, no skip, no completion)",
            schedule.expression,
        ),
        Some(fabro_automation::ScheduleHealth::Hung) => format!(
            "health: hung — schedule {} has a run that never terminated within the declared \
             lap-latency window",
            schedule.expression,
        ),
        _ => unreachable!("health_alarm_flag only renders the two alarm arms"),
    }
}

/// The provider-window hold state (denkhaus/work#1411): a closed window
/// holds the trigger's scheduled fires — no run is created, no
/// `last_error` is recorded, and the API surface stays fully "armed". The
/// gate's per-trigger read model names the closed providers, so the quiet
/// is surfaced as an explicit hold, deliberately NOT prefixed `fire drift`
/// (a held line never counts toward the scheduler-wedge signature).
fn closed_provider_window_flag(schedule: &ScheduleTrigger) -> Option<String> {
    let closed: Vec<_> = schedule
        .provider_window
        .as_ref()?
        .providers
        .iter()
        .filter(|fact| fact.window == ProviderWindowKind::Closed)
        .collect();
    if closed.is_empty() {
        return None;
    }
    let providers = closed
        .iter()
        .map(|fact| fact.provider.as_str())
        .collect::<Vec<_>>()
        .join(",");
    let next_probe = closed
        .iter()
        .map(|fact| fact.next_probe_at)
        .min()
        .map_or_else(|| "unknown".to_string(), |at| at.to_rfc3339());
    Some(format!(
        "provider window closed: schedule {} fires held (never attempted) by {providers}; next \
         probe {next_probe}",
        schedule.expression,
    ))
}

/// The `idle` state (denkhaus/work#1716): the workflow's declared
/// worklist was empty at the newest slot, so the scheduler skipped it —
/// no run, no error. Deliberately NOT prefixed `fire drift` (an idle
/// line never counts toward the scheduler-wedge signature). Rendered
/// when the door's verdict is `idle`; the record rides the trigger.
fn idle_flag(schedule: &ScheduleTrigger) -> Option<String> {
    let skip: &ScheduleSkipState = schedule.skip.as_ref()?;
    Some(format!(
        "idle: schedule {} skipped at {}, worklist empty",
        schedule.expression,
        skip.at.to_rfc3339(),
    ))
}

/// The `held_by_lap` state (denkhaus/work#2064): a non-terminal lap of
/// the gear holds this schedule's slots — the boundaries fold into the
/// coalesced catch-up holdover (work#1435), and the overlap-held skip
/// record names the holding run. Deliberately NOT prefixed `fire drift`
/// (a held line never counts toward the scheduler-wedge signature).
/// Rendered when the door's verdict is `held_by_lap`; the record rides
/// the trigger.
fn overlap_held_flag(schedule: &ScheduleTrigger) -> Option<String> {
    let skip: &ScheduleSkipState = schedule.skip.as_ref()?;
    let held_by = skip.held_by_run.as_deref().unwrap_or("<unnamed lap>");
    Some(format!(
        "held by lap: schedule {} slots held at {} by run {} (overlap holdover, one catch-up owed)",
        schedule.expression,
        skip.at.to_rfc3339(),
        held_by,
    ))
}

/// One drifted schedule's quiet, classified (denkhaus/work#1411): a run
/// inside the drift window that did not succeed is a fire ATTEMPTED and
/// failed; no run in the window means no fire was ever attempted (a held
/// or silently skipped schedule).
fn stalled_fire_flag(
    schedule: &ScheduleTrigger,
    runs: &[Run],
    now: DateTime<Utc>,
    threshold_seconds: i64,
    last_success: Option<DateTime<Utc>>,
) -> String {
    let window_start = now - chrono::Duration::seconds(threshold_seconds);
    let newest_attempt = runs
        .iter()
        .filter(|run| run.timestamps.created_at >= window_start)
        .max_by_key(|run| run.timestamps.created_at);
    if let Some(run) = newest_attempt {
        return format!(
            "fire drift: schedule {} enabled but fire attempted and failed (last run {} at {})",
            schedule.expression,
            run.lifecycle.status.kind(),
            run.timestamps.created_at.to_rfc3339(),
        );
    }
    format!(
        "fire drift: schedule {} enabled but no fire attempted within {threshold_seconds}s (last \
         success {})",
        schedule.expression,
        last_success.map_or_else(|| "never".to_string(), |success| success.to_rfc3339()),
    )
}

/// Creation time of the most recent succeeded run, if any.
fn last_success(runs: &[Run]) -> Option<DateTime<Utc>> {
    runs.iter()
        .filter(|run| matches!(run.lifecycle.status, RunStatus::Succeeded { .. }))
        .map(|run| run.timestamps.created_at)
        .max()
}

/// The scheduler-wedge signature (denkhaus/work#1143): two or more
/// enabled automations drifting together is the scheduler itself, not
/// the schedules. A row WITHOUT drift is evidence against the wedge
/// only when it fired AFTER the newest drifting fire (the scheduler
/// served it post-silence); a flagless row whose last success is older
/// is simply not due yet (a fresh row, a long cadence) — it neither
/// confirms nor denies. Per-row drift stays in the table; this line is
/// the alarm an exterior probe reads.
fn wedge_warning(rows: &[StatusRow]) -> Option<String> {
    /// Below this count, simultaneous drift is not a scheduler signature.
    const MIN_WEDGE_ROWS: usize = 2;

    let enabled: Vec<&StatusRow> = rows.iter().filter(|row| row.enabled).collect();
    let drifting: Vec<&StatusRow> = enabled
        .iter()
        .copied()
        .filter(|row| row.fire_drift)
        .collect();
    if drifting.len() < MIN_WEDGE_ROWS {
        return None;
    }
    let newest_drift = drifting.iter().filter_map(|row| row.last_success).max();
    let counterexample = enabled.iter().any(|row| {
        !row.fire_drift
            && row
                .last_success
                .is_some_and(|success| Some(success) > newest_drift)
    });
    if counterexample {
        return None;
    }
    Some(format!(
        "ALL {} enabled automations fire-drift together — the scheduler itself may \
         be wedged (a restart re-arms it; denkhaus/work#1143)",
        drifting.len()
    ))
}

fn render_table(ctx: &CommandContext, rows: &[StatusRow]) -> Result<()> {
    let printer = ctx.printer();
    if rows.is_empty() {
        fabro_util::printerr!(printer, "No automations found.");
        return Ok(());
    }

    let styles = Styles::detect_stdout();
    let use_color = styles.use_color;

    let title: Vec<CellStruct> = vec![
        "ID".cell().bold(use_color),
        "SCHEDULE".cell().bold(use_color),
        "ENABLED".cell().bold(use_color),
        "LAST SUCCESS".cell().bold(use_color),
        "STATUS".cell().bold(use_color),
    ];

    let table_rows: Vec<Vec<CellStruct>> = rows
        .iter()
        .map(|row| {
            vec![
                row.id.clone().cell().bold(use_color),
                row.schedule.clone().cell(),
                row.enabled.to_string().cell(),
                row.last_success
                    .map_or_else(|| "never".to_string(), |success| success.to_rfc3339())
                    .cell(),
                // A flagless row names its skip state when a trigger
                // carries one (denkhaus/work#2330): an idle schedule
                // says so instead of reading as a blank `ok`.
                if !row.flags.is_empty() {
                    row.flags.join("; ").cell()
                } else if !row.states.is_empty() {
                    row.states.join("; ").cell()
                } else {
                    "ok".to_string().cell()
                },
            ]
        })
        .collect();

    let color_choice = if use_color {
        cli_table::ColorChoice::Auto
    } else {
        cli_table::ColorChoice::Never
    };
    let table = table_rows
        .table()
        .title(title)
        .color_choice(color_choice)
        .border(Border::builder().build())
        .separator(Separator::builder().build());
    fabro_util::printout!(printer, "{}", table.display()?);

    Ok(())
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};
    use fabro_api::types::Automation;

    use super::{StatusRow, drift_flags, last_success, wedge_warning};

    /// A fixed clock for the skip-record rules: a quarter past the hour.
    fn test_now() -> chrono::DateTime<Utc> {
        chrono::Utc
            .with_ymd_and_hms(2026, 11, 28, 9, 15, 0)
            .unwrap()
    }

    fn row(id: &str, enabled: bool, flags: &[&str]) -> StatusRow {
        StatusRow {
            id: id.to_string(),
            schedule: "*/15 * * * *".to_string(),
            enabled,
            last_success: None,
            flags: flags.iter().map(|flag| (*flag).to_string()).collect(),
            fire_drift: flags.iter().any(|flag| (*flag).starts_with("fire drift")),
            health: Vec::new(),
            triggers: Vec::new(),
            states: Vec::new(),
        }
    }

    fn row_at(id: &str, enabled: bool, flags: &[&str], last_success: Option<&str>) -> StatusRow {
        let mut base = row(id, enabled, flags);
        base.last_success = last_success.map(|at| {
            chrono::DateTime::parse_from_rfc3339(at)
                .expect("test datetime should parse")
                .with_timezone(&Utc)
        });
        base
    }

    /// The Nightly fixture with the schedule trigger's quiet-cause verdict
    /// set (the door's answer this renderer consumes).
    fn automation_json_triggers_quiet(
        last_error: Option<&str>,
        quiet_cause: Option<serde_json::Value>,
    ) -> Automation {
        let mut schedule = serde_json::json!({
            "id": "nightly",
            "type": "schedule",
            "enabled": true,
            "expression": "0 3 * * *",
            "breaker": {
                "signature": "park|dependency-update|boundary",
                "consecutive_count": 2,
                "last_run_id": "01M2ZSYQR4ZM8N6HD67TT3AT3X",
                "paused_at": null
            }
        });
        if let Some(quiet_cause) = quiet_cause {
            schedule["quiet_cause"] = quiet_cause;
        }
        automation_json(
            "nightly-deps",
            "Nightly",
            "dependency-update",
            last_error,
            &schedule,
        )
    }

    /// One automation fixture with the manual trigger plus a single
    /// schedule trigger built from `schedule_trigger`'s raw JSON.
    fn automation_json(
        id: &str,
        name: &str,
        workflow: &str,
        last_error: Option<&str>,
        schedule_trigger: &serde_json::Value,
    ) -> Automation {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "revision": "1111111111111111111111111111111111111111111111111111111111111111",
            "name": name,
            "description": null,
            "environment_id": "toolchain",
            "last_error": last_error,
            "target": { "kind": "git", "repo": "fabro-sh/fabro", "branch": "main" },
            "workflow": workflow,
            "triggers": [
                { "id": "manual", "type": "api", "enabled": true },
                schedule_trigger
            ]
        }))
        .unwrap()
    }

    fn run_json(created_at: &str, status: &serde_json::Value) -> fabro_types::Run {
        serde_json::from_value(serde_json::json!({
            "id": "01M2ZSYQR4ZM8N6HD67TT3AT3X",
            "title": "t",
            "goal": "g",
            "workflow": { "slug": "dependency-update" },
            "created_by": {
                "kind": "user",
                "identity": { "issuer": "https://github.com", "subject": "123" },
                "login": "octocat",
                "auth_method": "github"
            },
            "origin": { "kind": "api" },
            "labels": {},
            "lifecycle": { "status": status, "error": null, "archived": false },
            "models": [],
            "timestamps": { "created_at": created_at },
            "links": { "web": null }
        }))
        .unwrap()
    }

    #[test]
    fn drift_flags_render_breaker_and_last_error_when_the_breaker_is_the_cause() {
        let now = Utc.with_ymd_and_hms(2026, 9, 20, 12, 0, 0).unwrap();
        // The door's verdict for this line is `breaker` (the known cause
        // suppresses the drift arms — denkhaus/work#1459): the renderer
        // phrases the breaker and the recorded error, never a drift flag.
        let automation = automation_json_triggers_quiet(
            Some("scheduler failed"),
            Some(serde_json::json!("breaker")),
        );
        let runs = vec![run_json(
            "2026-09-10T03:00:00Z",
            &serde_json::json!({ "kind": "succeeded", "reason": "completed" }),
        )];

        let flags = drift_flags(&automation, &runs, now);

        assert_eq!(flags.len(), 2);
        assert!(flags[0].contains("breaker count 2"));
        assert!(flags[1].contains("last_error: scheduler failed"));
        assert!(
            !flags.iter().any(|flag| flag.starts_with("fire drift")),
            "a breaker-paused line is a known cause, not drift: {flags:?}"
        );
    }

    /// denkhaus/work#1411 + #1459: the drift flag distinguishes a fire that
    /// was attempted and failed (`drift`) from one that was never attempted
    /// (`drift_lag`) — the verdict carries the arm, the runs carry the
    /// detail.
    #[test]
    fn drift_flags_distinguish_attempted_and_failed_from_never_attempted() {
        let now = Utc.with_ymd_and_hms(2026, 9, 20, 12, 0, 0).unwrap();
        // Newest run inside the drift window failed; the last success
        // predates the window — the schedule DID attempt and failed.
        let runs = vec![
            run_json(
                "2026-09-20T11:00:00Z",
                &serde_json::json!({ "kind": "failed", "reason": "workflow_error" }),
            ),
            run_json(
                "2026-09-10T03:00:00Z",
                &serde_json::json!({ "kind": "succeeded", "reason": "completed" }),
            ),
        ];
        let automation = automation_json_triggers_quiet(None, Some(serde_json::json!("drift")));
        let flags = drift_flags(&automation, &runs, now);
        let drift = flags.iter().find(|flag| flag.starts_with("fire drift"));
        assert!(
            drift.is_some(),
            "the attempted-and-failed quiet is still drift: {flags:?}"
        );
        let drift = drift.expect("the attempted-and-failed quiet is still drift");
        assert!(
            drift.contains("fire attempted and failed (last run failed at 2026-09-20T11:00:00"),
            "an in-window non-succeeded run is an attempted fire: {flags:?}"
        );

        // The never-attempted quiet renders the drift_lag arm: no run in
        // the window at all.
        let automation = automation_json_triggers_quiet(None, Some(serde_json::json!("drift_lag")));
        let flags = drift_flags(&automation, &[], now);
        assert!(
            flags[0].contains("no fire attempted"),
            "the never-attempted quiet says so: {flags:?}"
        );
    }

    /// denkhaus/work#1411: a closed provider window is an explicit hold
    /// state, distinct from drift — fires were never attempted, and the
    /// flag must not carry the `fire drift` prefix (held lines never count
    /// toward the scheduler-wedge signature).
    #[test]
    fn closed_provider_window_is_a_hold_state_not_drift() {
        let now = Utc.with_ymd_and_hms(2026, 11, 17, 16, 25, 0).unwrap();
        let automation = automation_json(
            "adjudicator",
            "Adjudicator",
            "adjudicate",
            None,
            &serde_json::json!({
                "id": "schedule",
                "type": "schedule",
                "enabled": true,
                "expression": "*/15 * * * *",
                "quiet_cause": "held",
                "provider_window": {
                    "providers": [
                        {
                            "provider": "zai",
                            "window": "closed",
                            "last_probe_at": "2026-11-17T16:20:00Z",
                            "next_probe_at": "2026-11-17T16:30:00Z"
                        },
                        {
                            "provider": "openai",
                            "window": "open",
                            "last_probe_at": "2026-11-17T16:20:00Z",
                            "next_probe_at": "2026-11-17T16:30:00Z"
                        }
                    ]
                }
            }),
        );
        // Last success long before the hold: the schedule is quiet, but the
        // closed window — not the scheduler — explains the quiet.
        let runs = vec![run_json(
            "2026-11-17T13:00:00Z",
            &serde_json::json!({ "kind": "succeeded", "reason": "completed" }),
        )];

        let flags = drift_flags(&automation, &runs, now);

        assert_eq!(flags.len(), 1);
        assert!(
            flags[0].starts_with("provider window closed: schedule */15 * * * * fires held"),
            "the hold names the schedule and the state: {flags:?}"
        );
        assert!(
            flags[0].contains("by zai"),
            "only closed providers are named: {flags:?}"
        );
        assert!(
            flags[0].contains("never attempted"),
            "the hold says fires were never attempted: {flags:?}"
        );
        assert!(
            flags[0].contains("next probe 2026-11-17T16:30:00"),
            "the hold carries the next probe time: {flags:?}"
        );
        assert!(
            !flags[0].starts_with("fire drift"),
            "a hold is not drift: {flags:?}"
        );
    }

    /// A schedule fixture carrying a skip record written `minutes_ago`
    /// and the door's verdict for it.
    fn automation_with_skip(minutes_ago: i64, quiet_cause: &str) -> Automation {
        automation_json(
            "merger",
            "Merger",
            "merge",
            None,
            &serde_json::json!({
                "id": "schedule",
                "type": "schedule",
                "enabled": true,
                "expression": "*/15 * * * *",
                "quiet_cause": quiet_cause,
                "skip": {
                    "at": (test_now() - chrono::Duration::minutes(minutes_ago)).to_rfc3339(),
                    "reason": "worklist_empty"
                }
            }),
        )
    }

    /// denkhaus/work#1716 + #1459: an `idle` verdict renders the idle flag
    /// from the skip record — its own flag, never `fire drift` — and idle
    /// rows never raise the wedge alarm.
    #[test]
    fn a_fresh_skip_record_is_idle_not_drift() {
        // Skip written one interval ago, verdict idle.
        let automation = automation_with_skip(15, "idle");
        let runs = vec![run_json(
            "2026-11-27T13:00:00Z",
            &serde_json::json!({ "kind": "succeeded", "reason": "completed" }),
        )];

        let flags = drift_flags(&automation, &runs, test_now());

        assert_eq!(flags.len(), 1, "exactly the idle flag: {flags:?}");
        assert_eq!(
            flags[0],
            format!(
                "idle: schedule */15 * * * * skipped at {}, worklist empty",
                (test_now() - chrono::Duration::minutes(15)).to_rfc3339()
            )
        );
        assert!(
            !flags[0].starts_with("fire drift"),
            "idle is not drift: {flags:?}"
        );
        let row = StatusRow {
            id:           automation.id.to_string(),
            schedule:     "*/15 * * * *".to_string(),
            enabled:      true,
            last_success: last_success(&runs),
            flags:        flags.clone(),
            fire_drift:   flags.iter().any(|flag| flag.starts_with("fire drift")),
            health:       Vec::new(),
            triggers:     Vec::new(),
            states:       Vec::new(),
        };
        assert!(!row.fire_drift);
        assert!(
            wedge_warning(&[row.clone(), row]).is_none(),
            "idle rows never raise the wedge alarm"
        );
    }

    /// denkhaus/work#2330: the skip record alone names the state — a
    /// worklist-empty skip reads `idle (worklist_empty, ..)`, an
    /// overlap-held skip `held by lap (overlap_held, ..)` with the
    /// holding run — regardless of the quiet-cause verdict. Without a
    /// record there is no state.
    #[test]
    fn the_skip_record_names_idle_and_held_by_lap_without_the_quiet_cause() {
        let skipped_at = (test_now() - chrono::Duration::minutes(15)).to_rfc3339();
        let idle = automation_json(
            "triager",
            "Triager",
            "triage",
            None,
            &serde_json::json!({
                "id": "schedule",
                "type": "schedule",
                "enabled": true,
                "expression": "*/15 * * * *",
                "skip": { "at": skipped_at, "reason": "worklist_empty" }
            }),
        );
        let schedule = super::super::schedule_triggers(&idle)
            .next()
            .expect("one schedule");
        assert_eq!(
            super::skip_state(schedule).as_deref(),
            Some(format!("idle (worklist_empty, {skipped_at})").as_str())
        );

        let held = automation_json(
            "merger",
            "Merger",
            "merge",
            None,
            &serde_json::json!({
                "id": "schedule",
                "type": "schedule",
                "enabled": true,
                "expression": "*/15 * * * *",
                "quiet_cause": "held_by_lap",
                "skip": {
                    "at": skipped_at,
                    "reason": "overlap_held",
                    "held_by_run": "01M9R6PEPB32W1R5GDE9H8HGNX"
                }
            }),
        );
        let schedule = super::super::schedule_triggers(&held)
            .next()
            .expect("one schedule");
        assert_eq!(
            super::skip_state(schedule).as_deref(),
            Some(
                format!("held by lap (overlap_held, 01M9R6PEPB32W1R5GDE9H8HGNX, {skipped_at})")
                    .as_str()
            )
        );

        let unskipped = automation_json(
            "merger",
            "Merger",
            "merge",
            None,
            &serde_json::json!({
                "id": "schedule",
                "type": "schedule",
                "enabled": true,
                "expression": "*/15 * * * *",
                "quiet_cause": "drift_lag"
            }),
        );
        let schedule = super::super::schedule_triggers(&unskipped)
            .next()
            .expect("one schedule");
        assert!(
            super::skip_state(schedule).is_none(),
            "no record, no state: the drift flags own the cell"
        );
    }

    /// denkhaus/work#2330: the JSON read model carries every runtime
    /// field of the schedule trigger as the server sent it — the skip
    /// record, the breaker, the quiet-cause verdict, the health state
    /// and the enablement — with `null` where the server sent nothing.
    #[test]
    fn the_trigger_read_model_carries_every_runtime_field() {
        let automation = automation_json(
            "merger",
            "Merger",
            "merge",
            None,
            &serde_json::json!({
                "id": "schedule",
                "type": "schedule",
                "enabled": true,
                "expression": "*/15 * * * *",
                "quiet_cause": "idle",
                "health": "healthy",
                "enabled_at": "2026-11-01T08:00:00Z",
                "skip": { "at": "2026-11-28T09:00:00Z", "reason": "worklist_empty" },
                "breaker": {
                    "signature": "park|merge|boundary",
                    "consecutive_count": 0,
                    "last_run_id": "01M2ZSYQR4ZM8N6HD67TT3AT3X"
                }
            }),
        );
        let schedule = super::super::schedule_triggers(&automation)
            .next()
            .expect("one schedule");
        let model = super::trigger_read_model(schedule);
        assert_eq!(
            model,
            serde_json::json!({
                "id": "schedule",
                "expression": "*/15 * * * *",
                "enabled": true,
                "skip": { "at": "2026-11-28T09:00:00Z", "reason": "worklist_empty" },
                "breaker": {
                    "signature": "park|merge|boundary",
                    "consecutive_count": 0,
                    "last_run_id": "01M2ZSYQR4ZM8N6HD67TT3AT3X"
                },
                "quiet_cause": "idle",
                "health": "healthy",
                "enabled_at": "2026-11-01T08:00:00Z"
            })
        );

        let bare = automation_json(
            "merger",
            "Merger",
            "merge",
            None,
            &serde_json::json!({
                "id": "schedule",
                "type": "schedule",
                "enabled": false,
                "expression": "*/15 * * * *"
            }),
        );
        let schedule = super::super::schedule_triggers(&bare)
            .next()
            .expect("one schedule");
        let model = super::trigger_read_model(schedule);
        for absent in ["skip", "breaker", "quiet_cause", "health", "enabled_at"] {
            assert!(
                model.get(absent).is_some_and(serde_json::Value::is_null),
                "{absent} is present as null when the server sent nothing: {model}"
            );
        }
    }

    /// denkhaus/work#2064: a `held_by_lap` verdict renders the
    /// overlap-held flag from the skip record — naming the holding run,
    /// its own flag, never `fire drift` — and held rows never raise the
    /// wedge alarm.
    #[test]
    fn a_fresh_overlap_held_record_renders_the_holding_lap_not_drift() {
        let automation = automation_json(
            "merger",
            "Merger",
            "merge",
            None,
            &serde_json::json!({
                "id": "schedule",
                "type": "schedule",
                "enabled": true,
                "expression": "*/15 * * * *",
                "quiet_cause": "held_by_lap",
                "skip": {
                    "at": (test_now() - chrono::Duration::minutes(15)).to_rfc3339(),
                    "reason": "overlap_held",
                    "held_by_run": "01M9R6PEPB32W1R5GDE9H8HGNX"
                }
            }),
        );
        let runs = vec![run_json(
            "2026-11-27T13:00:00Z",
            &serde_json::json!({ "kind": "succeeded", "reason": "completed" }),
        )];

        let flags = drift_flags(&automation, &runs, test_now());

        assert_eq!(flags.len(), 1, "exactly the held-by-lap flag: {flags:?}");
        assert!(
            flags[0].starts_with("held by lap: schedule */15 * * * * slots held at"),
            "the flag names the schedule and the hold: {flags:?}"
        );
        assert!(
            flags[0].contains("by run 01M9R6PEPB32W1R5GDE9H8HGNX"),
            "the flag names the holding lap: {flags:?}"
        );
        assert!(
            flags[0].contains("one catch-up owed"),
            "the flag states the work#1435 fire contract: {flags:?}"
        );
        assert!(
            !flags[0].starts_with("fire drift"),
            "a held line is not drift: {flags:?}"
        );
        let row = StatusRow {
            id:           automation.id.to_string(),
            schedule:     "*/15 * * * *".to_string(),
            enabled:      true,
            last_success: last_success(&runs),
            flags:        flags.clone(),
            fire_drift:   flags.iter().any(|flag| flag.starts_with("fire drift")),
            health:       Vec::new(),
            triggers:     Vec::new(),
            states:       Vec::new(),
        };
        assert!(!row.fire_drift);
        assert!(
            wedge_warning(&[row.clone(), row]).is_none(),
            "held-by-lap rows never raise the wedge alarm"
        );
    }

    /// The renderer trusts the door's classification: a skip record the
    /// door classified as stale (`drift_lag`) renders as drift, never as
    /// idle (the staleness decision is the door's, work#1459).
    #[test]
    fn a_stale_skip_record_renders_as_drift() {
        let automation = automation_with_skip(46, "drift_lag");
        let flags = drift_flags(&automation, &[], test_now());

        assert_eq!(flags.len(), 1, "exactly the drift flag: {flags:?}");
        assert!(
            flags[0].starts_with("fire drift"),
            "a stale record is drift again: {flags:?}"
        );
        assert!(
            !flags[0].starts_with("idle"),
            "the stale record is not rendered as idle: {flags:?}"
        );
    }

    /// A schedule the door classified `drift_lag` (no skip record, no
    /// success in the window) renders the drift rule's never-attempted
    /// quiet.
    /// The declared health policy's two ALARM arms
    /// (denkhaus/work#1931) render as their own flags beside fire
    /// drift: `stalled` (the silent stall) and `hung` (a run past the
    /// lap-latency window). Benign arms stay silent.
    #[test]
    fn health_alarm_states_render_as_flags_and_benign_states_stay_silent() {
        let now = Utc.with_ymd_and_hms(2026, 12, 7, 9, 15, 0).unwrap();
        let automation = |health: Option<&str>| {
            automation_json(
                "merger",
                "Merger",
                "merge",
                None,
                &serde_json::json!({
                    "id": "schedule",
                    "type": "schedule",
                    "enabled": true,
                    "expression": "*/15 * * * *",
                    "health": health,
                }),
            )
        };

        // `stalled` rides beside the drift flags (the quiet-cause door
        // says drift_lag for the same line — both surfaces carry it).
        let flags = drift_flags(&automation(Some("stalled")), &[], now);
        assert!(
            flags.iter().any(|flag| flag.starts_with("health: stalled")),
            "the stalled alarm renders: {flags:?}"
        );

        // `hung` renders even though the line is not quiet at all.
        let flags = drift_flags(&automation(Some("hung")), &[], now);
        assert!(
            flags.iter().any(|flag| flag.starts_with("health: hung")),
            "the hung alarm renders: {flags:?}"
        );

        // Benign arms stay silent: a graced, in-flight or healthy line
        // renders no health flag (the quiet-cause flags name causes).
        for health in ["exempt", "grace", "in_flight", "healthy"] {
            let flags = drift_flags(&automation(Some(health)), &[], now);
            assert!(
                !flags.iter().any(|flag| flag.starts_with("health: ")),
                "the {health} arm stays silent: {flags:?}"
            );
        }
    }

    #[test]
    fn no_skip_record_keeps_the_drift_rule() {
        let now = Utc.with_ymd_and_hms(2026, 11, 17, 16, 25, 0).unwrap();
        let automation = automation_json(
            "merger",
            "Merger",
            "merge",
            None,
            &serde_json::json!({
                "id": "schedule",
                "type": "schedule",
                "enabled": true,
                "expression": "*/15 * * * *",
                "quiet_cause": "drift_lag"
            }),
        );
        let flags = drift_flags(&automation, &[], now);

        assert_eq!(flags.len(), 1, "exactly the drift flag: {flags:?}");
        assert!(
            flags[0].starts_with("fire drift: schedule */15 * * * * enabled but no fire attempted"),
            "an unexplained quiet is still drift: {flags:?}"
        );
    }

    #[test]
    fn drift_flags_clean_when_recent_success_and_no_breaker_or_error() {
        let now = Utc.with_ymd_and_hms(2026, 9, 20, 12, 0, 0).unwrap();
        let automation = serde_json::from_value::<Automation>(serde_json::json!({
            "id": "nightly-deps",
            "revision": "1111111111111111111111111111111111111111111111111111111111111111",
            "name": "Nightly",
            "description": null,
            "environment_id": "toolchain",
            "last_error": null,
            "target": { "kind": "git", "repo": "fabro-sh/fabro", "branch": "main" },
            "workflow": "dependency-update",
            "triggers": [
                { "id": "manual", "type": "api", "enabled": true },
                { "id": "nightly", "type": "schedule", "enabled": true, "expression": "0 3 * * *" }
            ]
        }))
        .unwrap();
        let runs = vec![run_json(
            "2026-09-20T03:00:00Z",
            &serde_json::json!({ "kind": "succeeded", "reason": "completed" }),
        )];

        assert!(drift_flags(&automation, &runs, now).is_empty());
    }

    #[test]
    fn last_success_ignores_non_succeeded_runs() {
        let runs = vec![
            run_json(
                "2026-09-20T04:00:00Z",
                &serde_json::json!({ "kind": "failed", "reason": "workflow_error" }),
            ),
            run_json(
                "2026-09-20T03:00:00Z",
                &serde_json::json!({ "kind": "succeeded", "reason": "completed" }),
            ),
        ];
        assert_eq!(
            last_success(&runs).unwrap().to_rfc3339(),
            "2026-09-20T03:00:00+00:00"
        );
    }

    #[test]
    fn wedge_warning_fires_only_when_every_enabled_row_drifts() {
        // denkhaus/work#1143: the fork.30 wedge read as four independent
        // gear drifts; four schedules missing their ticks at once is the
        // scheduler's signature, and the view must say so.
        let all_drift = vec![
            row("adjudicator-fabro", true, &["fire drift: schedule */15"]),
            row("develop-fabro", true, &["fire drift: schedule 20,50"]),
            row("merger-fabro", true, &["fire drift: schedule 10,40"]),
            row("watchdog-fabro", true, &["fire drift: schedule 0"]),
        ];
        let warning = wedge_warning(&all_drift).expect("all-drift is the wedge signature");
        assert!(
            warning.to_lowercase().contains("scheduler"),
            "the warning names the scheduler: {warning}"
        );

        let one_healthy = vec![
            row_at(
                "adjudicator-fabro",
                true,
                &["fire drift: schedule */15"],
                Some("2026-11-06T23:15:00Z"),
            ),
            row_at("develop-fabro", true, &[], Some("2026-11-06T23:45:00Z")),
            row_at(
                "merger-fabro",
                true,
                &["fire drift: schedule 10,40"],
                Some("2026-11-06T23:10:00Z"),
            ),
        ];
        assert!(
            wedge_warning(&one_healthy).is_none(),
            "a flagless row that fired after the newest drift is a counterexample — no wedge"
        );

        let lone_drift = vec![row("nightly", true, &["fire drift: schedule 0 3"])];
        assert!(
            wedge_warning(&lone_drift).is_none(),
            "a single drifting schedule is its own problem, not the wedge"
        );

        let disabled_drift = vec![
            row("a", false, &["fire drift: schedule */15"]),
            row("b", true, &[]),
        ];
        assert!(
            wedge_warning(&disabled_drift).is_none(),
            "disabled schedules never count toward the signature"
        );

        // A flagless row that fired AFTER the newest drifting fire is a
        // counterexample: the scheduler served it post-silence — no wedge.
        let post_silence_fire = vec![
            row_at(
                "hourly",
                true,
                &["fire drift: schedule 0 * * * *"],
                Some("2026-11-06T23:00:00Z"),
            ),
            row_at(
                "quarterly",
                true,
                &["fire drift: schedule */15 * * * *"],
                Some("2026-11-06T23:15:00Z"),
            ),
            row_at("fresh", true, &[], Some("2026-11-06T23:45:00Z")),
        ];
        assert!(
            wedge_warning(&post_silence_fire).is_none(),
            "a flagless row that fired after the drift began disproves the wedge"
        );

        // A flagless row with an OLDER last success is simply not due yet
        // (a long cadence) — it neither confirms nor denies: the wedge
        // alarm still fires.
        let long_cadence_neutral = vec![
            row_at(
                "hourly",
                true,
                &["fire drift: schedule 0 * * * *"],
                Some("2026-11-06T23:00:00Z"),
            ),
            row_at(
                "quarterly",
                true,
                &["fire drift: schedule */15 * * * *"],
                Some("2026-11-06T23:15:00Z"),
            ),
            row_at("daily", true, &[], Some("2026-11-06T03:00:00Z")),
        ];
        assert!(
            wedge_warning(&long_cadence_neutral).is_some(),
            "a not-yet-due row does not suppress the wedge signature"
        );
    }
}
