//! Split from the former `server/tests.rs` monolith (denkhaus/work#1520).
use axum::body::Body;
use axum::http::{Method, Request};
use chrono::Utc;
use fabro_store::platform_records::{
    PlatformRecord, RunCreatedRecord, RunLifecycleKind, WorkClaimedRecord, WorkReleasedRecord,
};
use fabro_types::{FailureReason, RunId, RunStatus, SuccessReason, fixtures};
use serde_json::json;
use tower::ServiceExt;

use super::tests_common::{assert_status, response_json};
use super::*;
use crate::test_support::*;

#[tokio::test]
async fn archive_unknown_run_returns_not_found() {
    let app = test_app_with();
    let run_id = fixtures::RUN_64;

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(api(&format!("/runs/{run_id}/archive")))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_status!(response, StatusCode::NOT_FOUND).await;
}

/// work#1834: the detail read carries the run's claimed work item. A
/// `work.claimed` record on the run's stream must reach the summary the
/// `GET /runs/{id}` door serves, while the run is live and after it
/// ended; a `work.released` record clears it again.
#[tokio::test]
async fn the_run_summary_carries_the_claimed_work_item() {
    let state = test_app_state();
    let app = crate::test_support::build_test_router(Arc::clone(&state));
    let run_id = fixtures::RUN_1;

    let created = PlatformRecord::RunCreated(RunCreatedRecord {
        spec:         fabro_types::test_support::test_run_spec(),
        title:        None,
        parent_id:    None,
        retried_from: None,
        web_url:      None,
    });
    super::run_records::append(&state, run_id, created)
        .await
        .expect("the created record appends");
    let step = |kind, status| {
        super::run_records::lifecycle(&state, run_id, super::run_records::transition(kind, status))
    };
    step(RunLifecycleKind::Runnable, RunStatus::Runnable)
        .await
        .expect("runnable");
    step(RunLifecycleKind::Starting, RunStatus::Starting)
        .await
        .expect("starting");
    step(RunLifecycleKind::Running, RunStatus::Running)
        .await
        .expect("running");

    let read_item = || async {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(api(&format!("/runs/{run_id}")))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        response_json!(response, StatusCode::OK).await
    };

    let unclaimed = read_item().await;
    assert_eq!(unclaimed.get("current_work_item"), None);

    super::run_records::append(
        &state,
        run_id,
        PlatformRecord::WorkClaimed(WorkClaimedRecord {
            claim_id:   "claim-1".to_string(),
            project_id: "fabro".to_string(),
            item_key:   "owner/repo#123".to_string(),
            lane:       "build".to_string(),
        }),
    )
    .await
    .expect("the claimed record appends");

    let claimed = read_item().await;
    assert_eq!(
        claimed["current_work_item"], "owner/repo#123",
        "a live run's summary names the item it claimed: {claimed}"
    );

    step(RunLifecycleKind::Succeeded, RunStatus::Succeeded {
        reason: SuccessReason::Completed,
    })
    .await
    .expect("succeeded");
    let finished = read_item().await;
    assert_eq!(
        finished["current_work_item"], "owner/repo#123",
        "a finished run's summary keeps the item: {finished}"
    );

    super::run_records::append(
        &state,
        run_id,
        PlatformRecord::WorkReleased(WorkReleasedRecord {
            claim_id:   "claim-1".to_string(),
            project_id: "fabro".to_string(),
            item_key:   "owner/repo#123".to_string(),
            reason:     "landed".to_string(),
        }),
    )
    .await
    .expect("the released record appends");
    let released = read_item().await;
    assert_eq!(released.get("current_work_item"), None, "{released}");
}

/// work#1275: the archive door refused `human_needed` runs because its
/// terminal set predated the kind (work#1072). The engine parks a run
/// `human_needed` through its deadlock-exit fold; this test seeds the
/// same projection through platform records alone — no engine race
/// against a finishing minimal run: the created record, the legal
/// status chain to `Running`, then the park. The `Dead` transition kind
/// applies its carried status without writing a conclusion, which is
/// exactly the no-side-effect seeding the door's precondition needs.
#[tokio::test]
async fn a_human_needed_run_archives_and_unarchives() {
    let state = test_app_state();
    let app = crate::test_support::build_test_router(Arc::clone(&state));
    let run_id = fixtures::RUN_1;

    let created = PlatformRecord::RunCreated(RunCreatedRecord {
        spec:         fabro_types::test_support::test_run_spec(),
        title:        None,
        parent_id:    None,
        retried_from: None,
        web_url:      None,
    });
    super::run_records::append(&state, run_id, created)
        .await
        .expect("the created record appends");
    let step = |kind, status| {
        super::run_records::lifecycle(&state, run_id, super::run_records::transition(kind, status))
    };
    step(RunLifecycleKind::Runnable, RunStatus::Runnable)
        .await
        .expect("runnable");
    step(RunLifecycleKind::Starting, RunStatus::Starting)
        .await
        .expect("starting");
    step(RunLifecycleKind::Running, RunStatus::Running)
        .await
        .expect("running");
    step(RunLifecycleKind::Dead, RunStatus::HumanNeeded)
        .await
        .expect("the human_needed park");

    // The park took — asserted first, so a seeding failure cannot pass
    // the door assertions vacuously.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(api(&format!("/runs/{run_id}")))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = body_json(response.into_body()).await;
    assert_eq!(
        body["lifecycle"]["status"]["kind"], "human_needed",
        "the seeding must park the run human_needed, got {body}"
    );

    for (path, archived) in [("/archive", true), ("/unarchive", false)] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(api(&format!("/runs/{run_id}{path}")))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = body_json(response.into_body()).await;
        assert_eq!(status, StatusCode::OK, "the door accepts the parked run");
        assert_eq!(
            body["lifecycle"]["status"]["kind"], "human_needed",
            "archive keeps the parked status: {body}"
        );
        assert_eq!(
            body["lifecycle"]["archived"], archived,
            "the archive flag follows the operation: {body}"
        );
    }
}

/// work#1908: the post-flip park archives. The park is non-terminal
/// (`blocked(parked)` — the blocked column's "not in order" signal), and
/// the archive disposition is the way it leaves the board column (the
/// retry dispositions re-run it; archive files it off the board —
/// ADR-0057 decision 6: archiving hides a park like any other run). The
/// worker has concluded, so the terminal precondition extends to the
/// resumable parks — the same predicate the retry door already accepts.
/// RED against the pre-fix gate: the door refused the park with the
/// terminal-set error.
#[tokio::test]
async fn a_blocked_parked_run_archives_and_unarchives() {
    let state = test_app_state();
    let app = crate::test_support::build_test_router(Arc::clone(&state));
    let run_id = fixtures::RUN_1;

    let created = PlatformRecord::RunCreated(RunCreatedRecord {
        spec:         fabro_types::test_support::test_run_spec(),
        title:        None,
        parent_id:    None,
        retried_from: None,
        web_url:      None,
    });
    super::run_records::append(&state, run_id, created)
        .await
        .expect("the created record appends");
    let step = |kind, status| {
        super::run_records::lifecycle(&state, run_id, super::run_records::transition(kind, status))
    };
    step(RunLifecycleKind::Runnable, RunStatus::Runnable)
        .await
        .expect("runnable");
    step(RunLifecycleKind::Starting, RunStatus::Starting)
        .await
        .expect("starting");
    step(RunLifecycleKind::Running, RunStatus::Running)
        .await
        .expect("running");
    step(RunLifecycleKind::Blocked, RunStatus::Blocked {
        blocked_reason: fabro_types::BlockedReason::Parked,
    })
    .await
    .expect("the park");

    // The park took — asserted first, so a seeding failure cannot pass
    // the door assertions vacuously.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(api(&format!("/runs/{run_id}")))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = body_json(response.into_body()).await;
    assert_eq!(
        body["lifecycle"]["status"]["kind"], "blocked",
        "the seeding must park the run, got {body}"
    );
    assert_eq!(
        body["lifecycle"]["status"]["blocked_reason"], "parked",
        "the park reason rides the seeded status: {body}"
    );

    for (path, archived) in [("/archive", true), ("/unarchive", false)] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(api(&format!("/runs/{run_id}{path}")))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = body_json(response.into_body()).await;
        assert_eq!(status, StatusCode::OK, "the door accepts the parked run");
        assert_eq!(
            body["lifecycle"]["status"]["blocked_reason"], "parked",
            "archive keeps the parked status: {body}"
        );
        assert_eq!(
            body["lifecycle"]["archived"], archived,
            "the archive flag follows the operation: {body}"
        );
    }
}

/// work#1345: the owner-park channel end to end — a failed run parks
/// owner-pending through the door (a non-parkable run is refused), and
/// the archive disposition clears the park.
#[tokio::test]
async fn a_failed_run_owner_parks_and_the_archive_disposition_clears_it() {
    async fn seed_to(state: &Arc<crate::server::AppState>, run_id: RunId, terminal: RunStatus) {
        let created = PlatformRecord::RunCreated(RunCreatedRecord {
            spec:         fabro_types::test_support::test_run_spec(),
            title:        None,
            parent_id:    None,
            retried_from: None,
            web_url:      None,
        });
        super::run_records::append(state, run_id, created)
            .await
            .expect("the created record appends");
        let step = |kind, status| {
            super::run_records::lifecycle(
                state,
                run_id,
                super::run_records::transition(kind, status),
            )
        };
        step(RunLifecycleKind::Runnable, RunStatus::Runnable)
            .await
            .expect("runnable");
        step(RunLifecycleKind::Starting, RunStatus::Starting)
            .await
            .expect("starting");
        step(RunLifecycleKind::Running, RunStatus::Running)
            .await
            .expect("running");
        let kind = match terminal {
            RunStatus::Failed { .. } => RunLifecycleKind::Failed,
            _ => RunLifecycleKind::Succeeded,
        };
        step(kind, terminal).await.expect("terminal step");
    }

    let state = test_app_state();
    let app = crate::test_support::build_test_router(Arc::clone(&state));

    let failed_run = RunId::new();
    seed_to(&state, failed_run, RunStatus::Failed {
        reason: FailureReason::WorkflowError,
    })
    .await;
    let succeeded_run = RunId::new();
    seed_to(&state, succeeded_run, RunStatus::Succeeded {
        reason: SuccessReason::Completed,
    })
    .await;

    // The park gesture: only the retry-intent terminals park.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(api(&format!("/runs/{succeeded_run}/owner-park")))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_status!(response, StatusCode::CONFLICT).await;

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(api(&format!("/runs/{failed_run}/owner-park")))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_status!(response, StatusCode::OK).await;

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(api(&format!("/runs/{failed_run}")))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = body_json(response.into_body()).await;
    assert_eq!(body["lifecycle"]["status"]["kind"], "blocked", "{body}");
    assert_eq!(
        body["lifecycle"]["status"]["blocked_reason"], "owner_pending",
        "the park took: {body}"
    );

    // The reverse gesture restores the deferred terminal verdict.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(api(&format!("/runs/{failed_run}/owner-unpark")))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_status!(response, StatusCode::OK).await;
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(api(&format!("/runs/{failed_run}")))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = body_json(response.into_body()).await;
    assert_eq!(
        body["lifecycle"]["status"]["kind"], "failed",
        "the unpark restored the terminal verdict: {body}"
    );
    assert_eq!(
        body["lifecycle"]["status"]["reason"], "workflow_error",
        "the restored failure carries its recorded reason: {body}"
    );

    // Park again for the disposition arm below.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(api(&format!("/runs/{failed_run}/owner-park")))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_status!(response, StatusCode::OK).await;

    // The disposition clears the park: archive accepts the owner-parked
    // run (the restore record runs first) and archives it.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(api(&format!("/runs/{failed_run}/archive")))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_status!(response, StatusCode::OK).await;

    // The reverse gesture: unpark refuses a run that is not parked.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(api(&format!("/runs/{failed_run}/owner-unpark")))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_status!(response, StatusCode::CONFLICT).await;
}

/// Flip a created run to a terminal status in both stores AND in the
/// server's managed map (the fold is not under test): the delete door
/// judges the managed status first and refuses an active run
/// (ADR-0057), so the delete pins need a run that reads terminal on
/// both sides.
async fn finish_run_as_succeeded(state: &Arc<AppState>, run_id: RunId) {
    state.petri_projector.settle(run_id).await;
    let projection = state
        .stores
        .run_summaries
        .load_petri_projection(&run_id)
        .await
        .unwrap()
        .expect("the created run holds a projection");
    let mut projection = Arc::try_unwrap(projection).unwrap_or_else(|shared| (*shared).clone());
    projection.status = RunStatus::Succeeded {
        reason: SuccessReason::Completed,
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
    if let Ok(mut runs) = state.runs.lock() {
        if let Some(managed_run) = runs.get_mut(&run_id) {
            managed_run.status = RunStatus::Succeeded {
                reason: SuccessReason::Completed,
            };
        }
    }
}

#[tokio::test]
async fn delete_run_removes_durable_run() {
    let state = test_app_state();
    let app = crate::test_support::build_test_router(Arc::clone(&state));

    let req = Request::builder()
        .method("POST")
        .uri(api("/runs"))
        .header("content-type", "application/json")
        .body(intent_body(&app, MINIMAL_DOT).await)
        .unwrap();

    let response = app.clone().oneshot(req).await.unwrap();
    let body = body_json(response.into_body()).await;
    let run_id = body["id"].as_str().unwrap();
    finish_run_as_succeeded(&state, run_id.parse().unwrap()).await;

    let req = Request::builder()
        .method("DELETE")
        .uri(api(&format!("/runs/{run_id}")))
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    assert_status!(response, StatusCode::NO_CONTENT).await;

    let req = Request::builder()
        .method("GET")
        .uri(api(&format!("/runs/{run_id}")))
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_status!(response, StatusCode::NOT_FOUND).await;
}

/// The deletion chain (work#1452): a run's session RECORDS die with the
/// run, beside their events — before this they orphaned forever.
#[tokio::test]
async fn delete_run_removes_the_runs_session_records() {
    let state = test_app_state();
    let app = crate::test_support::build_test_router(Arc::clone(&state));

    let req = Request::builder()
        .method("POST")
        .uri(api("/runs"))
        .header("content-type", "application/json")
        .body(intent_body(&app, MINIMAL_DOT).await)
        .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    let body = body_json(response.into_body()).await;
    let run_id: RunId = body["id"].as_str().unwrap().parse().unwrap();
    finish_run_as_succeeded(&state, run_id).await;

    let session_id = fabro_types::SessionId::new();
    let record =
        pebble_coding_agent::state::SessionRecord::new(pebble_coding_agent::SessionScope::root(
            pebble_coding_agent::SessionId::new(session_id.to_string()),
        ));
    state
        .stores
        .session_records
        .put(session_id, Some(run_id), &record, Utc::now())
        .await
        .unwrap();
    assert_eq!(
        state
            .stores
            .session_records
            .list_for_run(run_id)
            .await
            .unwrap()
            .len(),
        1
    );

    let req = Request::builder()
        .method("DELETE")
        .uri(api(&format!("/runs/{run_id}")))
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_status!(response, StatusCode::NO_CONTENT).await;

    assert!(
        state
            .stores
            .session_records
            .list_for_run(run_id)
            .await
            .unwrap()
            .is_empty(),
        "the run's session records die with the run"
    );
    assert!(
        state
            .stores
            .session_records
            .get(session_id)
            .await
            .unwrap()
            .is_none()
    );
}

/// ADR-0057: an active run is refused under `run_active`, and the
/// operator's `force` does not bypass the door.
#[tokio::test]
async fn delete_active_run_is_refused_and_force_does_not_bypass() {
    let state = test_app_state();
    let app = crate::test_support::build_test_router(Arc::clone(&state));

    let req = Request::builder()
        .method("POST")
        .uri(api("/runs"))
        .header("content-type", "application/json")
        .body(intent_body(&app, MINIMAL_DOT).await)
        .unwrap();

    let response = app.clone().oneshot(req).await.unwrap();
    let body = body_json(response.into_body()).await;
    let run_id = body["id"].as_str().unwrap();

    for query in ["", "?force=true"] {
        let req = Request::builder()
            .method("DELETE")
            .uri(api(&format!("/runs/{run_id}{query}")))
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(req).await.unwrap();
        let body = response_json!(response, StatusCode::CONFLICT).await;
        assert_eq!(
            body["errors"][0]["code"].as_str(),
            Some("run_not_deletable"),
            "{query}: {body}"
        );
        assert_eq!(
            body["errors"][0]["meta"]["deletion_blockers"],
            json!([fabro_types::DeletionBlockerDetail::of(
                fabro_types::DeletionBlocker::RunActive,
            )]),
            "{query}: {body}"
        );
        assert_eq!(body["errors"][0]["meta"]["deletable"], false, "{query}");
    }

    let req = Request::builder()
        .method("GET")
        .uri(api(&format!("/runs/{run_id}")))
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_status!(response, StatusCode::OK).await;
}
