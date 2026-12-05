use fabro_test::{fabro_snapshot, test_context};
use httpmock::MockServer;
use serde_json::json;

#[test]
fn help() {
    let context = test_context!();
    let mut cmd = context.command();
    cmd.args(["api", "get", "--help"]);
    fabro_snapshot!(context.filters(), cmd, @"
    success: true
    exit_code: 0
    ----- stdout -----
    GET an API path and print the raw response body (read-only; ADR-0019)

    Usage: fabro api get [OPTIONS] <PATH>

    Arguments:
      <PATH>  API path after /api/v1, query string allowed (e.g. /runs?limit=3). A leading /api/v1 is accepted and stripped; the verb prefixes the API base itself. Writes stay engine-mediated (ADR-0019): GET only

    Options:
          --json              Output as JSON [env: FABRO_JSON=]
          --server <SERVER>   Fabro server target: http(s) URL or absolute Unix socket path [env: FABRO_SERVER=]
          --debug             Enable DEBUG-level logging (default is INFO) [env: FABRO_DEBUG=]
          --no-upgrade-check  Disable automatic upgrade check [env: FABRO_NO_UPGRADE_CHECK=true]
          --quiet             Suppress non-essential output [env: FABRO_QUIET=]
          --verbose           Enable verbose output [env: FABRO_VERBOSE=]
      -h, --help              Print help
    ----- stderr -----
    ");
}

#[test]
fn api_get_prefixes_the_api_base_and_prints_the_body_verbatim() {
    let context = test_context!();
    let server = MockServer::start();
    let body = json!({
        "data": [{
            "id": "01JNQVR7M0EJ5GKAT2SC4ERS1Z",
            "deletable": true,
            "deletion_blockers": []
        }],
        "meta": { "has_more": false }
    });
    // The mock pins the base prefix: the verb must land on
    // `/api/v1/runs` with the query intact — a request that skipped the
    // prefix (or mangled it) misses this mock and the test fails.
    let mock = server.mock(|when, then| {
        when.method("GET")
            .path("/api/v1/runs")
            .query_param("limit", "3");
        then.status(200)
            .header("Content-Type", "application/json")
            .body(body.to_string());
    });

    let output = context
        .command()
        .args([
            "api",
            "get",
            "/runs?limit=3",
            "--server",
            &format!("{}/api/v1", server.base_url()),
        ])
        .output()
        .expect("api get should run");

    assert!(
        output.status.success(),
        "api get should succeed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        body.to_string(),
        "the raw response body should come out verbatim, unprojected"
    );
    mock.assert();
}

#[test]
fn api_get_prints_error_bodies_and_fails_on_http_errors() {
    let context = test_context!();
    let server = MockServer::start();
    let body = json!({
        "errors": [{
            "status": "404",
            "title": "Not Found",
            "detail": "no such run",
            "code": "run_not_found"
        }]
    });
    let mock = server.mock(|when, then| {
        when.method("GET").path("/api/v1/runs/does-not-exist");
        then.status(404)
            .header("Content-Type", "application/json")
            .json_body(body.clone());
    });

    let output = context
        .command()
        .args([
            "api",
            "get",
            "/runs/does-not-exist",
            "--server",
            &format!("{}/api/v1", server.base_url()),
        ])
        .output()
        .expect("api get should run");

    assert!(
        !output.status.success(),
        "a 404 should fail the verb\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        body.to_string(),
        "the raw error body should still print on stdout — it is the proof"
    );
    mock.assert();
}

#[test]
fn api_get_rejects_paths_that_are_not_server_relative() {
    let context = test_context!();

    let output = context
        .command()
        .args([
            "api",
            "get",
            "https://example.com/runs",
            "--server",
            "http://127.0.0.1:9/api/v1",
        ])
        .output()
        .expect("api get should run");

    assert!(
        !output.status.success(),
        "an absolute URL is not a server-relative API path"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("server-relative"),
        "the rejection should explain the server-relative requirement:\n{stderr}"
    );
}
