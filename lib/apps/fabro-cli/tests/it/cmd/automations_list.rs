use fabro_test::{fabro_snapshot, test_context};
use httpmock::MockServer;

fn automation_json(id: &str, revision: &str, last_error: Option<&str>) -> serde_json::Value {
    automation_json_with_window(id, revision, last_error, None)
}

/// The same definition, optionally carrying the provider-window gate's
/// hold facts (fork, fabro-b869 step 5b) the scheduler writes.
fn automation_json_with_window(
    id: &str,
    revision: &str,
    last_error: Option<&str>,
    provider_window: Option<&serde_json::Value>,
) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "revision": revision,
        "name": "Nightly dependency update",
        "description": null,
        "environment_id": "toolchain",
        "last_error": last_error,
        "target": { "kind": "git", "repo": "fabro-sh/fabro", "branch": "main" },
        "workflow": "dependency-update",
        "on_overlap": "skip",
        "triggers": [
            { "id": "manual", "type": "api", "enabled": true },
            {
                "id": "nightly",
                "type": "schedule",
                "enabled": true,
                "expression": "0 3 * * *",
                "breaker": {
                    "signature": "park|dependency-update|boundary",
                    "consecutive_count": 1,
                    "last_run_id": "01M2ZSYQR4ZM8N6HD67TT3AT3X",
                    "paused_at": null
                },
                "provider_window": provider_window.cloned()
            }
        ]
    })
}

#[test]
fn help() {
    let context = test_context!();
    let mut cmd = context.command();
    cmd.args(["automations", "list", "--help"]);
    fabro_snapshot!(context.filters(), cmd, @"
    success: true
    exit_code: 0
    ----- stdout -----
    List server automations

    Usage: fabro automations list [OPTIONS]

    Options:
          --json              Output as JSON [env: FABRO_JSON=]
          --debug             Enable DEBUG-level logging (default is INFO) [env: FABRO_DEBUG=]
          --no-upgrade-check  Disable automatic upgrade check [env: FABRO_NO_UPGRADE_CHECK=true]
          --quiet             Suppress non-essential output [env: FABRO_QUIET=]
          --verbose           Enable verbose output [env: FABRO_VERBOSE=]
      -h, --help              Print help
    ----- stderr -----
    ");
}

#[test]
fn list_renders_automations_table() {
    let context = test_context!();
    let server = MockServer::start();
    let mock = server.mock(|when, then| {
        when.method("GET").path("/api/v1/automations");
        then.status(200)
            .header("Content-Type", "application/json")
            .body(
                serde_json::json!({
                    "data": [
                        automation_json(
                            "nightly-deps",
                            "1111111111111111111111111111111111111111111111111111111111111111",
                            None
                        ),
                        automation_json_with_window(
                            "architect",
                            "2222222222222222222222222222222222222222222222222222222222222222",
                            Some("scheduler failed to queue run"),
                            Some(&serde_json::json!({
                                "providers": [{
                                    "provider": "zai",
                                    "window": "closed",
                                    "last_probe_at": "2026-10-05T09:00:00Z",
                                    "next_probe_at": "2026-10-05T09:10:00Z"
                                }]
                            }))
                        )
                    ],
                    "meta": { "total": 2 }
                })
                .to_string(),
            );
    });
    context.set_http_target(&server.base_url());

    let output = context
        .command()
        .args(["automations", "list"])
        .output()
        .expect("command should run");

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    for expected in [
        "ID",
        "NAME",
        "SCHEDULE",
        "ENABLED",
        "BREAKER",
        "WINDOW",
        "zai",
        "LAST ERROR",
        "nightly-deps",
        "architect",
        "0 3 * * *",
        "1",
        "scheduler failed to queue run",
    ] {
        assert!(
            stdout.contains(expected),
            "automations list should show {expected}: {stdout}"
        );
    }
    mock.assert();
}

#[test]
fn list_json_returns_the_definitions() {
    let context = test_context!();
    let server = MockServer::start();
    let mock = server.mock(|when, then| {
        when.method("GET").path("/api/v1/automations");
        then.status(200)
            .header("Content-Type", "application/json")
            .body(
                serde_json::json!({
                    "data": [automation_json(
                        "nightly-deps",
                        "1111111111111111111111111111111111111111111111111111111111111111",
                        None
                    )],
                    "meta": { "total": 1 }
                })
                .to_string(),
            );
    });
    context.set_http_target(&server.base_url());

    let output = context
        .command()
        .args(["--json", "automations", "list"])
        .output()
        .expect("command should run");

    assert!(output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).expect("json output");
    assert_eq!(value[0]["id"], "nightly-deps");
    assert_eq!(value[0]["triggers"][1]["expression"], "0 3 * * *");
    mock.assert();
}

/// denkhaus/work#2330: `list --json` emits the automation as the server
/// sent it, so every schedule trigger carries its runtime read model —
/// the skip record, the breaker, the quiet cause, the health and the
/// enablement. Pinned on the schedule trigger alone.
#[test]
fn list_json_carries_the_schedule_triggers_read_model() {
    let context = test_context!();
    let server = MockServer::start();
    let mock = server.mock(|when, then| {
        when.method("GET").path("/api/v1/automations");
        then.status(200)
            .header("Content-Type", "application/json")
            .body(
                serde_json::json!({
                    "data": [automation_json_with_skip(
                        "triager-fabro",
                        "1111111111111111111111111111111111111111111111111111111111111111"
                    )],
                    "meta": { "total": 1 }
                })
                .to_string(),
            );
    });
    context.set_http_target(&server.base_url());

    let output = context
        .command()
        .args(["--json", "automations", "list"])
        .output()
        .expect("command should run");

    assert!(output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).expect("json output");
    insta::assert_snapshot!(
        serde_json::to_string_pretty(&value[0]["triggers"][1]).unwrap(),
        @r#"
    {
      "type": "schedule",
      "id": "tick",
      "enabled": true,
      "expression": "*/5 * * * *",
      "breaker": {
        "signature": "park|triage|boundary",
        "consecutive_count": 0,
        "last_run_id": "01M2ZSYQR4ZM8N6HD67TT3AT3X"
      },
      "skip": {
        "at": "2026-11-28T09:00:00Z",
        "reason": "worklist_empty"
      },
      "quiet_cause": "idle",
      "enabled_at": "2026-11-01T08:00:00Z",
      "health": "healthy"
    }
    "#
    );
    mock.assert();
}

/// An automation whose schedule trigger carries the full runtime read
/// model the server stamps on every read.
fn automation_json_with_skip(id: &str, revision: &str) -> serde_json::Value {
    let mut automation = automation_json(id, revision, None);
    automation["triggers"][1] = serde_json::json!({
        "id": "tick",
        "type": "schedule",
        "enabled": true,
        "expression": "*/5 * * * *",
        "enabled_at": "2026-11-01T08:00:00Z",
        "quiet_cause": "idle",
        "health": "healthy",
        "skip": { "at": "2026-11-28T09:00:00Z", "reason": "worklist_empty" },
        "breaker": {
            "signature": "park|triage|boundary",
            "consecutive_count": 0,
            "last_run_id": "01M2ZSYQR4ZM8N6HD67TT3AT3X"
        }
    });
    automation
}

#[test]
fn auto_alias_reaches_the_family() {
    let context = test_context!();
    let server = MockServer::start();
    let mock = server.mock(|when, then| {
        when.method("GET").path("/api/v1/automations");
        then.status(200)
            .header("Content-Type", "application/json")
            .body(
                serde_json::json!({
                    "data": [],
                    "meta": { "total": 0 }
                })
                .to_string(),
            );
    });
    context.set_http_target(&server.base_url());

    let output = context
        .command()
        .args(["auto", "list"])
        .output()
        .expect("command should run");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    mock.assert();
}
