//! Split from the former `server/tests.rs` monolith (denkhaus/work#1520).
use axum::body::Body;
use axum::http::{Method, Request, header};
use fabro_types::{RunId, RunTarget};
use serde_json::json;
use tower::ServiceExt;

use super::tests_common::{create_run_with_bearer, response_json};
use super::*;
use crate::test_support::*;

#[tokio::test]
async fn workflow_version_registration_requires_user_or_run_tools_capability() {
    let (state, app) = jwt_auth_app();
    let run_id = RunId::new();
    let body = json!({
        "entrypoint": "workflow.fabro",
        "files": {"workflow.fabro": "digraph W {}"},
        "workflow_dependencies": {},
    });
    for (token, expected) in [
        (issue_test_user_jwt(), StatusCode::CREATED),
        (
            issue_test_run_tools_worker_token(&run_id),
            StatusCode::CREATED,
        ),
        (issue_test_worker_token(&run_id), StatusCode::FORBIDDEN),
    ] {
        let response = app
            .clone()
            .oneshot(json_bearer_request(
                Method::POST,
                "/workflow-versions",
                &token,
                &body,
            ))
            .await
            .unwrap();
        fabro_test::expect_axum_status(response, expected, "POST /workflow-versions actor matrix")
            .await;
    }
    for body in [serde_json::to_string(&body).unwrap(), "{".to_string()] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(api("/workflow-versions"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        fabro_test::expect_axum_status(
            response,
            StatusCode::UNAUTHORIZED,
            "anonymous POST /workflow-versions",
        )
        .await;
    }
    let response = app
        .oneshot(bearer_request(
            Method::GET,
            "/runs",
            &issue_test_user_jwt(),
            Body::empty(),
        ))
        .await
        .unwrap();
    let listed =
        fabro_test::expect_axum_json(response, StatusCode::OK, "GET /runs after registration")
            .await;
    assert_eq!(listed["data"], json!([]));
    assert!(
        state
            .stores
            .runs
            .load_run_projection(&run_id)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn run_tools_worker_registers_contents_then_creates_by_version_id() {
    let (state, app) = jwt_auth_app();
    let parent_id = create_run_with_bearer(&app, &issue_test_user_jwt()).await;
    let token = issue_test_run_tools_worker_token(&parent_id);
    let response = app
        .clone()
        .oneshot(json_bearer_request(
            Method::POST,
            "/workflow-versions",
            &token,
            &json!({
                "entrypoint": "child.fabro",
                "files": {"child.fabro": MINIMAL_DOT},
                "workflow_dependencies": {}
            }),
        ))
        .await
        .unwrap();
    let registered = response_json!(response, StatusCode::CREATED).await;
    let response = app
        .oneshot(json_bearer_request(
            Method::POST,
            "/runs",
            &token,
            &json!({
                "workflow_version_id": registered["workflow_version_id"],
                "target": {"kind": "none"},
                "args": {"dry_run": true},
                "parent_id": parent_id,
                "goal": "A child created from sandbox-supplied contents"
            }),
        ))
        .await
        .unwrap();
    let child = response_json!(response, StatusCode::CREATED).await;
    assert_eq!(child["parent_id"], parent_id.to_string());
    assert_eq!(child["lifecycle"]["status"]["kind"], "submitted");
    let child_id = child["id"].as_str().unwrap().parse::<RunId>().unwrap();
    let projection = state
        .stores
        .runs
        .load_run_projection(&child_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::to_value(projection.spec.workflow_version_id).unwrap(),
        registered["workflow_version_id"]
    );
    assert_eq!(projection.spec.target, Some(RunTarget::None {}));
    assert!(projection.start.is_none());
}
