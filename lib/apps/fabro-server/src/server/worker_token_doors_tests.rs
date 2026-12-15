//! Split from the former `server/tests.rs` monolith (denkhaus/work#1520).
use axum::body::Body;
use axum::http::{Method, Request, header};
use chrono::Utc;
use fabro_store::platform_records::{CheckpointRecord, PlatformRecord};
use fabro_types::{BlobHash, RunId, SessionId};
use serde_json::json;
use tower::ServiceExt;

use super::tests_common::{assert_status, create_run_with_bearer, response_bytes, response_json};
use super::*;
use crate::run_files_security::SUPERVISOR_READ_MAX_BYTES;
use crate::test_support::*;

/// A supervisor worker token (ADR-0046) minted for a throwaway run id, as
/// a runless Ask Fabro session's backend carries.
fn issue_test_supervisor_worker_token() -> String {
    let keys = WorkerTokenKeys::from_master_secret(SERVER_TEST_SESSION_SECRET.as_bytes())
        .expect("worker keys should derive");
    crate::worker_token::issue_worker_token_with_scopes(
        &keys,
        &RunId::new(),
        crate::worker_token::WorkerScopeSet::run_worker_supervisor(),
    )
    .expect("worker token should issue")
}

#[tokio::test]
async fn worker_token_accepts_run_scoped_routes_and_falls_back_to_user_jwt() {
    let (state, app) = jwt_auth_app();
    let user_jwt = issue_test_user_jwt();
    let run_id = create_run_with_bearer(&app, &user_jwt).await;
    let worker_token = issue_test_worker_token(&run_id);
    let other_run_id = create_run_with_bearer(&app, &user_jwt).await;
    let other_worker_token = issue_test_worker_token(&other_run_id);
    let blob_hash = state
        .store_ref()
        .blobs()
        .write(b"preloaded blob")
        .await
        .unwrap();

    let response = app
        .clone()
        .oneshot(bearer_request(
            Method::GET,
            &format!("/runs/{run_id}/state"),
            &worker_token,
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_status!(response, StatusCode::OK).await;

    for path in [
        format!("/runs/{run_id}"),
        format!("/runs/{run_id}/questions"),
    ] {
        let response = app
            .clone()
            .oneshot(bearer_request(
                Method::GET,
                &path,
                &worker_token,
                Body::empty(),
            ))
            .await
            .unwrap();
        assert_status!(response, StatusCode::OK).await;
    }

    let response = app
        .clone()
        .oneshot(bearer_request(
            Method::GET,
            &format!("/runs/{run_id}/events"),
            &worker_token,
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_status!(response, StatusCode::OK).await;

    let response = app
        .clone()
        .oneshot(bearer_request(
            Method::POST,
            &format!("/runs/{run_id}/blobs"),
            &worker_token,
            Body::from("worker blob"),
        ))
        .await
        .unwrap();
    assert_status!(response, StatusCode::OK).await;

    let response = app
        .clone()
        .oneshot(bearer_request(
            Method::GET,
            &format!("/runs/{run_id}/blobs/{blob_hash}"),
            &worker_token,
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_status!(response, StatusCode::OK).await;

    let response = app
        .clone()
        .oneshot(bearer_request(
            Method::GET,
            &format!("/runs/{run_id}/state"),
            &user_jwt,
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_status!(response, StatusCode::OK).await;

    let response = app
        .clone()
        .oneshot(bearer_request(
            Method::GET,
            &format!("/runs/{run_id}/state"),
            &other_worker_token,
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_status!(response, StatusCode::FORBIDDEN).await;
}

#[tokio::test]
async fn run_tool_worker_token_can_use_client_backend_routes_across_runs() {
    let (state, app) = jwt_auth_app();
    let user_jwt = issue_test_user_jwt();
    let parent_run_id = create_run_with_bearer(&app, &user_jwt).await;
    let target_run_id = create_run_with_bearer(&app, &user_jwt).await;
    let run_tool_worker_token = issue_test_run_tools_worker_token(&parent_run_id);

    let response = app
        .clone()
        .oneshot(bearer_request(
            Method::GET,
            "/runs",
            &run_tool_worker_token,
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_status!(response, StatusCode::OK).await;

    let response = app
        .clone()
        .oneshot(bearer_request(
            Method::GET,
            &format!("/runs/resolve?selector={target_run_id}"),
            &run_tool_worker_token,
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_status!(response, StatusCode::OK).await;

    for path in [
        format!("/runs/{target_run_id}"),
        format!("/runs/{target_run_id}/state"),
        format!("/runs/{target_run_id}/events"),
        format!("/runs/{target_run_id}/questions"),
    ] {
        let response = app
            .clone()
            .oneshot(bearer_request(
                Method::GET,
                &path,
                &run_tool_worker_token,
                Body::empty(),
            ))
            .await
            .unwrap();
        assert_status!(response, StatusCode::OK).await;
    }

    let response = app
        .clone()
        .oneshot(json_bearer_request(
            Method::POST,
            &format!("/runs/{target_run_id}/start"),
            &run_tool_worker_token,
            &json!({ "resume": false }),
        ))
        .await
        .unwrap();
    assert_status!(response, StatusCode::OK).await;

    let response = app
        .clone()
        .oneshot(bearer_request(
            Method::POST,
            &format!("/runs/{target_run_id}/cancel"),
            &run_tool_worker_token,
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_status!(response, StatusCode::OK).await;

    for path in [
        format!("/runs/{target_run_id}/archive"),
        format!("/runs/{target_run_id}/unarchive"),
        format!("/runs/{target_run_id}/interrupt"),
    ] {
        let response = app
            .clone()
            .oneshot(bearer_request(
                Method::POST,
                &path,
                &run_tool_worker_token,
                Body::empty(),
            ))
            .await
            .unwrap();
        assert_ne!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
        assert_ne!(response.status(), StatusCode::FORBIDDEN, "{path}");
    }

    let response = app
        .clone()
        .oneshot(json_bearer_request(
            Method::POST,
            &format!("/runs/{target_run_id}/steer"),
            &run_tool_worker_token,
            &json!({ "text": "continue", "interrupt": false }),
        ))
        .await
        .unwrap();
    assert_ne!(response.status(), StatusCode::UNAUTHORIZED);
    assert_ne!(response.status(), StatusCode::FORBIDDEN);

    let response = app
        .clone()
        .oneshot(json_bearer_request(
            Method::POST,
            &format!("/runs/{target_run_id}/questions/q-1/answer"),
            &run_tool_worker_token,
            &json!({ "kind": "yes" }),
        ))
        .await
        .unwrap();
    assert_ne!(response.status(), StatusCode::UNAUTHORIZED);
    assert_ne!(response.status(), StatusCode::FORBIDDEN);

    let created_child = create_run_with_bearer(&app, &run_tool_worker_token).await;
    let projection = state
        .stores
        .runs
        .load_run_projection(&created_child)
        .await
        .unwrap()
        .expect("created run should have a projection");
    assert_eq!(projection.spec.provenance.subject, Principal::Worker {
        run_id: parent_run_id,
    },);

    let response = app
        .clone()
        .oneshot(json_bearer_request(
            Method::PUT,
            &format!("/runs/{created_child}/parent"),
            &run_tool_worker_token,
            &json!({ "parent_id": target_run_id.to_string() }),
        ))
        .await
        .unwrap();
    assert_status!(response, StatusCode::OK).await;

    let response = app
        .clone()
        .oneshot(bearer_request(
            Method::DELETE,
            &format!("/runs/{created_child}/parent"),
            &run_tool_worker_token,
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_status!(response, StatusCode::OK).await;
}

/// The read doors behind `fabro_run_diffs` (work#1680, work#1711): the
/// diff inventory's three reads — the checkpoint records, the patch
/// blob and the checkpoint timeline — accept a supervisor token whose
/// run id names no real run. Before the fix they were strict-equality
/// A run with a checkpoint whose patch blob is `patch`, its own worker's
/// token, and a supervisor token minted for a throwaway run id, as a
/// runless Ask Fabro session's backend carries.
async fn run_with_checkpoint_patch(
    app: &Router,
    patch: &[u8],
) -> (RunId, String, String, BlobHash) {
    let user_jwt = issue_test_user_jwt();
    let run_id = create_run_with_bearer(app, &user_jwt).await;
    let worker_token = issue_test_worker_token(&run_id);
    let patch_blob = BlobHash::new(patch);
    let append = json!({
        "execution": 1,
        "firing": 1,
        "record": serde_json::to_value(PlatformRecord::Checkpoint(CheckpointRecord {
            execution:      1,
            firing:         1,
            attempt:        Some(1),
            workspace:      None,
            git_commit_sha: Some("c2b0a".to_string()),
            diff_summary:   None,
            patch_blob:     Some(patch_blob),
            operation:      None,
        }))
        .expect("the record encodes"),
    })
    .to_string();
    let request = Request::builder()
        .method(Method::POST)
        .uri(api(&format!("/runs/{run_id}/petri/platform-records")))
        .header(header::AUTHORIZATION, format!("Bearer {worker_token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(append))
        .expect("the append request builds");
    let append = app
        .clone()
        .oneshot(request)
        .await
        .expect("the append routes");
    assert_status!(append, StatusCode::OK).await;
    (
        run_id,
        worker_token,
        issue_test_supervisor_worker_token(),
        patch_blob,
    )
}

async fn get(app: &Router, path: &str, bearer: &str) -> axum::response::Response {
    app.clone()
        .oneshot(bearer_request(Method::GET, path, bearer, Body::empty()))
        .await
        .expect("the request routes")
}

/// The read doors behind `fabro_run_diffs` (work#1680, work#1711) for a
/// supervisor token whose run id names no real run: the two diff record
/// kinds, the patch blob, and the checkpoint timeline.
#[tokio::test]
async fn supervisor_worker_token_reads_another_runs_diff_inventory() {
    let (state, app) = jwt_auth_app();
    let patch = b"diff --git a/a b/a\n+one\n";
    state
        .store_ref()
        .blobs()
        .write(patch)
        .await
        .expect("the patch blob stores");
    let (run_id, _worker_token, supervisor_token, patch_blob) =
        run_with_checkpoint_patch(&app, patch).await;

    for kind in ["checkpoint", "run.diff"] {
        let records = response_json!(
            get(
                &app,
                &format!("/runs/{run_id}/petri/platform-records?kind={kind}"),
                &supervisor_token,
            )
            .await,
            StatusCode::OK
        )
        .await;
        let records = records["records"].as_array().expect("a record list");
        let patches: Vec<&str> = records
            .iter()
            .filter(|record| record["record"]["patch_blob"].is_string())
            .filter_map(|record| record["record"]["patch_blob"].as_str())
            .collect();
        if kind == "checkpoint" {
            assert_eq!(patches, [patch_blob.to_string()], "kind {kind}");
        } else {
            assert!(
                patches.is_empty(),
                "no run-level diff was recorded: {patches:?}"
            );
        }
    }

    let response = get(
        &app,
        &format!("/runs/{run_id}/blobs/{patch_blob}"),
        &supervisor_token,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response_bytes!(response, StatusCode::OK).await;
    assert_eq!(body, patch);

    let timeline = response_json!(
        get(&app, &format!("/runs/{run_id}/timeline"), &supervisor_token).await,
        StatusCode::OK
    )
    .await;
    assert!(
        timeline["entries"]
            .as_array()
            .is_some_and(|entries| !entries.is_empty()),
        "the timeline answers: {timeline}"
    );

    // The timeline door keeps the logged-in user (ADR-0046).
    response_json!(
        get(
            &app,
            &format!("/runs/{run_id}/timeline"),
            &issue_test_user_jwt()
        )
        .await,
        StatusCode::OK
    )
    .await;
}

/// The supervisor reads ONLY the diff record kinds on the records door,
/// and the Petri store doors stay the run's own worker's.
#[tokio::test]
async fn supervisor_is_refused_outside_the_diff_records_with_a_reason() {
    let (_state, app) = jwt_auth_app();
    let (run_id, _worker_token, supervisor_token, _patch_blob) =
        run_with_checkpoint_patch(&app, b"diff --git a/a b/a\n+one\n").await;

    for path in [
        format!("/runs/{run_id}/petri/platform-records?kind=run.created"),
        format!("/runs/{run_id}/petri/platform-records"),
    ] {
        let response = get(&app, &path, &supervisor_token).await;
        let body = response_json!(response, StatusCode::FORBIDDEN).await;
        let detail = body["errors"][0]["detail"].as_str().unwrap_or_default();
        assert_ne!(detail, "Access denied.", "no bare denial for {path}");
        assert!(
            detail.contains("cross-run token reads only"),
            "the refusal names the restriction for {path}: {detail}"
        );
    }

    // The Petri blob door stays strict: the run's own worker only.
    let blob = BlobHash::new(b"any blob");
    let petri_blob = get(
        &app,
        &format!("/runs/{run_id}/petri/blobs/{blob}"),
        &supervisor_token,
    )
    .await;
    let petri_blob = response_json!(petri_blob, StatusCode::FORBIDDEN).await;
    assert!(
        petri_blob["errors"][0]["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("supervisor capability"),
        "the strict door names its cause: {petri_blob}"
    );
}

/// The run-self read scope on the timeline door (work#1760): the run's
/// own worker — the reviewer seat's plain run token, no supervisor
/// capability — reads its own run's diff inventory. The door's three
/// actor arms: the run's own worker (this test), the supervisor token
/// (`supervisor_worker_token_reads_another_runs_diff_inventory`), and
/// the logged-in user (asserted there too).
#[tokio::test]
async fn run_worker_reads_its_own_diff_timeline() {
    let (_state, app) = jwt_auth_app();
    let (run_id, worker_token, _supervisor_token, _patch_blob) =
        run_with_checkpoint_patch(&app, b"diff --git a/a b/a\n+one\n").await;

    let timeline = response_json!(
        get(&app, &format!("/runs/{run_id}/timeline"), &worker_token).await,
        StatusCode::OK
    )
    .await;
    assert!(
        timeline["entries"]
            .as_array()
            .is_some_and(|entries| !entries.is_empty()),
        "the run's own worker reads its own diff timeline: {timeline}"
    );
}

/// Cross-run reads keep the supervisor requirement (work#1760): a plain
/// worker token bound to another run is refused on the timeline door,
/// with the teaching detail, not a bare denial.
#[tokio::test]
async fn cross_run_worker_keeps_the_coded_diff_read_refusal() {
    let (_state, app) = jwt_auth_app();
    let (run_id, _worker_token, _supervisor_token, _patch_blob) =
        run_with_checkpoint_patch(&app, b"diff --git a/a b/a\n+one\n").await;
    let stranger = issue_test_worker_token(&RunId::new());

    let response = get(&app, &format!("/runs/{run_id}/timeline"), &stranger).await;
    let body = response_json!(response, StatusCode::FORBIDDEN).await;
    let detail = body["errors"][0]["detail"].as_str().unwrap_or_default();
    assert_ne!(detail, "Access denied.", "no bare denial: {detail}");
    assert!(
        detail.contains("supervisor capability"),
        "the cross-run refusal names the supervisor requirement: {detail}"
    );
}

/// The per-file read doors (`fabro_run_files` / `fabro_run_file`, the
/// paths the diff inventory drives) carry the same run-self read scope
/// (work#1760): the run's own worker passes, a cross-run worker without
/// the supervisor capability is refused. The run here has no sandbox
/// yet, so the run-self pass shows as the not-created answer rather
/// than a sandbox read — the probe isolates the actor check.
#[tokio::test]
async fn tool_file_doors_carry_the_run_self_read_scope() {
    let (_state, app) = jwt_auth_app();
    let user_jwt = issue_test_user_jwt();
    let run_id = create_run_with_bearer(&app, &user_jwt).await;
    let worker_token = issue_test_worker_token(&run_id);
    let stranger = issue_test_worker_token(&RunId::new());

    for path in [
        format!("/runs/{run_id}/sandbox/tool-files?path=/workspace"),
        format!("/runs/{run_id}/sandbox/tool-file?path=/workspace/README.md"),
    ] {
        let response = get(&app, &path, &worker_token).await;
        let body = response_json!(response, StatusCode::NOT_FOUND).await;
        assert!(
            body["errors"][0]["detail"]
                .as_str()
                .unwrap_or_default()
                .contains("sandbox was not created"),
            "the run's own worker passes the actor check on {path}: {body}"
        );

        let refusal = get(&app, &path, &stranger).await;
        let body = response_json!(refusal, StatusCode::FORBIDDEN).await;
        assert!(
            body["errors"][0]["detail"]
                .as_str()
                .unwrap_or_default()
                .contains("supervisor capability"),
            "the cross-run refusal names the supervisor requirement on {path}: {body}"
        );
    }
}

/// The door-call audit (work#1699, option (b)): a direct tool-file door
/// call by a worker principal whose token carries the mint-time session
/// claim leaves a `run.session.tool_door.call` event on the session it
/// was minted for — visible through the session event list, keyed to
/// the session's own (runless) anchor with the accessed run in the
/// properties, recorded even when the door itself answers the
/// no-sandbox 404. A sessionless worker token and a user principal
/// append nothing: their door calls stay audit-free by decision.
#[tokio::test]
async fn worker_tool_file_door_calls_leave_session_events() {
    let (state, app) = jwt_auth_app();
    let user_jwt = issue_test_user_jwt();
    let run_id = create_run_with_bearer(&app, &user_jwt).await;

    // A runless supervisor session (work#1677): the shape a full-access
    // ask session's backend presents when it reads another run's doors.
    let session_id = SessionId::new();
    state
        .stores
        .session_events
        .append(
            None,
            session_id,
            fabro_types::SessionEventBody::Created(
                fabro_types::session_event::SessionCreatedProps {
                    title:      Some("Ask Fabro".to_string()),
                    model:      None,
                    provider:   None,
                    capability: fabro_types::AskFabroCapability::FullAccess,
                },
            ),
            Utc::now(),
        )
        .await
        .unwrap();

    let supervisor = issue_test_supervisor_worker_token_for_session(&RunId::new(), &session_id);
    let sessionless = issue_test_supervisor_worker_token();

    for (door, suffix, expected_path) in [
        (
            "tool_files",
            "/sandbox/tool-files?path=/workspace",
            "/workspace",
        ),
        (
            "tool_file",
            "/sandbox/tool-file?path=/workspace/README.md",
            "/workspace/README.md",
        ),
    ] {
        // The worker call with the session claim: the door answers the
        // no-sandbox 404, and the audit event is recorded regardless.
        let response = get(&app, &format!("/runs/{run_id}{suffix}"), &supervisor).await;
        response_json!(response, StatusCode::NOT_FOUND).await;

        // A sessionless worker token and a user call append nothing.
        let response = get(&app, &format!("/runs/{run_id}{suffix}"), &sessionless).await;
        response_json!(response, StatusCode::NOT_FOUND).await;
        let response = get(&app, &format!("/runs/{run_id}{suffix}"), &user_jwt).await;
        response_json!(response, StatusCode::NOT_FOUND).await;

        let events = state
            .stores
            .session_events
            .list_from(session_id, 1, 100)
            .await
            .unwrap();
        let expected_door: fabro_types::SessionToolDoor = door.parse().unwrap();
        let door_call = events
            .iter()
            .find(|event| {
                matches!(
                    &event.body,
                    fabro_types::SessionEventBody::ToolDoorCall(props)
                        if props.door == expected_door
                )
            })
            .unwrap_or_else(|| panic!("the {door} call leaves its audit event: {events:?}"));
        assert_eq!(
            door_call.body,
            fabro_types::SessionEventBody::ToolDoorCall(fabro_types::SessionToolDoorCallProps {
                run_id,
                door: door.parse().unwrap(),
                path: Some(expected_path.to_string()),
            }),
            "the door-call event names the accessed run, the door, and the path: {door_call:?}"
        );
        assert!(
            door_call.run_id.is_none(),
            "the event is keyed to the session's runless anchor, not the read run: {door_call:?}"
        );
    }

    // The sessionless worker and the user principal appended no audit
    // events: exactly the two worker calls are recorded.
    let events = state
        .stores
        .session_events
        .list_from(session_id, 1, 100)
        .await
        .unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_name() == "run.session.tool_door.call")
            .count(),
        2
    );

    // Visible through the session event list door (the user's read).
    let response = get(&app, &format!("/sessions/{session_id}/events"), &user_jwt).await;
    let body = response_json!(response, StatusCode::OK).await;
    let listed: Vec<&serde_json::Value> = body["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["event"].as_str() == Some("run.session.tool_door.call"))
        .collect();
    assert_eq!(listed.len(), 2, "the list door serves the audit events");
    assert!(
        listed.iter().all(|event| event["run_id"].is_null()
            && event["properties"]["run_id"].as_str() == Some(&run_id.to_string())),
        "each listed event carries the session's null anchor and the accessed run: {listed:?}"
    );
}

/// The blob door keeps the access it had before this change
/// (operator decision 2026-11-28): a cross-run supervisor reads any blob
/// of any run, not only one a diff record references, and gets it whole
/// under the cap.
#[tokio::test]
async fn supervisor_reads_a_blob_no_diff_record_references_whole_under_the_cap() {
    let (state, app) = jwt_auth_app();
    let unrelated = BlobHash::new(b"not a diff patch");
    state
        .store_ref()
        .blobs()
        .write(b"not a diff patch")
        .await
        .expect("the unrelated blob stores");
    let (run_id, _worker_token, supervisor_token, _patch_blob) =
        run_with_checkpoint_patch(&app, b"diff --git a/a b/a\n+one\n").await;

    let body = response_bytes!(
        get(
            &app,
            &format!("/runs/{run_id}/blobs/{unrelated}"),
            &supervisor_token
        )
        .await,
        StatusCode::OK
    )
    .await;
    assert_eq!(body, b"not a diff patch");
}

/// One supervisor response never exceeds the supervisor read bound: a
/// patch over the cap is refused with its size, and paged by `Range`
/// into pieces of at most the cap.
#[tokio::test]
async fn supervisor_blob_reads_are_bounded() {
    let (state, app) = jwt_auth_app();
    let patch = vec![b'a'; SUPERVISOR_READ_MAX_BYTES + 10];
    state
        .store_ref()
        .blobs()
        .write(&patch)
        .await
        .expect("the patch blob stores");
    let (run_id, _worker_token, supervisor_token, patch_blob) =
        run_with_checkpoint_patch(&app, &patch).await;
    let path = format!("/runs/{run_id}/blobs/{patch_blob}");

    let response = get(&app, &path, &supervisor_token).await;
    let body = response_json!(response, StatusCode::PAYLOAD_TOO_LARGE).await;
    assert_eq!(body["errors"][0]["code"], "supervisor_read_cap");
    let detail = body["errors"][0]["detail"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        detail.contains(&format!("{} bytes", patch.len())),
        "the refusal names the size: {detail}"
    );

    let last = SUPERVISOR_READ_MAX_BYTES;
    let page = app
        .clone()
        .oneshot(bearer_request(
            Method::GET,
            &path,
            &supervisor_token,
            Body::empty(),
        ))
        .await
        .unwrap()
        .into_parts()
        .0;
    let _ = page;
    let request = Request::builder()
        .method(Method::GET)
        .uri(api(&path))
        .header(header::AUTHORIZATION, format!("Bearer {supervisor_token}"))
        .header(header::RANGE, format!("bytes=0-{last}"))
        .body(Body::empty())
        .expect("the range request builds");
    let response = app
        .clone()
        .oneshot(request)
        .await
        .expect("the range request routes");
    let status = response.status();
    let content_range = response
        .headers()
        .get(header::CONTENT_RANGE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let page = response_bytes!(response, StatusCode::PARTIAL_CONTENT).await;
    let _ = status;
    assert_eq!(page.len(), SUPERVISOR_READ_MAX_BYTES);
    assert_eq!(page, patch[..SUPERVISOR_READ_MAX_BYTES]);
    assert_eq!(
        content_range.as_deref(),
        Some(format!("bytes 0-{}/{}", SUPERVISOR_READ_MAX_BYTES - 1, patch.len()).as_str())
    );
}

/// The run's own worker reads what it read before: every record kind
/// and the whole list, its Petri blobs, and a blob over the supervisor
/// cap whole, with no range.
#[tokio::test]
async fn the_runs_own_worker_keeps_its_unbounded_reads() {
    let (state, app) = jwt_auth_app();
    let patch = vec![b'a'; SUPERVISOR_READ_MAX_BYTES + 10];
    state
        .store_ref()
        .blobs()
        .write(&patch)
        .await
        .expect("the patch blob stores");
    let (run_id, worker_token, _supervisor_token, patch_blob) =
        run_with_checkpoint_patch(&app, &patch).await;

    for path in [
        format!("/runs/{run_id}/petri/platform-records?kind=run.created"),
        format!("/runs/{run_id}/petri/platform-records"),
    ] {
        response_json!(get(&app, &path, &worker_token).await, StatusCode::OK).await;
    }
    let body = response_bytes!(
        get(
            &app,
            &format!("/runs/{run_id}/blobs/{patch_blob}"),
            &worker_token
        )
        .await,
        StatusCode::OK
    )
    .await;
    assert_eq!(body.len(), patch.len());
}

/// A run-tools worker whose run declares no grants is refused from the
/// diff doors with the grant reason (denkhaus/work#2326), not a bare
/// "Access denied.": the refusal names the missing `run_content_read`
/// declaration and the run it is bound to.
#[tokio::test]
async fn run_tools_worker_without_the_content_read_grant_is_refused_from_the_diff_doors() {
    let (_state, app) = jwt_auth_app();
    let user_jwt = issue_test_user_jwt();
    let target_run_id = create_run_with_bearer(&app, &user_jwt).await;
    let origin_run_id = create_run_with_bearer(&app, &user_jwt).await;
    let worker_token = issue_test_run_tools_worker_token(&origin_run_id);
    let blob_hash = BlobHash::new(b"patch");

    // The granted class reads through the diff doors: the platform
    // records and the checkpoint timeline (the fabro_run_diffs reads)
    // and the artifacts blob door (the fabro_blob read). Without the
    // declaration the refusal names the missing grant and the bound run.
    for path in [
        format!("/runs/{target_run_id}/petri/platform-records?kind=checkpoint"),
        format!("/runs/{target_run_id}/blobs/{blob_hash}"),
        format!("/runs/{target_run_id}/timeline"),
    ] {
        let response = app
            .clone()
            .oneshot(bearer_request(
                Method::GET,
                &path,
                &worker_token,
                Body::empty(),
            ))
            .await
            .unwrap();
        let status = response.status();
        let body = response_json!(response, StatusCode::FORBIDDEN).await;
        let detail = body["errors"][0]["detail"].as_str().unwrap_or_default();
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
        assert!(
            detail.contains("run_content_read") && detail.contains(&origin_run_id.to_string()),
            "the refusal names the missing grant and the bound run for {path}: {detail}"
        );
        assert_ne!(detail, "Access denied.", "no bare denial for {path}");
    }

    // The Petri store blob door is NOT the granted class's door: it
    // stays the run's own worker's (the supervisor included), whatever
    // the caller's workflow declares.
    let petri_blob = get(
        &app,
        &format!("/runs/{target_run_id}/petri/blobs/{blob_hash}"),
        &worker_token,
    )
    .await;
    let body = response_json!(petri_blob, StatusCode::FORBIDDEN).await;
    let detail = body["errors"][0]["detail"].as_str().unwrap_or_default();
    assert!(
        detail.contains("needs the supervisor capability"),
        "the strict worker-store door keeps its own refusal: {detail}"
    );
}

/// The declared-grant reader (denkhaus/work#2326): a run-tools worker of
/// a run whose workflow declares `run_content_read = true` reads another
/// run's diff inventory — the two record kinds, the patch blob, and the
/// checkpoint timeline — the exact reads the adjudicate pass's
/// `fabro_run_diffs` + `fabro_blob` review needs.
#[tokio::test]
async fn granted_run_tools_worker_reads_another_runs_diff_inventory() {
    let (state, app) = jwt_auth_app();
    let patch = b"diff --git a/a b/a\n+one\n";
    state
        .store_ref()
        .blobs()
        .write(patch)
        .await
        .expect("the patch blob stores");
    let (run_id, _worker_token, _supervisor_token, patch_blob) =
        run_with_checkpoint_patch(&app, patch).await;
    let origin_run_id = RunId::new();
    super::merge_door_tests::seed_run(
        &state,
        &origin_run_id,
        "adjudicator",
        fabro_types::settings::run::RunGrantsSettings {
            run_content_read: true,
            ..Default::default()
        },
        None,
    )
    .await;
    let reader_token = issue_test_run_tools_worker_token(&origin_run_id);

    for kind in ["checkpoint", "run.diff"] {
        let records = response_json!(
            get(
                &app,
                &format!("/runs/{run_id}/petri/platform-records?kind={kind}"),
                &reader_token,
            )
            .await,
            StatusCode::OK
        )
        .await;
        let patches: Vec<&str> = records["records"]
            .as_array()
            .expect("a record list")
            .iter()
            .filter_map(|record| record["record"]["patch_blob"].as_str())
            .collect();
        if kind == "checkpoint" {
            assert_eq!(patches, [patch_blob.to_string()], "kind {kind}");
        } else {
            assert!(
                patches.is_empty(),
                "no run-level diff was recorded: {patches:?}"
            );
        }
    }

    let body = response_bytes!(
        get(
            &app,
            &format!("/runs/{run_id}/blobs/{patch_blob}"),
            &reader_token
        )
        .await,
        StatusCode::OK
    )
    .await;
    assert_eq!(body, patch, "the granted reader pulls the patch blob");

    let timeline = response_json!(
        get(&app, &format!("/runs/{run_id}/timeline"), &reader_token).await,
        StatusCode::OK
    )
    .await;
    assert!(
        timeline["entries"]
            .as_array()
            .is_some_and(|entries| !entries.is_empty()),
        "the granted reader reads the checkpoint timeline: {timeline}"
    );
}

/// The grant buys the supervisor's bounds, not unlimited reads: an
/// over-cap blob is refused with `supervisor_read_cap` and paged by
/// `Range`, exactly the supervisor's treatment (work#1711) — the client's
/// paging walk needs no change.
#[tokio::test]
async fn granted_blob_reads_are_bounded() {
    let (state, app) = jwt_auth_app();
    let patch = vec![b'a'; SUPERVISOR_READ_MAX_BYTES + 10];
    state
        .store_ref()
        .blobs()
        .write(&patch)
        .await
        .expect("the patch blob stores");
    let (run_id, _worker_token, _supervisor_token, patch_blob) =
        run_with_checkpoint_patch(&app, &patch).await;
    let origin_run_id = RunId::new();
    super::merge_door_tests::seed_run(
        &state,
        &origin_run_id,
        "adjudicator",
        fabro_types::settings::run::RunGrantsSettings {
            run_content_read: true,
            ..Default::default()
        },
        None,
    )
    .await;
    let reader_token = issue_test_run_tools_worker_token(&origin_run_id);
    let path = format!("/runs/{run_id}/blobs/{patch_blob}");

    let response = get(&app, &path, &reader_token).await;
    let body = response_json!(response, StatusCode::PAYLOAD_TOO_LARGE).await;
    assert_eq!(body["errors"][0]["code"], "supervisor_read_cap");

    let last = SUPERVISOR_READ_MAX_BYTES;
    let request = Request::builder()
        .method(Method::GET)
        .uri(api(&path))
        .header(header::AUTHORIZATION, format!("Bearer {reader_token}"))
        .header(header::RANGE, format!("bytes=0-{last}"))
        .body(Body::empty())
        .expect("the range request builds");
    let response = app
        .clone()
        .oneshot(request)
        .await
        .expect("the range request routes");
    let page = response_bytes!(response, StatusCode::PARTIAL_CONTENT).await;
    assert_eq!(page.len(), SUPERVISOR_READ_MAX_BYTES);
    assert_eq!(page, patch[..SUPERVISOR_READ_MAX_BYTES]);
}

/// The grant stays narrow: a granted reader is still bound by the
/// record-kind restriction — every kind beyond the diff inventory stays
/// the run's own worker's.
#[tokio::test]
async fn granted_reader_is_refused_outside_the_diff_record_kinds() {
    let (state, app) = jwt_auth_app();
    let (run_id, _worker_token, _supervisor_token, _patch_blob) =
        run_with_checkpoint_patch(&app, b"diff --git a/a b/a\n+one\n").await;
    let origin_run_id = RunId::new();
    super::merge_door_tests::seed_run(
        &state,
        &origin_run_id,
        "adjudicator",
        fabro_types::settings::run::RunGrantsSettings {
            run_content_read: true,
            ..Default::default()
        },
        None,
    )
    .await;
    let reader_token = issue_test_run_tools_worker_token(&origin_run_id);

    let response = get(
        &app,
        &format!("/runs/{run_id}/petri/platform-records?kind=run.created"),
        &reader_token,
    )
    .await;
    let body = response_json!(response, StatusCode::FORBIDDEN).await;
    let detail = body["errors"][0]["detail"].as_str().unwrap_or_default();
    assert!(
        detail.contains("cross-run token reads only"),
        "the refusal names the record-kind restriction: {detail}"
    );
}

#[tokio::test]
async fn cross_run_base_worker_remains_forbidden_from_pair_routes() {
    let (_state, app) = jwt_auth_app();
    let user_jwt = issue_test_user_jwt();
    let origin_run_id = create_run_with_bearer(&app, &user_jwt).await;
    let target_run_id = create_run_with_bearer(&app, &user_jwt).await;
    let worker_token = issue_test_worker_token(&origin_run_id);

    let response = app
        .clone()
        .oneshot(bearer_request(
            Method::GET,
            &format!("/runs/{target_run_id}/pair"),
            &worker_token,
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_status!(response, StatusCode::FORBIDDEN).await;
}

#[tokio::test]
async fn run_tools_worker_cannot_call_user_only_non_mcp_routes() {
    let (_state, app) = jwt_auth_app();
    let user_jwt = issue_test_user_jwt();
    let origin_run_id = create_run_with_bearer(&app, &user_jwt).await;
    let target_run_id = create_run_with_bearer(&app, &user_jwt).await;
    let worker_token = issue_test_run_tools_worker_token(&origin_run_id);

    for (method, path) in [
        (Method::POST, format!("/runs/{target_run_id}/approve")),
        (Method::POST, format!("/runs/{target_run_id}/deny")),
    ] {
        let response = app
            .clone()
            .oneshot(bearer_request(
                method.clone(),
                &path,
                &worker_token,
                Body::empty(),
            ))
            .await
            .unwrap();
        assert!(
            matches!(
                response.status(),
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
            ),
            "{method} {path} unexpectedly accepted run-tools worker token with status {}",
            response.status()
        );
    }
}

#[tokio::test]
async fn base_worker_token_is_rejected_by_run_tool_only_routes() {
    let (_state, app) = jwt_auth_app();
    let user_jwt = issue_test_user_jwt();
    let run_id = create_run_with_bearer(&app, &user_jwt).await;
    let worker_token = issue_test_worker_token(&run_id);

    for (method, path) in [
        (Method::GET, "/runs".to_string()),
        (Method::POST, "/runs".to_string()),
        (Method::GET, "/runs/resolve?selector=latest".to_string()),
    ] {
        let response = app
            .clone()
            .oneshot(bearer_request(
                method.clone(),
                &path,
                &worker_token,
                Body::empty(),
            ))
            .await
            .unwrap();
        assert!(
            matches!(
                response.status(),
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
            ),
            "{method} {path} unexpectedly accepted base worker token with status {}",
            response.status()
        );
    }
}

#[tokio::test]
async fn worker_token_is_rejected_on_user_only_routes() {
    let (_state, app) = jwt_auth_app();
    let user_jwt = issue_test_user_jwt();
    let run_id = create_run_with_bearer(&app, &user_jwt).await;
    let worker_token = issue_test_worker_token(&run_id);
    let blob_hash = BlobHash::new(b"blob");
    let user_only_routes = vec![
        (Method::GET, "/runs".to_string()),
        (Method::POST, "/runs".to_string()),
        (Method::GET, "/runs/resolve".to_string()),
        (Method::POST, "/preflight".to_string()),
        (Method::POST, "/validate".to_string()),
        (Method::POST, "/graph/render".to_string()),
        (Method::GET, "/attach".to_string()),
        (Method::DELETE, format!("/runs/{run_id}")),
        (Method::GET, format!("/runs/{run_id}/attach")),
        (Method::POST, format!("/runs/{run_id}/pause")),
        (Method::POST, format!("/runs/{run_id}/unpause")),
        (Method::GET, format!("/runs/{run_id}/graph")),
        (Method::GET, format!("/runs/{run_id}/graph/source")),
        (Method::GET, format!("/runs/{run_id}/stages")),
        (Method::GET, format!("/runs/{run_id}/artifacts")),
        (Method::GET, format!("/runs/{run_id}/artifacts/download")),
        (Method::GET, format!("/runs/{run_id}/files")),
        (
            Method::GET,
            format!("/runs/{run_id}/stages/code@2/artifacts"),
        ),
        (
            Method::GET,
            format!("/runs/{run_id}/stages/code@2/artifacts/download"),
        ),
        (Method::GET, format!("/runs/{run_id}/usage")),
        (Method::GET, format!("/runs/{run_id}/settings")),
        (Method::POST, format!("/runs/{run_id}/preview")),
        (Method::POST, format!("/runs/{run_id}/ssh")),
        (Method::GET, format!("/runs/{run_id}/sandbox/files")),
        (Method::GET, format!("/runs/{run_id}/sandbox/services")),
        (Method::GET, format!("/runs/{run_id}/sandbox/file")),
        (Method::PUT, format!("/runs/{run_id}/sandbox/file")),
        // The project delete door is operator-only (denkhaus/work#1832).
        (Method::DELETE, "/projects/leftover".to_string()),
    ];

    for (method, path) in user_only_routes {
        let response = app
            .clone()
            .oneshot(bearer_request(
                method.clone(),
                &path,
                &worker_token,
                Body::empty(),
            ))
            .await
            .unwrap();
        assert!(
            matches!(
                response.status(),
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
            ),
            "{method} {path} unexpectedly accepted worker token with status {}",
            response.status()
        );
    }

    let response = app
        .clone()
        .oneshot(bearer_request(
            Method::GET,
            &format!("/runs/{run_id}/blobs/{blob_hash}"),
            &worker_token,
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_ne!(response.status(), StatusCode::UNAUTHORIZED);
}
