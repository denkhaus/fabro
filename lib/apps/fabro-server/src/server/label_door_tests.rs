//! The label door over a mocked GitHub (ADR-0040's session half,
//! denkhaus/work#1205) and its conflict route (denkhaus/work#1869): the
//! listing names each pull request's head branch, a merge refusal that
//! is a CONFLICT answers 409 `merge_conflict` (the same typed signal the
//! run merge door carries — the fast path's label arm packets the pull
//! request for the resolve pass on exactly that code), every other
//! refusal stays a 502, and the session resolve door
//! (`POST /pull-requests/{id}/resolution`) refuses every unauthorized
//! shape BEFORE any sandbox or forge push: a run without the
//! `resolve_push` grant, a closed or merged pull request, an open one
//! without the `merge:enabled` label, a head branch equal to the base
//! (line) branch, and a head under `fabro/run/` (the run door's
//! namespace). The forge-facing landing itself is pinned in
//! `resolution_push.rs` against a local bare origin.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use fabro_types::RunId;
use httpmock::MockServer;
use serde_json::{Value, json};
use tower::ServiceExt;

use super::merge_door_tests::seed_run;
use crate::server::AppState;
use crate::test_support::{build_test_router, create_github_token_app_state};

const REPO: &str = "denkhaus/fabro";

async fn call(
    state: &Arc<AppState>,
    worker: &RunId,
    method: Method,
    path_and_query: &str,
    body: Option<Value>,
) -> axum::http::Response<Body> {
    let app = build_test_router(Arc::clone(state));
    let token = state.test_issue_worker_token_with_run_tools(worker);
    let mut request = Request::builder()
        .method(method)
        .uri(format!(
            "/api/v1/{}",
            path_and_query.trim_start_matches('/')
        ))
        .header(header::AUTHORIZATION, format!("Bearer {token}"));
    let body = match body {
        Some(json) => {
            request = request.header(header::CONTENT_TYPE, "application/json");
            Body::from(json.to_string())
        }
        None => Body::empty(),
    };
    app.oneshot(request.body(body).expect("request builds"))
        .await
        .expect("request runs")
}

async fn push_as(state: &Arc<AppState>, worker: &RunId, id: &str) -> axum::http::Response<Body> {
    call(
        state,
        worker,
        Method::POST,
        &format!("/pull-requests/{id}/resolution"),
        Some(json!({"repo": REPO, "commit": "abc123"})),
    )
    .await
}

async fn body_json(response: axum::http::Response<Body>) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("response body");
    serde_json::from_slice(&bytes).expect("response json")
}

fn detail(head: &str, base: &str, state: &str, merged: bool) -> Value {
    json!({
        "number": 777, "state": state, "draft": false, "merged": merged, "title": "session work",
        "body": null, "additions": 1, "deletions": 1, "changed_files": 1,
        "html_url": "https://github.com/denkhaus/fabro/pull/777",
        "user": {"login": "denkhaus"},
        "head": {"ref": head}, "base": {"ref": base},
        "created_at": "2026-12-01T10:00:00Z", "updated_at": "2026-12-01T11:00:00Z"
    })
}

/// The admission worklist on the forge: open, labeled pull requests
/// #777, #781 and #782 on the issues page, their heads on the pulls
/// page — the label arm's worklist, and the session resolve door's
/// admission read.
fn label_listing_mock(github: &MockServer) {
    let issue = |number: u64| {
        json!({
            "number": number, "title": "session work", "state": "open",
            "body": format!("Work denkhaus/work#1957: session landing #{number}"),
            "html_url": format!("https://github.com/denkhaus/fabro/pull/{number}"),
            "labels": [{"name": "merge:enabled"}],
            "pull_request": {"url": format!("https://api.github.com/repos/denkhaus/fabro/pulls/{number}")}
        })
    };
    github.mock(|when, then| {
        when.method("GET").path("/repos/denkhaus/fabro/issues");
        then.status(200)
            .json_body(json!([issue(777), issue(781), issue(782)]));
    });
    github.mock(|when, then| {
        when.method("GET").path("/repos/denkhaus/fabro/pulls");
        then.status(200).json_body(json!([
            {"number": 777, "head": {"ref": "fix/1869-session-branch"}},
            {"number": 781, "head": {"ref": "denkhaus"}},
            {"number": 782, "head": {"ref": "fabro/run/01ARZ3NDEKTSV4RRFFQ69G5FAV"}}
        ]));
    });
}

/// The listing names the head branch (the conflict packet's `branch`)
/// and the body (denkhaus/work#1957: the merger's session arm parses
/// the goal convention from title and body to close the named work
/// items at the merge).
#[tokio::test]
async fn the_label_listing_names_the_head_branch_and_body() {
    let github = MockServer::start();
    let state = create_github_token_app_state(Some("ghu_test"), Some(github.base_url()));
    let merger = RunId::new();
    seed_run(
        &state,
        &merger,
        "merger",
        crate::test_support::test_grants_integrator(),
        None,
    )
    .await;
    label_listing_mock(&github);

    let response = call(
        &state,
        &merger,
        Method::GET,
        "/pull-requests?repo=denkhaus%2Ffabro&label=merge%3Aenabled",
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["data"][0]["id"], "777");
    assert_eq!(
        body["data"][0]["head_branch"], "fix/1869-session-branch",
        "the listing carries the head branch: {body}"
    );
    assert_eq!(
        body["data"][0]["body"], "Work denkhaus/work#1957: session landing #777",
        "the listing carries the body the session arm parses: {body}"
    );
}

/// A merge refusal that is a conflict answers 409 `merge_conflict` —
/// the typed signal the label arm routes on.
#[tokio::test]
async fn the_label_merge_conflict_answers_the_typed_merge_conflict_code() {
    let github = MockServer::start();
    let state = create_github_token_app_state(Some("ghu_test"), Some(github.base_url()));
    let merger = RunId::new();
    seed_run(
        &state,
        &merger,
        "merger",
        crate::test_support::test_grants_integrator(),
        None,
    )
    .await;
    github.mock(|when, then| {
        when.method("PUT")
            .path("/repos/denkhaus/fabro/pulls/777/merge");
        then.status(405)
            .json_body(json!({"message": "Pull Request is not mergeable"}));
    });

    let response = call(
        &state,
        &merger,
        Method::POST,
        "/pull-requests/777/merge",
        Some(json!({"repo": REPO, "method": "merge"})),
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::CONFLICT,
        "a conflict is a 409, never a 502"
    );
    let body = body_json(response).await;
    assert_eq!(
        body["errors"][0]["code"], "merge_conflict",
        "the refusal carries the typed code: {body}"
    );
}

/// Every other refusal stays a reported failure (502) — the fast path
/// fails the stage on it.
#[tokio::test]
async fn a_transport_refusal_on_the_label_merge_stays_a_failed_call() {
    let github = MockServer::start();
    let state = create_github_token_app_state(Some("ghu_test"), Some(github.base_url()));
    let merger = RunId::new();
    seed_run(
        &state,
        &merger,
        "merger",
        crate::test_support::test_grants_integrator(),
        None,
    )
    .await;
    github.mock(|when, then| {
        when.method("PUT")
            .path("/repos/denkhaus/fabro/pulls/777/merge");
        then.status(500).json_body(json!({"message": "boom"}));
    });

    let response = call(
        &state,
        &merger,
        Method::POST,
        "/pull-requests/777/merge",
        Some(json!({"repo": REPO, "method": "merge"})),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let body = body_json(response).await;
    assert_ne!(body["errors"][0]["code"], "merge_conflict", "{body}");
}

/// The session resolve door refuses every unauthorized shape before any
/// sandbox or forge push, each with its teaching code.
#[tokio::test]
async fn the_session_resolution_door_refuses_every_unauthorized_shape() {
    let github = MockServer::start();
    let state = create_github_token_app_state(Some("ghu_test"), Some(github.base_url()));
    let merger = RunId::new();
    let plain = RunId::new();
    seed_run(
        &state,
        &merger,
        "merger",
        crate::test_support::test_grants_integrator(),
        None,
    )
    .await;
    seed_run(
        &state,
        &plain,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        None,
    )
    .await;

    // The admission worklist: one open, labeled pull request — #777.
    // Every other id below is NOT on it; the detail reads tell the
    // arms apart.
    label_listing_mock(&github);
    // #778: closed, not merged (the state word refuses it).
    github.mock(|when, then| {
        when.method("GET").path("/repos/denkhaus/fabro/pulls/778");
        then.status(200)
            .json_body(detail("fix/closed", "denkhaus", "closed", false));
    });
    // #779: merged.
    github.mock(|when, then| {
        when.method("GET").path("/repos/denkhaus/fabro/pulls/779");
        then.status(200)
            .json_body(detail("fix/merged", "denkhaus", "closed", true));
    });
    // #780: open WITHOUT the label — never admitted to the merger.
    github.mock(|when, then| {
        when.method("GET").path("/repos/denkhaus/fabro/pulls/780");
        then.status(200)
            .json_body(detail("fix/unlabeled", "denkhaus", "open", false));
    });
    // #781 and #782 are admitted (below) but their head is the base
    // branch itself / a run-door branch.
    github.mock(|when, then| {
        when.method("GET").path("/repos/denkhaus/fabro/pulls/781");
        then.status(200)
            .json_body(detail("denkhaus", "denkhaus", "open", false));
    });
    github.mock(|when, then| {
        when.method("GET").path("/repos/denkhaus/fabro/pulls/782");
        then.status(200).json_body(detail(
            "fabro/run/01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "denkhaus",
            "open",
            false,
        ));
    });
    // #999: the forge knows no such pull request.
    github.mock(|when, then| {
        when.method("GET").path("/repos/denkhaus/fabro/pulls/999");
        then.status(404).json_body(json!({"message": "Not Found"}));
    });

    // The grant: a plain worker's workflow declares no resolve_push.
    let refused = push_as(&state, &plain, "777").await;
    assert_eq!(
        refused.status(),
        StatusCode::FORBIDDEN,
        "a plain worker refuses"
    );
    let body = body_json(refused).await;
    assert_eq!(
        body["errors"][0]["code"], "resolution_push_not_allowed",
        "{body}"
    );

    // Closed and merged pull requests: nothing left to resolve.
    for closed in ["778", "779"] {
        let response = push_as(&state, &merger, closed).await;
        assert_eq!(
            response.status(),
            StatusCode::CONFLICT,
            "#{closed} is closed"
        );
        let body = body_json(response).await;
        assert_eq!(
            body["errors"][0]["code"], "resolution_push_pull_request_closed",
            "#{closed}: {body}"
        );
    }

    // Open without the label: never admitted to the merger.
    let unlabeled = push_as(&state, &merger, "780").await;
    assert_eq!(unlabeled.status(), StatusCode::FORBIDDEN);
    let body = body_json(unlabeled).await;
    assert_eq!(
        body["errors"][0]["code"], "resolution_push_not_enabled",
        "{body}"
    );

    // A head equal to the base is the line branch — never the door's.
    let line = push_as(&state, &merger, "781").await;
    assert_eq!(line.status(), StatusCode::FORBIDDEN);
    let body = body_json(line).await;
    assert_eq!(
        body["errors"][0]["code"], "resolution_push_branch_scope",
        "{body}"
    );

    // A fabro/run/ head belongs to the run door.
    let run_branch = push_as(&state, &merger, "782").await;
    assert_eq!(run_branch.status(), StatusCode::FORBIDDEN);
    let body = body_json(run_branch).await;
    assert_eq!(
        body["errors"][0]["code"], "resolution_push_branch_scope",
        "{body}"
    );

    // An unknown pull request.
    let missing = push_as(&state, &merger, "999").await;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);

    // A blank commit is the caller's malformed request.
    let blank = call(
        &state,
        &merger,
        Method::POST,
        "/pull-requests/777/resolution",
        Some(json!({"repo": REPO, "commit": "  "})),
    )
    .await;
    assert_eq!(blank.status(), StatusCode::BAD_REQUEST);
    let body = body_json(blank).await;
    assert_eq!(
        body["errors"][0]["code"], "resolution_push_commit_missing",
        "{body}"
    );
}
