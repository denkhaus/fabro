//! `fabro pr push-resolution` (denkhaus/work#1869): the CLI twin of the
//! `fabro_pr_push_resolution` agent tool — one endpoint, the tool's
//! validation verbatim.

use fabro_test::{fabro_snapshot, test_context};
use httpmock::MockServer;

#[test]
fn help() {
    let context = test_context!();
    let mut cmd = context.command();
    cmd.args(["pr", "push-resolution", "--help"]);
    fabro_snapshot!(context.filters(), cmd, @"
    success: true
    exit_code: 0
    ----- stdout -----
    Push a conflict resolution onto a session pull request's head branch (denkhaus/work#1869 — the merger's session resolve push door)

    Usage: fabro pr push-resolution [OPTIONS] --repo <REPO> <ID> <COMMIT>

    Arguments:
      <ID>      The SESSION pull request whose head branch receives the resolution: it must be open and carry the merge:enabled label, and the commit must sit on its head branch in the calling run's checkout (the door pushes only that branch, read off the pull request itself)
      <COMMIT>  The resolution commit's sha (short or full), as committed on the pull request's head branch in the calling run's checkout

    Options:
          --json              Output as JSON [env: FABRO_JSON=]
          --server <SERVER>   Fabro server target: http(s) URL or absolute Unix socket path [env: FABRO_SERVER=]
          --debug             Enable DEBUG-level logging (default is INFO) [env: FABRO_DEBUG=]
          --repo <REPO>       The repository the pull request lives in (`owner/name`)
          --no-upgrade-check  Disable automatic upgrade check [env: FABRO_NO_UPGRADE_CHECK=true]
          --quiet             Suppress non-essential output [env: FABRO_QUIET=]
          --verbose           Enable verbose output [env: FABRO_VERBOSE=]
      -h, --help              Print help
    ----- stderr -----
    ");
}

/// The happy path: one POST to the session resolve door with the repo
/// and the commit, the pushed branch and sha rendered back.
#[test]
fn pr_push_resolution_uses_the_session_resolution_door() {
    let context = test_context!();
    let server = MockServer::start();
    let push_mock = server.mock(|when, then| {
        when.method("POST")
            .path("/api/v1/pull-requests/777/resolution")
            .header("content-type", "application/json")
            .json_body(serde_json::json!({
                "repo": "denkhaus/fabro",
                "commit": "f32050d6f"
            }));
        then.status(200)
            .header("Content-Type", "application/json")
            .json_body(serde_json::json!({
                "pull_request": "777",
                "pushed": true,
                "branch": "fix/1869-session-branch",
                "head_sha": "f32050d6f3a1b2c4d5e6f7a8b9c0d1e2f3a4b5c6"
            }));
    });

    let mut cmd = context.command();
    cmd.args([
        "pr",
        "push-resolution",
        "--server",
        &server.base_url(),
        "--repo",
        "denkhaus/fabro",
        "777",
        "f32050d6f",
    ]);

    fabro_snapshot!(context.filters(), cmd, @"
    success: true
    exit_code: 0
    ----- stdout -----
    pull request 777 resolution f32050d6f3a1b2c4d5e6f7a8b9c0d1e2f3a4b5c6 on fix/1869-session-branch — pushed
    ----- stderr -----
    ");

    push_mock.assert();
}

/// The tool's validation runs before any dial: a blank commit refuses
/// against a dead server, teaching the sha (both twins refuse the same
/// argv).
#[test]
fn pr_push_resolution_refuses_a_blank_commit_before_dialing() {
    let context = test_context!();
    let mut cmd = context.command();
    cmd.args([
        "pr",
        "push-resolution",
        "--server",
        "http://127.0.0.1:1",
        "--repo",
        "denkhaus/fabro",
        "777",
        "  ",
    ]);
    let output = cmd.output().expect("the command runs");
    assert!(!output.status.success(), "a blank commit refuses");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("resolution commit"),
        "the refusal teaches the sha: {stderr}"
    );
}
