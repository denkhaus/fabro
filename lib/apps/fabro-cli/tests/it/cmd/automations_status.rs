use chrono::{Duration, Utc};
use fabro_test::{fabro_snapshot, test_context};
use httpmock::MockServer;

use super::support::remote_run_summary_json;

const REVISION_1: &str = "1111111111111111111111111111111111111111111111111111111111111111";

fn automation_json(
    expression: &str,
    last_error: Option<&str>,
    breaker_count: u64,
    quiet_cause: Option<&str>,
) -> serde_json::Value {
    serde_json::json!({
        "id": "conductor-fabro",
        "revision": REVISION_1,
        "name": "Conductor",
        "description": null,
        "environment_id": "toolchain",
        "last_error": last_error,
        "target": { "kind": "git", "repo": "fabro-sh/fabro", "branch": "main" },
        "workflow": "conductor",
        "on_overlap": "skip",
        "triggers": [
            { "id": "manual", "type": "api", "enabled": true },
            {
                "id": "tick",
                "type": "schedule",
                "enabled": true,
                "expression": expression,
                // The mocked server answers the quiet-cause door
                // (denkhaus/work#1459): the CLI consumes the verdict.
                "quiet_cause": quiet_cause,
                "breaker": (breaker_count > 0).then(|| serde_json::json!({
                    "signature": "api_transient|zai|rate_limited",
                    "consecutive_count": breaker_count,
                    "last_run_id": "01M2ZSYQR4ZM8N6HD67TT3AT3X",
                    "paused_at": null
                }))
            }
        ]
    })
}

fn runs_response(last_success: Option<&str>) -> serde_json::Value {
    let data = last_success
        .map(|created_at| {
            vec![remote_run_summary_json(
                "01M2ZSYQR4ZM8N6HD67TT3AT3X",
                "Conductor",
                "conductor",
                "Keep the loop moving",
                &serde_json::json!({ "kind": "succeeded", "reason": "completed" }),
                created_at,
            )]
        })
        .unwrap_or_default();
    serde_json::json!({ "data": data, "meta": { "has_more": false } })
}

#[test]
fn status_flags_fire_drift_breaker_and_last_error() {
    let context = test_context!();
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method("GET").path("/api/v1/automations");
        then.status(200)
            .header("Content-Type", "application/json")
            .body(
                serde_json::json!({
                    // The door classified the line drift_lag past the
                    // tick window: the drift flag renders from it.
                    "data": [automation_json("*/5 * * * *", Some("scheduler failed"), 2, Some("drift_lag"))],
                    "meta": { "total": 1 }
                })
                .to_string(),
            );
    });
    // The door's drift_lag verdict makes the rendering deterministic
    // regardless of when the test runs; the runs feed the detail.
    server.mock(|when, then| {
        when.method("GET")
            .path("/api/v1/automations/conductor-fabro/runs");
        then.status(200)
            .header("Content-Type", "application/json")
            .body(runs_response(Some("2026-01-01T00:00:00Z")).to_string());
    });
    context.set_http_target(&server.base_url());

    let output = context
        .command()
        .args(["automations", "status"])
        .output()
        .expect("command should run");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("fire drift"),
        "status should flag the stale schedule: {stdout}"
    );
    assert!(
        stdout.contains("breaker count 2"),
        "status should flag the breaker: {stdout}"
    );
    assert!(
        stdout.contains("last_error: scheduler failed"),
        "status should flag last_error: {stdout}"
    );
}

/// denkhaus/work#1716: a schedule whose newest slot was skipped because
/// the worklist was empty renders as `idle`, never as fire drift.
#[test]
fn status_renders_a_worklist_empty_skip_as_idle() {
    let context = test_context!();
    let server = MockServer::start();
    let skipped_at = (Utc::now() - Duration::minutes(2)).to_rfc3339();
    let mut automation = automation_json("*/5 * * * *", None, 0, Some("idle"));
    automation["triggers"][1]["skip"] = serde_json::json!({
        "at": skipped_at,
        "reason": "worklist_empty"
    });
    server.mock(|when, then| {
        when.method("GET").path("/api/v1/automations");
        then.status(200)
            .header("Content-Type", "application/json")
            .body(
                serde_json::json!({
                    "data": [automation],
                    "meta": { "total": 1 }
                })
                .to_string(),
            );
    });
    // No runs at all: without the skip record the drift rule would flag
    // the schedule.
    server.mock(|when, then| {
        when.method("GET")
            .path("/api/v1/automations/conductor-fabro/runs");
        then.status(200)
            .header("Content-Type", "application/json")
            .body(runs_response(None).to_string());
    });
    context.set_http_target(&server.base_url());

    let output = context
        .command()
        .args(["automations", "status"])
        .output()
        .expect("command should run");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("idle: schedule */5 * * * * skipped at"),
        "status should render the skip as idle: {stdout}"
    );
    assert!(
        stdout.contains("worklist empty"),
        "the idle flag names the reason: {stdout}"
    );
    assert!(
        !stdout.contains("fire drift"),
        "an idle schedule is not drifting: {stdout}"
    );
}

#[test]
fn status_reports_healthy_automations_as_ok() {
    let context = test_context!();
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method("GET").path("/api/v1/automations");
        then.status(200)
            .header("Content-Type", "application/json")
            .body(
                serde_json::json!({
                    "data": [automation_json("0 3 * * *", None, 0, None)],
                    "meta": { "total": 1 }
                })
                .to_string(),
            );
    });
    // Daily cron with a success one hour ago is well within the 2-day
    // threshold; computed relative to the test's real clock.
    let recent = (Utc::now() - Duration::hours(1)).to_rfc3339();
    server.mock(|when, then| {
        when.method("GET")
            .path("/api/v1/automations/conductor-fabro/runs");
        then.status(200)
            .header("Content-Type", "application/json")
            .body(runs_response(Some(&recent)).to_string());
    });
    context.set_http_target(&server.base_url());

    let output = context
        .command()
        .args(["automations", "status"])
        .output()
        .expect("command should run");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("ok"),
        "status should render the healthy automation as ok: {stdout}"
    );
    assert!(
        !stdout.contains("fire drift"),
        "a recent success must not flag drift: {stdout}"
    );
}

/// A schedule trigger carrying every runtime field the server stamps
/// (denkhaus/work#2330): the skip record, the breaker, the quiet-cause
/// verdict, the health state and the enablement.
fn idle_schedule_trigger(skip_at: &str) -> serde_json::Value {
    serde_json::json!({
        "id": "tick",
        "type": "schedule",
        "enabled": true,
        "expression": "*/5 * * * *",
        "enabled_at": "2026-11-01T08:00:00Z",
        "quiet_cause": "idle",
        "health": "healthy",
        "skip": { "at": skip_at, "reason": "worklist_empty" },
        "breaker": {
            "signature": "park|conductor|boundary",
            "consecutive_count": 0,
            "last_run_id": "01M2ZSYQR4ZM8N6HD67TT3AT3X",
            "paused_at": null
        }
    })
}

fn automation_with_trigger(trigger: serde_json::Value) -> serde_json::Value {
    let mut automation = automation_json("*/5 * * * *", None, 0, None);
    automation["triggers"][1] = trigger;
    automation
}

fn mock_automation_listing(server: &MockServer, automation: &serde_json::Value) {
    server.mock(|when, then| {
        when.method("GET").path("/api/v1/automations");
        then.status(200)
            .header("Content-Type", "application/json")
            .body(serde_json::json!({ "data": [automation], "meta": { "total": 1 } }).to_string());
    });
    server.mock(|when, then| {
        when.method("GET")
            .path("/api/v1/automations/conductor-fabro/runs");
        then.status(200)
            .header("Content-Type", "application/json")
            .body(runs_response(None).to_string());
    });
}

/// denkhaus/work#2330: `status --json` carries every schedule trigger's
/// runtime read model under `triggers` — the skip record, the breaker,
/// the quiet cause, the health and the enablement — instead of dropping
/// them beside the expression-level health list.
#[test]
fn status_json_carries_the_schedule_triggers_read_model() {
    let context = test_context!();
    let server = MockServer::start();
    mock_automation_listing(
        &server,
        &automation_with_trigger(idle_schedule_trigger("2026-11-28T09:00:00+00:00")),
    );
    context.set_http_target(&server.base_url());

    let mut cmd = context.command();
    cmd.args(["--json", "automations", "status"]);
    fabro_snapshot!(context.filters(), cmd, @r#"
    success: true
    exit_code: 0
    ----- stdout -----
    [
      {
        "id": "conductor-fabro",
        "schedule": "*/5 * * * *",
        "enabled": true,
        "last_success": null,
        "drift": [
          "idle: schedule */5 * * * * skipped at 2026-11-28T09:00:00+00:00, worklist empty"
        ],
        "health": [
          [
            "*/5 * * * *",
            "healthy"
          ]
        ],
        "triggers": [
          {
            "id": "tick",
            "expression": "*/5 * * * *",
            "enabled": true,
            "skip": {
              "at": "2026-11-28T09:00:00Z",
              "reason": "worklist_empty"
            },
            "breaker": {
              "signature": "park|conductor|boundary",
              "consecutive_count": 0,
              "last_run_id": "[ULID]"
            },
            "quiet_cause": "idle",
            "health": "healthy",
            "enabled_at": "2026-11-01T08:00:00Z"
          }
        ]
      }
    ]
    ----- stderr -----
    "#);
}

/// denkhaus/work#2330: an idle schedule renders as such in the table —
/// `idle (worklist_empty, ..)` from the skip record itself. The server's
/// quiet-cause verdict is absent here (the run-history read it depends
/// on can fail unstamped), which is exactly the case that used to read
/// as a blank `ok`.
#[test]
fn status_table_names_an_idle_schedule_from_the_skip_record_alone() {
    let context = test_context!();
    let server = MockServer::start();
    let mut trigger = idle_schedule_trigger("2026-11-28T09:00:00+00:00");
    trigger["quiet_cause"] = serde_json::Value::Null;
    trigger["health"] = serde_json::Value::Null;
    mock_automation_listing(&server, &automation_with_trigger(trigger));
    context.set_http_target(&server.base_url());

    let mut cmd = context.command();
    cmd.args(["automations", "status"]);
    fabro_snapshot!(context.filters(), cmd, @"
    success: true
    exit_code: 0
    ----- stdout -----
    ID               SCHEDULE     ENABLED  LAST SUCCESS  STATUS                                           
     conductor-fabro  */5 * * * *  true     never         idle (worklist_empty, 2026-11-28T09:00:00+00:00)
    ----- stderr -----
    ");
}

/// denkhaus/work#2330: a disabled schedule stays `exempt` — its old skip
/// record is not its present state, so the trigger read model still
/// carries the record while the table keeps its quiet cell.
#[test]
fn a_disabled_schedule_stays_exempt_with_an_old_skip_record() {
    let context = test_context!();
    let server = MockServer::start();
    let mut trigger = idle_schedule_trigger("2026-11-28T09:00:00+00:00");
    trigger["enabled"] = serde_json::json!(false);
    trigger["quiet_cause"] = serde_json::json!("disabled");
    trigger["health"] = serde_json::json!("exempt");
    mock_automation_listing(&server, &automation_with_trigger(trigger));
    context.set_http_target(&server.base_url());

    let mut cmd = context.command();
    cmd.args(["--json", "automations", "status"]);
    fabro_snapshot!(context.filters(), cmd, @r#"
    success: true
    exit_code: 0
    ----- stdout -----
    [
      {
        "id": "conductor-fabro",
        "schedule": "*/5 * * * *",
        "enabled": false,
        "last_success": null,
        "drift": [],
        "health": [
          [
            "*/5 * * * *",
            "exempt"
          ]
        ],
        "triggers": [
          {
            "id": "tick",
            "expression": "*/5 * * * *",
            "enabled": false,
            "skip": {
              "at": "2026-11-28T09:00:00Z",
              "reason": "worklist_empty"
            },
            "breaker": {
              "signature": "park|conductor|boundary",
              "consecutive_count": 0,
              "last_run_id": "[ULID]"
            },
            "quiet_cause": "disabled",
            "health": "exempt",
            "enabled_at": "2026-11-01T08:00:00Z"
          }
        ]
      }
    ]
    ----- stderr -----
    "#);

    // The table keeps the exempt schedule's quiet cell: no state from a
    // disabled trigger.
    let output = context
        .command()
        .args(["automations", "status"])
        .output()
        .expect("command should run");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("idle"),
        "a disabled schedule renders no idle state: {stdout}"
    );
    assert!(
        stdout
            .lines()
            .any(|line| line.split_whitespace().next_back() == Some("ok")),
        "a disabled schedule keeps its quiet cell: {stdout}"
    );
}
