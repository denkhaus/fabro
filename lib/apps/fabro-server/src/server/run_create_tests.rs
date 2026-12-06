//! Split from the former `server/tests.rs` monolith (denkhaus/work#1520).
use axum::body::Body;
use axum::http::Request;
use chrono::Utc;
use fabro_config::RunLayer;
use fabro_store::platform_records::PlatformRecord;
use fabro_types::{FailureReason, GitRunTarget, RunId, RunStatus, RunTarget, SystemActorKind};
use httpmock::Method::POST;
use httpmock::MockServer;
use serde_json::json;
use tower::ServiceExt;

use super::tests_common::{assert_status, post_run_intent, response_json};
use super::*;
use crate::test_support::*;

#[tokio::test]
async fn create_run_response_includes_web_url_when_web_enabled() {
    let state = test_app_state_with_options(
        server_settings_from_toml(
            r#"
_version = 1

[server.auth]
methods = ["dev-token"]

[server.web]
enabled = true
url = "http://127.0.0.1:32276"
"#,
        ),
        RunLayer::default(),
        5,
    );
    let app = crate::test_support::build_test_router(Arc::clone(&state));
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(api("/runs"))
                .header("content-type", "application/json")
                .body(intent_body(&app, MINIMAL_DOT).await)
                .unwrap(),
        )
        .await
        .unwrap();
    let body = response_json!(response, StatusCode::CREATED).await;
    let id = body["id"].as_str().expect("id should be a string");
    assert_eq!(
        body["links"]["web"].as_str(),
        Some(format!("http://127.0.0.1:32276/runs/{id}").as_str()),
    );
}

#[tokio::test]
async fn create_run_response_omits_web_url_when_web_disabled() {
    let state = test_app_state_with_options(
        server_settings_from_toml(
            r#"
_version = 1

[server.auth]
methods = ["dev-token"]

[server.web]
enabled = false
url = "http://127.0.0.1:32276"
"#,
        ),
        RunLayer::default(),
        5,
    );
    let app = crate::test_support::build_test_router(Arc::clone(&state));
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(api("/runs"))
                .header("content-type", "application/json")
                .body(intent_body(&app, MINIMAL_DOT).await)
                .unwrap(),
        )
        .await
        .unwrap();
    let body = response_json!(response, StatusCode::CREATED).await;
    assert!(
        body.get("web_url").is_none() || body["web_url"].is_null(),
        "web_url should be absent or null when web is disabled, got {body}"
    );
}

#[tokio::test]
async fn create_run_without_explicit_title_returns_deterministic_then_updates_generated_title() {
    let llm = MockServer::start_async().await;
    let title_mock = mock_openai_title_response(&llm, "Generated deploy title", None).await;
    let state = TestAppStateBuilder::new()
        .provider_base_url("openai", llm.url("/v1"))
        .env_lookup(|_| None)
        .build();
    state
        .stores
        .vault
        .set("OPENAI_API_KEY", "openai-key", SecretType::Token, None)
        .await
        .unwrap();
    let app = crate::test_support::build_test_router(Arc::clone(&state));

    let body = post_run_intent(&app, test_intent(&app, MINIMAL_DOT).await).await;
    let run_id: RunId = body["id"].as_str().unwrap().parse().unwrap();

    assert_eq!(body["title"], "Test");
    wait_for_run_title(&state, run_id, "Generated deploy title").await;
    assert_eq!(title_update_event_count(&state, run_id).await, 1);
    title_mock.assert_async().await;
}

#[tokio::test]
async fn create_run_with_explicit_title_skips_generated_title_work() {
    let llm = MockServer::start_async().await;
    let title_mock = mock_openai_title_response(&llm, "Generated deploy title", None).await;
    let state = TestAppStateBuilder::new()
        .provider_base_url("openai", llm.url("/v1"))
        .env_lookup(|_| None)
        .build();
    state
        .stores
        .vault
        .set("OPENAI_API_KEY", "openai-key", SecretType::Token, None)
        .await
        .unwrap();
    let app = crate::test_support::build_test_router(Arc::clone(&state));
    let mut intent = test_intent(&app, MINIMAL_DOT).await;
    intent["title"] = json!("Caller title");

    let body = post_run_intent(&app, intent).await;
    let run_id: RunId = body["id"].as_str().unwrap().parse().unwrap();
    // The spawn gate is synchronous in `create_run`, so once the response
    // returns we know no title task was scheduled. No sleep needed.

    assert_eq!(
        state
            .stores
            .run_summaries
            .get(&run_id, Utc::now())
            .await
            .unwrap()
            .unwrap()
            .title,
        "Caller title"
    );
    assert_eq!(title_update_event_count(&state, run_id).await, 0);
    title_mock.assert_calls_async(0).await;
}

#[tokio::test]
async fn create_run_without_ready_llm_provider_rejects_implicit_model_selection() {
    const AGENT_DOT: &str = r#"digraph Test {
    graph [goal="Test"]
    start [shape=Mdiamond]
    work [shape=box, prompt="Do the work"]
    exit  [shape=Msquare]
    start -> work -> exit
}"#;
    let state = TestAppStateBuilder::new().env_lookup(|_| None).build();
    let app = crate::test_support::build_test_router(Arc::clone(&state));

    // A workflow with a node that runs a model is refused: no provider is
    // ready, so no model could be chosen for it.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(api("/runs"))
                .header("content-type", "application/json")
                .body(Body::from(test_intent(&app, AGENT_DOT).await.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let body = response_json!(response, StatusCode::UNPROCESSABLE_ENTITY).await;

    // The full message, pinned end to end (fabro-f93b review — a corrupted
    // continuation once glued source indentation into this public text),
    // and the diagnostic's fix hint with it: both render as single
    // readable sentences.
    assert!(
        body["errors"][0]["detail"].as_str().is_some_and(|detail| {
            detail.contains(
                "no default model is available: no LLM provider is ready, and the workflow \
                 has a node that runs a model",
            )
        }),
        "unexpected response: {body}"
    );
    let diagnostic = fabro_admission::petri_check::no_ready_provider_diagnostic();
    assert_eq!(
        diagnostic.message,
        "no default model is available: no LLM provider is ready, and the workflow has a \
         node that runs a model"
    );
    assert_eq!(
        diagnostic.fix.as_deref(),
        Some(
            "configure a provider credential (for example `OPENAI_API_KEY`) or a \
             `[run.model]`"
        )
    );
    assert!(state.runs.lock().expect("runs lock poisoned").is_empty());

    // A workflow without one needs no model, so it is admitted.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(api("/runs"))
                .header("content-type", "application/json")
                .body(Body::from(test_intent(&app, MINIMAL_DOT).await.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    response_json!(response, StatusCode::CREATED).await;
}

#[tokio::test]
async fn create_run_refuses_a_stage_whose_provider_has_no_stored_credential() {
    const PROVIDER_DOT: &str = r#"digraph Test {
        graph [goal="Test"]
        start [shape=Mdiamond]
        work [shape=box, prompt="Do the work", model="glm-4.7", provider="zai"]
        exit  [shape=Msquare]
        start -> work -> exit
    }"#;
    const MODEL_DOT: &str = r#"digraph Test {
        graph [goal="Test"]
        start [shape=Mdiamond]
        work [shape=box, prompt="Do the work", model="glm-4.7"]
        exit  [shape=Msquare]
        start -> work -> exit
    }"#;
    // Only openrouter is credentialed; the workflow needs moonshot, whose
    // key is absent — the fire is refused instead of dying in the stage
    // (fabro-b46e).
    let state = TestAppStateBuilder::new()
        .llm_overlay_toml("[providers.openrouter]\nenabled = true\n")
        .vault_entries([(EnvVars::OPENROUTER_API_KEY, "test-openrouter-key")])
        .build();
    let app = crate::test_support::build_test_router(Arc::clone(&state));

    // One arm pins the provider explicitly; the other resolves by model
    // name — both must name provider and model in the refusal.
    for dot in [PROVIDER_DOT, MODEL_DOT] {
        let intent = test_intent(&app, dot).await;
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(api("/runs"))
                    .header("content-type", "application/json")
                    .body(Body::from(intent.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = response_json!(response, StatusCode::UNPROCESSABLE_ENTITY).await;
        let detail = body["errors"][0]["detail"].as_str().unwrap_or_default();
        assert!(
            detail.contains("fabro.model.provider_not_ready")
                && detail.contains("zai")
                && detail.contains("glm-4.7")
                && detail.contains("ZAI_API_KEY"),
            "unexpected response: {body}"
        );
    }
    assert!(state.runs.lock().expect("runs lock poisoned").is_empty());

    // A forced intent fires through the miss; the finding stays a warning.
    let mut intent = test_intent(&app, PROVIDER_DOT).await;
    intent["force"] = json!(true);
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(api("/runs"))
                .header("content-type", "application/json")
                .body(Body::from(intent.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    response_json!(response, StatusCode::CREATED).await;
}

#[tokio::test]
async fn fork_retry_and_rewind_refuse_a_successor_whose_provider_has_no_stored_credential() {
    const PROVIDER_DOT: &str = r#"digraph Test {
        graph [goal="Test"]
        start [shape=Mdiamond]
        work [shape=box, prompt="Do the work", model="glm-4.7", provider="zai"]
        exit  [shape=Msquare]
        start -> work -> exit
    }"#;
    // The source was created while its readiness finding was forced
    // through (fabro-b46e's warning path); with zai still carrying no
    // credential, every successor is refused before any new run record
    // exists (fabro-f93b).
    let state = TestAppStateBuilder::new()
        .llm_overlay_toml("[providers.openrouter]\nenabled = true\n")
        .vault_entries([(EnvVars::OPENROUTER_API_KEY, "test-openrouter-key")])
        .build();
    let app = crate::test_support::build_test_router(Arc::clone(&state));

    let mut intent = test_intent(&app, PROVIDER_DOT).await;
    intent["force"] = json!(true);
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(api("/runs"))
                .header("content-type", "application/json")
                .body(Body::from(intent.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let body = response_json!(response, StatusCode::CREATED).await;
    let run_id: RunId = body["id"].as_str().unwrap().parse().unwrap();

    // The fork is refused naming provider, model and the expected secret,
    // with the create path's rule.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(api(&format!("/runs/{run_id}/fork")))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = response_json!(response, StatusCode::UNPROCESSABLE_ENTITY).await;
    let detail = body["errors"][0]["detail"].as_str().unwrap_or_default();
    assert_eq!(
        body["errors"][0]["code"].as_str(),
        Some("provider_not_ready"),
        "unexpected response: {body}"
    );
    assert!(
        detail.contains("fabro.model.provider_not_ready")
            && detail.contains("zai")
            && detail.contains("glm-4.7")
            && detail.contains("ZAI_API_KEY")
            && detail.contains("store the credential or pass --force (?force=true) to fire anyway"),
        "unexpected response: {body}"
    );
    // The source is untouched: no successor record, no lifecycle change.
    let records = platform_records(state.as_ref(), run_id).await;
    assert_created_then_submitted(&records);

    // Force fires through the miss: the refusal class is gone and the fork
    // fails on the next honest gate, the missing checkpoint.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(api(&format!("/runs/{run_id}/fork?force=true")))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = response_json!(response, StatusCode::BAD_REQUEST).await;
    assert!(
        body["errors"][0]["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("no checkpoint")),
        "the forced fork should reach the checkpoint gate: {body}"
    );

    // Retry and rewind of the now-terminal source carry the same refusal.
    // The terminal state is seeded the way the staleness-supervisor tests
    // seed their read-path views: the projection's status flipped and both
    // stores rewritten (the fold itself is not under test here).
    state.petri_projector.settle(run_id).await;
    let projection = state
        .stores
        .run_summaries
        .load_petri_projection(&run_id)
        .await
        .unwrap()
        .expect("the created run holds a projection");
    let mut projection = Arc::try_unwrap(projection).unwrap_or_else(|shared| (*shared).clone());
    projection.status = RunStatus::Failed {
        reason: FailureReason::WorkflowError,
    };
    let projection_json = serde_json::to_string(&projection).unwrap();
    let pool = state.stores.run_summaries.pool();
    let mut tx = pool.begin().await.unwrap();
    fabro_store::RunSummaryStore::write_petri_run_row_on_connection(&mut tx, &run_id, &projection)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO petri_projection (run_id, projection_json, fold_json, positions_json, \
         stream_seq, updated_at_ms) VALUES (?, ?, '{}', '{}', 0, 0) ON CONFLICT(run_id) DO \
         UPDATE SET projection_json = excluded.projection_json",
    )
    .bind(run_id.to_string())
    .bind(&projection_json)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    for path in [
        format!("/runs/{run_id}/retry"),
        format!("/runs/{run_id}/rewind"),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(api(&path))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = response_json!(response, StatusCode::UNPROCESSABLE_ENTITY).await;
        assert_eq!(
            body["errors"][0]["code"].as_str(),
            Some("provider_not_ready"),
            "unexpected response for {path}: {body}"
        );
    }

    // A ready provider is unaffected: with the credential stored, the same
    // fork passes readiness and fails on the missing checkpoint alone.
    let ready_state = TestAppStateBuilder::new()
        .vault_entries([(EnvVars::ZAI_API_KEY, "test-zai-key")])
        .build();
    let ready_app = crate::test_support::build_test_router(Arc::clone(&ready_state));
    let run_id = create_run(&ready_app, PROVIDER_DOT).await;
    let response = ready_app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(api(&format!("/runs/{run_id}/fork")))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = response_json!(response, StatusCode::BAD_REQUEST).await;
    assert!(
        body["errors"][0]["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("no checkpoint")),
        "a ready provider must not refuse the fork: {body}"
    );

    // The zero-ready arm is its own refusal reason and says so with its own
    // code (fabro-f93b): the last credential vanishes while the run exists,
    // so NO provider is ready at the fork and the no-ready rule refuses it.
    let solo_state = TestAppStateBuilder::new()
        .vault_entries([(EnvVars::ZAI_API_KEY, "test-zai-key")])
        .build();
    let solo_app = crate::test_support::build_test_router(Arc::clone(&solo_state));
    let solo_run = create_run(&solo_app, PROVIDER_DOT).await;
    solo_state
        .stores
        .vault
        .remove(EnvVars::ZAI_API_KEY.as_ref())
        .await
        .unwrap();
    let response = solo_app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(api(&format!("/runs/{solo_run}/fork")))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = response_json!(response, StatusCode::UNPROCESSABLE_ENTITY).await;
    assert_eq!(
        body["errors"][0]["code"].as_str(),
        Some("no_ready_provider"),
        "unexpected response: {body}"
    );
    assert!(
        body["errors"][0]["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("no default model is available")),
        "the refusal names the rule's message: {body}"
    );
}

#[tokio::test]
async fn create_run_refuses_a_manual_fire_while_the_provider_window_is_closed() {
    const ZAI_DOT: &str = r#"digraph Test {
        graph [goal="Test"]
        start [shape=Mdiamond]
        work [shape=box, prompt="Do the work", model="glm-4.7", provider="zai"]
        exit  [shape=Msquare]
        start -> work -> exit
    }"#;
    // zai carries a credential (readiness passes) but the fork's provider
    // window gate last saw its window CLOSED: the manual fire is refused
    // before any run record exists (fabro-b869 step 4).
    let state = TestAppStateBuilder::new()
        .env_lookup(|_| None)
        .vault_entries([(EnvVars::ZAI_API_KEY, "test-zai-key")])
        .build();
    let probed_at = chrono::Utc::now();
    {
        let mut gate = state.provider_gate.lock().await;
        gate.note_probe(
            "zai",
            super::fork_line_recovery::ProviderWindow::Closed,
            "zai/glm-4.7",
            probed_at,
        );
    }
    let app = crate::test_support::build_test_router(Arc::clone(&state));

    let intent = test_intent(&app, ZAI_DOT).await;
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(api("/runs"))
                .header("content-type", "application/json")
                .body(Body::from(intent.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let body = response_json!(response, StatusCode::CONFLICT).await;
    let detail = body["errors"][0]["detail"].as_str().unwrap_or_default();
    assert_eq!(
        body["errors"][0]["code"].as_str(),
        Some("provider_window_closed"),
        "unexpected response: {body}"
    );
    assert!(
        detail.contains("zai") && detail.contains("pass --force"),
        "unexpected response: {body}"
    );
    assert!(
        detail.contains(&probed_at.to_rfc3339()[..16]),
        "the refusal names the last probe: {detail}"
    );
    assert!(state.runs.lock().expect("runs lock poisoned").is_empty());

    // The force override fires through the closed window.
    let mut intent = test_intent(&app, ZAI_DOT).await;
    intent["force"] = json!(true);
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(api("/runs"))
                .header("content-type", "application/json")
                .body(Body::from(intent.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    response_json!(response, StatusCode::CREATED).await;

    // An OPEN window never refuses the same workflow.
    let mut gate = state.provider_gate.lock().await;
    gate.note_probe(
        "zai",
        super::fork_line_recovery::ProviderWindow::Open,
        "zai/glm-4.7",
        chrono::Utc::now(),
    );
    drop(gate);
    let intent = test_intent(&app, ZAI_DOT).await;
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(api("/runs"))
                .header("content-type", "application/json")
                .body(Body::from(intent.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    response_json!(response, StatusCode::CREATED).await;
}

#[tokio::test]
async fn manual_fires_share_one_provider_probe_per_cadence() {
    const ZAI_DOT: &str = r#"digraph Test {
        graph [goal="Test"]
        start [shape=Mdiamond]
        work [shape=box, prompt="Do the work", model="glm-4.7", provider="zai"]
        exit  [shape=Msquare]
        start -> work -> exit
    }"#;
    // The provider answers its probe with a plain 500: no usage-window
    // signature, so the gate fails OPEN (fabro-986b) — and the probe is
    // still recorded, which is what the create path's cadence claim is
    // about (fabro-b869 step 4).
    let llm = MockServer::start_async().await;
    let probe = llm
        .mock_async(|when, then| {
            when.any_request();
            then.status(500)
                .header("content-type", "application/json")
                .json_body(json!({
                    "error": {"message": "probe unavailable"}
                }));
        })
        .await;
    let state = TestAppStateBuilder::new()
        .provider_base_url("zai", llm.url("/v1"))
        .env_lookup(|_| None)
        .vault_entries([(EnvVars::ZAI_API_KEY, "test-zai-key")])
        .build();
    let app = crate::test_support::build_test_router(Arc::clone(&state));

    let intent = test_intent(&app, ZAI_DOT).await;
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(api("/runs"))
                .header("content-type", "application/json")
                .body(Body::from(intent.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    response_json!(response, StatusCode::CREATED).await;

    // The probe really ran: the provider answered it (a 500 without a
    // usage-window signature, hence fail open) — a claim-only regression
    // (probing never executed) would leave this at zero.
    assert!(
        probe.calls_async().await > 0,
        "the create path probes an unknown provider on demand"
    );
    let first_probe_at = {
        let gate = state.provider_gate.lock().await;
        assert!(
            gate.window("zai").is_some(),
            "the create path probed the unknown provider"
        );
        gate.last_probe_at("zai").expect("the probe is recorded")
    };

    // A second manual fire inside the cadence reuses the answer: the
    // provider is probed ONCE per recheck interval, whatever fires it.
    let intent = test_intent(&app, ZAI_DOT).await;
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(api("/runs"))
                .header("content-type", "application/json")
                .body(Body::from(intent.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    response_json!(response, StatusCode::CREATED).await;
    let second_probe_at = {
        let gate = state.provider_gate.lock().await;
        gate.last_probe_at("zai").expect("still probed")
    };
    assert_eq!(
        first_probe_at, second_probe_at,
        "one probe per provider per recheck cadence, shared by every fire"
    );
}

#[tokio::test]
async fn generated_title_failure_leaves_deterministic_title_unchanged() {
    let llm = MockServer::start_async().await;
    let title_mock = llm
        .mock_async(|when, then| {
            when.method(POST).path("/v1/responses");
            then.status(500)
                .header("content-type", "application/json")
                .json_body(json!({"error": {"message": "boom"}}));
        })
        .await;
    let state = TestAppStateBuilder::new()
        .provider_base_url("openai", llm.url("/v1"))
        .env_lookup(|_| None)
        .build();
    state
        .stores
        .vault
        .set("OPENAI_API_KEY", "openai-key", SecretType::Token, None)
        .await
        .unwrap();
    let app = crate::test_support::build_test_router(Arc::clone(&state));

    let body = post_run_intent(&app, test_intent(&app, MINIMAL_DOT).await).await;
    let run_id: RunId = body["id"].as_str().unwrap().parse().unwrap();
    wait_for_mock_hits(&title_mock, 1).await;
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;

    assert_eq!(
        state
            .stores
            .run_summaries
            .get(&run_id, Utc::now())
            .await
            .unwrap()
            .unwrap()
            .title,
        "Test"
    );
    assert_eq!(title_update_event_count(&state, run_id).await, 0);
}

#[tokio::test]
async fn generated_title_does_not_overwrite_user_title_edit() {
    let llm = MockServer::start_async().await;
    let title_mock = mock_openai_title_response(
        &llm,
        "Generated deploy title",
        Some(std::time::Duration::from_millis(150)),
    )
    .await;
    let state = TestAppStateBuilder::new()
        .provider_base_url("openai", llm.url("/v1"))
        .env_lookup(|_| None)
        .build();
    state
        .stores
        .vault
        .set("OPENAI_API_KEY", "openai-key", SecretType::Token, None)
        .await
        .unwrap();
    let app = crate::test_support::build_test_router(Arc::clone(&state));

    let body = post_run_intent(&app, test_intent(&app, MINIMAL_DOT).await).await;
    let run_id: RunId = body["id"].as_str().unwrap().parse().unwrap();
    let patch = Request::builder()
        .method("PATCH")
        .uri(api(&format!("/runs/{run_id}")))
        .header("content-type", "application/json")
        .body(Body::from(json!({"title": "User title"}).to_string()))
        .unwrap();
    let response = app.clone().oneshot(patch).await.unwrap();
    response_json!(response, StatusCode::OK).await;

    wait_for_mock_hits(&title_mock, 1).await;
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;

    assert_eq!(
        state
            .stores
            .run_summaries
            .get(&run_id, Utc::now())
            .await
            .unwrap()
            .unwrap()
            .title,
        "User title"
    );
    assert_eq!(title_update_event_count(&state, run_id).await, 1);
}

#[tokio::test]
async fn create_run_from_intent_helper_persists_automation_version_and_exact_target() {
    let state = TestAppStateBuilder::new()
        .env_lookup(|_| None)
        .vault_entries([(EnvVars::OPENAI_API_KEY, "test-openai-api-key")])
        .build();
    let workflow_version_id = store_workflow_version(&state, MINIMAL_DOT, None).await;
    let run_id = RunId::new();
    let automation = fabro_types::AutomationRef {
        id:              "nightly".to_string(),
        name:            Some("Nightly".to_string()),
        trigger_id:      Some("schedule".to_string()),
        workflow_source: None,
    };
    let target = RunTarget::Git(GitRunTarget {
        repo:   "fabro-sh/fabro".to_string(),
        branch: "main".to_string(),
        tag:    Some("v1.2.3".to_string()),
        sha:    Some("0123456789abcdef0123456789abcdef01234567".to_string()),
    });

    let response = Box::pin(handler::runs::create_run_from_intent(
        Arc::clone(&state),
        handler::runs::CreateRunFromIntentRequest {
            intent:          fabro_api::types::RunIntent {
                workflow_version_id,
                target: target.clone(),
                args: fabro_api::types::RunIntentArgs::default(),
                environment_id: None,
                parent_id: None,
                title: None,
                goal: None,
                force: None,
            },
            explicit_run_id: Some(run_id),
            actor:           Principal::System {
                system_kind: SystemActorKind::Engine,
            },
            headers:         HeaderMap::new(),
            automation:      Some(automation.clone()),
        },
    ))
    .await;

    let body = response_json!(response, StatusCode::CREATED).await;
    assert_eq!(body["automation"]["id"], automation.id);
    let summary = state
        .stores
        .run_summaries
        .get(&run_id, Utc::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(summary.automation, Some(automation.clone()));
    let projection = state.load_run_projection(&run_id).await.unwrap();
    assert_eq!(
        projection.spec.workflow_version_id,
        Some(workflow_version_id)
    );
    assert_eq!(projection.spec.target, Some(target));
    assert_eq!(projection.spec.automation, Some(automation));
    assert_created_then_submitted(&platform_records(&state, run_id).await);
}

async fn mock_openai_title_response<'a>(
    server: &'a MockServer,
    title: &str,
    delay: Option<std::time::Duration>,
) -> httpmock::Mock<'a> {
    let title = title.to_string();
    server
        .mock_async(move |when, then| {
            when.method(POST).path("/v1/responses");
            let then = then
                .status(200)
                .header("content-type", "application/json")
                .json_body(openai_responses_payload(
                    &json!({ "title": title }).to_string(),
                ));
            if let Some(delay) = delay {
                then.delay(delay);
            }
        })
        .await
}

async fn wait_for_run_title(state: &AppState, run_id: RunId, expected: &str) {
    for _ in 0..50 {
        let title = state
            .stores
            .run_summaries
            .get(&run_id, Utc::now())
            .await
            .unwrap()
            .unwrap()
            .title;
        if title == expected {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("run {run_id} title did not become {expected:?}");
}

async fn wait_for_mock_hits(mock: &httpmock::Mock<'_>, expected: usize) {
    for _ in 0..50 {
        if mock.calls_async().await >= expected {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("mock did not receive {expected} request(s)");
}

async fn title_update_event_count(state: &AppState, run_id: RunId) -> usize {
    platform_records(state, run_id)
        .await
        .iter()
        .filter(|stored| matches!(stored.record, PlatformRecord::RunTitle(_)))
        .count()
}

#[tokio::test]
async fn create_run_persists_run_spec() {
    let state = test_app_state();
    let app = crate::test_support::build_test_router(Arc::clone(&state));

    let run_id = create_run(&app, MINIMAL_DOT)
        .await
        .parse::<RunId>()
        .unwrap();
    let run_state = state.load_run_projection(&run_id).await.unwrap();

    assert_eq!(run_state.spec.graph.name, "Test");
}

#[tokio::test]
async fn create_run_keeps_missing_project_and_workflow_names_absent() {
    let state = test_app_state();
    let app = crate::test_support::build_test_router(Arc::clone(&state));

    let intent = test_intent_with_bearer(
        &app,
        "workflow.fabro",
        "digraph Demo { start [shape=Mdiamond] exit [shape=Msquare] start -> exit }",
        Some("_version = 1\n"),
        None,
    )
    .await;

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(api("/runs"))
                .header("content-type", "application/json")
                .body(Body::from(intent.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let body = body_json(response.into_body()).await;
    let run_id = body["id"].as_str().unwrap().parse::<RunId>().unwrap();

    let run_state = state.load_run_projection(&run_id).await.unwrap();

    assert_eq!(run_state.spec.settings.project.name.as_deref(), None);
    assert_eq!(run_state.spec.settings.workflow.name.as_deref(), None);
    assert_eq!(run_state.spec.graph_name(), Some("Demo"));
}

#[tokio::test]
async fn create_run_accepts_explicit_title() {
    let state = test_app_state();
    let app = crate::test_support::build_test_router(Arc::clone(&state));
    let mut intent = test_intent(&app, MINIMAL_DOT).await;
    intent["title"] = json!("  Explicit server title  ");

    let req = Request::builder()
        .method("POST")
        .uri(api("/runs"))
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_string(&intent).unwrap()))
        .unwrap();

    let response = app.clone().oneshot(req).await.unwrap();
    let body = response_json!(response, StatusCode::CREATED).await;
    assert_eq!(body["title"], "Explicit server title");

    let run_id = body["id"].as_str().unwrap();
    let detail_response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(api(&format!("/runs/{run_id}")))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let detail = response_json!(detail_response, StatusCode::OK).await;
    assert_eq!(detail["title"], "Explicit server title");
}

#[tokio::test]
async fn create_run_rejects_invalid_titles() {
    let app = test_app_with();
    for title in [
        "   ".to_string(),
        "First\nSecond".to_string(),
        "x".repeat(101),
    ] {
        let mut intent = test_intent(&app, MINIMAL_DOT).await;
        intent["title"] = json!(title);
        let req = Request::builder()
            .method("POST")
            .uri(api("/runs"))
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_string(&intent).unwrap()))
            .unwrap();

        let response = app.clone().oneshot(req).await.unwrap();
        assert_status!(response, StatusCode::UNPROCESSABLE_ENTITY).await;
    }
}
