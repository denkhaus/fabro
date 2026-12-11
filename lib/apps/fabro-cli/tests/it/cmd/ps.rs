use fabro_client::ServerTarget;
use fabro_config::{Storage, envfile};
use fabro_test::{fabro_snapshot, test_context};
use fabro_util::dev_token;
use httpmock::MockServer;
use serde_json::Value;

use super::support::{
    local_dev_token, remote_run_summary_json, setup_seeded_completed_dry_run,
    setup_seeded_created_dry_run,
};
use crate::support::{fatal_error_line, seed_dev_token_auth, unique_run_id};

const TEST_DEV_TOKEN: &str =
    "fabro_dev_abababababababababababababababababababababababababababababababab";
const TEST_SESSION_SECRET: &str =
    "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn provision_local_server_auth(context: &fabro_test::TestContext, storage_dir: &std::path::Path) {
    context.ensure_home_server_auth_methods();
    let runtime_directory = Storage::new(storage_dir).runtime_directory();
    let server_env_path = runtime_directory.env_path();
    envfile::merge_env_file(&server_env_path, [
        ("FABRO_DEV_TOKEN", TEST_DEV_TOKEN),
        ("SESSION_SECRET", TEST_SESSION_SECRET),
    ])
    .expect("merging server auth into server.env");
    dev_token::write_dev_token(&runtime_directory.dev_token_path(), TEST_DEV_TOKEN)
        .expect("writing runtime dev-token");
}

#[test]
fn help() {
    let context = test_context!();
    let mut cmd = context.command();
    cmd.args(["ps", "--help"]);
    fabro_snapshot!(context.filters(), cmd, @"
    success: true
    exit_code: 0
    ----- stdout -----
    List workflow runs

    Usage: fabro ps [OPTIONS]

    Options:
          --json                 Output as JSON [env: FABRO_JSON=]
          --server <SERVER>      Fabro server target: http(s) URL or absolute Unix socket path [env: FABRO_SERVER=]
          --before <BEFORE>      Only include runs started before this date (YYYY-MM-DD prefix match)
          --debug                Enable DEBUG-level logging (default is INFO) [env: FABRO_DEBUG=]
          --no-upgrade-check     Disable automatic upgrade check [env: FABRO_NO_UPGRADE_CHECK=true]
          --workflow <WORKFLOW>  Filter by workflow name (substring match)
          --label <KEY=VALUE>    Filter by label (KEY=VALUE, repeatable, AND semantics)
          --orphans              Include orphan directories (no matching durable run)
          --verbose              Enable verbose output [env: FABRO_VERBOSE=]
      -a, --all                  Show all runs, not just running (like docker ps -a): active plus terminal runs, including archived ones. Archived rows are marked `archived/<status>` in the table and carry `\"archived\": true` in --json output. Use --archived for archived runs only
          --archived             Show only archived runs (terminal runs carrying the archived overlay flag). Mutually exclusive with -a: -a includes archived runs among everything else, --archived filters down to them
      -q, --quiet                Only display run IDs
          --parent <RUN>         Only display runs linked to this orchestration parent
          --limit <N>            Show at most N runs (newest first). The table stops paging the server once it holds N matching rows; --json and --quiet cap the same way
          --deletable            Only show runs the delete door stands open on (ADR-0057): rows whose derived `deletable` is true. Filtered client-side over the fetched pages; a run without an evaluated indicator never counts. Combine with `runs inspect` to read the blocked reasons
          --oldest               Print the table oldest first (the order before work#1413). The rows are still the newest N; --json and --quiet stay newest first
      -h, --help                 Print help
    ----- stderr -----
    ");
}

#[test]
fn ps_explicit_local_tcp_server_target_ignores_env_dev_token() {
    let context = test_context!();
    let storage_root = tempfile::tempdir_in("/tmp").unwrap();
    let storage_dir = storage_root.path().join("storage");
    std::fs::create_dir_all(&storage_dir).unwrap();
    provision_local_server_auth(&context, &storage_dir);

    context
        .command()
        .env("FABRO_STORAGE_DIR", &storage_dir)
        .args(["server", "start", "--bind", "127.0.0.1"])
        .assert()
        .success();

    let status_output = context
        .command()
        .env("FABRO_STORAGE_DIR", &storage_dir)
        .args(["server", "status", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let status_json: Value = serde_json::from_slice(&status_output).unwrap();
    let bind = status_json["bind"]
        .as_str()
        .expect("bind should be present");

    let output = context
        .command()
        .env("FABRO_STORAGE_DIR", &storage_dir)
        .env("FABRO_DEV_TOKEN", TEST_DEV_TOKEN)
        .args(["ps", "-a", "--json", "--server", &format!("http://{bind}")])
        .output()
        .expect("ps should run");

    context
        .command()
        .env("FABRO_STORAGE_DIR", &storage_dir)
        .args(["server", "stop"])
        .assert()
        .success();

    assert!(
        !output.status.success(),
        "ps against an explicit local TCP target should ignore FABRO_DEV_TOKEN and require persisted auth:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.status.code(), Some(4));
    assert_eq!(fatal_error_line(&output.stderr), "Authentication required.");
}

#[test]
fn ps_explicit_local_tcp_server_target_accepts_explicit_dev_token() {
    let context = test_context!();
    let storage_root = tempfile::tempdir_in("/tmp").unwrap();
    let storage_dir = storage_root.path().join("storage");
    std::fs::create_dir_all(&storage_dir).unwrap();
    provision_local_server_auth(&context, &storage_dir);

    context
        .command()
        .env("FABRO_STORAGE_DIR", &storage_dir)
        .args(["server", "start", "--bind", "127.0.0.1"])
        .assert()
        .success();

    let status_output = context
        .command()
        .env("FABRO_STORAGE_DIR", &storage_dir)
        .args(["server", "status", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let status_json: Value = serde_json::from_slice(&status_output).unwrap();
    let bind = status_json["bind"]
        .as_str()
        .expect("bind should be present");
    let token = local_dev_token(&storage_dir).expect("local dev token should exist");
    let target = ServerTarget::http_url(format!("http://{bind}")).expect("bind should parse");
    seed_dev_token_auth(&context.home_dir, &target, &token);

    let output = context
        .command()
        .args(["ps", "-a", "--json", "--server", &format!("http://{bind}")])
        .output()
        .expect("ps should run");

    context
        .command()
        .env("FABRO_STORAGE_DIR", &storage_dir)
        .args(["server", "stop"])
        .assert()
        .success();

    assert!(
        output.status.success(),
        "ps against local TCP target with explicit auth failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let runs: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert!(runs.is_empty(), "new local TCP server should have no runs");
}

#[test]
fn ps_default_excludes_non_running_runs() {
    let context = test_context!();
    setup_seeded_completed_dry_run(&context);
    let mut cmd = context.ps();
    cmd.args(["--label", &context.test_case_label()]);

    fabro_snapshot!(context.filters(), cmd, @"
    success: true
    exit_code: 0
    ----- stdout -----
    ----- stderr -----
    No running processes found. Use -a to show all runs (including archived).
    ");
}

/// The default scope surfaces the interview runs (work#1989): a frozen
/// `human_needed` run is terminal in the lifecycle sense but the
/// operator's action surface, so plain `fabro ps` — no `-a` — lists it
/// while the ordinary terminal verdicts stay hidden.
#[test]
fn ps_default_lists_human_needed_runs_without_flags() {
    let context = test_context!();
    let server = MockServer::start();
    let mut interview = ps_listing_row("frozen interview goal", 30);
    // Typed status (work#1997): the wire form is the enum's own
    // serialization, so a vocabulary rename recompiles this fixture
    // instead of stranding a stale literal.
    interview["lifecycle"]["status"] =
        serde_json::json!({ "kind": fabro_types::RunStatusKind::HumanNeeded });
    let terminal = ps_listing_row("finished goal", 20);
    let list_mock = ps_mock_listing(&server, &[interview, terminal], false);

    let output = context
        .ps()
        .args([
            "--json",
            "--server",
            &format!("{}/api/v1", server.base_url()),
        ])
        .output()
        .expect("ps should execute");

    assert!(output.status.success(), "ps should succeed");
    let runs: Vec<Value> = serde_json::from_slice(&output.stdout).expect("ps JSON should parse");
    list_mock.assert();
    assert_eq!(
        runs.len(),
        1,
        "only the interview run should list: {runs:#?}"
    );
    assert_eq!(
        runs[0]["status"]["kind"],
        serde_json::json!(fabro_types::RunStatusKind::HumanNeeded)
    );
    assert_eq!(runs[0]["title"], "frozen interview goal");

    let table = context
        .ps()
        .args(["--server", &format!("{}/api/v1", server.base_url())])
        .output()
        .expect("ps table should execute");
    assert!(table.status.success(), "ps table should succeed");
    let stdout = String::from_utf8_lossy(&table.stdout);
    let interview_status = fabro_types::RunStatusKind::HumanNeeded.to_string();
    assert!(
        stdout.contains("frozen interview goal") && stdout.contains(&interview_status),
        "the default table should carry the interview row with its status:\n{stdout}"
    );
    assert!(
        !stdout.contains("finished goal"),
        "an ordinary terminal run stays hidden without -a:\n{stdout}"
    );
}

#[test]
fn ps_all_json_lists_created_and_completed_runs() {
    let context = test_context!();
    setup_seeded_completed_dry_run(&context);
    setup_seeded_created_dry_run(&context);
    let output = context
        .ps()
        .args(["-a", "--json", "--label", &context.test_case_label()])
        .output()
        .expect("ps should run");

    assert!(output.status.success(), "ps should succeed");
    let runs: Vec<Value> = serde_json::from_slice(&output.stdout).expect("ps JSON should parse");
    assert_eq!(runs.len(), 2, "expected submitted + completed runs");
    assert!(
        runs.iter().all(|run| run["archived"] == false),
        "ps JSON rows must always carry the archived flag: {runs:#?}"
    );
    assert!(
        runs.iter()
            .all(|run| run["workflow_name"].is_null() && run["workflow_graph_name"] == "Simple"),
        "all runs should expose Simple as the graph name, not a workflow name: {runs:#?}"
    );
    assert!(
        runs.iter()
            .all(|run| run["labels"]["fabro_test_case"] == context.test_case_id()),
        "all runs should be scoped to the current test case: {runs:#?}"
    );
    assert!(
        runs.iter()
            .all(|run| run["labels"]["fabro_test_run"] == context.test_run_id()),
        "all runs should be scoped to the current test session: {runs:#?}"
    );
    assert!(
        runs.iter().any(|run| run["status"]["kind"] == "submitted"),
        "ps should include the created run: {runs:#?}"
    );
    assert!(
        runs.iter().any(|run| {
            run["status"]["kind"] == "succeeded" && run["status"]["reason"] == "completed"
        }),
        "ps should include the completed run: {runs:#?}"
    );
}

#[test]
fn setup_seeded_run_helpers_preserve_handle_when_another_run_exists() {
    let context = test_context!();

    let created = setup_seeded_created_dry_run(&context);
    let completed = setup_seeded_completed_dry_run(&context);

    assert_ne!(created.run_id, completed.run_id);
    assert_ne!(created.run_dir, completed.run_dir);
    assert!(created.run_dir.exists(), "created run dir should exist");
    assert!(completed.run_dir.exists(), "completed run dir should exist");
}

#[test]
fn ps_quiet_outputs_run_ids_only() {
    let context = test_context!();
    setup_seeded_completed_dry_run(&context);
    setup_seeded_created_dry_run(&context);
    let mut cmd = context.ps();
    cmd.args(["-a", "--quiet", "--label", &context.test_case_label()]);

    fabro_snapshot!(context.filters(), cmd, @r###"
    success: true
    exit_code: 0
    ----- stdout -----
    [ULID]
    [ULID]
    ----- stderr -----
    "###);
}

#[test]
fn ps_filters_by_workflow_and_label() {
    if !fabro_test::docker_available() {
        return;
    }
    let context = test_context!();
    let simple = context.temp_dir.join("simple.fabro");
    let branching = context.temp_dir.join("branching.fabro");
    context.write_temp(
        "simple.fabro",
        r#"digraph Simple {
  start [shape=Mdiamond]
  exit [shape=Msquare]
  run [shape=parallelogram, script="true"]
  start -> run -> exit
}
"#,
    );
    context.write_temp(
        "branching.fabro",
        r#"digraph Branching {
  start [shape=Mdiamond]
  exit [shape=Msquare]
  run [shape=parallelogram, script="true"]
  start -> run -> exit
}
"#,
    );

    context
        .run_cmd()
        .args(["--dry-run", "--auto-approve", "--label", "suite=alpha"])
        .arg(&simple)
        .assert()
        .success();
    context
        .create_cmd()
        .args(["--dry-run", "--auto-approve", "--label", "suite=beta"])
        .arg(&branching)
        .assert()
        .success();

    let output = context
        .ps()
        .args([
            "-a",
            "--json",
            "--workflow",
            "Simple",
            "--label",
            "suite=alpha",
            "--label",
            &context.test_case_label(),
        ])
        .output()
        .expect("ps should run");

    assert!(output.status.success(), "ps should succeed");
    let runs: Vec<Value> = serde_json::from_slice(&output.stdout).expect("ps JSON should parse");
    assert_eq!(
        runs.len(),
        1,
        "workflow+label filter should isolate one run"
    );
    let run = &runs[0];
    assert!(run["workflow_name"].is_null());
    assert_eq!(run["workflow_graph_name"], "Simple");
    assert_eq!(run["status"]["kind"], "succeeded");
    assert_eq!(run["status"]["reason"], "completed");
    assert_eq!(run["labels"]["suite"], "alpha");
    assert_eq!(run["labels"]["fabro_test_case"], context.test_case_id());
    assert_eq!(run["labels"]["fabro_test_run"], context.test_run_id());
}

#[test]
fn ps_uses_configured_server_target_without_server_flag() {
    let context = test_context!();
    let server = MockServer::start();
    let run_id = unique_run_id();
    let mut summary = remote_run_summary_json(
        &run_id,
        "Remote Workflow",
        "remote-workflow",
        "Remote goal",
        &serde_json::json!({
            "kind": "succeeded",
            "reason": "completed"
        }),
        "2026-04-05T12:00:00Z",
    );
    summary["labels"] = serde_json::json!({
        "suite": "remote"
    });
    let mock = server.mock(|when, then| {
        when.method("GET").path("/api/v1/runs");
        then.status(200)
            .header("Content-Type", "application/json")
            .body(
                serde_json::json!({
                    "data": [summary],
                    "meta": { "has_more": false }
                })
                .to_string(),
            );
    });
    context.set_http_target(&server.base_url());

    let output = context
        .ps()
        .args(["-a", "--json"])
        .output()
        .expect("ps should execute");

    assert!(output.status.success(), "ps should succeed");
    let runs: Vec<Value> = serde_json::from_slice(&output.stdout).expect("ps JSON should parse");
    mock.assert();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["workflow_name"], "Remote Workflow");
    assert_eq!(runs[0]["source_directory"], "/srv/repo");
}

#[test]
fn ps_parent_resolves_parent_and_filters_on_server() {
    let context = test_context!();
    let server = MockServer::start();
    let child_id = unique_run_id();
    let parent_id = unique_run_id();
    let resolve_mock = super::support::mock_resolved_run(&server, "nightly-parent", &parent_id);
    let mut summary = remote_run_summary_json(
        &child_id,
        "Child Workflow",
        "child-workflow",
        "Child goal",
        &serde_json::json!({
            "kind": "succeeded",
            "reason": "completed"
        }),
        "2026-04-20T12:00:00Z",
    );
    summary["parent_id"] = serde_json::json!(parent_id);
    let list_mock = server.mock(|when, then| {
        when.method("GET")
            .path("/api/v1/runs")
            .query_param("parent_id", parent_id.as_str());
        then.status(200)
            .header("Content-Type", "application/json")
            .body(
                serde_json::json!({
                    "data": [summary],
                    "meta": { "has_more": false }
                })
                .to_string(),
            );
    });

    let output = context
        .ps()
        .args([
            "-a",
            "--json",
            "--server",
            &format!("{}/api/v1", server.base_url()),
            "--parent",
            "nightly-parent",
        ])
        .output()
        .expect("ps should execute");

    assert!(output.status.success(), "ps should succeed");
    let runs: Vec<Value> = serde_json::from_slice(&output.stdout).expect("ps JSON should parse");
    resolve_mock.assert();
    list_mock.assert();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["run_id"], child_id);
    assert_eq!(runs[0]["parent_id"], parent_id);
}

/// A terminal run row for a mocked listing page, with the goal as the
/// title (the table's TITLE column carries it verbatim).
fn ps_listing_row(goal: &str, minute: u32) -> Value {
    remote_run_summary_json(
        &unique_run_id(),
        "Row Workflow",
        "row-workflow",
        goal,
        &serde_json::json!({
            "kind": "succeeded",
            "reason": "completed"
        }),
        &format!("2026-04-20T12:{minute:02}:00Z"),
    )
}

fn ps_mock_listing<'a>(
    server: &'a MockServer,
    data: &[Value],
    has_more: bool,
) -> httpmock::Mock<'a> {
    server.mock(|when, then| {
        when.method("GET").path("/api/v1/runs");
        then.status(200)
            .header("Content-Type", "application/json")
            .body(
                serde_json::json!({
                    "data": data,
                    "meta": {"has_more": has_more}
                })
                .to_string(),
            );
    })
}

/// The table is newest first by default (work#1413): the row the server
/// sent first — the newest — prints on top, whatever the former
/// ascending order did.
#[test]
fn ps_table_lists_newest_first_by_default_and_oldest_on_opt_out() {
    let context = test_context!();
    let server = MockServer::start();
    ps_mock_listing(
        &server,
        &[
            ps_listing_row("newest goal", 30),
            ps_listing_row("older goal", 20),
            ps_listing_row("oldest goal", 10),
        ],
        false,
    );

    let newest_first = context
        .ps()
        .args(["-a", "--server", &format!("{}/api/v1", server.base_url())])
        .output()
        .expect("ps should execute");
    let oldest_first = context
        .ps()
        .args([
            "-a",
            "--oldest",
            "--server",
            &format!("{}/api/v1", server.base_url()),
        ])
        .output()
        .expect("ps should execute");

    assert!(newest_first.status.success(), "default should succeed");
    assert!(oldest_first.status.success(), "--oldest should succeed");
    let newest_first = String::from_utf8_lossy(&newest_first.stdout);
    let oldest_first = String::from_utf8_lossy(&oldest_first.stdout);
    assert!(
        newest_first
            .find("newest goal")
            .is_some_and(|newest| newest < newest_first.find("older goal").unwrap())
            && newest_first.find("older goal").unwrap() < newest_first.find("oldest goal").unwrap(),
        "default table should be newest first:\n{newest_first}"
    );
    assert!(
        oldest_first
            .find("oldest goal")
            .is_some_and(|oldest| oldest < oldest_first.find("older goal").unwrap()),
        "--oldest table should be oldest first:\n{oldest_first}"
    );
}

/// --limit caps the table and rides the wire as the page limit: three
/// rows on the server, two shown, one request asking for two.
#[test]
fn ps_limit_caps_the_table_and_is_the_wire_page_limit() {
    let context = test_context!();
    let server = MockServer::start();
    let limit_mock = server.mock(|when, then| {
        when.method("GET")
            .path("/api/v1/runs")
            .query_param("page[limit]", "2")
            .query_param("sort", "created_at")
            .query_param("direction", "desc");
        then.status(200)
            .header("Content-Type", "application/json")
            .body(
                serde_json::json!({
                    "data": [
                        ps_listing_row("newest goal", 30),
                        ps_listing_row("older goal", 20),
                        ps_listing_row("oldest goal", 10),
                    ],
                    "meta": {"has_more": false}
                })
                .to_string(),
            );
    });

    let output = context
        .ps()
        .args([
            "-a",
            "--limit",
            "2",
            "--server",
            &format!("{}/api/v1", server.base_url()),
        ])
        .output()
        .expect("ps should execute");

    assert!(output.status.success(), "ps should succeed");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("newest goal"), "{stdout}");
    assert!(stdout.contains("older goal"), "{stdout}");
    assert!(
        !stdout.contains("oldest goal"),
        "the cap must drop the third row:\n{stdout}"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("2 run(s) listed."),
        "the footer must count the capped rows"
    );
    limit_mock.assert();
}

/// The cap counts MATCHING rows: a default (active-only) listing skips
/// the terminal rows of page one and keeps paging until `limit` active
/// rows are in hand — then stops, without a third request.
#[test]
fn ps_limit_counts_matching_rows_and_stops_paging_early() {
    let context = test_context!();
    let server = MockServer::start();
    let running = |goal: &str, minute: u32| {
        let mut row = ps_listing_row(goal, minute);
        row["lifecycle"]["status"] = serde_json::json!({"kind": "running"});
        row
    };
    let first_page = server.mock(|when, then| {
        when.method("GET")
            .path("/api/v1/runs")
            .query_param("page[offset]", "0");
        then.status(200)
            .header("Content-Type", "application/json")
            .body(
                serde_json::json!({
                    "data": [ps_listing_row("terminal goal", 30)],
                    "meta": {"has_more": true}
                })
                .to_string(),
            );
    });
    let second_page = server.mock(|when, then| {
        when.method("GET")
            .path("/api/v1/runs")
            .query_param("page[offset]", "1");
        then.status(200)
            .header("Content-Type", "application/json")
            .body(
                serde_json::json!({
                    "data": [running("active goal", 20), running("spare goal", 10)],
                    "meta": {"has_more": true}
                })
                .to_string(),
            );
    });

    let output = context
        .ps()
        .args([
            "--limit",
            "1",
            "--server",
            &format!("{}/api/v1", server.base_url()),
        ])
        .output()
        .expect("ps should execute");

    assert!(output.status.success(), "ps should succeed");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("active goal"), "{stdout}");
    assert!(!stdout.contains("spare goal"), "{stdout}");
    assert!(!stdout.contains("terminal goal"), "{stdout}");
    first_page.assert();
    // Exactly two requests: the walk stopped once the one active row
    // the cap allows was in hand, although page two advertised more.
    second_page.assert();
    first_page.assert_calls(1);
    second_page.assert_calls(1);
}

#[test]
fn ps_limit_rejects_values_outside_the_range() {
    let context = test_context!();
    for value in ["0", "501"] {
        let output = context
            .ps()
            .args(["--limit", value])
            .output()
            .expect("ps should execute");
        assert!(
            !output.status.success(),
            "--limit {value} should be refused"
        );
    }
}

#[test]
fn ps_table_adds_parent_column_for_unfiltered_child_runs() {
    let context = test_context!();
    let server = MockServer::start();
    let child_id = unique_run_id();
    let parent_id = unique_run_id();
    let mut summary = remote_run_summary_json(
        &child_id,
        "Child Workflow",
        "child-workflow",
        "Child goal",
        &serde_json::json!({
            "kind": "succeeded",
            "reason": "completed"
        }),
        "2026-04-20T12:00:00Z",
    );
    summary["parent_id"] = serde_json::json!(parent_id);
    let list_mock = server.mock(|when, then| {
        when.method("GET").path("/api/v1/runs");
        then.status(200)
            .header("Content-Type", "application/json")
            .body(
                serde_json::json!({
                    "data": [summary],
                    "meta": { "has_more": false }
                })
                .to_string(),
            );
    });

    let output = context
        .ps()
        .args(["-a", "--server", &format!("{}/api/v1", server.base_url())])
        .output()
        .expect("ps should execute");

    assert!(output.status.success(), "ps should succeed");
    let stdout = String::from_utf8_lossy(&output.stdout);
    list_mock.assert();
    assert!(
        stdout.contains("PARENT"),
        "table should include parent column:\n{stdout}"
    );
    assert!(
        stdout.contains(&child_id[..12]),
        "table should include child run id:\n{stdout}"
    );
    assert!(
        stdout.contains(&parent_id[..12]),
        "table should include parent run id:\n{stdout}"
    );
}

#[test]
fn ps_rows_carry_the_run_title_after_set_title() {
    let context = test_context!();
    let server = MockServer::start();
    let titled_id = unique_run_id();
    let fallback_id = unique_run_id();
    let new_title = "seed denkhaus/work#1161: ps carries the run title";
    let resolve_mock = super::support::mock_resolved_run(&server, &titled_id, &titled_id);
    let mut titled = remote_run_summary_json(
        &titled_id,
        "Titled Workflow",
        "titled-workflow",
        "Original goal",
        &serde_json::json!({
            "kind": "succeeded",
            "reason": "completed"
        }),
        "2026-04-20T12:00:00Z",
    );
    titled["title"] = serde_json::json!(new_title);
    // A run that never set a title: the server materializes the
    // goal-derived fallback, so the ps row still carries a title.
    let fallback_goal = "Ship the fallback workflow";
    let fallback = remote_run_summary_json(
        &fallback_id,
        "Fallback Workflow",
        "fallback-workflow",
        fallback_goal,
        &serde_json::json!({
            "kind": "succeeded",
            "reason": "completed"
        }),
        "2026-04-20T11:00:00Z",
    );
    let patch_mock = server.mock(|when, then| {
        when.method("PATCH")
            .path(format!("/api/v1/runs/{titled_id}"));
        then.status(200)
            .header("Content-Type", "application/json")
            .body(titled.to_string());
    });
    let list_mock = server.mock(|when, then| {
        when.method("GET").path("/api/v1/runs");
        then.status(200)
            .header("Content-Type", "application/json")
            .body(
                serde_json::json!({
                    "data": [titled, fallback],
                    "meta": { "has_more": false }
                })
                .to_string(),
            );
    });
    context.set_http_target(&server.base_url());

    let set_title_output = context
        .command()
        .args(["run", "set-title", "--run", &titled_id, new_title])
        .output()
        .expect("run set-title should execute");
    assert!(
        set_title_output.status.success(),
        "run set-title should succeed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&set_title_output.stdout),
        String::from_utf8_lossy(&set_title_output.stderr)
    );

    let json_output = context
        .ps()
        .args(["-a", "--json"])
        .output()
        .expect("ps should execute");
    assert!(json_output.status.success(), "ps should succeed");
    resolve_mock.assert();
    patch_mock.assert();
    list_mock.assert();
    let runs: Vec<Value> =
        serde_json::from_slice(&json_output.stdout).expect("ps JSON should parse");
    let titled_row = runs
        .iter()
        .find(|run| run["run_id"] == titled_id.as_str())
        .expect("the retitled run should be listed");
    assert_eq!(
        titled_row["title"], new_title,
        "the set-title round trip should reach the ps JSON row: {titled_row:#?}"
    );
    let fallback_row = runs
        .iter()
        .find(|run| run["run_id"] == fallback_id.as_str())
        .expect("the never-titled run should be listed");
    assert_eq!(
        fallback_row["title"], fallback_goal,
        "a run that never set a title should carry the server's goal-derived fallback: \
         {fallback_row:#?}"
    );

    let table_output = context
        .ps()
        .args(["-a"])
        .output()
        .expect("ps table should execute");
    assert!(table_output.status.success(), "ps table should succeed");
    let table = String::from_utf8_lossy(&table_output.stdout);
    assert!(
        table.contains("TITLE"),
        "the text table should show a title column:\n{table}"
    );
    assert!(
        table.contains(new_title),
        "the text table should show the retitled run's title:\n{table}"
    );
}

#[test]
fn ps_explicit_remote_target_ignores_broken_local_storage_settings() {
    let context = test_context!();
    let server = MockServer::start();
    let run_id = unique_run_id();
    let summary = remote_run_summary_json(
        &run_id,
        "Explicit Remote",
        "explicit-remote",
        "Remote goal",
        &serde_json::json!({
            "kind": "succeeded",
            "reason": "completed"
        }),
        "2026-04-20T12:00:00Z",
    );
    let mock = server.mock(|when, then| {
        when.method("GET").path("/api/v1/runs");
        then.status(200)
            .header("Content-Type", "application/json")
            .body(
                serde_json::json!({
                    "data": [summary],
                    "meta": { "has_more": false }
                })
                .to_string(),
            );
    });
    context.write_home(
        ".fabro/settings.toml",
        "_version = 1\n\n[server.storage]\nroot = \"${FABRO_MISSING_STORAGE_ROOT}\"\n",
    );

    let output = context
        .command()
        .env_remove("FABRO_STORAGE_DIR")
        .args([
            "ps",
            "-a",
            "--json",
            "--server",
            &format!("{}/api/v1", server.base_url()),
        ])
        .output()
        .expect("ps should execute");

    assert!(
        output.status.success(),
        "explicit remote ps should ignore broken local storage settings\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    mock.assert();
    let runs: Vec<Value> = serde_json::from_slice(&output.stdout).expect("ps JSON should parse");
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["workflow_name"], "Explicit Remote");
}

/// The deletion indicator rides the ps surfaces (work#1935): the
/// hand-picked --json projection must carry both wire fields, a
/// deletable row muted, a blocked row with the blocker count.
fn summary_with_indicator(
    run_id: &str,
    goal: &str,
    timestamp: &str,
    deletable: Option<bool>,
    blockers: Option<Vec<&str>>,
) -> Value {
    let mut summary = remote_run_summary_json(
        run_id,
        "Indicator Workflow",
        "indicator-workflow",
        goal,
        &serde_json::json!({
            "kind": "succeeded",
            "reason": "completed"
        }),
        timestamp,
    );
    match deletable {
        Some(deletable) => summary["deletable"] = serde_json::json!(deletable),
        None => {
            summary["deletable"] = serde_json::Value::Null;
        }
    }
    match blockers {
        // The wire carries each blocker as its detail (work#2120): the
        // code with its server-rendered meaning.
        Some(codes) => {
            summary["deletion_blockers"] = serde_json::Value::Array(
                codes
                    .iter()
                    .map(|code| {
                        let blocker: fabro_types::DeletionBlocker =
                            code.parse().expect("a known blocker code");
                        serde_json::json!({"code": code, "meaning": blocker.meaning()})
                    })
                    .collect(),
            );
        }
        None => {
            summary["deletion_blockers"] = serde_json::Value::Null;
        }
    }
    summary
}

#[test]
fn ps_json_carries_the_deletion_indicator_fields() {
    let context = test_context!();
    let server = MockServer::start();
    let blocked = summary_with_indicator(
        unique_run_id().as_str(),
        "Blocked goal",
        "2026-04-20T12:00:00Z",
        Some(false),
        Some(vec!["run_active", "pr_open"]),
    );
    let deletable = summary_with_indicator(
        unique_run_id().as_str(),
        "Deletable goal",
        "2026-04-21T12:00:00Z",
        Some(true),
        Some(vec![]),
    );
    let unevaluated = summary_with_indicator(
        unique_run_id().as_str(),
        "Unevaluated goal",
        "2026-04-19T12:00:00Z",
        None,
        None,
    );
    let list_mock = server.mock(|when, then| {
        when.method("GET").path("/api/v1/runs");
        then.status(200)
            .header("Content-Type", "application/json")
            .body(
                serde_json::json!({
                    "data": [blocked, deletable, unevaluated],
                    "meta": { "has_more": false }
                })
                .to_string(),
            );
    });

    let output = context
        .ps()
        .args([
            "-a",
            "--json",
            "--server",
            &format!("{}/api/v1", server.base_url()),
        ])
        .output()
        .expect("ps should execute");

    assert!(output.status.success(), "ps should succeed");
    let runs: Vec<Value> = serde_json::from_slice(&output.stdout).expect("ps JSON should parse");
    list_mock.assert();
    assert_eq!(runs.len(), 3);
    let by_goal = |goal: &str| {
        runs.iter()
            .find(|run| run["title"] == goal)
            .unwrap_or_else(|| panic!("row with title {goal} should be listed: {runs:#?}"))
    };
    let blocked_row = by_goal("Blocked goal");
    assert_eq!(blocked_row["deletable"], false);
    assert_eq!(
        blocked_row["deletion_blockers"],
        serde_json::json!([
            {"code": "run_active", "meaning": "The run is not terminal."},
            {
                "code": "pr_open",
                "meaning": "The run's pull request is open, or its state is unknown."
            }
        ]),
        "the blocked row carries its blockers as wire details in the projection"
    );
    let deletable_row = by_goal("Deletable goal");
    assert_eq!(deletable_row["deletable"], true);
    assert_eq!(deletable_row["deletion_blockers"], serde_json::json!([]));
    let unevaluated_row = by_goal("Unevaluated goal");
    assert!(
        unevaluated_row.get("deletable").is_none(),
        "a row the server did not evaluate stays absent, never faked"
    );
    assert!(unevaluated_row.get("deletion_blockers").is_none());
}

/// The trust layer's CLI pin: a state-stale verdict (the server
/// decorated the row with `deletion_state_stale`) renders the `~`
/// suffix in the table and the field in --json; an unevaluated
/// indicator carries neither.
#[test]
fn ps_carries_the_state_stale_mark() {
    let context = test_context!();
    let server = MockServer::start();
    let mut stale_deletable = summary_with_indicator(
        unique_run_id().as_str(),
        "Stale deletable goal",
        "2026-04-21T12:00:00Z",
        Some(true),
        Some(vec![]),
    );
    stale_deletable["deletion_state_stale"] = serde_json::json!(true);
    let mut fresh_deletable = summary_with_indicator(
        unique_run_id().as_str(),
        "Fresh deletable goal",
        "2026-04-21T13:00:00Z",
        Some(true),
        Some(vec![]),
    );
    fresh_deletable["deletion_state_stale"] = serde_json::json!(false);
    let unevaluated = summary_with_indicator(
        unique_run_id().as_str(),
        "Unevaluated goal",
        "2026-04-19T12:00:00Z",
        None,
        None,
    );
    let list_mock = server.mock(|when, then| {
        when.method("GET").path("/api/v1/runs");
        then.status(200)
            .header("Content-Type", "application/json")
            .body(
                serde_json::json!({
                    "data": [stale_deletable, fresh_deletable, unevaluated],
                    "meta": { "has_more": false }
                })
                .to_string(),
            );
    });

    let output = context
        .ps()
        .args([
            "-a",
            "--json",
            "--server",
            &format!("{}/api/v1", server.base_url()),
        ])
        .output()
        .expect("ps should execute");

    assert!(output.status.success(), "ps should succeed");
    let runs: Vec<Value> = serde_json::from_slice(&output.stdout).expect("ps JSON should parse");
    list_mock.assert();
    let by_goal = |goal: &str| {
        runs.iter()
            .find(|run| run["title"] == goal)
            .unwrap_or_else(|| panic!("row with title {goal} should be listed: {runs:#?}"))
    };
    assert_eq!(
        by_goal("Stale deletable goal")["deletion_state_stale"],
        true,
        "the stale verdict carries the trust mark in the projection"
    );
    assert_eq!(
        by_goal("Fresh deletable goal")["deletion_state_stale"],
        false
    );
    assert!(
        by_goal("Unevaluated goal")
            .get("deletion_state_stale")
            .is_none()
    );

    let table = context
        .ps()
        .args(["-a", "--server", &format!("{}/api/v1", server.base_url())])
        .output()
        .expect("ps table should execute");
    assert!(table.status.success(), "ps table should succeed");
    let stdout = console::strip_ansi_codes(&String::from_utf8_lossy(&table.stdout)).into_owned();
    assert!(
        stdout.contains("deletable~"),
        "the state-stale row should carry the `~` mark:\n{stdout}"
    );
}

#[test]
fn ps_table_marks_deletable_and_blocked_rows() {
    let context = test_context!();
    let server = MockServer::start();
    let blocked = summary_with_indicator(
        unique_run_id().as_str(),
        "Blocked goal",
        "2026-04-20T12:00:00Z",
        Some(false),
        Some(vec!["run_active", "pr_open"]),
    );
    let deletable = summary_with_indicator(
        unique_run_id().as_str(),
        "Deletable goal",
        "2026-04-21T12:00:00Z",
        Some(true),
        Some(vec![]),
    );
    let list_mock = server.mock(|when, then| {
        when.method("GET").path("/api/v1/runs");
        then.status(200)
            .header("Content-Type", "application/json")
            .body(
                serde_json::json!({
                    "data": [blocked, deletable],
                    "meta": { "has_more": false }
                })
                .to_string(),
            );
    });

    let output = context
        .ps()
        .args(["-a", "--server", &format!("{}/api/v1", server.base_url())])
        .output()
        .expect("ps should execute");

    assert!(output.status.success(), "ps should succeed");
    let stdout = console::strip_ansi_codes(&String::from_utf8_lossy(&output.stdout)).into_owned();
    list_mock.assert();
    assert!(
        stdout.contains("DELETE"),
        "the table should carry the DELETE column:\n{stdout}"
    );
    assert!(
        stdout.contains("blocked · 2"),
        "the blocked row should carry the blocker count:\n{stdout}"
    );
    assert!(
        stdout.contains("deletable"),
        "the deletable row should carry the muted mark:\n{stdout}"
    );
}

/// The `--deletable` flag (work#1935 spot-check workflow): the fetched
/// pages filter down to exactly the runs whose derived `deletable` is
/// true — a blocked run and an unevaluated row (fields absent) never
/// count. Absent fields are fail-open at display and fail-strict here.
#[test]
fn ps_deletable_flag_prints_only_runs_the_delete_door_stands_open_on() {
    let context = test_context!();
    let server = MockServer::start();
    let deletable = summary_with_indicator(
        unique_run_id().as_str(),
        "Deletable goal",
        "2026-04-21T12:00:00Z",
        Some(true),
        Some(vec![]),
    );
    let blocked = summary_with_indicator(
        unique_run_id().as_str(),
        "Blocked goal",
        "2026-04-20T12:00:00Z",
        Some(false),
        Some(vec!["run_active", "pr_open"]),
    );
    let unevaluated = summary_with_indicator(
        unique_run_id().as_str(),
        "Unevaluated goal",
        "2026-04-19T12:00:00Z",
        None,
        None,
    );
    let list_mock = server.mock(|when, then| {
        when.method("GET").path("/api/v1/runs");
        then.status(200)
            .header("Content-Type", "application/json")
            .body(
                serde_json::json!({
                    "data": [deletable, blocked, unevaluated],
                    "meta": { "has_more": false }
                })
                .to_string(),
            );
    });

    let output = context
        .ps()
        .args([
            "-a",
            "--deletable",
            "--json",
            "--server",
            &format!("{}/api/v1", server.base_url()),
        ])
        .output()
        .expect("ps should execute");

    assert!(output.status.success(), "ps should succeed");
    let runs: Vec<Value> = serde_json::from_slice(&output.stdout).expect("ps JSON should parse");
    list_mock.assert();
    assert_eq!(runs.len(), 1, "only the deletable row prints: {runs:#?}");
    assert_eq!(runs[0]["title"], "Deletable goal");
    assert_eq!(runs[0]["deletable"], true);

    // The table shows the same set: the other two rows never render.
    let table = context
        .ps()
        .args([
            "-a",
            "--deletable",
            "--server",
            &format!("{}/api/v1", server.base_url()),
        ])
        .output()
        .expect("ps table should execute");
    assert!(table.status.success(), "ps table should succeed");
    let stdout = console::strip_ansi_codes(&String::from_utf8_lossy(&table.stdout)).into_owned();
    assert!(
        stdout.contains("Deletable goal"),
        "the deletable row should render:\n{stdout}"
    );
    assert!(
        !stdout.contains("Blocked goal") && !stdout.contains("Unevaluated goal"),
        "blocked and unevaluated rows must not render under --deletable:\n{stdout}"
    );
}
