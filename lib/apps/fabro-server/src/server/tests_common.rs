//! Shared test utilities that depend on dev-dependencies (the fabro_test
//! assertion macros and the request helpers that use them), split from the
//! former `server/tests.rs` monolith (denkhaus/work#1520). Kept
//! `#[cfg(test)]`-gated instead of `test-support` so `cargo build
//! --features test-support` stays dev-dependency-free; the feature-gated
//! fixture seam lives in `crate::test_support`.
use axum::body::Body;
use axum::http::{Request, header};
use fabro_types::RunId;
use tower::ServiceExt;

use super::*;
use crate::test_support::*;

macro_rules! assert_status {
    ($response:expr, $expected:expr) => {
        fabro_test::assert_axum_status($response, $expected, concat!(file!(), ":", line!()))
    };
}

pub(crate) use assert_status;

macro_rules! checked_response {
    ($response:expr, $expected:expr) => {
        fabro_test::expect_axum_status($response, $expected, concat!(file!(), ":", line!()))
    };
}

pub(crate) use checked_response;

macro_rules! response_json {
    ($response:expr, $expected:expr) => {
        fabro_test::expect_axum_json($response, $expected, concat!(file!(), ":", line!()))
    };
}

pub(crate) use response_json;

macro_rules! response_bytes {
    ($response:expr, $expected:expr) => {
        fabro_test::expect_axum_bytes($response, $expected, concat!(file!(), ":", line!()))
    };
}

pub(crate) use response_bytes;

pub(crate) async fn create_run_with_bearer(app: &Router, bearer: &str) -> RunId {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(api("/runs"))
                .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    test_intent_with_bearer(app, "workflow.fabro", MINIMAL_DOT, None, Some(bearer))
                        .await
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let body = response_json!(response, StatusCode::CREATED).await;
    body["id"].as_str().unwrap().parse().unwrap()
}

pub(crate) async fn post_run_intent(app: &Router, intent: serde_json::Value) -> serde_json::Value {
    let response = post_run_intent_response(app, intent).await;
    response_json!(response, StatusCode::CREATED).await
}
