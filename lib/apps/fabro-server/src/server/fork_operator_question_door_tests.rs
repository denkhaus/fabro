//! Fork presence pins for the operator-question door (denkhaus/work#2054):
//! the server half of `fabro_ask_operator`. The door surfaces a tool-asked
//! question on the run's question surface, gates on the claimed item's
//! interactive label, enforces the per-run budget, delivers the board's
//! answer over the worker control channel, and retires an unanswered
//! question on its timeout. These pins prove the whole door survives on
//! the fork side of any upstream merge.

use std::sync::Arc as StdArc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use fabro_types::RunId;
use serde_json::json;
use tower::ServiceExt;

use super::tests_common::{assert_status, response_json};
use super::*;
use crate::test_support::*;

fn work_item_with_labels(item_key: &str, labels: &[&str]) -> fabro_work::WorkItem {
    fabro_work::WorkItem {
        item_key:   item_key.to_string(),
        title:      "An interactive item".to_string(),
        body:       "The item's body".to_string(),
        state:      "open".to_string(),
        labels:     labels.iter().map(ToString::to_string).collect(),
        priority:   2,
        url:        format!("https://github.com/{item_key}"),
        updated_at: None,
        created_at: None,
        closed_at:  None,
    }
}

async fn ask_operator(
    app: &Router,
    bearer: &str,
    run_id: &RunId,
    body: serde_json::Value,
) -> axum::response::Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(api(&format!("/runs/{run_id}/questions/operator")))
                .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn grant_claim(state: &AppState, project_id: &str, item_key: &str, run_id: &RunId) {
    state
        .work_store()
        .grant(&fabro_work::GrantRequest {
            project_id: project_id.to_string(),
            item_key:   item_key.to_string(),
            run_id:     *run_id,
            lane:       "develop".to_string(),
        })
        .await
        .expect("the test claim grants");
}

async fn list_questions(app: &Router, bearer: &str, run_id: &RunId) -> serde_json::Value {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(api(&format!("/runs/{run_id}/questions")))
                .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    response_json!(response, StatusCode::OK).await
}

#[tokio::test]
async fn the_door_serves_only_a_claimed_interactive_item() {
    let state = TestAppStateBuilder::new()
        .work_projects([test_work_project("fabro")])
        .build();
    let app = crate::test_support::build_test_router(StdArc::clone(&state));
    let run_id = create_run(&app, MINIMAL_DOT)
        .await
        .parse::<RunId>()
        .unwrap();
    let bearer = state.test_issue_worker_token_with_run_tools(&run_id);
    let body = json!({"question": "Which layout?"});

    // No claim: the door refuses.
    let response = ask_operator(&app, &bearer, &run_id, body.clone()).await;
    assert_status!(response, StatusCode::FORBIDDEN).await;

    // A claim on an item that carries no interactive label: refused.
    state
        .stores
        .work_item_views
        .put(
            "fabro",
            &work_item_with_labels("denkhaus/work#2", &["lane:develop"]),
        )
        .await
        .expect("the view seeds");
    grant_claim(&state, "fabro", "denkhaus/work#2", &run_id).await;
    let response = ask_operator(&app, &bearer, &run_id, body.clone()).await;
    assert_status!(response, StatusCode::FORBIDDEN).await;

    // A plain worker token (no run-tools capability) is refused even
    // with the claim and the label.
    state
        .stores
        .work_item_views
        .put(
            "fabro",
            &work_item_with_labels("denkhaus/work#3", &["interactive"]),
        )
        .await
        .expect("the view seeds");
    let plain_bearer = state.test_issue_worker_token(&run_id);
    let response = ask_operator(&app, &plain_bearer, &run_id, body).await;
    assert_status!(response, StatusCode::FORBIDDEN).await;
}

#[tokio::test]
async fn the_door_surfaces_the_question_answers_it_and_enforces_the_budget() {
    let state = TestAppStateBuilder::new()
        .work_projects([test_work_project("fabro")])
        .build();
    let app = crate::test_support::build_test_router(StdArc::clone(&state));
    let run_id = create_run(&app, MINIMAL_DOT)
        .await
        .parse::<RunId>()
        .unwrap();
    let bearer = state.test_issue_worker_token_with_run_tools(&run_id);

    state
        .stores
        .work_item_views
        .put(
            "fabro",
            &work_item_with_labels("denkhaus/work#4", &["interactive"]),
        )
        .await
        .expect("the view seeds");
    grant_claim(&state, "fabro", "denkhaus/work#4", &run_id).await;

    let body = json!({
        "question": "Which layout?",
        "options": [
            {"key": "compact", "label": "Compact cards"},
            {"key": "spacious", "label": "Spacious cards"}
        ],
        "context": "the fork's background",
        "timeout_seconds": 600
    });
    let response = ask_operator(&app, &bearer, &run_id, body).await;
    let body = response_json!(response, StatusCode::OK).await;
    let qid = body["question_id"].as_str().unwrap().to_string();
    assert!(
        qid.starts_with("operator~"),
        "the id names its origin: {qid}"
    );

    // The question surfaces as a pending interview — the dock's shape.
    let questions = list_questions(&app, &bearer, &run_id).await;
    let questions = questions["data"].as_array().unwrap().clone();
    let question = questions
        .iter()
        .find(|question| question["id"].as_str() == Some(qid.as_str()))
        .unwrap_or_else(|| panic!("the operator question is pending: {questions:?}"));
    assert_eq!(question["question_type"], "multiple_choice");
    assert_eq!(question["options"][0]["key"].as_str(), Some("compact"));

    // The answer delivery: the run's worker transport receives the
    // interview.answer envelope by qid, exactly as a gate answer does.
    let (answer_transport, mut control_rx) = worker_transport_with_receiver(run_id).await;
    {
        let mut runs = state.runs.lock().expect("runs lock poisoned");
        let managed_run = runs.get_mut(&run_id).expect("run should exist");
        managed_run.status = RunStatus::Running;
        managed_run.answer_transport = Some(answer_transport);
    }
    let answer = json!({"kind": "selected", "option_key": "compact"});
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(api(&format!("/runs/{run_id}/questions/{qid}/answer")))
                .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(answer.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_status!(response, StatusCode::NO_CONTENT).await;

    let envelope = control_rx.recv().await.expect("the answer envelope");
    let delivered = format!("{envelope:?}");
    assert!(
        delivered.contains(qid.as_str()) && delivered.contains("InterviewAnswer"),
        "the answer travels the worker control channel by qid: {delivered}"
    );

    // The answered question leaves the surface.
    let questions = list_questions(&app, &bearer, &run_id).await;
    assert!(
        !questions["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|question| question["id"].as_str() == Some(qid.as_str())),
        "the answered question is gone: {questions:?}"
    );

    // The budget: the answered question still counts, so exactly one
    // more ask fits before the door refuses.
    let response = ask_operator(&app, &bearer, &run_id, json!({"question": "one more?"})).await;
    assert_status!(response, StatusCode::OK).await;
    let response = ask_operator(&app, &bearer, &run_id, json!({"question": "one too many?"})).await;
    assert_status!(response, StatusCode::TOO_MANY_REQUESTS).await;
}

#[tokio::test]
async fn an_unanswered_question_expires_off_the_surface() {
    let state = TestAppStateBuilder::new()
        .work_projects([test_work_project("fabro")])
        .build();
    let app = crate::test_support::build_test_router(StdArc::clone(&state));
    let run_id = create_run(&app, MINIMAL_DOT)
        .await
        .parse::<RunId>()
        .unwrap();
    let bearer = state.test_issue_worker_token_with_run_tools(&run_id);

    state
        .stores
        .work_item_views
        .put(
            "fabro",
            &work_item_with_labels("denkhaus/work#5", &["interactive"]),
        )
        .await
        .expect("the view seeds");
    grant_claim(&state, "fabro", "denkhaus/work#5", &run_id).await;

    let response = ask_operator(
        &app,
        &bearer,
        &run_id,
        json!({"question": "Which layout?", "timeout_seconds": 1}),
    )
    .await;
    let body = response_json!(response, StatusCode::OK).await;
    let qid = body["question_id"].as_str().unwrap().to_string();

    let questions = list_questions(&app, &bearer, &run_id).await;
    assert!(
        questions["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|question| question["id"].as_str() == Some(qid.as_str())),
        "the question is pending before its timeout"
    );

    tokio::time::sleep(Duration::from_millis(1500)).await;
    for _ in 0..20 {
        let questions = list_questions(&app, &bearer, &run_id).await;
        if !questions["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|question| question["id"].as_str() == Some(qid.as_str()))
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the expired question leaves the run's question surface");
}
