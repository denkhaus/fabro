//! The operator-question door (denkhaus/work#2054): the worker-token door
//! behind `fabro_ask_operator`. The tests pin the door's policy frame —
//! the interactive-item gating, the per-run budget — and that the
//! question the door appends surfaces on the run's pending-question
//! surface and leaves it on close.

use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use fabro_work::{TrackerProvider, WorkItem, WorkItemDraft, WorkItemFilter, WorkProject};
use serde_json::{Value, json};
use tower::ServiceExt;

use super::tests_common::{create_run_with_bearer, response_json};
use super::*;
use crate::test_support::*;

/// The tracker the gating reads: one item per key, with its labels.
struct ScriptedTracker {
    items: Vec<(String, Vec<String>)>,
}

impl ScriptedTracker {
    fn with(item_key: &str, labels: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            items: vec![(
                item_key.to_string(),
                labels.iter().map(ToString::to_string).collect(),
            )],
        })
    }
}

#[async_trait]
impl TrackerProvider for ScriptedTracker {
    async fn list(
        &self,
        _project: &WorkProject,
        _filter: WorkItemFilter,
    ) -> anyhow::Result<Vec<WorkItem>> {
        Ok(Vec::new())
    }

    async fn get(
        &self,
        _project: &WorkProject,
        item_key: &str,
    ) -> anyhow::Result<Option<WorkItem>> {
        Ok(self
            .items
            .iter()
            .find(|(key, _)| key == item_key)
            .map(|(key, labels)| WorkItem {
                item_key:   key.clone(),
                title:      "the interactive item".to_string(),
                body:       String::new(),
                state:      "open".to_string(),
                labels:     labels.clone(),
                priority:   2,
                url:        format!("https://github.com/{key}"),
                updated_at: None,
                created_at: None,
                closed_at:  None,
            }))
    }

    async fn create(
        &self,
        _project: &WorkProject,
        _draft: WorkItemDraft,
    ) -> anyhow::Result<WorkItem> {
        anyhow::bail!("not needed")
    }

    async fn update(
        &self,
        _project: &WorkProject,
        _item_key: &str,
        _title: Option<&str>,
        _body: Option<&str>,
    ) -> anyhow::Result<WorkItem> {
        anyhow::bail!("not needed")
    }

    async fn close(
        &self,
        _project: &WorkProject,
        _item_key: &str,
        _reason: &str,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn comment(
        &self,
        _project: &WorkProject,
        _item_key: &str,
        _body: &str,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn project_claim(
        &self,
        _project: &WorkProject,
        _item_key: &str,
        _run_id: &str,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn clear_claim(
        &self,
        _project: &WorkProject,
        _item_key: &str,
        _run_id: &str,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

/// An app whose tracker scripts one item (`denkhaus/work#77`, labels from
/// the caller) and whose work store holds that project, with a run
/// claiming the item. Returns (app, run_id, worker_token).
async fn app_with_claimed_item(labels: &[&str]) -> (Router, RunId, String) {
    let state = TestAppStateBuilder::new()
        .work_tracker(ScriptedTracker::with("denkhaus/work#77", labels))
        .build();
    let app = build_router(Arc::clone(&state), jwt_auth_mode());
    let run_id = create_run_with_bearer(&app, &issue_test_user_jwt()).await;
    let store = fabro_work::WorkStore::new(state.db_pool.clone());
    store
        .upsert_project(&WorkProject {
            project_id:               "fabro".to_string(),
            display_name:             "Fabro".to_string(),
            tracker_provider:         "github".to_string(),
            tracker_repo:             "denkhaus/work".to_string(),
            target_repo:              None,
            project_label:            "project:fabro".to_string(),
            lane_labels:              [("loop".to_string(), "lane:loop".to_string())]
                .into_iter()
                .collect(),
            claim_label_prefix:       "fabro:run:".to_string(),
            claim_comment_enabled:    false,
            backpressure_open_pr_cap: 0,
        })
        .await
        .expect("project upserts");
    let granted = store
        .grant(&fabro_work::GrantRequest {
            project_id: "fabro".to_string(),
            item_key: "denkhaus/work#77".to_string(),
            run_id,
            lane: "loop".to_string(),
        })
        .await
        .expect("grant");
    assert!(matches!(granted, fabro_work::GrantOutcome::Granted(_)));
    let worker_token = issue_test_worker_token(&run_id);
    (app, run_id, worker_token)
}

async fn post_question(
    app: &Router,
    run_id: &RunId,
    worker_token: &str,
    body: Value,
) -> axum::response::Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(api(&format!("/runs/{run_id}/operator-questions")))
                .header(header::AUTHORIZATION, format!("Bearer {worker_token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .expect("the question request builds"),
        )
        .await
        .expect("the question routes")
}

async fn post_close(
    app: &Router,
    run_id: &RunId,
    worker_token: &str,
    qid: &str,
) -> axum::response::Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(api(&format!(
                    "/runs/{run_id}/operator-questions/{qid}/close"
                )))
                .header(header::AUTHORIZATION, format!("Bearer {worker_token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({"reason": "timeout"}).to_string()))
                .expect("the close request builds"),
        )
        .await
        .expect("the close routes")
}

fn question_body() -> Value {
    json!({
        "question": "compact cards or list rows?",
        "options": [
            {"key": "cards", "label": "Compact cards"},
            {"key": "rows", "label": "List rows"}
        ],
        "context": "the fork's background",
        "timeout_seconds": 600
    })
}

async fn pending_questions(app: &Router, run_id: &RunId, bearer: &str) -> Value {
    response_json!(
        app.clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(api(&format!("/runs/{run_id}/questions")))
                    .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
                    .body(Body::empty())
                    .expect("the questions request builds")
            )
            .await
            .expect("the questions route"),
        StatusCode::OK
    )
    .await
}

#[tokio::test]
async fn a_worker_question_surfaces_on_the_pending_question_surface() {
    let (app, run_id, worker_token) = app_with_claimed_item(&["interactive"]).await;
    let response = post_question(&app, &run_id, &worker_token, question_body()).await;
    let created = response_json!(response, StatusCode::OK).await;
    let question_id = created["question_id"].as_str().expect("the id").to_string();
    assert_eq!(question_id, "ask~1");

    // The question the door appended is pending: the board's dock reads
    // this surface, and the answer door serves it.
    let questions = pending_questions(&app, &run_id, &issue_test_user_jwt()).await;
    let listed = questions["data"].as_array().expect("a question list");
    let asked = listed
        .iter()
        .find(|question| question["id"].as_str() == Some(question_id.as_str()))
        .expect("the operator question is pending");
    assert_eq!(asked["stage"], json!("operator"));
    assert_eq!(asked["question_type"], json!("multiple_choice"));
    assert_eq!(asked["options"].as_array().expect("options").len(), 2);

    // Closing it (the timeout fallback) drops it from the surface.
    let response = post_close(&app, &run_id, &worker_token, &question_id).await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let questions = pending_questions(&app, &run_id, &issue_test_user_jwt()).await;
    assert!(
        !questions["data"]
            .as_array()
            .expect("a question list")
            .iter()
            .any(|question| question["id"].as_str() == Some(question_id.as_str())),
        "the closed question left the surface: {questions}"
    );
}

#[tokio::test]
async fn the_budget_refuses_the_third_question() {
    let (app, run_id, worker_token) = app_with_claimed_item(&["interactive"]).await;
    for _ in 0..fabro_tool::OPERATOR_ASK_BUDGET_PER_RUN {
        let response = post_question(&app, &run_id, &worker_token, question_body()).await;
        assert_eq!(response.status(), StatusCode::OK);
    }
    let response = post_question(&app, &run_id, &worker_token, question_body()).await;
    let body = response_json!(response, StatusCode::CONFLICT).await;
    assert!(
        body["errors"][0]["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("budget"),
        "the refusal names the budget: {body}"
    );
}

#[tokio::test]
async fn a_run_without_an_interactive_claim_is_refused() {
    let (app, run_id, worker_token) = app_with_claimed_item(&["lane:loop"]).await;
    let response = post_question(&app, &run_id, &worker_token, question_body()).await;
    let body = response_json!(response, StatusCode::FORBIDDEN).await;
    assert!(
        body["errors"][0]["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("interactive"),
        "the refusal names the interactive gating: {body}"
    );
}

#[tokio::test]
async fn an_invalid_question_is_refused_at_the_door() {
    let (app, run_id, worker_token) = app_with_claimed_item(&["interactive"]).await;
    let mut one_option = question_body();
    one_option["options"] = json!([{"key": "cards", "label": "Compact cards"}]);
    let response = post_question(&app, &run_id, &worker_token, one_option).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let mut blank = question_body();
    blank["question"] = json!("   ");
    let response = post_question(&app, &run_id, &worker_token, blank).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}
