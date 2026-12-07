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

/// The listing names the head branch (the conflict packet's `branch`).
#[tokio::test]
async fn the_label_listing_names_the_head_branch() {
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

// --- The goal-named session close (denkhaus/work#1957) --------------------
//
// A session pull request whose body names work items through the goal
// convention (`Work <owner>/work#<n>`) closes those items at the merge
// through the label door; a merge without the convention leaves them.

/// The scripted tracker for the session-close pins: one open item the
/// goal names, one the goal must never touch, and a record of every
/// close that landed.
struct SessionCloseTracker {
    item_key: usize,
    closed:   std::sync::Mutex<Vec<String>>,
}

impl SessionCloseTracker {
    fn new() -> Self {
        Self {
            item_key: 0,
            closed:   std::sync::Mutex::new(Vec::new()),
        }
    }

    fn closed_keys(&self) -> Vec<String> {
        self.closed.lock().expect("tracker lock").clone()
    }
}

#[async_trait::async_trait]
impl fabro_work::TrackerProvider for SessionCloseTracker {
    async fn list(
        &self,
        _project: &fabro_work::WorkProject,
        _filter: fabro_work::WorkItemFilter,
    ) -> anyhow::Result<Vec<fabro_work::WorkItem>> {
        Ok(Vec::new())
    }

    async fn get(
        &self,
        _project: &fabro_work::WorkProject,
        item_key: &str,
    ) -> anyhow::Result<Option<fabro_work::WorkItem>> {
        let key: usize = item_key.rsplit('#').next().and_then(|n| n.parse().ok()).unwrap_or(0);
        if self.item_key != key {
            return Ok(None);
        }
        Ok(Some(fabro_work::WorkItem {
            item_key:   item_key.to_string(),
            title:      "The stale-open session landing".to_string(),
            body:       "the item body".to_string(),
            state:      "open".to_string(),
            labels:     Vec::new(),
            priority:   2,
            url:        format!("https://github.com/denkhaus/work/issues/{key}"),
            updated_at: None,
            created_at: None,
            closed_at:  None,
        }))
    }

    async fn create(
        &self,
        _project: &fabro_work::WorkProject,
        _draft: fabro_work::WorkItemDraft,
    ) -> anyhow::Result<fabro_work::WorkItem> {
        anyhow::bail!("not needed")
    }

    async fn update(
        &self,
        _project: &fabro_work::WorkProject,
        _item_key: &str,
        _title: Option<&str>,
        _body: Option<&str>,
    ) -> anyhow::Result<fabro_work::WorkItem> {
        anyhow::bail!("not needed")
    }

    async fn close(
        &self,
        _project: &fabro_work::WorkProject,
        item_key: &str,
        _reason: &str,
    ) -> anyhow::Result<()> {
        self.closed
            .lock()
            .expect("tracker lock")
            .push(item_key.to_string());
        Ok(())
    }

    async fn comment(
        &self,
        _project: &fabro_work::WorkProject,
        _item_key: &str,
        _body: &str,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn project_claim(
        &self,
        _project: &fabro_work::WorkProject,
        _item_key: &str,
        _claim: &str,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn clear_claim(
        &self,
        _project: &fabro_work::WorkProject,
        _item_key: &str,
        _claim: &str,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

/// The state carrying the goal-named item's project: the tracker
/// override serves the item, the project registry maps the merged
/// repository to the tracker's project.
fn session_close_state(
    github: &MockServer,
    tracker: Arc<SessionCloseTracker>,
) -> Arc<AppState> {
    crate::test_support::TestAppStateBuilder::new()
        .vault_entries([("GITHUB_TOKEN", "ghu_test")])
        .github_api_base_url(github.base_url())
        .work_projects([fabro_work::WorkProject {
            project_id:               "fabro".to_string(),
            display_name:             "Fabro".to_string(),
            tracker_provider:         "github".to_string(),
            tracker_repo:             "denkhaus/work".to_string(),
            target_repo:              Some(REPO.to_string()),
            project_label:            "project:fabro".to_string(),
            lane_labels:              [
                ("develop".to_string(), "lane:develop".to_string()),
            ]
            .into_iter()
            .collect(),
            claim_label_prefix:       fabro_work::DEFAULT_CLAIM_LABEL_PREFIX.to_owned(),
            claim_comment_enabled:    false,
            backpressure_open_pr_cap: 0,
        }])
        .work_tracker(tracker as Arc<dyn fabro_work::TrackerProvider>)
        .build()
}

/// The grants of a merger run whose workflow declares the session
/// close door (the declaration `.fabro/workflows/merger/workflow.toml`
/// pins in production).
fn merger_grants_with_work_item_close() -> fabro_types::settings::run::RunGrantsSettings {
    fabro_types::settings::run::RunGrantsSettings {
        verdict_fields:     vec![fabro_types::OrchestrationField::Closable],
        observation_triage: false,
        work_item_close:    true,
        merge:              true,
        resolve_push:       true,
    }
}

/// A goal-named session landing closes the item at the merge
/// (denkhaus/work#1957): the pull request's body names
/// `Work denkhaus/work#1476`, the merge lands, the item closes, and the
/// response carries the closed key.
#[tokio::test]
async fn a_goal_named_session_merge_closes_the_item() {
    let github = MockServer::start();
    let tracker = Arc::new(SessionCloseTracker { item_key: 1476, ..SessionCloseTracker::new() });
    let state = session_close_state(&github, Arc::clone(&tracker));
    let merger = RunId::new();
    seed_run(&state, &merger, "merger", merger_grants_with_work_item_close(), None).await;

    github.mock(|when, then| {
        when.method("PUT").path("/repos/denkhaus/fabro/pulls/1476/merge");
        then.status(200).json_body(json!({"sha": "abc123"}));
    });
    github.mock(|when, then| {
        when.method("GET").path("/repos/denkhaus/fabro/pulls/1476");
        then.status(200).json_body(json!({
            "number": 1476, "title": "session work", "state": "closed", "draft": false,
            "merged": true,
            "body": "Work denkhaus/work#1476: claim it, implement, gate, review, exit",
            "additions": 1, "deletions": 1, "changed_files": 1,
            "html_url": "https://github.com/denkhaus/fabro/pull/1476",
            "user": {"login": "denkhaus"},
            "head": {"ref": "fix/1957-session-close"}, "base": {"ref": "denkhaus"},
            "created_at": "2026-12-05T10:00:00Z", "updated_at": "2026-12-05T11:00:00Z"
        }));
    });
    github.mock(|when, then| {
        when.method("GET").path("/repos/denkhaus/fabro/issues");
        then.status(200).json_body(json!([]));
    });

    let response = call(
        &state,
        &merger,
        Method::POST,
        "/pull-requests/1476/merge",
        Some(json!({"repo": REPO, "method": "merge"})),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK, "the merge lands");
    let body = body_json(response).await;
    assert_eq!(
        body["closed_items"],
        json!(["denkhaus/work#1476"]),
        "the response names the goal-named close: {body}"
    );
    assert_eq!(
        tracker.closed_keys(),
        vec!["denkhaus/work#1476".to_string()],
        "the goal-named item closed at the merge"
    );
}

/// A merge without the goal convention closes nothing
/// (denkhaus/work#1957): an ordinary pull-request body leaves every
/// item open — the parse is convention-scoped, never a guess.
#[tokio::test]
async fn a_merge_without_the_goal_convention_closes_nothing() {
    let github = MockServer::start();
    let tracker = Arc::new(SessionCloseTracker { item_key: 1476, ..SessionCloseTracker::new() });
    let state = session_close_state(&github, Arc::clone(&tracker));
    let merger = RunId::new();
    seed_run(&state, &merger, "merger", merger_grants_with_work_item_close(), None).await;

    github.mock(|when, then| {
        when.method("PUT").path("/repos/denkhaus/fabro/pulls/1476/merge");
        then.status(200).json_body(json!({"sha": "abc123"}));
    });
    github.mock(|when, then| {
        when.method("GET").path("/repos/denkhaus/fabro/pulls/1476");
        then.status(200).json_body(json!({
            "number": 1476, "title": "session work", "state": "closed", "draft": false,
            "merged": true,
            "body": "mentions denkhaus/work#1476 in prose but not through the convention",
            "additions": 1, "deletions": 1, "changed_files": 1,
            "html_url": "https://github.com/denkhaus/fabro/pull/1476",
            "user": {"login": "denkhaus"},
            "head": {"ref": "fix/no-convention"}, "base": {"ref": "denkhaus"},
            "created_at": "2026-12-05T10:00:00Z", "updated_at": "2026-12-05T11:00:00Z"
        }));
    });
    github.mock(|when, then| {
        when.method("GET").path("/repos/denkhaus/fabro/issues");
        then.status(200).json_body(json!([]));
    });

    let response = call(
        &state,
        &merger,
        Method::POST,
        "/pull-requests/1476/merge",
        Some(json!({"repo": REPO, "method": "merge"})),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK, "the merge lands");
    let body = body_json(response).await;
    assert_eq!(body["closed_items"], json!([]), "nothing closes: {body}");
    assert!(
        tracker.closed_keys().is_empty(),
        "the item stays open without the convention"
    );
}

/// A worker whose workflow declares no `work_item_close` grant merges
/// but closes nothing (ADR-0052): the session close is a declared door.
#[tokio::test]
async fn a_worker_without_the_work_item_close_grant_skips_the_close() {
    let github = MockServer::start();
    let tracker = Arc::new(SessionCloseTracker { item_key: 1476, ..SessionCloseTracker::new() });
    let state = session_close_state(&github, Arc::clone(&tracker));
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
        when.method("PUT").path("/repos/denkhaus/fabro/pulls/1476/merge");
        then.status(200).json_body(json!({"sha": "abc123"}));
    });
    github.mock(|when, then| {
        when.method("GET").path("/repos/denkhaus/fabro/issues");
        then.status(200).json_body(json!([]));
    });

    let response = call(
        &state,
        &merger,
        Method::POST,
        "/pull-requests/1476/merge",
        Some(json!({"repo": REPO, "method": "merge"})),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK, "the merge itself lands");
    let body = body_json(response).await;
    assert_eq!(body["closed_items"], json!([]), "the close is a declared door: {body}");
    assert!(
        tracker.closed_keys().is_empty(),
        "an undeclared workflow never closes the goal-named item"
    );
}
