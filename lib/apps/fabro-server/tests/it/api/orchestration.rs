//! HTTP-level integration tests for the orchestration doors (ADR-0039
//! stage D, denkhaus/work#1107): the verdict write door's authorization
//! matrix, the adjudication queue's anti-join, and the run-observations
//! read.

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use fabro_server::server::{RouterOptions, build_router_with_options};
use fabro_server::test_support::{build_test_router, test_auth_mode};
use fabro_types::{RunId, RunStatus, SuccessReason};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::helpers::{api, response_json};

/// The scripted tracker for this file's work-item surfaces: the
/// observations read resolves linked item states through it (#9 open,
/// #10 closed); every other key resolves to nothing. `get` calls are
/// counted so the feed's batching pin (work#1362) can assert one
/// tracker round-trip per DISTINCT item, not one per record.
struct ObservationsFakeTracker {
    get_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl ObservationsFakeTracker {
    fn shared() -> Arc<Self> {
        Arc::new(Self {
            get_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        })
    }
}

#[async_trait::async_trait]
impl fabro_work::TrackerProvider for ObservationsFakeTracker {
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
        self.get_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let state = match item_key {
            "denkhaus/work#9" | "denkhaus/work#11" | "denkhaus/work#12" => "open",
            "denkhaus/work#10" => "closed",
            _ => return Ok(None),
        };
        Ok(Some(fabro_work::WorkItem {
            item_key:   item_key.to_owned(),
            title:      "observations fixture item".to_owned(),
            body:       String::new(),
            state:      state.to_owned(),
            labels:     vec!["project:fabro".to_owned()],
            priority:   2,
            url:        String::new(),
            updated_at: None,
            created_at: None,
            closed_at:  None,
        }))
    }

    async fn create(
        &self,
        _project: &fabro_work::WorkProject,
        draft: fabro_work::WorkItemDraft,
    ) -> anyhow::Result<fabro_work::WorkItem> {
        Ok(fabro_work::WorkItem {
            item_key:   draft.title.clone(),
            title:      draft.title,
            body:       draft.body,
            state:      "open".to_owned(),
            labels:     draft.labels,
            priority:   2,
            url:        String::new(),
            updated_at: None,
            created_at: None,
            closed_at:  None,
        })
    }

    async fn update(
        &self,
        _project: &fabro_work::WorkProject,
        _item_key: &str,
        _title: Option<&str>,
        _body: Option<&str>,
    ) -> anyhow::Result<fabro_work::WorkItem> {
        anyhow::bail!("update is outside the observations IT's scope")
    }

    async fn close(
        &self,
        _project: &fabro_work::WorkProject,
        _item_key: &str,
        _reason: &str,
    ) -> anyhow::Result<()> {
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
        _run_id: &str,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn clear_claim(
        &self,
        _project: &fabro_work::WorkProject,
        _item_key: &str,
        _run_id: &str,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

fn orchestration_app() -> (
    axum::Router,
    Arc<fabro_server::server::AppState>,
    Arc<fabro_store::Database>,
) {
    let (app, state, store, _get_calls) = orchestration_app_counting();
    (app, state, store)
}

/// A tracker whose per-item states a test can flip BETWEEN writes and
/// reads (the live-overlay pin): `#9` starts open, and `flip` closes it
/// after the write door materialized `filed` against the open answer.
#[derive(Default)]
struct FlippableObservationsTracker {
    states:    std::sync::Mutex<HashMap<String, String>>,
    get_calls: Arc<std::sync::atomic::AtomicUsize>,
}

impl FlippableObservationsTracker {
    fn shared() -> (Arc<Self>, Arc<std::sync::atomic::AtomicUsize>) {
        let tracker = Arc::new(Self {
            states:    std::sync::Mutex::new(HashMap::from([(
                "denkhaus/work#9".to_string(),
                "open".to_string(),
            )])),
            get_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        });
        let get_calls = tracker.get_calls.clone();
        (tracker, get_calls)
    }

    fn flip(&self, item_key: &str, state: &str) {
        self.states
            .lock()
            .expect("tracker states lock")
            .insert(item_key.to_string(), state.to_string());
    }
}

#[async_trait::async_trait]
impl fabro_work::TrackerProvider for FlippableObservationsTracker {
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
        self.get_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let state = self
            .states
            .lock()
            .expect("tracker states lock")
            .get(item_key)
            .cloned();
        let Some(state) = state else {
            return Ok(None);
        };
        Ok(Some(fabro_work::WorkItem {
            item_key: item_key.to_owned(),
            title: "flippable fixture item".to_owned(),
            body: String::new(),
            state,
            labels: vec!["project:fabro".to_owned()],
            priority: 2,
            url: String::new(),
            updated_at: None,
            created_at: None,
            closed_at: None,
        }))
    }

    async fn create(
        &self,
        _project: &fabro_work::WorkProject,
        _draft: fabro_work::WorkItemDraft,
    ) -> anyhow::Result<fabro_work::WorkItem> {
        anyhow::bail!("create is outside the flippable tracker's scope")
    }

    async fn update(
        &self,
        _project: &fabro_work::WorkProject,
        _item_key: &str,
        _title: Option<&str>,
        _body: Option<&str>,
    ) -> anyhow::Result<fabro_work::WorkItem> {
        anyhow::bail!("update is outside the flippable tracker's scope")
    }

    async fn close(
        &self,
        _project: &fabro_work::WorkProject,
        _item_key: &str,
        _reason: &str,
    ) -> anyhow::Result<()> {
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
        _run_id: &str,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn clear_claim(
        &self,
        _project: &fabro_work::WorkProject,
        _item_key: &str,
        _run_id: &str,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

/// The materialized triage state of one record, read straight out of the
/// records store's side table (the write-door pins read the column the
/// feed's SQL filter matches on).
async fn materialized_triage(
    store: &Arc<fabro_store::Database>,
    run: &RunId,
    seq: u64,
) -> Option<String> {
    let pool = store.run_summary_store().pool();
    let state: Option<String> = sqlx::query_scalar(
        "SELECT state FROM observation_triage_state WHERE run_id = ? \
                            AND seq = ?",
    )
    .bind(run.to_string())
    .bind(i64::try_from(seq).expect("seq fits"))
    .fetch_optional(&pool)
    .await
    .expect("the materialized triage reads");
    state
}

/// The counting form of [`orchestration_app`]: the app beside the
/// tracker's `get`-call counter (the work#1362 batching pin reads it).
fn orchestration_app_counting() -> (
    axum::Router,
    Arc<fabro_server::server::AppState>,
    Arc<fabro_store::Database>,
    Arc<std::sync::atomic::AtomicUsize>,
) {
    let settings = crate::helpers::test_settings();
    let (store, artifact_store) = fabro_server::test_support::test_store_bundle();
    let tracker = ObservationsFakeTracker::shared();
    let get_calls = tracker.get_calls.clone();
    let state = fabro_server::test_support::test_app_state_with_store_and_tracker(
        settings.server_settings,
        settings.manifest_run_defaults,
        5,
        Arc::clone(&store),
        artifact_store,
        tracker,
    );
    let app = build_router_with_options(state.clone(), &test_auth_mode(), RouterOptions::default());
    (app, state, store, get_calls)
}

/// Seed a run row the projector's way, with a workflow slug (a label
/// for the reader), the grants its workflow declares, and a terminal
/// status.
async fn seed_run(
    store: &Arc<fabro_store::Database>,
    run_id: RunId,
    workflow_slug: &str,
    grants: fabro_types::settings::run::RunGrantsSettings,
    terminal: bool,
) {
    seed_run_with_labels(
        store,
        run_id,
        workflow_slug,
        grants,
        terminal,
        HashMap::new(),
    )
    .await;
}

/// The bench-origin rule's fixture (denkhaus/work#1538): seeds a run
/// whose summary carries the given labels — the feed's SQL reads the
/// `bench` label out of the runs row the same way production would.
async fn seed_run_with_labels(
    store: &Arc<fabro_store::Database>,
    run_id: RunId,
    workflow_slug: &str,
    grants: fabro_types::settings::run::RunGrantsSettings,
    terminal: bool,
    labels: HashMap<String, String>,
) {
    let status = if terminal {
        RunStatus::Succeeded {
            reason: SuccessReason::Completed,
        }
    } else {
        RunStatus::Running
    };
    seed_run_with_status(store, run_id, workflow_slug, grants, status, labels).await;
}

/// The same seed under an explicit status (denkhaus/work#2155: the
/// finished-park shapes — a blocked run is neither the terminal nor the
/// live default).
async fn seed_run_with_status(
    store: &Arc<fabro_store::Database>,
    run_id: RunId,
    workflow_slug: &str,
    grants: fabro_types::settings::run::RunGrantsSettings,
    status: RunStatus,
    labels: HashMap<String, String>,
) {
    let mut projection = fabro_types::RunProjection::new(
        format!("{workflow_slug} run"),
        fabro_types::RunSpec {
            run_id,
            settings: fabro_types::WorkflowSettings::default(),
            graph: fabro_types::RunGraph::new("test"),
            graph_source: None,
            workflow_slug: Some(workflow_slug.to_string()),
            workflow_version_id: None,
            target: None,
            automation: None,
            source_directory: None,
            labels,
            provenance: fabro_types::test_support::test_run_provenance(),
            definition_blob: None,
            spec_blob: None,
            git: None,
            fork_source_ref: None,
            admission: fabro_types::PetriAdmission::default(),
        },
        chrono::Utc::now(),
    );
    projection.status = status;
    projection.spec.settings.run.grants = grants;
    let pool = store.run_summary_store().pool();
    let mut tx = pool.begin().await.expect("seed tx");
    fabro_store::RunSummaryStore::write_petri_run_row_on_connection(&mut tx, &run_id, &projection)
        .await
        .expect("seed run row");
    let projection_json = serde_json::to_string(&projection).expect("projection json");
    sqlx::query(
        "INSERT INTO petri_projection (run_id, projection_json, fold_json, positions_json, \
         stream_seq, updated_at_ms) VALUES (?, ?, '{}', '{}', 0, 0) \
         ON CONFLICT(run_id) DO UPDATE SET projection_json = excluded.projection_json",
    )
    .bind(run_id.to_string())
    .bind(projection_json)
    .execute(&mut *tx)
    .await
    .expect("seed projection row");
    tx.commit().await.expect("seed commit");
}

/// One mark call as a workflow worker of `writer`.
async fn mark_call(
    app: &axum::Router,
    token: &str,
    target: &RunId,
    body: Value,
) -> axum::http::Response<Body> {
    let request = Request::builder()
        .method(Method::POST)
        .uri(api(&format!("/runs/{target}/orchestration")))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_vec(&body).expect("mark body serializes"),
        ))
        .expect("mark request builds");
    app.clone()
        .oneshot(request)
        .await
        .expect("mark request runs")
}

/// The mark door's authorization matrix (the stage-D grill): only the
/// field's own workflow writes its verdict — the adjudicator owns
/// `merge`, the merger owns `closable` — a foreign workflow is refused,
/// a run cannot mark itself, and a user principal has no write at all.
#[tokio::test]
async fn the_mark_door_enforces_one_writer_per_field() {
    let (app, state, store) = orchestration_app();
    let adjudicator = RunId::new();
    let merger = RunId::new();
    let developer = RunId::new();
    let target = RunId::new();
    seed_run(
        &store,
        adjudicator,
        "adjudicator",
        fabro_server::test_support::test_grants_verdict_writer(),
        true,
    )
    .await;
    seed_run(
        &store,
        merger,
        "merger",
        fabro_server::test_support::test_grants_integrator(),
        true,
    )
    .await;
    seed_run(
        &store,
        developer,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    seed_run(
        &store,
        target,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    let adjudicator_token = state.test_issue_worker_token_with_run_tools(&adjudicator);
    let merger_token = state.test_issue_worker_token_with_run_tools(&merger);
    let developer_token = state.test_issue_worker_token_with_run_tools(&developer);

    // The adjudicator writes merge — the happy path.
    let response = mark_call(
        &app,
        &adjudicator_token,
        &target,
        json!({"field": "merge", "verdict": "enabled"}),
    )
    .await;
    let body = response_json(response, StatusCode::OK, "adjudicator marks merge").await;
    assert_eq!(body["run_id"].as_str(), Some(target.to_string().as_str()));
    assert_eq!(body["field"].as_str(), Some("merge"));
    assert_eq!(body["verdict"].as_str(), Some("enabled"));
    assert_eq!(
        body["by_run"].as_str(),
        Some(adjudicator.to_string().as_str()),
        "the response names the WRITER run"
    );

    // The adjudicator's workflow declares `merge` only: it cannot write
    // the field it did not declare.
    let response = mark_call(
        &app,
        &adjudicator_token,
        &target,
        json!({"field": "closable", "verdict": "enabled"}),
    )
    .await;
    let body = response_json(
        response,
        StatusCode::FORBIDDEN,
        "adjudicator marks closable",
    )
    .await;
    assert!(
        body["errors"][0]["detail"]
            .as_str()
            .expect("refusal detail")
            .contains("verdict_fields")
            && body["errors"][0]["detail"]
                .as_str()
                .expect("refusal detail")
                .contains("not `closable`"),
        "the field-ownership refusal names the declaration: {body}"
    );

    // The integrating workflow declares `closable` only: it cannot write
    // the other field.
    let response = mark_call(
        &app,
        &merger_token,
        &target,
        json!({"field": "merge", "verdict": "refused"}),
    )
    .await;
    response_json(response, StatusCode::FORBIDDEN, "merger marks merge").await;

    // A workflow that declares no verdict field has no door at all.
    let response = mark_call(
        &app,
        &developer_token,
        &target,
        json!({"field": "merge", "verdict": "enabled"}),
    )
    .await;
    let body = response_json(response, StatusCode::FORBIDDEN, "developer marks merge").await;
    assert!(
        body["errors"][0]["detail"]
            .as_str()
            .expect("refusal detail")
            .contains("declares no `verdict_fields`"),
        "the refusal names the missing declaration: {body}"
    );

    // A run cannot mark itself.
    let response = mark_call(
        &app,
        &adjudicator_token,
        &adjudicator,
        json!({"field": "merge", "verdict": "enabled"}),
    )
    .await;
    response_json(response, StatusCode::FORBIDDEN, "adjudicator marks itself").await;
}

/// A user principal has no verdict write: the door is for workflow runs
/// (the gears), and the run view serves users their reads.
#[tokio::test]
async fn the_mark_door_refuses_user_principals() {
    let (store, artifact_store) = fabro_server::test_support::test_store_bundle();
    let settings = crate::helpers::test_settings();
    let state = fabro_server::test_support::test_app_state_with_store(
        settings.server_settings,
        settings.manifest_run_defaults,
        5,
        Arc::clone(&store),
        artifact_store,
    );
    let app = build_test_router(state);
    let target = RunId::new();
    seed_run(
        &store,
        target,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    let request = Request::builder()
        .method(Method::POST)
        .uri(api(&format!("/runs/{target}/orchestration")))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_vec(&json!({"field": "merge", "verdict": "enabled"}))
                .expect("mark body serializes"),
        ))
        .expect("mark request builds");
    let response = app.oneshot(request).await.expect("request runs");
    let body = response_json(response, StatusCode::FORBIDDEN, "user marks a verdict").await;
    assert!(
        body["errors"][0]["detail"]
            .as_str()
            .expect("refusal detail")
            .contains("Only workflow runs"),
        "the user refusal names who may write: {body}"
    );
}

/// The verdict transition table at the door (denkhaus/work#2172): a
/// field whose LATEST verdict is settled takes no further write — the
/// same value included (a second mark pollutes the verdict record
/// stream) and any flip included. The failed adjudicator lap of
/// 2026-12-12 re-verdicted one settled run ELEVEN times inside a lap
/// and flipped it to refused after its item had closed (work#2165);
/// five refused verdicts overwrote verified ones minutes after the
/// settle (PR #958's operator-attention section) — both rode the
/// last-write-wins door this table closes. The table is per field: the
/// settled `merge` never closes `closable` (the merger's closing pass
/// writes its FIRST verdict there on merge-settled runs).
#[tokio::test]
async fn a_settled_field_refuses_every_further_mark_including_the_same_value() {
    let (app, state, store) = orchestration_app();
    let adjudicator = RunId::new();
    let merger = RunId::new();
    let target = RunId::new();
    seed_run(
        &store,
        adjudicator,
        "adjudicator",
        fabro_server::test_support::test_grants_verdict_writer(),
        true,
    )
    .await;
    seed_run(
        &store,
        merger,
        "merger",
        fabro_server::test_support::test_grants_integrator(),
        true,
    )
    .await;
    seed_run(
        &store,
        target,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    let adjudicator_token = state.test_issue_worker_token_with_run_tools(&adjudicator);
    let merger_token = state.test_issue_worker_token_with_run_tools(&merger);

    // The first mark settles the field.
    let response = mark_call(
        &app,
        &adjudicator_token,
        &target,
        json!({"field": "merge", "verdict": "enabled"}),
    )
    .await;
    response_json(response, StatusCode::OK, "the first mark settles merge").await;

    // Every further write refuses — the same value, the flips, the
    // park: the settled field is closed to every principal.
    for verdict in ["enabled", "refused", "verified", "parked"] {
        let response = mark_call(
            &app,
            &adjudicator_token,
            &target,
            json!({"field": "merge", "verdict": verdict}),
        )
        .await;
        let body = response_json(
            response,
            StatusCode::CONFLICT,
            &format!("the settled merge field refuses {verdict}"),
        )
        .await;
        assert_eq!(
            body["errors"][0]["code"].as_str(),
            Some("verdict_settled"),
            "the settled-field refusal carries the wire code: {body}"
        );
        assert!(
            body["errors"][0]["detail"]
                .as_str()
                .expect("refusal detail")
                .contains("settled at `enabled`"),
            "the refusal names the verdict the field settled under: {body}"
        );
    }

    // Per-field independence: `closable` is still pending — the
    // merger's first write goes through on the merge-settled run (the
    // closing pass's shape), and only the SECOND closable write
    // refuses.
    let response = mark_call(
        &app,
        &merger_token,
        &target,
        json!({"field": "closable", "verdict": "enabled"}),
    )
    .await;
    response_json(response, StatusCode::OK, "closable takes its first mark").await;
    let response = mark_call(
        &app,
        &merger_token,
        &target,
        json!({"field": "closable", "verdict": "enabled"}),
    )
    .await;
    let body = response_json(
        response,
        StatusCode::CONFLICT,
        "the settled closable field refuses the re-mark",
    )
    .await;
    assert_eq!(
        body["errors"][0]["code"].as_str(),
        Some("verdict_settled"),
        "the table is per field and closes each settled one: {body}"
    );
}

/// Parked stays writable — the open escalation re-parks every pass
/// (evidence updates) and the park resolution settles it: the
/// `parked → verified` settle of PR #958's flow is the canonical legal
/// transition. The settling mark closes the field like any other.
#[tokio::test]
async fn a_parked_field_stays_writable_until_the_settling_mark() {
    let (app, state, store) = orchestration_app();
    let adjudicator = RunId::new();
    let target = RunId::new();
    seed_run(
        &store,
        adjudicator,
        "adjudicator",
        fabro_server::test_support::test_grants_verdict_writer(),
        true,
    )
    .await;
    seed_run(
        &store,
        target,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    let token = state.test_issue_worker_token_with_run_tools(&adjudicator);

    let mark = |verdict: &'static str| {
        let app = app.clone();
        let token = token.clone();
        let run = target;
        async move {
            let response = mark_call(
                &app,
                &token,
                &run,
                json!({"field": "merge", "verdict": verdict}),
            )
            .await;
            let context = format!("merge={verdict} lands");
            response_json(response, StatusCode::OK, &context).await
        }
    };

    // The park, then the re-park (the fast path's evidence update —
    // parked stays queued and writable), then the park resolution.
    mark("parked").await;
    mark("parked").await;
    mark("verified").await;

    // The settling mark closed the field: the next write refuses.
    let response = mark_call(
        &app,
        &token,
        &target,
        json!({"field": "merge", "verdict": "refused"}),
    )
    .await;
    let body = response_json(
        response,
        StatusCode::CONFLICT,
        "the settled verified field refuses",
    )
    .await;
    assert_eq!(
        body["errors"][0]["code"].as_str(),
        Some("verdict_settled"),
        "the park resolution settles the field against further writes: {body}"
    );
}

/// The queue's anti-join over HTTP: terminal runs without a verdict on
/// the field, minus the verdicted, minus the non-terminal — and the
/// marked run leaves the merge queue while the closable field stays
/// pending.
#[tokio::test]
async fn the_queue_lists_terminal_runs_minus_the_field_verdicts() {
    let (app, state, store) = orchestration_app();
    let adjudicator = RunId::new();
    let unadjudicated = RunId::new();
    let verdicted = RunId::new();
    let live = RunId::new();
    seed_run(
        &store,
        adjudicator,
        "adjudicator",
        fabro_server::test_support::test_grants_verdict_writer(),
        true,
    )
    .await;
    seed_run(
        &store,
        unadjudicated,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    seed_run(
        &store,
        verdicted,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    seed_run(
        &store,
        live,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        false,
    )
    .await;
    let token = state.test_issue_worker_token_with_run_tools(&adjudicator);

    // verdicted carries merge = refused already.
    let response = mark_call(
        &app,
        &token,
        &verdicted,
        json!({"field": "merge", "verdict": "refused"}),
    )
    .await;
    response_json(response, StatusCode::OK, "seed verdict").await;

    let queue_ids = |body: &Value| {
        body["data"]
            .as_array()
            .expect("queue entries")
            .iter()
            .map(|entry| {
                entry["run"]["id"]
                    .as_str()
                    .expect("run id inside the entry")
                    .to_string()
            })
            .collect::<Vec<_>>()
    };
    let read_queue = |field: &str| {
        let request = Request::builder()
            .method(Method::GET)
            .uri(api(&format!("/runs/queue?field={field}")))
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .expect("queue request builds");
        let app = app.clone();
        async move {
            let response = app.oneshot(request).await.expect("queue request runs");
            response_json(response, StatusCode::OK, "queue read").await
        }
    };

    let merge_queue = read_queue("merge").await;
    let ids = queue_ids(&merge_queue);
    assert!(
        ids.contains(&unadjudicated.to_string()),
        "the unadjudicated terminal run queues: {ids:?}"
    );
    assert!(
        !ids.contains(&verdicted.to_string()),
        "the verdicted run left the queue: {ids:?}"
    );
    assert!(
        !ids.contains(&live.to_string()),
        "a non-terminal run never queues: {ids:?}"
    );

    // The closable field is still pending for the verdicted run: the
    // merge verdict does not free the merger's queue.
    let closable_queue = read_queue("closable").await;
    let closable_ids = queue_ids(&closable_queue);
    assert!(
        closable_ids.contains(&verdicted.to_string()),
        "the merge verdict does not free the closable queue: {closable_ids:?}"
    );

    // Marking the unadjudicated run removes it from the merge queue.
    let response = mark_call(
        &app,
        &token,
        &unadjudicated,
        json!({"field": "merge", "verdict": "enabled"}),
    )
    .await;
    response_json(response, StatusCode::OK, "mark the queued run").await;
    let after = read_queue("merge").await;
    let after_ids = queue_ids(&after);
    assert!(
        !after_ids.contains(&unadjudicated.to_string()),
        "the marked run left the merge queue: {after_ids:?}"
    );
}

/// The finished parks reach the adjudicator (denkhaus/work#2155): a
/// blocked run on a finished park lists on the plain merge sweep over
/// HTTP — the production shape of 2026-12-11 (dozens of parked develop
/// runs, the adjudicator's worklist reading 0, each lap parking another).
/// The admission is the plain merge sweep's alone: the merger's
/// worklist and the `closable` reads keep the terminal set, and a park
/// settled `merge = verified` lists on the closing pass's second
/// worklist (its work#2144 pre-check needs the live claim run there).
/// An active block and a quota park never list.
#[tokio::test]
async fn the_queue_lists_finished_parks_on_the_plain_merge_sweep() {
    let (app, state, store) = orchestration_app();
    let adjudicator = RunId::new();
    let parked = RunId::new();
    let asking = RunId::new();
    let quota = RunId::new();
    seed_run(
        &store,
        adjudicator,
        "adjudicator",
        fabro_server::test_support::test_grants_verdict_writer(),
        true,
    )
    .await;
    for (run_id, reason) in [
        (parked, "parked"),
        (asking, "human_input_required"),
        (quota, "quota_rate_limit"),
    ] {
        let status = serde_json::from_value::<RunStatus>(serde_json::json!({
            "kind": "blocked",
            "blocked_reason": reason,
        }))
        .expect("the blocked status parses");
        seed_run_with_status(
            &store,
            run_id,
            "develop",
            fabro_types::settings::run::RunGrantsSettings::default(),
            status,
            HashMap::new(),
        )
        .await;
    }
    let token = state.test_issue_worker_token_with_run_tools(&adjudicator);

    let read_queue = |query: &str| {
        let request = Request::builder()
            .method(Method::GET)
            .uri(api(&format!("/runs/queue?{query}")))
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .expect("queue request builds");
        let app = app.clone();
        async move {
            let response = app.oneshot(request).await.expect("queue request runs");
            response_json(response, StatusCode::OK, "queue read").await
        }
    };
    let queue_ids = |body: &Value| {
        body["data"]
            .as_array()
            .expect("queue entries")
            .iter()
            .map(|entry| {
                entry["run"]["id"]
                    .as_str()
                    .expect("run id inside the entry")
                    .to_string()
            })
            .collect::<Vec<_>>()
    };

    let merge_ids = queue_ids(&read_queue("field=merge&workflow=develop").await);
    assert_eq!(
        merge_ids,
        vec![parked.to_string()],
        "the finished park lists on the adjudicator's worklist; the active block and the quota \
         park (worker in flight) do not"
    );

    let merger_ids =
        queue_ids(&read_queue("field=closable&requires=merge=enabled&workflow=develop").await);
    assert!(
        merger_ids.is_empty(),
        "the merger's worklist never lists a park: {merger_ids:?}"
    );
    let closable_ids = queue_ids(&read_queue("field=closable&workflow=develop").await);
    assert!(
        closable_ids.is_empty(),
        "the plain closable anti-join never lists a park: {closable_ids:?}"
    );
    let closing_ids =
        queue_ids(&read_queue("field=closable&verdict=enabled&workflow=develop").await);
    assert!(
        closing_ids.is_empty(),
        "the closing pass's closable = enabled read never lists a park: {closing_ids:?}"
    );

    // The blocked review settles the park: merge = verified frees it
    // from the sweep and lists it on the closing pass's second worklist.
    let response = mark_call(
        &app,
        &token,
        &parked,
        json!({"field": "merge", "verdict": "verified"}),
    )
    .await;
    response_json(response, StatusCode::OK, "seed the verified verdict").await;
    let merge_ids = queue_ids(&read_queue("field=merge&workflow=develop").await);
    assert!(
        merge_ids.is_empty(),
        "the verified park left the sweep: {merge_ids:?}"
    );
    let verified_ids =
        queue_ids(&read_queue("field=merge&verdict=verified&workflow=develop").await);
    assert_eq!(
        verified_ids,
        vec![parked.to_string()],
        "the verified park lists where the closing pass closes its item"
    );
}

/// The verdict-filtered queue (stage E): `verdict=enabled` flips the
/// join — exactly the runs settled on that verdict list, the closing
/// pass's worklist. Parked and never-verdicted runs stay out.
#[tokio::test]
async fn the_queue_with_a_verdict_filter_lists_exactly_the_settled_runs() {
    let (app, state, store) = orchestration_app();
    let merger = RunId::new();
    let merged = RunId::new();
    let parked = RunId::new();
    let fresh = RunId::new();
    seed_run(
        &store,
        merger,
        "merger",
        fabro_server::test_support::test_grants_integrator(),
        true,
    )
    .await;
    seed_run(
        &store,
        merged,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    seed_run(
        &store,
        parked,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    seed_run(
        &store,
        fresh,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    let token = state.test_issue_worker_token_with_run_tools(&merger);

    // The merger merged `merged` (closable = enabled); a conflict parked
    // `parked` (closable = parked); `fresh` carries no verdict at all.
    for (target, verdict) in [(merged, "enabled"), (parked, "parked")] {
        let response = mark_call(
            &app,
            &token,
            &target,
            json!({"field": "closable", "verdict": verdict}),
        )
        .await;
        response_json(response, StatusCode::OK, "seed closable verdict").await;
    }

    let request = Request::builder()
        .method(Method::GET)
        .uri(api(
            "/runs/queue?field=closable&verdict=enabled&workflow=develop",
        ))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .expect("closing-pass queue request builds");
    let response = app.oneshot(request).await.expect("queue request runs");
    let body = response_json(response, StatusCode::OK, "closing-pass queue read").await;
    let ids = body["data"]
        .as_array()
        .expect("queue entries")
        .iter()
        .map(|entry| {
            entry["run"]["id"]
                .as_str()
                .expect("run id inside the entry")
                .to_string()
        })
        .collect::<Vec<_>>();
    assert_eq!(
        ids,
        vec![merged.to_string()],
        "the closing-pass worklist holds exactly the closable-enabled run — parked and \
         never-verdicted runs stay out: {body}"
    );
}

/// The other-field requirement (work#1126): `requires=merge=enabled`
/// on `field=closable` is the merger's worklist — exactly the
/// merge-enabled runs without a settled closable verdict. A
/// merge-pending or merge-refused run never reaches the merge door;
/// the malformed shapes refuse with teaching codes.
#[tokio::test]
async fn the_queue_requirement_lists_exactly_the_merger_worklist() {
    let (app, state, store) = orchestration_app();
    let adjudicator = RunId::new();
    let merger = RunId::new();
    let enabled = RunId::new();
    let pending = RunId::new();
    let refused = RunId::new();
    let drained = RunId::new();
    seed_run(
        &store,
        adjudicator,
        "adjudicator",
        fabro_server::test_support::test_grants_verdict_writer(),
        true,
    )
    .await;
    seed_run(
        &store,
        merger,
        "merger",
        fabro_server::test_support::test_grants_integrator(),
        true,
    )
    .await;
    for run in [&enabled, &pending, &refused, &drained] {
        seed_run(
            &store,
            *run,
            "develop",
            fabro_types::settings::run::RunGrantsSettings::default(),
            true,
        )
        .await;
    }
    let token = state.test_issue_worker_token_with_run_tools(&adjudicator);
    let merger_token = state.test_issue_worker_token_with_run_tools(&merger);

    // merge:enabled on `enabled`; merge:refused on `refused`; `pending`
    // carries nothing; `drained` is merge:enabled AND closable:enabled
    // (the merger already processed it). The adjudicator writes merge;
    // the merger writes closable (field ownership at the door).
    for (target, field, verdict) in [
        (enabled, "merge", "enabled"),
        (refused, "merge", "refused"),
        (drained, "merge", "enabled"),
    ] {
        let response = mark_call(
            &app,
            &token,
            &target,
            json!({"field": field, "verdict": verdict}),
        )
        .await;
        response_json(response, StatusCode::OK, "seed merge verdict").await;
    }
    let response = mark_call(
        &app,
        &merger_token,
        &drained,
        json!({"field": "closable", "verdict": "enabled"}),
    )
    .await;
    response_json(response, StatusCode::OK, "seed closable verdict").await;
    // The reversal's shape note (denkhaus/work#2167): a merge-enabled
    // run lists on the merger's worklist regardless of stored PR copies
    // — this fixture attaches one so the assertion can pin EXACTLY this
    // run, not a PR-carrying shape (attached after the verdict writes —
    // the record append re-derives the summary off the projection).
    attach_pull_request(&store, &enabled, 4242).await;

    let request = Request::builder()
        .method(Method::GET)
        .uri(api(
            "/runs/queue?field=closable&requires=merge=enabled&workflow=develop",
        ))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .expect("merger worklist request builds");
    let response = app
        .clone()
        .oneshot(request)
        .await
        .expect("merger worklist request runs");
    let body = response_json(response, StatusCode::OK, "merger worklist read").await;
    let ids = body["data"]
        .as_array()
        .expect("queue entries")
        .iter()
        .map(|entry| {
            entry["run"]["id"]
                .as_str()
                .expect("run id inside the entry")
                .to_string()
        })
        .collect::<Vec<_>>();
    assert_eq!(
        ids,
        vec![enabled.to_string()],
        "the merger worklist holds exactly the merge-enabled run without a settled closable \
         verdict — pending and refused never reach the merge door, the drained run stays \
         out: {body}"
    );

    // The teaching refusals: the same field, the verdict combination,
    // the malformed pair, the unknown halves.
    for (query, code) in [
        (
            "/runs/queue?field=closable&requires=closable=enabled",
            "queue_requires_same_field",
        ),
        (
            "/runs/queue?field=closable&verdict=enabled&requires=merge=enabled",
            "queue_requires_conflict",
        ),
        (
            "/runs/queue?field=closable&requires=merge",
            "queue_requires_malformed",
        ),
        (
            "/runs/queue?field=closable&requires=bogus=enabled",
            "queue_requires_unknown_field",
        ),
        (
            "/runs/queue?field=closable&requires=merge=parked",
            "queue_requires_not_settled",
        ),
    ] {
        let request = Request::builder()
            .method(Method::GET)
            .uri(api(query))
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .expect("refusal request builds");
        let response = app
            .clone()
            .oneshot(request)
            .await
            .expect("refusal request runs");
        let body = response_json(response, StatusCode::BAD_REQUEST, "requirement refusal").await;
        assert_eq!(
            body["errors"][0]["code"].as_str().unwrap_or_default(),
            code,
            "the refusal carries its teaching code: {body}"
        );
    }
}

/// Attach a pull request link to a seeded run's stored summary: the
/// fixture's run carries its own PR evidence (the merge door reads the
/// settled fold, and the queue lists runs regardless of stored copies —
/// work#2167 reversed the queue-side PR filter these ITs once pinned).
async fn attach_pull_request(store: &Arc<fabro_store::Database>, run_id: &RunId, number: u64) {
    let link = fabro_types::PullRequestLink {
        owner: "denkhaus".to_string(),
        repo: "fabro".to_string(),
        number,
        state: Some(fabro_types::PullRequestState::Open),
        // ADJACENT REPAIR (verified pre-existing break, denkhaus/work#1536
        // pass): the field joined the struct without this fixture —
        // minimal `None` keeps the fixture's Open link unmerged.
        merge_commit_sha: None,
    };
    let link_json = serde_json::to_string(&link).expect("PR link serializes"); // Both surfaces carry the link: the queue reads runs.summary_json,
    // and the projector re-derives that summary off
    // petri_projection.projection_json — a link on only one surface is
    // clobbered on the next re-derivation.
    let pool = store.run_summary_store().pool();
    let result = sqlx::query(
        "UPDATE runs SET summary_json = json_set(summary_json, '$.pull_request', json(?)) \
         WHERE id = ?",
    )
    .bind(&link_json)
    .bind(run_id.to_string())
    .execute(&pool)
    .await
    .expect("PR link attaches to the run summary");
    assert_eq!(
        result.rows_affected(),
        1,
        "the PR link attaches to exactly one seeded run row"
    );
    let result = sqlx::query(
        "UPDATE petri_projection SET projection_json = json_set(projection_json, \
         '$.pull_request', json(?)) WHERE run_id = ?",
    )
    .bind(&link_json)
    .bind(run_id.to_string())
    .execute(&pool)
    .await
    .expect("PR link attaches to the projection");
    assert_eq!(
        result.rows_affected(),
        1,
        "the PR link attaches to exactly one seeded projection row"
    );
}

/// The work#1485 invariant REVERSED (work#2167, the work#1414 starvation
/// of 2026-12-12): a merge-enabled run WITHOUT a pull request (the run
/// 01M7T9Q75D621NKEZE8W4865TZ defect — a cancelled run whose merge
/// verdict was written without a PR) LISTS on the merger's worklist and
/// the plain closable queue, beside the PR-carrying merge-enabled run.
/// The merge door is the sole authority for PR-less packets: it answers
/// `merge_no_pull_request` off the settled fold (its own IT pins that
/// arm), and the merger parks such a packet mechanically instead of the
/// queue hiding it — the predicate starved work#2054 and work#1414, the
/// second time despite the fold-first repair.
#[tokio::test]
async fn the_queue_keeps_prless_merge_enabled_runs_for_the_merge_door() {
    let (app, state, store) = orchestration_app();
    let adjudicator = RunId::new();
    let prless = RunId::new();
    let with_pr = RunId::new();
    seed_run(
        &store,
        adjudicator,
        "adjudicator",
        fabro_server::test_support::test_grants_verdict_writer(),
        true,
    )
    .await;
    for run in [&prless, &with_pr] {
        seed_run(
            &store,
            *run,
            "develop",
            fabro_types::settings::run::RunGrantsSettings::default(),
            true,
        )
        .await;
    }
    let token = state.test_issue_worker_token_with_run_tools(&adjudicator);

    for target in [&prless, &with_pr] {
        let response = mark_call(
            &app,
            &token,
            target,
            json!({"field": "merge", "verdict": "enabled"}),
        )
        .await;
        response_json(response, StatusCode::OK, "seed merge verdict").await;
    }
    // Attach AFTER the verdict writes: the mark door's record append
    // re-derives the run summary off the stored projection, so a link
    // attached earlier would be clobbered back to PR-less.
    attach_pull_request(&store, &with_pr, 4242).await;

    let read_queue = |query: &str| {
        let request = Request::builder()
            .method(Method::GET)
            .uri(api(query))
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .expect("queue request builds");
        let app = app.clone();
        async move {
            let response = app.oneshot(request).await.expect("queue request runs");
            response_json(response, StatusCode::OK, "queue read").await
        }
    };
    let queue_ids = |body: &Value| {
        body["data"]
            .as_array()
            .expect("queue entries")
            .iter()
            .map(|entry| {
                entry["run"]["id"]
                    .as_str()
                    .expect("run id inside the entry")
                    .to_string()
            })
            .collect::<Vec<_>>()
    };

    let merger_worklist =
        read_queue("/runs/queue?field=closable&requires=merge=enabled&workflow=develop").await;
    let mut merger_ids = queue_ids(&merger_worklist);
    merger_ids.sort();
    let mut merger_want = vec![with_pr.to_string(), prless.to_string()];
    merger_want.sort();
    assert_eq!(
        merger_ids, merger_want,
        "the merger's worklist lists merge-enabled runs regardless of stored PR \
         copies — the door refuses the PR-less packet, never the queue: {merger_worklist}"
    );

    let closable_queue = read_queue("/runs/queue?field=closable&workflow=develop").await;
    let closable_ids = queue_ids(&closable_queue);
    assert!(
        closable_ids.contains(&with_pr.to_string()) && closable_ids.contains(&prless.to_string()),
        "the plain closable queue keeps the PR-less merge-enabled run too — the \
         invariant is the merge door's, not the queue's: {closable_queue}"
    );
}

/// The merge door's refusal arms (stage E): every non-merger shape
/// refuses BEFORE any GitHub call — a plain worker, the adjudicator
/// (the content judge never integrates), a self-merge, a PR-less run,
/// and a run whose merge verdict is not enabled.
#[tokio::test]
async fn the_merge_door_refuses_every_non_merger_shape() {
    let (app, state, store) = orchestration_app();
    let merger = RunId::new();
    let adjudicator = RunId::new();
    let plain = RunId::new();
    let merged = RunId::new();
    let pr_less = RunId::new();
    seed_run(
        &store,
        merger,
        "merger",
        fabro_server::test_support::test_grants_integrator(),
        true,
    )
    .await;
    seed_run(
        &store,
        adjudicator,
        "adjudicator",
        fabro_server::test_support::test_grants_verdict_writer(),
        true,
    )
    .await;
    seed_run(
        &store,
        plain,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    seed_run(
        &store,
        merged,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    seed_run(
        &store,
        pr_less,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;

    // The merged run carries a PR and merge = enabled (the adjudicator's
    // content verdict); the PR-less run carries neither.
    store
        .run_summary_store()
        .platform_records()
        .append(
            &merged,
            &fabro_store::platform_records::PlatformRecord::PullRequestCreated(
                fabro_store::platform_records::PullRequestCreatedRecord {
                    number:    501,
                    owner:     "denkhaus".to_string(),
                    repo:      "fabro".to_string(),
                    html_url:  "https://github.com/denkhaus/fabro/pull/501".to_string(),
                    head_sha:  None,
                    draft:     false,
                    operation: None,
                },
            ),
            None,
        )
        .await
        .unwrap();
    store
        .run_summary_store()
        .platform_records()
        .append(
            &merged,
            &fabro_store::platform_records::PlatformRecord::RunOrchestration(
                fabro_store::platform_records::RunOrchestrationRecord {
                    field:   fabro_types::OrchestrationField::Merge,
                    verdict: fabro_types::OrchestrationVerdict::Enabled,
                    by_run:  Some(adjudicator),
                },
            ),
            None,
        )
        .await
        .unwrap();

    let merge_as = |worker: &RunId, target: &RunId| {
        let app = app.clone();
        let token = state.test_issue_worker_token_with_run_tools(worker);
        let target = *target;
        async move {
            app.oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(api(&format!("/runs/{target}/merge")))
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .expect("merge request builds"),
            )
            .await
            .expect("merge request runs")
        }
    };

    // A plain develop worker's workflow declares no merge grant.
    let refused = merge_as(&plain, &merged).await;
    assert_eq!(
        refused.status(),
        StatusCode::FORBIDDEN,
        "a plain worker refuses"
    );
    // The adjudicator judges content — it never integrates.
    let judge = merge_as(&adjudicator, &merged).await;
    assert_eq!(
        judge.status(),
        StatusCode::FORBIDDEN,
        "the adjudicator refuses"
    );
    let judge_body = response_json(judge, StatusCode::FORBIDDEN, "adjudicator refusal").await;
    assert!(
        judge_body["errors"][0]["detail"]
            .as_str()
            .expect("detail")
            .contains("run.grants")
            && judge_body["errors"][0]["detail"]
                .as_str()
                .expect("detail")
                .contains("merge = true"),
        "the refusal names the declared grant it lacks: {judge_body}"
    );
    // A run cannot merge itself.
    let self_merge = merge_as(&merger, &merger).await;
    assert_eq!(
        self_merge.status(),
        StatusCode::FORBIDDEN,
        "a self-merge refuses"
    );
    // A PR-less run has nothing to merge.
    let no_pr = merge_as(&merger, &pr_less).await;
    assert_eq!(
        no_pr.status(),
        StatusCode::CONFLICT,
        "a PR-less run refuses"
    );
    let no_pr_body = response_json(no_pr, StatusCode::CONFLICT, "PR-less refusal").await;
    assert!(
        no_pr_body["errors"][0]["detail"]
            .as_str()
            .expect("detail")
            .contains("no pull request"),
        "the refusal names the missing pull request: {no_pr_body}"
    );
}

/// The resolve push door's refusal arms (ADR-0047): every unauthorized
/// shape refuses BEFORE any sandbox or forge work — a plain worker, the
/// adjudicator (the content judge never integrates), a self-push, a
/// PR-less run, a run whose merge verdict is not enabled, and a target
/// whose recorded branch does not name the run's own
/// `fabro/run/<id>` shape.
#[tokio::test]
async fn the_resolution_push_door_refuses_every_unauthorized_shape() {
    let (app, state, store) = orchestration_app();
    let merger = RunId::new();
    let adjudicator = RunId::new();
    let plain = RunId::new();
    let targeted = RunId::new();
    let pr_less = RunId::new();
    let not_enabled = RunId::new();
    let no_branch = RunId::new();
    seed_run(
        &store,
        merger,
        "merger",
        fabro_server::test_support::test_grants_integrator(),
        true,
    )
    .await;
    seed_run(
        &store,
        adjudicator,
        "adjudicator",
        fabro_server::test_support::test_grants_verdict_writer(),
        true,
    )
    .await;
    seed_run(
        &store,
        plain,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    seed_run(
        &store,
        targeted,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    seed_run(
        &store,
        pr_less,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    seed_run(
        &store,
        not_enabled,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    seed_run(
        &store,
        no_branch,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;

    // The targeted run carries a PR and merge = enabled (the
    // adjudicator's content verdict); not_enabled carries only the PR;
    // no_branch carries both but records no run branch, so the
    // server-side branch scope has nothing to match.
    for (run, with_verdict) in [(targeted, true), (not_enabled, false), (no_branch, true)] {
        store
            .run_summary_store()
            .platform_records()
            .append(
                &run,
                &fabro_store::platform_records::PlatformRecord::PullRequestCreated(
                    fabro_store::platform_records::PullRequestCreatedRecord {
                        number:    501,
                        owner:     "denkhaus".to_string(),
                        repo:      "fabro".to_string(),
                        html_url:  "https://github.com/denkhaus/fabro/pull/501".to_string(),
                        head_sha:  None,
                        draft:     false,
                        operation: None,
                    },
                ),
                None,
            )
            .await
            .unwrap();
        if with_verdict {
            store
                .run_summary_store()
                .platform_records()
                .append(
                    &run,
                    &fabro_store::platform_records::PlatformRecord::RunOrchestration(
                        fabro_store::platform_records::RunOrchestrationRecord {
                            field:   fabro_types::OrchestrationField::Merge,
                            verdict: fabro_types::OrchestrationVerdict::Enabled,
                            by_run:  Some(adjudicator),
                        },
                    ),
                    None,
                )
                .await
                .unwrap();
        }
        // A direct store append does not wake the projector — production
        // appends ride `run_records::append`, which notifies the store's
        // platform hook and waits for the pass before returning. The
        // door's projection read only waits for an already-signalled
        // pass, so the test wakes the projector and waits for the fold
        // itself; without it the door serves the seeded PR-less view and
        // the not-enabled arm answers 409 instead of 403. After the
        // loop's last append: a pass woken earlier could commit before
        // the verdict lands.
        let projector = state.test_petri_projector();
        projector.signal(run);
        projector.settle(run).await;
    }

    let push_as = |worker: &RunId, target: &RunId| {
        let app = app.clone();
        let token = state.test_issue_worker_token_with_run_tools(worker);
        let target = *target;
        async move {
            app.oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(api(&format!("/runs/{target}/resolution")))
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(json!({"commit": "abc123"}).to_string()))
                    .expect("push request builds"),
            )
            .await
            .expect("push request runs")
        }
    };

    // A plain develop worker's workflow declares no merge grant.
    let refused = push_as(&plain, &targeted).await;
    assert_eq!(
        refused.status(),
        StatusCode::FORBIDDEN,
        "a plain worker refuses"
    );
    // The adjudicator judges content — it never pushes resolutions.
    let judge = push_as(&adjudicator, &targeted).await;
    assert_eq!(
        judge.status(),
        StatusCode::FORBIDDEN,
        "the adjudicator refuses"
    );
    // A run cannot push its own branch through the door.
    let self_push = push_as(&merger, &merger).await;
    assert_eq!(
        self_push.status(),
        StatusCode::FORBIDDEN,
        "a self-push refuses"
    );
    // A PR-less run has no run-branch flow to land a resolution on.
    let no_pr = push_as(&merger, &pr_less).await;
    assert_eq!(
        no_pr.status(),
        StatusCode::CONFLICT,
        "a PR-less run refuses"
    );
    // The verdict gate: the adjudicator has not enabled this merge.
    let unelected = push_as(&merger, &not_enabled).await;
    assert_eq!(
        unelected.status(),
        StatusCode::FORBIDDEN,
        "a not-enabled run refuses"
    );
    // The branch scope: the door names the branch server-side; a
    // target whose projection records no run branch cannot match it.
    let scoped = push_as(&merger, &no_branch).await;
    assert_eq!(
        scoped.status(),
        StatusCode::FORBIDDEN,
        "a branch-scope mismatch refuses"
    );
    let scoped_body = response_json(scoped, StatusCode::FORBIDDEN, "branch scope refusal").await;
    assert_eq!(
        scoped_body["errors"][0]["code"].as_str().expect("code"),
        "resolution_push_branch_scope",
        "the scope refusal carries its teaching code: {scoped_body}"
    );
}

/// The observations read door: a run's observation records in seq order
/// with the category that routes adjudication, the stage attribution
/// from the positioned fold, and the linked work-item column (the run
/// detail observations table, denkhaus/work#1098).
#[tokio::test]
async fn the_observations_read_lists_a_runs_records() {
    let (app, state, store) = orchestration_app();
    let run = RunId::new();
    seed_run(
        &store,
        run,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    let records = store.run_summary_store().platform_records();
    for (category, text) in [
        (
            fabro_types::ObservationCategory::Painpoint,
            "fact=patch-visibility verdict=not-visible base=abc1234 item=denkhaus/work#1",
        ),
        (
            fabro_types::ObservationCategory::Note,
            "fact=patch-visibility verdict=visible base=abc1234 item=denkhaus/work#1",
        ),
    ] {
        records
            .append(
                &run,
                &fabro_store::platform_records::PlatformRecord::ObservationRecorded(
                    fabro_store::platform_records::ObservationRecordedRecord {
                        category,
                        text: text.to_string(),
                        execution: 3,
                        firing: 1,
                    },
                ),
                None,
            )
            .await
            .expect("observation seed");
    }
    // Position the FIRST record (seq 1) on a stage: patch the seeded
    // projection's stage fold the way the projector would — the stage's
    // observations list is the attribution the handler joins on.
    let pool = store.run_summary_store().pool();
    let projection_json: String =
        sqlx::query_scalar("SELECT projection_json FROM petri_projection WHERE run_id = ?")
            .bind(run.to_string())
            .fetch_one(&pool)
            .await
            .expect("seeded projection row");
    let mut projection: fabro_types::RunProjection =
        serde_json::from_str(&projection_json).expect("projection json");
    let stage = projection.stage_entry(
        "reviewer",
        3,
        std::num::NonZeroU32::new(1).expect("nonzero"),
    );
    stage.observations.push(fabro_types::StageObservation {
        seq:      1,
        category: fabro_types::ObservationCategory::Painpoint,
        text:     "positioned".to_string(),
    });
    let patched_json = serde_json::to_string(&projection).expect("patched projection json");
    serde_json::from_str::<fabro_types::RunProjection>(&patched_json)
        .expect("patched projection round-trips");
    sqlx::query("UPDATE petri_projection SET projection_json = ? WHERE run_id = ?")
        .bind(patched_json)
        .bind(run.to_string())
        .execute(&pool)
        .await
        .expect("projection patch");
    // Link one work item to the first record through the user-only link
    // surface — the column's data source.
    seed_work_project(&state).await;
    let link_app = fabro_server::test_support::build_test_router(Arc::clone(&state));
    let link_request = Request::builder()
        .method(Method::POST)
        .uri(api("/projects/fabro/work-items/link"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "itemKey": "denkhaus/work#9",
                "runId": run.to_string(),
                "seq": 1,
            }))
            .expect("link body serializes"),
        ))
        .expect("link request builds");
    let link_response = link_app.oneshot(link_request).await.expect("link runs");
    assert_eq!(
        link_response.status(),
        StatusCode::OK,
        "the observation link seeds through the user surface"
    );

    let token = state.test_issue_worker_token_with_run_tools(&run);
    let request = Request::builder()
        .method(Method::GET)
        .uri(api(&format!("/runs/{run}/observations")))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .expect("observations request builds");
    let response = app.oneshot(request).await.expect("request runs");
    let body = response_json(response, StatusCode::OK, "observations read").await;
    let observations = body["observations"].as_array().expect("observations");
    assert_eq!(observations.len(), 2, "both records list: {body}");
    assert_eq!(observations[0]["category"].as_str(), Some("painpoint"));
    assert_eq!(observations[0]["execution"].as_i64(), Some(3));
    assert_eq!(observations[0]["firing"].as_i64(), Some(1));
    assert!(
        observations[0]["text"]
            .as_str()
            .expect("text")
            .starts_with("fact=patch-visibility"),
        "the fact head rides the text: {body}"
    );
    assert_eq!(
        observations[0]["stage"].as_str(),
        Some("reviewer@3"),
        "the positioned record carries its stage: {body}"
    );
    let linked = observations[0]["linked_work_items"]
        .as_array()
        .unwrap_or_else(|| panic!("linked items array: {body}"));
    assert_eq!(
        linked[0]["item_key"].as_str(),
        Some("denkhaus/work#9"),
        "the linked work item rides the record: {body}"
    );
    assert_eq!(
        linked[0]["item_state"].as_str(),
        Some("open"),
        "the linked item's live state rides the link: {body}"
    );
    assert_eq!(observations[1]["category"].as_str(), Some("note"));
    assert_eq!(
        observations[1]["stage"].as_str(),
        None,
        "a positionless record renders un-attributed: {body}"
    );
    assert!(
        observations[1]["linked_work_items"]
            .as_array()
            .expect("linked items always present")
            .is_empty(),
        "an unlinked record carries an empty column: {body}"
    );
}

/// A live claim outranks the tracker read: an open item with a live
/// claim resolves in_progress (a run is working it); a closed item
/// stays closed beside any claim state.
#[tokio::test]
async fn the_observations_read_resolves_the_claim_ledgers_in_progress() {
    let (app, state, store) = orchestration_app();
    let run = RunId::new();
    seed_run(
        &store,
        run,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    store
        .run_summary_store()
        .platform_records()
        .append(
            &run,
            &fabro_store::platform_records::PlatformRecord::ObservationRecorded(
                fabro_store::platform_records::ObservationRecordedRecord {
                    category:  fabro_types::ObservationCategory::Painpoint,
                    text:      "claimed painpoint".to_owned(),
                    execution: 1,
                    firing:    1,
                },
            ),
            None,
        )
        .await
        .expect("observation seed");
    seed_work_project(&state).await;
    let link_app = fabro_server::test_support::build_test_router(Arc::clone(&state));
    for key in ["denkhaus/work#9", "denkhaus/work#10"] {
        let link_request = Request::builder()
            .method(Method::POST)
            .uri(api("/projects/fabro/work-items/link"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::to_vec(&json!({
                    "itemKey": key,
                    "runId": run.to_string(),
                    "seq": 1,
                }))
                .expect("link body serializes"),
            ))
            .expect("link request builds");
        let link_response = link_app
            .clone()
            .oneshot(link_request)
            .await
            .expect("link runs");
        assert_eq!(link_response.status(), StatusCode::OK, "link {key} seeds");
    }
    // A live claim on the OPEN item: the ledger says a run works it.
    seed_claim(&state, &run, "denkhaus/work#9").await;

    let token = state.test_issue_worker_token_with_run_tools(&run);
    let request = Request::builder()
        .method(Method::GET)
        .uri(api(&format!("/runs/{run}/observations")))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .expect("observations request builds");
    let response = app.oneshot(request).await.expect("request runs");
    let body = response_json(response, StatusCode::OK, "observations read").await;
    let states: Vec<&str> = body["observations"][0]["linked_work_items"]
        .as_array()
        .expect("linked items")
        .iter()
        .filter_map(|link| link["item_state"].as_str())
        .collect();
    assert!(
        states.contains(&"in_progress"),
        "the claimed open item reads in_progress: {body}"
    );
    assert!(
        states.contains(&"closed"),
        "the closed item stays closed: {body}"
    );
}

/// The triage decision's read surface (work#2031): the decision row the
/// manage door writes rides BOTH observation reads — the run's list and
/// the global feed — as the full triage block (decision, reason,
/// decided_at, by_run); a record without a decision carries the
/// all-null block. The run list's `state` is the server's derivation
/// (decision 4): a decided-and-linkless record reads `reviewed` there —
/// the client-side links-only guess rendered it untriaged, the drift
/// this slice fixes — a fresh painpoint reads `untriaged`, a note reads
/// its birth state `none`.
#[tokio::test]
async fn the_triage_decision_rides_the_observation_reads() {
    let (app, state, store) = orchestration_app();
    let recording = RunId::new();
    let triager = RunId::new();
    seed_run(
        &store,
        recording,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    seed_run(
        &store,
        triager,
        "triager",
        fabro_server::test_support::test_grants_triage_writer(),
        true,
    )
    .await;
    let records = store.run_summary_store().platform_records();
    for (category, text) in [
        (
            fabro_types::ObservationCategory::Painpoint,
            "decided painpoint",
        ),
        (
            fabro_types::ObservationCategory::Painpoint,
            "fresh painpoint",
        ),
        (fabro_types::ObservationCategory::Note, "a plain note"),
    ] {
        records
            .append(
                &recording,
                &fabro_store::platform_records::PlatformRecord::ObservationRecorded(
                    fabro_store::platform_records::ObservationRecordedRecord {
                        category,
                        text: text.to_owned(),
                        execution: 1,
                        firing: 1,
                    },
                ),
                None,
            )
            .await
            .expect("observation seed");
    }
    seed_work_project(&state).await;
    let triager_token = state.test_issue_worker_token_with_run_tools(&triager);

    // The triager decides seq 1 through the manage door (ADR-0044: the
    // reason is mandatory at every write door; the park of work#1585
    // never enters — `no_filing` writes the decision alone).
    let reason = "the merger painpoint is the run-end hook's own friction; no item warranted";
    let request = Request::builder()
        .method(Method::POST)
        .uri(api("/observations/manage"))
        .header(header::AUTHORIZATION, format!("Bearer {triager_token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "runId": recording.to_string(),
                "seq": 1,
                "action": "no_filing",
                "reason": reason,
            }))
            .expect("manage body serializes"),
        ))
        .expect("manage request builds");
    let response = app.clone().oneshot(request).await.expect("request runs");
    response_json(response, StatusCode::OK, "triager decides").await;

    // The run's observations read carries the block: the decided record
    // exposes decision, reason, clock and writer beside the server's
    // derived `reviewed`; the untouched records carry the all-null
    // block and their own derived states.
    let request = Request::builder()
        .method(Method::GET)
        .uri(api(&format!("/runs/{recording}/observations")))
        .header(header::AUTHORIZATION, format!("Bearer {triager_token}"))
        .body(Body::empty())
        .expect("run observations request builds");
    let response = app.clone().oneshot(request).await.expect("request runs");
    let body = response_json(response, StatusCode::OK, "run observations").await;
    let observations = body["observations"].as_array().expect("observations array");
    assert_eq!(observations.len(), 3, "every record lists: {body}");
    let decided = observations
        .iter()
        .find(|record| record["text"] == "decided painpoint")
        .expect("the decided record lists");
    assert_eq!(
        decided["state"], "reviewed",
        "the server derives reviewed for the linkless no_filing record: {decided}"
    );
    assert_eq!(decided["triage"]["decision"], "no_filing");
    assert_eq!(
        decided["triage"]["reason"], reason,
        "the reason is READABLE"
    );
    assert!(
        decided["triage"]["decided_at"].is_string(),
        "the decision's clock rides the block: {decided}"
    );
    assert_eq!(
        decided["triage"]["by_run"],
        json!(triager.to_string()),
        "the writing run is named: {decided}"
    );
    let fresh = observations
        .iter()
        .find(|record| record["text"] == "fresh painpoint")
        .expect("the fresh record lists");
    assert_eq!(fresh["state"], "untriaged");
    assert_eq!(
        fresh["triage"],
        json!({"decision": null, "reason": null, "decided_at": null, "by_run": null}),
        "a record without a decision carries the all-null block: {fresh}"
    );
    let note = observations
        .iter()
        .find(|record| record["text"] == "a plain note")
        .expect("the note lists");
    assert_eq!(note["state"], "none", "a note's birth state (work#2000)");

    // The global feed carries the same block for the same record.
    let request = Request::builder()
        .method(Method::GET)
        .uri(api("/observations"))
        .header(header::AUTHORIZATION, format!("Bearer {triager_token}"))
        .body(Body::empty())
        .expect("feed request builds");
    let response = app.oneshot(request).await.expect("request runs");
    let body = response_json(response, StatusCode::OK, "observations feed").await;
    let feed = body["observations"].as_array().expect("feed array");
    let decided = feed
        .iter()
        .find(|record| record["text"] == "decided painpoint")
        .expect("the decided record is in the feed");
    assert_eq!(decided["state"], "reviewed");
    assert_eq!(decided["triage"]["decision"], "no_filing");
    assert_eq!(decided["triage"]["reason"], reason);
    assert_eq!(decided["triage"]["by_run"], json!(triager.to_string()));
    assert!(
        feed.iter().any(|record| record["text"] == "fresh painpoint"
            && record["triage"]["reason"] == Value::Null),
        "the feed's undecided records carry nulls too: {body}"
    );
}

/// The global observations feed: records across runs, newest first,
/// with the triage filter riding the MATERIALIZED state (work#1385) and
/// a live claim reading in_progress — the link write's materialization
/// resolves the linked item WITH its live claim when the claim precedes
/// the link, exactly as the feed's overlay will re-derive it.
#[tokio::test]
async fn the_global_observations_feed_derives_and_filters_triage() {
    let (app, state, store) = orchestration_app();
    let older = RunId::new();
    let newer = RunId::new();
    seed_run(
        &store,
        older,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    seed_run(
        &store,
        newer,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    let records = store.run_summary_store().platform_records();
    for (run, text) in [(older, "unlinked painpoint"), (newer, "claimed painpoint")] {
        records
            .append(
                &run,
                &fabro_store::platform_records::PlatformRecord::ObservationRecorded(
                    fabro_store::platform_records::ObservationRecordedRecord {
                        category:  fabro_types::ObservationCategory::Painpoint,
                        text:      text.to_owned(),
                        execution: 1,
                        firing:    1,
                    },
                ),
                None,
            )
            .await
            .expect("observation seed");
    }
    records
        .append(
            &older,
            &fabro_store::platform_records::PlatformRecord::ObservationRecorded(
                fabro_store::platform_records::ObservationRecordedRecord {
                    category:  fabro_types::ObservationCategory::Note,
                    text:      "a plain note".to_owned(),
                    execution: 1,
                    firing:    1,
                },
            ),
            None,
        )
        .await
        .expect("observation seed");
    seed_work_project(&state).await;
    // The live claim precedes the link: the link write door's
    // materialization resolves #9 as in_progress (a run is working it)
    // — the state the feed's SQL filter then matches.
    seed_claim(&state, &newer, "denkhaus/work#9").await;
    let link_app = fabro_server::test_support::build_test_router(Arc::clone(&state));
    let link_request = Request::builder()
        .method(Method::POST)
        .uri(api("/projects/fabro/work-items/link"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "itemKey": "denkhaus/work#9",
                "runId": newer.to_string(),
                "seq": 1,
            }))
            .expect("link body serializes"),
        ))
        .expect("link request builds");
    let link_response = link_app.oneshot(link_request).await.expect("link runs");
    assert_eq!(link_response.status(), StatusCode::OK, "link seeds");

    let token = state.test_issue_worker_token_with_run_tools(&newer);
    let request = Request::builder()
        .method(Method::GET)
        .uri(api("/observations?triage=in_progress"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .expect("feed request builds");
    let response = app.clone().oneshot(request).await.expect("request runs");
    let body = response_json(response, StatusCode::OK, "observations feed").await;
    let feed = body["observations"].as_array().expect("feed array");
    assert!(
        feed.iter()
            .all(|item| item["state"].as_str() == Some("in_progress")),
        "the triage filter holds: {body}"
    );
    assert!(
        feed.iter()
            .any(|item| item["text"].as_str() == Some("claimed painpoint")),
        "the claimed record is in the filtered feed: {body}"
    );
    assert!(
        !feed
            .iter()
            .any(|item| item["text"].as_str() == Some("unlinked painpoint")),
        "the unlinked record is filtered out: {body}"
    );
    // The pager's EXACT total (denkhaus/work#1296): the triage filter
    // counts its MATERIALIZED matches (SQL over the side table,
    // work#1385), the unfiltered feed counts every record, and the
    // category filter counts through SQL — stable across pages, never a
    // growing guess.
    assert_eq!(
        body["total"].as_i64(),
        Some(1),
        "the filtered feed counts its matches: {body}"
    );
    for (query, want) in [("", 3i64), ("category=painpoint", 2)] {
        let request = Request::builder()
            .method(Method::GET)
            .uri(api(&format!("/observations?{query}")))
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .expect("feed request builds");
        let response = app.clone().oneshot(request).await.expect("request runs");
        let body = response_json(response, StatusCode::OK, "observations feed").await;
        assert_eq!(
            body["total"].as_i64(),
            Some(want),
            "the {query:?} feed names its exact total: {body}"
        );
    }
}

/// The bench-origin rule (denkhaus/work#1538): a run labeled
/// `bench=<id>` contributes NO records to the global feed — page and
/// exact total, the untriaged worklist and the run-narrowed feed
/// included — so the triager sweep never sees a bench specimen run's
/// observations and files nothing into the production tracker. The
/// per-run observations door keeps serving them (the observations
/// stay), and an unlabeled run's records are untouched: production
/// behavior is unchanged.
#[tokio::test]
async fn the_global_observations_feed_excludes_bench_origin_runs() {
    let (app, state, store) = orchestration_app();
    let production = RunId::new();
    let bench = RunId::new();
    seed_run(
        &store,
        production,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    seed_run_with_labels(
        &store,
        bench,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
        HashMap::from([(
            fabro_types::BENCH_ORIGIN_LABEL_KEY.to_string(),
            "b-17".to_string(),
        )]),
    )
    .await;
    let records = store.run_summary_store().platform_records();
    for (run, text) in [
        (production, "production painpoint"),
        (bench, "bench painpoint"),
    ] {
        records
            .append(
                &run,
                &fabro_store::platform_records::PlatformRecord::ObservationRecorded(
                    fabro_store::platform_records::ObservationRecordedRecord {
                        category:  fabro_types::ObservationCategory::Painpoint,
                        text:      text.to_owned(),
                        execution: 1,
                        firing:    1,
                    },
                ),
                None,
            )
            .await
            .expect("observation seed");
    }

    let token = state.test_issue_worker_token_with_run_tools(&production);
    let narrowed = format!("run={bench}");
    for (query, want) in [
        (String::new(), 1i64),
        ("triage=untriaged".to_string(), 1),
        (narrowed, 0),
    ] {
        let request = Request::builder()
            .method(Method::GET)
            .uri(api(&format!("/observations?{query}")))
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .expect("feed request builds");
        let response = app.clone().oneshot(request).await.expect("request runs");
        let body = response_json(response, StatusCode::OK, "observations feed").await;
        assert_eq!(
            body["total"].as_i64(),
            Some(want),
            "the {query:?} feed names its exact total: {body}"
        );
        let feed = body["observations"].as_array().expect("feed array");
        assert!(
            feed.iter()
                .all(|item| item["text"].as_str() != Some("bench painpoint")),
            "the bench run's record never reaches the page: {body}"
        );
        assert!(
            feed.iter()
                .any(|item| item["text"].as_str() == Some("production painpoint"))
                || want == 0,
            "the production record keeps serving: {body}"
        );
    }

    // The per-run observations door keeps serving the bench run's
    // records: the observations stay (the probe doors read them this
    // way), only the feed and the filings it drives suppress.
    let request = Request::builder()
        .method(Method::GET)
        .uri(api(&format!("/runs/{bench}/observations")))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .expect("per-run request builds");
    let response = app.clone().oneshot(request).await.expect("request runs");
    let body = response_json(response, StatusCode::OK, "run observations").await;
    let run_observations = body["observations"].as_array().expect("run array");
    assert_eq!(
        run_observations.len(),
        1,
        "the bench run reads its record: {body}"
    );
    assert!(
        run_observations[0]["text"].as_str() == Some("bench painpoint"),
        "the per-run door serves what the feed suppressed: {body}"
    );
}

/// The feed's stage column (denkhaus/work#1328): every row carries the
/// StageId of the stage the record folded onto — the same positioned
/// attribution the per-run observations read joins on — and a
/// positionless record (no fold entry) stays un-attributed.
#[tokio::test]
async fn the_global_observations_feed_carries_the_recording_stage() {
    let (app, state, store) = orchestration_app();
    let run = RunId::new();
    seed_run(
        &store,
        run,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    let records = store.run_summary_store().platform_records();
    for (category, text) in [
        (
            fabro_types::ObservationCategory::Painpoint,
            "positioned painpoint",
        ),
        (fabro_types::ObservationCategory::Note, "positionless note"),
    ] {
        records
            .append(
                &run,
                &fabro_store::platform_records::PlatformRecord::ObservationRecorded(
                    fabro_store::platform_records::ObservationRecordedRecord {
                        category,
                        text: text.to_owned(),
                        execution: 1,
                        firing: 1,
                    },
                ),
                None,
            )
            .await
            .expect("observation seed");
    }
    // Position the FIRST record (seq 1) on a stage the way the
    // projector would: the stage's observations list is the fold the
    // feed's attribution joins on.
    let pool = store.run_summary_store().pool();
    let projection_json: String =
        sqlx::query_scalar("SELECT projection_json FROM petri_projection WHERE run_id = ?")
            .bind(run.to_string())
            .fetch_one(&pool)
            .await
            .expect("seeded projection row");
    let mut projection: fabro_types::RunProjection =
        serde_json::from_str(&projection_json).expect("projection json");
    let stage =
        projection.stage_entry("planner", 1, std::num::NonZeroU32::new(1).expect("nonzero"));
    stage.observations.push(fabro_types::StageObservation {
        seq:      1,
        category: fabro_types::ObservationCategory::Painpoint,
        text:     "positioned".to_string(),
    });
    let patched_json = serde_json::to_string(&projection).expect("patched projection json");
    sqlx::query("UPDATE petri_projection SET projection_json = ? WHERE run_id = ?")
        .bind(patched_json)
        .bind(run.to_string())
        .execute(&pool)
        .await
        .expect("projection patch");

    let token = state.test_issue_worker_token_with_run_tools(&run);
    let request = Request::builder()
        .method(Method::GET)
        .uri(api("/observations"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .expect("feed request builds");
    let response = app.oneshot(request).await.expect("request runs");
    let body = response_json(response, StatusCode::OK, "observations feed").await;
    let feed = body["observations"].as_array().expect("feed array");
    let positioned = feed
        .iter()
        .find(|item| item["text"].as_str() == Some("positioned painpoint"))
        .unwrap_or_else(|| panic!("the positioned record lists: {body}"));
    assert_eq!(
        positioned["stage"].as_str(),
        Some("planner@1"),
        "the positioned record carries its recording stage: {body}"
    );
    let positionless = feed
        .iter()
        .find(|item| item["text"].as_str() == Some("positionless note"))
        .unwrap_or_else(|| panic!("the positionless record lists: {body}"));
    assert!(
        positionless["stage"].is_null(),
        "the positionless record stays un-attributed: {body}"
    );
}

/// The read-time archive rule (work#1372, Option B): the operator
/// archive IS a review decision — a run with `lifecycle.archived_at`
/// set has EVERY observation record derive the terminal `archived`
/// state at read time. The untriaged filter (the triager sweep's
/// worklist) never matches an archived run's records — page or total
/// (the convergence metric counts no zombie) — the `archived` filter
/// selects them, and a filing made BEFORE the archive stays visible
/// beside the terminal state. The materialized column keeps its
/// pre-archive state: a derivation, never a migration.
#[tokio::test]
async fn archived_runs_derive_a_terminal_triage_state_at_read_time() {
    let (app, state, store) = orchestration_app();
    let live = RunId::new();
    let dead = RunId::new();
    seed_run(
        &store,
        live,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    seed_run(
        &store,
        dead,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    let records = store.run_summary_store().platform_records();
    for (run, text) in [
        (live, "live run's painpoint"),
        (dead, "archived run's painpoint"),
    ] {
        records
            .append(
                &run,
                &fabro_store::platform_records::PlatformRecord::ObservationRecorded(
                    fabro_store::platform_records::ObservationRecordedRecord {
                        category:  fabro_types::ObservationCategory::Painpoint,
                        text:      text.to_owned(),
                        execution: 1,
                        firing:    1,
                    },
                ),
                None,
            )
            .await
            .expect("observation seed");
    }
    // The filing precedes the archive: the link door materializes
    // `filed` against the open item, and the operator archives the run
    // afterwards.
    seed_work_project(&state).await;
    link_record(&state, "denkhaus/work#9", &dead, 1).await;
    assert_eq!(
        materialized_triage(&store, &dead, 1).await.as_deref(),
        Some("filed"),
        "the pre-archive filing materializes filed"
    );
    sqlx::query("UPDATE runs SET archived_at_ms = ? WHERE id = ?")
        .bind(2)
        .bind(dead.to_string())
        .execute(&store.run_summary_store().pool())
        .await
        .expect("the run archives");
    assert_eq!(
        materialized_triage(&store, &dead, 1).await.as_deref(),
        Some("filed"),
        "the archive rewrites nothing — a read-time derivation, never a migration"
    );

    let token = state.test_issue_worker_token_with_run_tools(&live);
    // The sweep's worklist: the untriaged filter offers the live run's
    // record alone — page AND total (the archived run's untriaged rows
    // never enter it).
    let request = Request::builder()
        .method(Method::GET)
        .uri(api("/observations?triage=untriaged"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .expect("feed request builds");
    let response = app.clone().oneshot(request).await.expect("request runs");
    let body = response_json(response, StatusCode::OK, "untriaged feed").await;
    let feed = body["observations"].as_array().expect("feed array");
    assert_eq!(
        body["total"].as_i64(),
        Some(1),
        "the total counts no zombie: {body}"
    );
    assert!(
        feed.iter()
            .any(|item| item["text"].as_str() == Some("live run's painpoint")),
        "the live record is in the untriaged feed: {body}"
    );
    assert!(
        !feed
            .iter()
            .any(|item| item["text"].as_str() == Some("archived run's painpoint")),
        "the archived run's record never enters the sweep: {body}"
    );

    // The archived filter selects the dead run's records, and the
    // pre-archive filing stays VISIBLE beside the terminal state.
    let request = Request::builder()
        .method(Method::GET)
        .uri(api("/observations?triage=archived"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .expect("feed request builds");
    let response = app.clone().oneshot(request).await.expect("request runs");
    let body = response_json(response, StatusCode::OK, "archived feed").await;
    let feed = body["observations"].as_array().expect("feed array");
    assert_eq!(
        body["total"].as_i64(),
        Some(1),
        "the archived feed counts one: {body}"
    );
    assert_eq!(feed.len(), 1, "the archived page serves one: {body}");
    assert_eq!(
        feed[0]["state"].as_str(),
        Some("archived"),
        "the archived record derives the terminal state: {body}"
    );
    let links: Vec<&str> = feed[0]["linked_work_items"]
        .as_array()
        .expect("linked items")
        .iter()
        .filter_map(|link| link["item_key"].as_str())
        .collect();
    assert_eq!(
        links,
        vec!["denkhaus/work#9"],
        "the filing written before the archive stays visible: {body}"
    );

    // The unfiltered feed keeps the record with the terminal state —
    // evidence stays readable.
    let request = Request::builder()
        .method(Method::GET)
        .uri(api("/observations"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .expect("feed request builds");
    let response = app.clone().oneshot(request).await.expect("request runs");
    let body = response_json(response, StatusCode::OK, "unfiltered feed").await;
    let feed = body["observations"].as_array().expect("feed array");
    assert_eq!(feed.len(), 2, "both records stay readable: {body}");
    assert!(
        feed.iter().any(
            |item| item["text"].as_str() == Some("archived run's painpoint")
                && item["state"].as_str() == Some("archived")
        ),
        "the unfiltered feed colors the archived record terminal: {body}"
    );
    assert!(
        feed.iter()
            .any(|item| item["text"].as_str() == Some("live run's painpoint")
                && item["state"].as_str() == Some("untriaged")),
        "the live record keeps its derivation: {body}"
    );
}

/// A note reads its birth state on the wire (work#2000): a note-category
/// record with no link and no decision is served as `state: "none"`,
/// while a painpoint in the same fixture is served as `untriaged` — the
/// contrast is the pin. The `none` filter selects the note and the
/// `untriaged` sweep's worklist never carries it: a note cannot be
/// triaged, so nothing is owed and nothing blocks a deletion.
#[tokio::test]
async fn a_note_record_is_served_at_its_birth_state_none() {
    let (app, state, store) = orchestration_app();
    let recording = RunId::new();
    seed_run(
        &store,
        recording,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    let records = store.run_summary_store().platform_records();
    for (category, text) in [
        (fabro_types::ObservationCategory::Note, "a plain note"),
        (
            fabro_types::ObservationCategory::Painpoint,
            "a plain painpoint",
        ),
    ] {
        records
            .append(
                &recording,
                &fabro_store::platform_records::PlatformRecord::ObservationRecorded(
                    fabro_store::platform_records::ObservationRecordedRecord {
                        category,
                        text: text.to_owned(),
                        execution: 1,
                        firing: 1,
                    },
                ),
                None,
            )
            .await
            .expect("observation seed");
    }
    let state_of = |page: &Value, text: &str| {
        page["observations"]
            .as_array()
            .expect("feed array")
            .iter()
            .find(|item| item["text"].as_str() == Some(text))
            .map_or_else(
                || panic!("{text:?} is served: {page}"),
                |item| item["state"].as_str().expect("wire state").to_owned(),
            )
    };

    let token = state.test_issue_worker_token_with_run_tools(&recording);
    let unfiltered = triage_feed_page(&app, &token, "").await;
    assert_eq!(state_of(&unfiltered, "a plain note"), "none");
    assert_eq!(state_of(&unfiltered, "a plain painpoint"), "untriaged");
    assert_eq!(
        materialized_triage(&store, &recording, 1).await.as_deref(),
        Some("none"),
        "the append door materialized the note's birth state"
    );

    let none = triage_feed_page(&app, &token, "triage=none").await;
    assert_eq!(none["total"].as_i64(), Some(1), "the none page: {none}");
    assert_eq!(state_of(&none, "a plain note"), "none");

    let untriaged = triage_feed_page(&app, &token, "triage=untriaged").await;
    assert_eq!(
        untriaged["total"].as_i64(),
        Some(1),
        "the untriaged worklist carries the painpoint alone: {untriaged}"
    );
    assert_eq!(state_of(&untriaged, "a plain painpoint"), "untriaged");
    assert!(
        untriaged["observations"]
            .as_array()
            .expect("feed array")
            .iter()
            .all(|item| item["text"].as_str() != Some("a plain note")),
        "a note never enters the untriaged worklist: {untriaged}"
    );
}

/// Link one record to a work item through the user surface (the
/// seeding route the other feed tests use).
async fn link_record(
    state: &Arc<fabro_server::server::AppState>,
    item_key: &str,
    run: &RunId,
    seq: u64,
) {
    let app = fabro_server::test_support::build_test_router(Arc::clone(state));
    let request = Request::builder()
        .method(Method::POST)
        .uri(api("/projects/fabro/work-items/link"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "itemKey": item_key,
                "runId": run.to_string(),
                "seq": seq,
            }))
            .expect("link body serializes"),
        ))
        .expect("link request builds");
    let response = app.oneshot(request).await.expect("link runs");
    assert_eq!(response.status(), StatusCode::OK, "link seeds");
}

/// The batching pin (denkhaus/work#1362): a feed request resolves each
/// DISTINCT linked item exactly once — one tracker round-trip per item,
/// not one per record per link. Three records linking the same item
/// page (triage-filtered) and read (unfiltered) through ONE resolution
/// each; the per-record N+1 that made triage-filtered pages take ~66s
/// and burned the GitHub API budget would answer three per request. The
/// counter reads the FEED's delta: the link writes above each resolved
/// the item once at write time (the door's materialization, work#1385).
#[tokio::test]
async fn the_global_observations_feed_resolves_each_distinct_item_once_per_request() {
    let (app, state, store, get_calls) = orchestration_app_counting();
    let run = RunId::new();
    seed_run(
        &store,
        run,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    let records = store.run_summary_store().platform_records();
    for text in [
        "linked painpoint one",
        "linked painpoint two",
        "linked painpoint three",
    ] {
        records
            .append(
                &run,
                &fabro_store::platform_records::PlatformRecord::ObservationRecorded(
                    fabro_store::platform_records::ObservationRecordedRecord {
                        category:  fabro_types::ObservationCategory::Painpoint,
                        text:      text.to_owned(),
                        execution: 1,
                        firing:    1,
                    },
                ),
                None,
            )
            .await
            .expect("observation seed");
    }
    seed_work_project(&state).await;
    for seq in 1..=3u64 {
        link_record(&state, "denkhaus/work#9", &run, seq).await;
    }

    let resolved_before_feed = get_calls.load(std::sync::atomic::Ordering::SeqCst);
    let token = state.test_issue_worker_token_with_run_tools(&run);
    let request = Request::builder()
        .method(Method::GET)
        .uri(api("/observations?triage=filed"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .expect("feed request builds");
    let response = app.clone().oneshot(request).await.expect("request runs");
    let body = response_json(response, StatusCode::OK, "observations feed").await;
    assert_eq!(
        body["total"].as_i64(),
        Some(3),
        "every linked record matches the filed filter: {body}"
    );
    assert_eq!(
        get_calls.load(std::sync::atomic::Ordering::SeqCst) - resolved_before_feed,
        1,
        "the triage page resolves the ONE distinct item exactly once, not once per record"
    );

    // The unfiltered page shares the same per-request batching: one more
    // resolution for the same item, not three.
    let resolved_before_unfiltered = get_calls.load(std::sync::atomic::Ordering::SeqCst);
    let request = Request::builder()
        .method(Method::GET)
        .uri(api("/observations"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .expect("feed request builds");
    let response = app.oneshot(request).await.expect("request runs");
    assert_eq!(response.status(), StatusCode::OK, "unfiltered feed answers");
    assert_eq!(
        get_calls.load(std::sync::atomic::Ordering::SeqCst) - resolved_before_unfiltered,
        1,
        "the unfiltered page adds exactly one more resolution for the same item"
    );
}

/// The merged pin (denkhaus/work#1298): a linked item whose closure rode
/// a merged PR colors `merged`, distinct from a plain close. The fake
/// tracker answers "closed" for denkhaus/work#10 — the merged signal is
/// the claim ledger's, not the tracker's: the item's latest landed
/// claim carries the pull-request URL (the ADR-0040 happy path — the
/// PR merged, then the closing pass closed the item). The claim drives
/// grant → active → await_merge → land through the store over the test
/// app's shared pool (the same seam test_support seeds projects
/// through).
#[tokio::test]
async fn the_feed_colors_a_closed_item_merged_when_its_landed_claim_carries_the_pr_url() {
    let (app, state, store, _get_calls) = orchestration_app_counting();
    let run = RunId::new();
    seed_run(
        &store,
        run,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    let records = store.run_summary_store().platform_records();
    records
        .append(
            &run,
            &fabro_store::platform_records::PlatformRecord::ObservationRecorded(
                fabro_store::platform_records::ObservationRecordedRecord {
                    category:  fabro_types::ObservationCategory::Painpoint,
                    text:      "linked painpoint that landed".to_owned(),
                    execution: 1,
                    firing:    1,
                },
            ),
            None,
        )
        .await
        .expect("observation seed");
    seed_work_project(&state).await;
    link_record(&state, "denkhaus/work#10", &run, 1).await;

    let work_store =
        fabro_work::WorkStore::new(fabro_server::test_support::test_app_db_pool(&state));
    let claim = match work_store
        .grant(&fabro_work::GrantRequest {
            project_id: "fabro".to_owned(),
            item_key:   "denkhaus/work#10".to_owned(),
            run_id:     run,
            lane:       "loop".to_owned(),
        })
        .await
        .expect("claim granted")
    {
        fabro_work::GrantOutcome::Granted(claim) => claim,
        other => panic!("the seeded grant must create the claim, got: {other:?}"),
    };
    work_store
        .activate(&claim.claim_id)
        .await
        .expect("claim active");
    let pr_url = "https://github.com/denkhaus/fabro/pull/42";
    work_store
        .await_merge(&claim.claim_id, pr_url)
        .await
        .expect("claim awaiting merge");
    work_store
        .land(&claim.claim_id, Some(pr_url))
        .await
        .expect("claim landed");

    let token = state.test_issue_worker_token_with_run_tools(&run);
    let request = Request::builder()
        .method(Method::GET)
        .uri(api("/observations"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .expect("feed request builds");
    let response = app.oneshot(request).await.expect("request runs");
    let body = response_json(response, StatusCode::OK, "observations feed").await;
    assert_eq!(
        body["observations"][0]["linked_work_items"][0]["item_state"].as_str(),
        Some("merged"),
        "the closure rode a merged PR: the feed colors merged, not closed: {body}"
    );
}

/// The presence-decidable pin (denkhaus/work#1379), re-targeted to the
/// materialized read (work#1385): the untriaged page matches the
/// MATERIALIZED column and derives each returned row from link presence
/// and the decision row alone — a record WITH link rows can never derive
/// untriaged (`derive_triage`), and the SQL filter never offers it to
/// the page, so the read must pay NO tracker resolution. The production
/// walk used to resolve every distinct linked item before the filter
/// rejected the record, which kept every triage-filtered read past the
/// triager sweep's 30-second client budget even after the work#1363
/// batching fix (measured 2026-11-16 on fork.39: untriaged 32.6s,
/// unfiltered 0.13s). The `get` counter reads the FEED's delta — the
/// link write above resolved its item once at write time — and it is
/// the direct witness: zero calls, or the waste came back.
#[tokio::test]
async fn the_untriaged_read_resolves_no_tracker_state() {
    let (app, state, store, get_calls) = orchestration_app_counting();
    let run = RunId::new();
    seed_run(
        &store,
        run,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    let records = store.run_summary_store().platform_records();
    for text in ["unlinked painpoint", "linked painpoint"] {
        records
            .append(
                &run,
                &fabro_store::platform_records::PlatformRecord::ObservationRecorded(
                    fabro_store::platform_records::ObservationRecordedRecord {
                        category:  fabro_types::ObservationCategory::Painpoint,
                        text:      text.to_owned(),
                        execution: 1,
                        firing:    1,
                    },
                ),
                None,
            )
            .await
            .expect("observation seed");
    }
    seed_work_project(&state).await;
    link_record(&state, "denkhaus/work#9", &run, 2).await;

    let resolved_before_feed = get_calls.load(std::sync::atomic::Ordering::SeqCst);
    let token = state.test_issue_worker_token_with_run_tools(&run);
    let request = Request::builder()
        .method(Method::GET)
        .uri(api(
            "/observations?category=painpoint&triage=untriaged&sort=recorded",
        ))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .expect("feed request builds");
    let response = app.clone().oneshot(request).await.expect("request runs");
    let body = response_json(response, StatusCode::OK, "observations feed").await;
    assert_eq!(
        body["total"].as_i64(),
        Some(1),
        "only the linkless record derives untriaged: {body}"
    );
    let feed = body["observations"].as_array().expect("feed array");
    assert!(
        feed.iter()
            .any(|item| item["text"].as_str() == Some("unlinked painpoint")),
        "the unlinked record is in the untriaged feed: {body}"
    );
    assert!(
        !feed
            .iter()
            .any(|item| item["text"].as_str() == Some("linked painpoint")),
        "the linked record never derives untriaged: {body}"
    );
    assert_eq!(
        get_calls.load(std::sync::atomic::Ordering::SeqCst) - resolved_before_feed,
        0,
        "the untriaged read decides by link presence alone — no tracker resolution (work#1379)"
    );
}

/// The third category's feed door (work#1775): a deferred record is
/// filterable through `category=deferred`, and an unknown category
/// still 400s — with the enumeration naming all three categories.
#[tokio::test]
async fn the_feed_filters_the_deferred_category_and_refuses_unknown_ones() {
    let (app, state, store, _get_calls) = orchestration_app_counting();
    let run = RunId::new();
    seed_run(
        &store,
        run,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    let records = store.run_summary_store().platform_records();
    for (category, text) in [
        (
            fabro_types::ObservationCategory::Deferred,
            "a postponed follow-up",
        ),
        (
            fabro_types::ObservationCategory::Note,
            "nothing durable to record",
        ),
    ] {
        records
            .append(
                &run,
                &fabro_store::platform_records::PlatformRecord::ObservationRecorded(
                    fabro_store::platform_records::ObservationRecordedRecord {
                        category,
                        text: text.to_owned(),
                        execution: 1,
                        firing: 1,
                    },
                ),
                None,
            )
            .await
            .expect("observation seed");
    }
    let token = state.test_issue_worker_token_with_run_tools(&run);

    let request = Request::builder()
        .method(Method::GET)
        .uri(api("/observations?category=deferred"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .expect("deferred feed request builds");
    let response = app.clone().oneshot(request).await.expect("request runs");
    let body = response_json(response, StatusCode::OK, "deferred feed").await;
    assert_eq!(
        body["total"].as_i64(),
        Some(1),
        "exactly the deferred record matches: {body}"
    );
    assert_eq!(
        body["observations"][0]["category"].as_str(),
        Some("deferred"),
        "the deferred category rides the feed row: {body}"
    );

    let request = Request::builder()
        .method(Method::GET)
        .uri(api("/observations?category=postponed"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .expect("unknown-category request builds");
    let response = app.oneshot(request).await.expect("request runs");
    assert_eq!(
        response.status(),
        StatusCode::BAD_REQUEST,
        "an unknown category never silently matches"
    );
    let body = response_json(response, StatusCode::BAD_REQUEST, "unknown category").await;
    let message = body["errors"][0]["detail"].as_str().unwrap_or_default();
    assert!(
        message.contains("painpoint | note | deferred"),
        "the 400 names all three categories (work#1775): {message}"
    );
}

/// The triage filter's wire vocabulary is the enum's own (work#1622):
/// an unknown state 400s naming every `ObservationState` variant — the
/// list derived from strum `VariantNames`, never a hand-typed prose
/// string — and a known state parses through the derived `EnumString`.
#[tokio::test]
async fn the_feed_refuses_unknown_triage_states() {
    let (app, state, store, _get_calls) = orchestration_app_counting();
    let run = RunId::new();
    seed_run(
        &store,
        run,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    let token = state.test_issue_worker_token_with_run_tools(&run);

    let request = Request::builder()
        .method(Method::GET)
        .uri(api("/observations?triage=parked"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .expect("unknown-state request builds");
    let response = app.clone().oneshot(request).await.expect("request runs");
    assert_eq!(
        response.status(),
        StatusCode::BAD_REQUEST,
        "an unknown triage state never silently matches"
    );
    let body = response_json(response, StatusCode::BAD_REQUEST, "unknown state").await;
    let message = body["errors"][0]["detail"].as_str().unwrap_or_default();
    assert!(
        message.contains(
            "none | untriaged | filed | in_progress | closed | reviewed | filing_blocked | \
             archived"
        ),
        "the 400 names every ObservationState variant (work#1622): {message}"
    );

    let request = Request::builder()
        .method(Method::GET)
        .uri(api("/observations?triage=filing_blocked"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .expect("known-state request builds");
    let response = app.oneshot(request).await.expect("request runs");
    let body = response_json(response, StatusCode::OK, "known state parses").await;
    assert_eq!(
        body["total"].as_i64(),
        Some(0),
        "the known state parses through the derived EnumString: {body}"
    );
}

/// Seed the work project through the user surface (the run_channel
/// precedent): the claims the decoration test grants need it.
async fn seed_work_project(state: &Arc<fabro_server::server::AppState>) {
    let app = fabro_server::test_support::build_test_router(Arc::clone(state));
    let request = Request::builder()
        .method(Method::PUT)
        .uri(api("/projects/fabro"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "displayName": "Fabro",
                "trackerProvider": "github",
                "trackerRepo": "denkhaus/work",
                "targetRepo": "denkhaus/fabro",
                "projectLabel": "project:fabro",
                "laneLabels": {"loop": "lane:loop"},
                "claimLabelPrefix": "fabro:run:",
                "claimCommentEnabled": false
            }))
            .expect("project fixture serializes"),
        ))
        .expect("project request builds");
    let response = app.oneshot(request).await.expect("project upsert runs");
    response_json(response, StatusCode::OK, "PUT /projects/fabro (user seed)").await;
}

/// Grant one claim for `run` on `item` through the user surface and
/// return the claim id (the run_channel precedent).
async fn seed_claim(
    state: &Arc<fabro_server::server::AppState>,
    run: &RunId,
    item: &str,
) -> String {
    let app = fabro_server::test_support::build_test_router(Arc::clone(state));
    let payload = json!({"itemKey": item, "runId": run.to_string(), "lane": "loop"});
    let request = Request::builder()
        .method(Method::POST)
        .uri(api("/projects/fabro/claims"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_vec(&payload).expect("claim fixture serializes"),
        ))
        .expect("claim request builds");
    let response = app.oneshot(request).await.expect("claim seed runs");
    let body = response_json(response, StatusCode::OK, "POST /projects/fabro/claims").await;
    body["claim"]["claimId"]
        .as_str()
        .expect("the seeded claim id")
        .to_string()
}

/// The part-2 queue semantics over HTTP (ADR-0039 stage D part 2):
/// entries carry the work item of the run's latest claim, a PARKED
/// latest verdict keeps the run queued with the escalation visible in
/// the entry's verdict, and the workflow filter narrows the worklist to
/// the named workflow's runs.
#[tokio::test]
async fn the_queue_decorates_work_items_keeps_parked_and_filters_by_workflow() {
    let (app, state, store) = orchestration_app();
    let adjudicator = RunId::new();
    let claimed = RunId::new();
    let parked = RunId::new();
    let smoke = RunId::new();
    seed_run(
        &store,
        adjudicator,
        "adjudicator",
        fabro_server::test_support::test_grants_verdict_writer(),
        true,
    )
    .await;
    seed_run(
        &store,
        claimed,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    seed_run(
        &store,
        parked,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    seed_run(
        &store,
        smoke,
        "smoke",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    seed_work_project(&state).await;
    seed_claim(&state, &claimed, "denkhaus/work#1").await;
    seed_claim(&state, &parked, "denkhaus/work#2").await;
    let token = state.test_issue_worker_token_with_run_tools(&adjudicator);

    // The adjudicator parks one run: an open operator escalation.
    let response = mark_call(
        &app,
        &token,
        &parked,
        json!({"field": "merge", "verdict": "parked"}),
    )
    .await;
    response_json(response, StatusCode::OK, "seed parked verdict").await;

    let read_queue = |query: &str| {
        let request = Request::builder()
            .method(Method::GET)
            .uri(api(&format!("/runs/queue?{query}")))
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .expect("queue request builds");
        let app = app.clone();
        async move {
            let response = app.oneshot(request).await.expect("queue request runs");
            response_json(response, StatusCode::OK, "queue read").await
        }
    };
    let entry_of = |body: &Value, run: &RunId| {
        body["data"]
            .as_array()
            .expect("queue entries")
            .iter()
            .find(|entry| entry["run"]["id"].as_str() == Some(run.to_string().as_str()))
            .cloned()
            .unwrap_or_else(|| panic!("run {run} is not queued: {body}"))
    };

    let queue = read_queue("field=merge").await;
    let claimed_entry = entry_of(&queue, &claimed);
    assert_eq!(
        claimed_entry["work_item"].as_str(),
        Some("denkhaus/work#1"),
        "the entry carries the run's claimed work item: {claimed_entry}"
    );
    assert_eq!(
        claimed_entry["project"].as_str(),
        Some("fabro"),
        "the entry carries the claim's project — queue consumers must not hardcode one \
         (work#1113): {claimed_entry}"
    );
    assert_eq!(
        claimed_entry["verdict"].as_str(),
        Some("pending"),
        "a never-adjudicated run reads pending: {claimed_entry}"
    );
    let parked_entry = entry_of(&queue, &parked);
    assert_eq!(
        parked_entry["verdict"].as_str(),
        Some("parked"),
        "the parked run stays queued with its escalation visible: {parked_entry}"
    );
    assert_eq!(
        parked_entry["merge_verdict"].as_str(),
        Some("parked"),
        "the merge verdict column carries the park (work#1616): {parked_entry}"
    );
    assert_eq!(
        parked_entry["closable_verdict"].as_str(),
        Some("pending"),
        "the closable verdict column reads absence as pending (work#1616): {parked_entry}"
    );
    let smoke_entry = entry_of(&queue, &smoke);
    assert_eq!(
        smoke_entry["work_item"].as_str(),
        None,
        "an unclaimed run decorates with no work item: {smoke_entry}"
    );
    assert_eq!(
        smoke_entry["project"].as_str(),
        None,
        "an unclaimed run decorates with no project: {smoke_entry}"
    );

    // The workflow filter narrows the worklist: smoke stays out.
    let develop_queue = read_queue("field=merge&workflow=develop").await;
    let develop_ids = develop_queue["data"]
        .as_array()
        .expect("queue entries")
        .iter()
        .map(|entry| entry["run"]["id"].as_str().expect("run id").to_string())
        .collect::<Vec<_>>();
    assert!(
        !develop_ids.contains(&smoke.to_string()),
        "the workflow filter keeps other workflows out: {develop_ids:?}"
    );
    assert!(
        develop_ids.contains(&parked.to_string()) && develop_ids.contains(&claimed.to_string()),
        "the develop worklist holds both develop runs: {develop_ids:?}"
    );
}

/// The queue entries carry the claimed item's acceptance fold
/// (denkhaus/work#1555), re-derived per read and never stored: a
/// claimed-but-unadjudicated run reads `waiting_for_merge_verdict`, a
/// merge-enabled claim reads `waiting_for_closable`, and an unclaimed
/// run reads null. Read under `field=closable` so both runs stay on the
/// anti-join (a settled MERGE verdict would drop the enabled run from
/// the merge queue, but its fold reads BOTH fields' verdicts).
#[tokio::test]
async fn the_queue_carries_the_acceptance_fold_of_the_claimed_item() {
    let (app, state, store) = orchestration_app();
    let adjudicator = RunId::new();
    let pending = RunId::new();
    let enabled = RunId::new();
    let unclaimed = RunId::new();
    seed_run(
        &store,
        adjudicator,
        "adjudicator",
        fabro_server::test_support::test_grants_verdict_writer(),
        true,
    )
    .await;
    seed_run(
        &store,
        pending,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    seed_run(
        &store,
        enabled,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    seed_run(
        &store,
        unclaimed,
        "smoke",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    seed_work_project(&state).await;
    let enabled_claim_id = seed_claim(&state, &enabled, "denkhaus/work#2").await;
    seed_claim(&state, &pending, "denkhaus/work#1").await;

    // The enabled claim walks to awaiting_merge (the reconciler's path
    // to that state), and the adjudicator enables its merge.
    let work_store =
        fabro_work::WorkStore::new(fabro_server::test_support::test_app_db_pool(&state));
    work_store
        .activate(&enabled_claim_id)
        .await
        .expect("claim active");
    work_store
        .await_merge(
            &enabled_claim_id,
            "https://github.com/denkhaus/fabro/pull/7",
        )
        .await
        .expect("claim awaiting merge");
    let token = state.test_issue_worker_token_with_run_tools(&adjudicator);
    let response = mark_call(
        &app,
        &token,
        &enabled,
        json!({"field": "merge", "verdict": "enabled"}),
    )
    .await;
    response_json(response, StatusCode::OK, "seed enabled verdict").await;
    // The fixture attaches the pull request its claim awaits (number
    // 7) — the merge-enabled run's own PR. The queue lists merge-enabled
    // runs regardless of stored PR copies now (work#2167 reversed the
    // work#1485 queue-side filter); this attachment is the claim's
    // evidence, not a worklist precondition.
    attach_pull_request(&store, &enabled, 7).await;

    let request = Request::builder()
        .method(Method::GET)
        .uri(api("/runs/queue?field=closable"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .expect("queue request builds");
    let response = app.oneshot(request).await.expect("queue request runs");
    let body = response_json(response, StatusCode::OK, "queue read").await;
    let entry_of = |run: &RunId| {
        body["data"]
            .as_array()
            .expect("queue entries")
            .iter()
            .find(|entry| entry["run"]["id"].as_str() == Some(run.to_string().as_str()))
            .cloned()
            .unwrap_or_else(|| panic!("run {run} is not queued: {body}"))
    };
    let enabled_entry = entry_of(&enabled);
    assert_eq!(
        enabled_entry["acceptance"].as_str(),
        Some("waiting_for_closable"),
        "the merge-enabled awaiting_merge claim waits for the merger: {enabled_entry}"
    );
    // The field-named verdict columns (denkhaus/work#1616): the
    // 2026-11-22 #1615 incident read this exact row's ambiguous
    // verdict=pending as "the merge verdict is unset" — the distinct
    // columns must name both fields so the merger's ownership is
    // readable without knowing which field the query selected.
    assert_eq!(
        enabled_entry["verdict"].as_str(),
        Some("pending"),
        "the queried-field echo still reads the closable verdict: {enabled_entry}"
    );
    assert_eq!(
        enabled_entry["merge_verdict"].as_str(),
        Some("enabled"),
        "the merge verdict column names the settled merge verdict: {enabled_entry}"
    );
    assert_eq!(
        enabled_entry["closable_verdict"].as_str(),
        Some("pending"),
        "the closable verdict column names the unsettled closable verdict: {enabled_entry}"
    );
    let pending_entry = entry_of(&pending);
    assert_eq!(
        pending_entry["acceptance"].as_str(),
        Some("waiting_for_merge_verdict"),
        "the unadjudicated claim waits for the adjudicator: {pending_entry}"
    );
    let unclaimed_entry = entry_of(&unclaimed);
    assert_eq!(
        unclaimed_entry["acceptance"],
        Value::Null,
        "an unclaimed run carries no acceptance fold: {unclaimed_entry}"
    );
}

/// The merge queue's pool re-admission arm (denkhaus/work#2115): a
/// terminal develop run with NO live claim (the pool fold
/// `no_claim_open_item`), an open item, and an OPEN pull request
/// appears in the merge queue DESPITE its settled refusal — the
/// PR-creation race shape (run 01M9EBHM…/PR #921: the fast path
/// refused the run between `pull_request.requested` and
/// `pull_request.created`, the refusal released the claim, and the PR
/// starved outside every door).
///
/// The repair flip is EVIDENCE-BASED legal (operator decision of
/// 2026-12-12, denkhaus/work#2172): `refused -> enabled` on `merge`
/// passes the transition table exactly when the run carries the pool
/// re-admission shape — terminal, unarchived, an OPEN pull request, a
/// released claim, and its item fold reading `no_claim_open_item` (the
/// same inputs `readmits_pool_run` checks for the queue arm). The
/// flipped `enabled` settles the field like any first mark: the
/// re-admission ends, the run reaches the merger's worklist, and a
/// further mark refuses.
#[tokio::test]
async fn the_pool_re_admitted_refused_run_takes_its_repair_flip() {
    let (app, state, store) = orchestration_app();
    let adjudicator = RunId::new();
    let starved = RunId::new();
    let control = RunId::new();
    seed_run(
        &store,
        adjudicator,
        "adjudicator",
        fabro_server::test_support::test_grants_verdict_writer(),
        true,
    )
    .await;
    seed_run(
        &store,
        starved,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    seed_run(
        &store,
        control,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    seed_work_project(&state).await;
    // The starved run's claim: granted, then RELEASED (the run-exit
    // claim release after the refusal — the pool fold's input). The
    // control run keeps its live claim (the plain anti-join shape).
    let starved_claim = seed_claim(&state, &starved, "denkhaus/work#9").await;
    seed_claim(&state, &control, "denkhaus/work#8").await;
    let work_store =
        fabro_work::WorkStore::new(fabro_server::test_support::test_app_db_pool(&state));
    work_store
        .release(
            &starved_claim,
            "merge refused: the adjudicator rejected the run",
        )
        .await
        .expect("the starved run's claim releases");
    // The PR anchor: open, never merged (the race's other half).
    attach_pull_request(&store, &starved, 921).await;

    let token = state.test_issue_worker_token_with_run_tools(&adjudicator);
    // The refusal written in the PR-creation race settles the starved
    // run out of the plain anti-join.
    let response = mark_call(
        &app,
        &token,
        &starved,
        json!({"field": "merge", "verdict": "refused"}),
    )
    .await;
    response_json(response, StatusCode::OK, "seed the race's refusal").await;

    let read_queue = |query: &str| {
        let request = Request::builder()
            .method(Method::GET)
            .uri(api(&format!("/runs/queue?{query}")))
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .expect("queue request builds");
        let app = app.clone();
        async move {
            let response = app.oneshot(request).await.expect("queue request runs");
            response_json(response, StatusCode::OK, "queue read").await
        }
    };
    let entry_of = |body: &Value, run: &RunId| {
        body["data"]
            .as_array()
            .expect("queue entries")
            .iter()
            .find(|entry| entry["run"]["id"].as_str() == Some(run.to_string().as_str()))
            .cloned()
            .unwrap_or_else(|| panic!("run {run} is not queued: {body}"))
    };

    // The pool re-admission: the starved run queues despite the settled
    // refusal, decorated with the pool fold and the item it carried.
    let merge_queue = read_queue("field=merge&workflow=develop").await;
    let starved_entry = entry_of(&merge_queue, &starved);
    assert_eq!(
        starved_entry["acceptance"].as_str(),
        Some("no_claim_open_item"),
        "the pool run carries the pool fold: {starved_entry}"
    );
    assert_eq!(
        starved_entry["work_item"].as_str(),
        Some("denkhaus/work#9"),
        "the released claim still names the run's item: {starved_entry}"
    );
    assert_eq!(
        starved_entry["verdict"].as_str(),
        Some("refused"),
        "the race's refusal stays visible on the re-admitted entry: {starved_entry}"
    );
    // The control run (live claim, no verdict) queues through the plain
    // anti-join beside it.
    assert!(
        merge_queue["data"]
            .as_array()
            .expect("queue entries")
            .iter()
            .any(|entry| entry["run"]["id"].as_str() == Some(control.to_string().as_str())),
        "the ordinary pending run stays queued: {merge_queue}"
    );

    // The repair flip: the adjudicator marks the re-admitted run
    // against the PR it now carries — the evidence shape makes
    // refused -> enabled the one legal settled write (operator decision
    // of 2026-12-12, denkhaus/work#2172).
    let response = mark_call(
        &app,
        &token,
        &starved,
        json!({"field": "merge", "verdict": "enabled"}),
    )
    .await;
    response_json(response, StatusCode::OK, "the repair flip lands").await;

    // The merger's worklist (closable anti-join restricted to
    // merge=enabled) now holds the starved run — the PR the merger
    // merges.
    let merger_queue = read_queue("field=closable&requires=merge=enabled").await;
    let merger_ids = merger_queue["data"]
        .as_array()
        .expect("queue entries")
        .iter()
        .map(|entry| entry["run"]["id"].as_str().expect("run id").to_string())
        .collect::<Vec<_>>();
    assert!(
        merger_ids.contains(&starved.to_string()),
        "the enabled pool run reaches the merger's worklist: {merger_ids:?}"
    );

    // The enabled verdict ends the re-admission (the merger owns the
    // run now — no re-mark churn on every lap).
    let after = read_queue("field=merge&workflow=develop").await;
    let after_ids = after["data"]
        .as_array()
        .expect("queue entries")
        .iter()
        .map(|entry| entry["run"]["id"].as_str().expect("run id").to_string())
        .collect::<Vec<_>>();
    assert!(
        !after_ids.contains(&starved.to_string()),
        "the enabled verdict leaves the merge queue to the merger: {after_ids:?}"
    );

    // The flipped enabled settled the field like any first mark: the
    // next write refuses — the exception is one write, not a license.
    let response = mark_call(
        &app,
        &token,
        &starved,
        json!({"field": "merge", "verdict": "refused"}),
    )
    .await;
    let body = response_json(
        response,
        StatusCode::CONFLICT,
        "the second mark after the repair flip refuses",
    )
    .await;
    assert_eq!(
        body["errors"][0]["code"].as_str(),
        Some("verdict_settled"),
        "the flipped enabled is settled against further writes: {body}"
    );
}

/// The repair flip's negative shapes (denkhaus/work#2172, operator
/// decision of 2026-12-12): `refused -> enabled` is legal ONLY under
/// the pool re-admission evidence shape, so a refused run outside the
/// shape answers 409 `verdict_settled` — no open pull request (the PR
/// anchor is gone), an item whose chain holds LANDED work (the fold is
/// `closable_landed`, not `no_claim_open_item`), and a run whose claim
/// still HOLDS the item (the reconciler's refused arm owns that
/// release, never a repair flip).
#[tokio::test]
async fn a_refused_run_outside_the_pool_shape_refuses_the_repair_flip() {
    let (app, state, store) = orchestration_app();
    let adjudicator = RunId::new();
    let pr_less = RunId::new();
    let landed_item = RunId::new();
    let lander = RunId::new();
    let live_claim = RunId::new();
    seed_run(
        &store,
        adjudicator,
        "adjudicator",
        fabro_server::test_support::test_grants_verdict_writer(),
        true,
    )
    .await;
    for run in [&pr_less, &landed_item, &lander, &live_claim] {
        seed_run(
            &store,
            *run,
            "develop",
            fabro_types::settings::run::RunGrantsSettings::default(),
            true,
        )
        .await;
    }
    seed_work_project(&state).await;
    let work_store =
        fabro_work::WorkStore::new(fabro_server::test_support::test_app_db_pool(&state));

    // The landed fold: the target claimed the item, released, and an
    // earlier lap's claim LANDED — the item's chain holds work, so the
    // fold is not the pool's.
    let landed_target_claim = seed_claim(&state, &landed_item, "denkhaus/work#11").await;
    work_store
        .release(&landed_target_claim, "merge refused: superseded")
        .await
        .expect("the target's claim releases");
    let landed_claim = seed_claim(&state, &lander, "denkhaus/work#11").await;
    work_store
        .activate(&landed_claim)
        .await
        .expect("the lander's claim activates");
    work_store
        .land(
            &landed_claim,
            Some("https://github.com/denkhaus/fabro/pull/12"),
        )
        .await
        .expect("the item's work lands");

    // The live claim: still granted on its item — the plain anti-join
    // owns this run, never the pool arm.
    seed_claim(&state, &live_claim, "denkhaus/work#12").await;

    let token = state.test_issue_worker_token_with_run_tools(&adjudicator);
    // Each shape takes its FIRST mark (refused) — the race's refusal is
    // a first write and stays legal whatever the shape.
    for target in [&pr_less, &landed_item, &live_claim] {
        let response = mark_call(
            &app,
            &token,
            target,
            json!({"field": "merge", "verdict": "refused"}),
        )
        .await;
        response_json(response, StatusCode::OK, "the first mark settles").await;
    }

    // The flips refuse: none of the three runs carries the pool
    // evidence shape (no open PR / landed item fold / holding claim).
    for (target, why) in [
        (&pr_less, "no open pull request"),
        (&landed_item, "the item fold holds landed work"),
        (&live_claim, "the claim still holds the item"),
    ] {
        let response = mark_call(
            &app,
            &token,
            target,
            json!({"field": "merge", "verdict": "enabled"}),
        )
        .await;
        let body = response_json(
            response,
            StatusCode::CONFLICT,
            &format!("the repair flip refuses: {why}"),
        )
        .await;
        assert_eq!(
            body["errors"][0]["code"].as_str(),
            Some("verdict_settled"),
            "outside the pool shape the flip is an ordinary settled write ({why}): {body}"
        );
    }
}

/// The manage door (ADR-0044): the triage decision's keyed home. A
/// develop worker is refused (the allowlist keys on the triager
/// workflow), the triager worker and user principals write `no_filing`
/// (the record derives `reviewed`, never `untriaged`), `link_existing`
/// writes the link row beside the decision (dedupe at the link), a
/// decision without the item half refuses, and a nonexistent record
/// answers 404 — the door keys on the record's append-only identity.
#[tokio::test]
async fn the_manage_door_decides_reviews_and_links_existing() {
    let (app, state, store) = orchestration_app();
    let recording = RunId::new();
    let triager = RunId::new();
    let develop = RunId::new();
    seed_run(
        &store,
        recording,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    seed_run(
        &store,
        triager,
        "triager",
        fabro_server::test_support::test_grants_triage_writer(),
        true,
    )
    .await;
    seed_run(
        &store,
        develop,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    let records = store.run_summary_store().platform_records();
    for text in ["decided painpoint", "linked painpoint"] {
        records
            .append(
                &recording,
                &fabro_store::platform_records::PlatformRecord::ObservationRecorded(
                    fabro_store::platform_records::ObservationRecordedRecord {
                        category:  fabro_types::ObservationCategory::Painpoint,
                        text:      text.to_owned(),
                        execution: 1,
                        firing:    1,
                    },
                ),
                None,
            )
            .await
            .expect("observation seed");
    }
    seed_work_project(&state).await;
    let decided_seq = 1u64;
    let linked_seq = 2u64;

    // A develop worker is NOT the triager: the allowlist refuses it.
    let develop_token = state.test_issue_worker_token_with_run_tools(&develop);
    let request = Request::builder()
        .method(Method::POST)
        .uri(api("/observations/manage"))
        .header(header::AUTHORIZATION, format!("Bearer {develop_token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "runId": recording.to_string(),
                "seq": decided_seq,
                "action": "no_filing",
                "reason": "not the triager's to write",
            }))
            .expect("refused body serializes"),
        ))
        .expect("refused request builds");
    let response = app.clone().oneshot(request).await.expect("request runs");
    let body = response_json(response, StatusCode::FORBIDDEN, "develop worker refused").await;
    assert_eq!(body["errors"][0]["code"], "triage_manage_not_allowed");

    // The triager worker records no_filing: the record derives reviewed.
    let triager_token = state.test_issue_worker_token_with_run_tools(&triager);
    let request = Request::builder()
        .method(Method::POST)
        .uri(api("/observations/manage"))
        .header(header::AUTHORIZATION, format!("Bearer {triager_token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "runId": recording.to_string(),
                "seq": decided_seq,
                "action": "no_filing",
                "reason": "one-off already explained in the run's journal",
            }))
            .expect("decision body serializes"),
        ))
        .expect("decision request builds");
    let response = app.clone().oneshot(request).await.expect("request runs");
    let body = response_json(response, StatusCode::OK, "triager decides").await;
    assert_eq!(body["action"], "no_filing");
    assert_eq!(body["byRun"], triager.to_string());
    assert_eq!(body["itemKey"], Value::Null);

    // link_existing without the item half refuses at the boundary.
    let request = Request::builder()
        .method(Method::POST)
        .uri(api("/observations/manage"))
        .header(header::AUTHORIZATION, format!("Bearer {triager_token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "runId": recording.to_string(),
                "seq": linked_seq,
                "action": "link_existing",
                "reason": "item half missing",
            }))
            .expect("half body serializes"),
        ))
        .expect("half request builds");
    let response = app.clone().oneshot(request).await.expect("request runs");
    response_json(
        response,
        StatusCode::BAD_REQUEST,
        "link_existing needs the item half",
    )
    .await;

    // link_existing writes the link beside the decision (the fake
    // tracker knows denkhaus/work#9 as OPEN — the record derives filed).
    let request = Request::builder()
        .method(Method::POST)
        .uri(api("/observations/manage"))
        .header(header::AUTHORIZATION, format!("Bearer {triager_token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "runId": recording.to_string(),
                "seq": linked_seq,
                "action": "link_existing",
                "reason": "denkhaus/work#9 carries this finding",
                "projectId": "fabro",
                "itemKey": "denkhaus/work#9",
            }))
            .expect("link body serializes"),
        ))
        .expect("link request builds");
    let response = app.clone().oneshot(request).await.expect("request runs");
    let body = response_json(response, StatusCode::OK, "triager links existing").await;
    assert_eq!(body["itemKey"], "denkhaus/work#9");

    // work#2121: a re-issued link_existing on the same pair answers the
    // idempotent `already_linked` echo, and that echo carries the
    // decisive marker — the record is already disposed, the response
    // says so verbatim (the prompt quotes the marker as the terminal
    // success signal; a bare "(already_linked)" suffix taught nothing
    // and the judgment pass re-decided the record six times).
    let request = Request::builder()
        .method(Method::POST)
        .uri(api("/observations/manage"))
        .header(header::AUTHORIZATION, format!("Bearer {triager_token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "runId": recording.to_string(),
                "seq": linked_seq,
                "action": "link_existing",
                "reason": "denkhaus/work#9 carries this finding",
                "projectId": "fabro",
                "itemKey": "denkhaus/work#9",
            }))
            .expect("re-link body serializes"),
        ))
        .expect("re-link request builds");
    let response = app.clone().oneshot(request).await.expect("re-link runs");
    let body = response_json(response, StatusCode::OK, "idempotent re-link answers").await;
    let reason = body["reason"].as_str().expect("reason is a string");
    assert_eq!(
        body["action"], "link_existing",
        "the re-issue stays a link_existing decision — verdicts identical"
    );
    assert!(
        reason.contains(
            "already_linked — idempotent success: the record is already disposed, \
             never re-issue this link"
        ),
        "the echo names the decisive marker verbatim, got: {reason:?}"
    );
    assert!(
        reason.starts_with("denkhaus/work#9 carries this finding ("),
        "the stored rationale rides beside the outcome note, got: {reason:?}"
    );

    // A decision for a nonexistent record answers 404 — the door keys
    // on the record's append-only identity.
    let request = Request::builder()
        .method(Method::POST)
        .uri(api("/observations/manage"))
        .header(header::AUTHORIZATION, format!("Bearer {triager_token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "runId": recording.to_string(),
                "seq": 99,
                "action": "no_filing",
                "reason": "no such record",
            }))
            .expect("missing body serializes"),
        ))
        .expect("missing request builds");
    let response = app.clone().oneshot(request).await.expect("request runs");
    let body = response_json(response, StatusCode::NOT_FOUND, "missing record").await;
    assert_eq!(body["errors"][0]["code"], "observation_not_found");

    // The feed derives the dispositions: seq 1 reviewed, seq 2 filed —
    // and nothing untriaged remains on the recording run.
    let reviewed =
        triage_feed_page(&app, &triager_token, "triage=reviewed&category=painpoint").await;
    assert_eq!(
        reviewed["total"], 1,
        "the decided record reads reviewed: {reviewed}"
    );
    assert_eq!(reviewed["observations"][0]["text"], "decided painpoint");
    let filed = triage_feed_page(&app, &triager_token, "triage=filed&category=painpoint").await;
    assert_eq!(filed["total"], 1, "the linked record reads filed: {filed}");
    let untriaged =
        triage_feed_page(&app, &triager_token, "triage=untriaged&category=painpoint").await;
    assert_eq!(
        untriaged["total"], 0,
        "both records carry a disposition — none untriaged: {untriaged}"
    );
}

/// One triage-filtered feed page as an authenticated triager reads it.
async fn triage_feed_page(app: &axum::Router, token: &str, query: &str) -> Value {
    let request = Request::builder()
        .method(Method::GET)
        .uri(api(&format!("/observations?{query}")))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .expect("feed request builds");
    let response = app.clone().oneshot(request).await.expect("feed runs");
    response_json(response, StatusCode::OK, "observations feed").await
}

/// Create-with-refs (ADR-0044: filing IS linking): the create door
/// writes the link rows in the same request, and the feed derives
/// `filed` for the referenced record with the new item linked.
#[tokio::test]
async fn create_work_item_links_its_observation_refs() {
    let (_app, state, store) = orchestration_app();
    let recording = RunId::new();
    seed_run(
        &store,
        recording,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    store
        .run_summary_store()
        .platform_records()
        .append(
            &recording,
            &fabro_store::platform_records::PlatformRecord::ObservationRecorded(
                fabro_store::platform_records::ObservationRecordedRecord {
                    category:  fabro_types::ObservationCategory::Painpoint,
                    text:      "filed-through-create painpoint".to_owned(),
                    execution: 1,
                    firing:    1,
                },
            ),
            None,
        )
        .await
        .expect("observation seed");
    seed_work_project(&state).await;

    // The create rides the user surface (the seed precedent: a second
    // router over the shared state carries the test user); the fake
    // tracker's create answers itemKey = title — the link's target is
    // predictable for the assertion.
    let user_app = fabro_server::test_support::build_test_router(Arc::clone(&state));
    let request = Request::builder()
        .method(Method::POST)
        .uri(api("/projects/fabro/work-items"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "title": "create-linked fixture item",
                "body": "the finding, the run it came from, what closes it",
                "labels": ["prio:p1", "type:bug"],
                "observations": [{"runId": recording.to_string(), "seq": 1}],
            }))
            .expect("create body serializes"),
        ))
        .expect("create request builds");
    let response = user_app
        .clone()
        .oneshot(request)
        .await
        .expect("create runs");
    let body = response_json(response, StatusCode::CREATED, "create with refs").await;
    assert_eq!(body["itemKey"], "create-linked fixture item");

    // The referenced record derives filed with the created item linked.
    let request = Request::builder()
        .method(Method::GET)
        .uri(api("/observations?triage=filed&category=painpoint"))
        .body(Body::empty())
        .expect("feed request builds");
    let response = user_app.oneshot(request).await.expect("feed runs");
    let body = response_json(response, StatusCode::OK, "observations feed").await;
    assert_eq!(
        body["total"], 1,
        "the filed record is the feed's match: {body}"
    );
    let record = &body["observations"][0];
    assert_eq!(record["text"], "filed-through-create painpoint");
    assert_eq!(
        record["linked_work_items"][0]["item_key"], "create-linked fixture item",
        "the link row landed with the create: {record}"
    );
    // The decision half (denkhaus/work#2204): the create door writes the
    // filed decision beside the link — decision, reason, clock. A
    // user-surface filing names no writer run (by_run null), the same
    // block with an operator's hand.
    assert_eq!(
        record["triage"]["decision"], "filed",
        "the filing decision rode the create: {record}"
    );
    assert_eq!(
        record["triage"]["reason"], "filed as create-linked fixture item",
        "the reason names the filed item: {record}"
    );
    assert!(
        record["triage"]["decided_at"].is_string(),
        "the decision's clock rode the create: {record}"
    );
    assert_eq!(
        record["triage"]["by_run"],
        json!(null),
        "a user-surface filing names no writer run: {record}"
    );
}

/// The materialized write-door pin (denkhaus/work#1385): the triage
/// state the feed matches on is MATERIALIZED at write time. A linkless
/// record decided `no_filing` materializes `reviewed`; linking it
/// afterwards flips the column to `filed`. The column is read straight
/// from the records store — the same row the SQL filter matches.
#[tokio::test]
async fn the_write_doors_materialize_the_triage_state() {
    let (app, state, store) = orchestration_app();
    let recording = RunId::new();
    let triager = RunId::new();
    seed_run(
        &store,
        recording,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    seed_run(
        &store,
        triager,
        "triager",
        fabro_server::test_support::test_grants_triage_writer(),
        true,
    )
    .await;
    store
        .run_summary_store()
        .platform_records()
        .append(
            &recording,
            &fabro_store::platform_records::PlatformRecord::ObservationRecorded(
                fabro_store::platform_records::ObservationRecordedRecord {
                    category:  fabro_types::ObservationCategory::Painpoint,
                    text:      "decided then linked painpoint".to_owned(),
                    execution: 1,
                    firing:    1,
                },
            ),
            None,
        )
        .await
        .expect("observation seed");
    seed_work_project(&state).await;
    let triager_token = state.test_issue_worker_token_with_run_tools(&triager);

    // The decision write door: no_filing on a linkless record.
    let request = Request::builder()
        .method(Method::POST)
        .uri(api("/observations/manage"))
        .header(header::AUTHORIZATION, format!("Bearer {triager_token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "runId": recording.to_string(),
                "seq": 1,
                "action": "no_filing",
                "reason": "one-off, explained in the run's journal",
            }))
            .expect("decision body serializes"),
        ))
        .expect("decision request builds");
    let response = app.clone().oneshot(request).await.expect("request runs");
    response_json(response, StatusCode::OK, "triager decides").await;
    assert_eq!(
        materialized_triage(&store, &recording, 1).await.as_deref(),
        Some("reviewed"),
        "the decision write materializes reviewed for the linkless record"
    );

    // The link write door: the same record links to an OPEN item — the
    // column flips to filed (a filing overrides the decision, ADR-0044).
    let request = Request::builder()
        .method(Method::POST)
        .uri(api("/observations/manage"))
        .header(header::AUTHORIZATION, format!("Bearer {triager_token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "runId": recording.to_string(),
                "seq": 1,
                "action": "link_existing",
                "reason": "the finding belongs on this item",
                "projectId": "fabro",
                "itemKey": "denkhaus/work#9",
            }))
            .expect("link body serializes"),
        ))
        .expect("link request builds");
    let response = app.clone().oneshot(request).await.expect("request runs");
    response_json(response, StatusCode::OK, "triager links").await;
    assert_eq!(
        materialized_triage(&store, &recording, 1).await.as_deref(),
        Some("filed"),
        "the link write flips the materialized state to filed"
    );
}

/// The runs list carries what the runs table needs to find the triage
/// backlog (operator finding, 2026-11-29): each row's observation counts
/// — `total` and the `untriaged` share linked to no work item (ADR-0038),
/// per category too (the painpoints and notes columns) — and the work
/// item the run claims. One count read serves the page.
#[tokio::test]
async fn the_runs_list_carries_observation_counts_and_the_work_item() {
    let (app, state, store) = orchestration_app();
    let recording = RunId::new();
    let quiet = RunId::new();
    seed_run(
        &store,
        recording,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    seed_run(
        &store,
        quiet,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    for (category, text) in [
        (
            fabro_types::ObservationCategory::Painpoint,
            "linked painpoint",
        ),
        (
            fabro_types::ObservationCategory::Painpoint,
            "unlinked painpoint",
        ),
        (fabro_types::ObservationCategory::Note, "unlinked note"),
    ] {
        store
            .run_summary_store()
            .platform_records()
            .append(
                &recording,
                &fabro_store::platform_records::PlatformRecord::ObservationRecorded(
                    fabro_store::platform_records::ObservationRecordedRecord {
                        category,
                        text: text.to_owned(),
                        execution: 1,
                        firing: 1,
                    },
                ),
                None,
            )
            .await
            .expect("observation seed");
    }
    seed_work_project(&state).await;
    link_record(&state, "denkhaus/work#9", &recording, 1).await;

    // The projection carries the claimed work item; the projector writes
    // the summary row from it (here by hand, no projector runs in a test).
    let mut projection = (*store
        .run_summary_store()
        .load_petri_projection(&recording)
        .await
        .expect("projection read")
        .expect("the seeded projection"))
    .clone();
    projection.current_work_item = Some("denkhaus/work#9".to_owned());
    let pool = store.run_summary_store().pool();
    let mut tx = pool.begin().await.expect("summary tx");
    fabro_store::RunSummaryStore::write_petri_run_row_on_connection(
        &mut tx,
        &recording,
        &projection,
    )
    .await
    .expect("summary row with the work item");
    tx.commit().await.expect("summary commit");

    let token = state.test_issue_worker_token_with_run_tools(&quiet);
    let request = Request::builder()
        .method(Method::GET)
        .uri(api("/runs?limit=100"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .expect("list request builds");
    let response = app.oneshot(request).await.expect("list runs");
    let body = response_json(response, StatusCode::OK, "the runs list").await;
    let row_of = |id: &RunId| {
        body["data"]
            .as_array()
            .expect("rows")
            .iter()
            .find(|row| row["id"].as_str() == Some(id.to_string().as_str()))
            .cloned()
            .unwrap_or_else(|| panic!("run {id} is listed"))
    };

    let recording_row = row_of(&recording);
    assert_eq!(
        recording_row["observation_counts"],
        json!({
            "total": 3,
            "untriaged": 1,
            "painpoints": {"total": 2, "untriaged": 1},
            "notes": {"total": 1, "untriaged": 0},
            "deferred": {"total": 0, "untriaged": 0}
        }),
        "two painpoints and a note, one painpoint linked to a work item — the note is born none (work#2000) and never counts untriaged"
    );
    assert_eq!(
        recording_row["current_work_item"], "denkhaus/work#9",
        "the summary carries the claimed work item"
    );
    assert_eq!(
        row_of(&quiet)["observation_counts"],
        json!({
            "total": 0,
            "untriaged": 0,
            "painpoints": {"total": 0, "untriaged": 0},
            "notes": {"total": 0, "untriaged": 0},
            "deferred": {"total": 0, "untriaged": 0}
        }),
        "a run without records counts zero"
    );
}

/// The live-overlay pin (denkhaus/work#1385): a materialized-`filed`
/// record whose tracker item has SINCE closed drops from the filed page
/// — the returned page re-resolves live and keeps only rows whose live
/// derivation still matches the filter. The total counts the
/// MATERIALIZED membership, not the live page (the documented corner:
/// the row stays counted until a write touches the record again).
#[tokio::test]
async fn a_materialized_filed_record_whose_item_closed_drops_from_the_filed_page() {
    let settings = crate::helpers::test_settings();
    let (store, artifact_store) = fabro_server::test_support::test_store_bundle();
    let (tracker, get_calls) = FlippableObservationsTracker::shared();
    let state = fabro_server::test_support::test_app_state_with_store_and_tracker(
        settings.server_settings,
        settings.manifest_run_defaults,
        5,
        Arc::clone(&store),
        artifact_store,
        tracker.clone(),
    );
    let app = build_router_with_options(state.clone(), &test_auth_mode(), RouterOptions::default());
    let run = RunId::new();
    seed_run(
        &store,
        run,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    store
        .run_summary_store()
        .platform_records()
        .append(
            &run,
            &fabro_store::platform_records::PlatformRecord::ObservationRecorded(
                fabro_store::platform_records::ObservationRecordedRecord {
                    category:  fabro_types::ObservationCategory::Painpoint,
                    text:      "filed then closed painpoint".to_owned(),
                    execution: 1,
                    firing:    1,
                },
            ),
            None,
        )
        .await
        .expect("observation seed");
    seed_work_project(&state).await;
    link_record(&state, "denkhaus/work#9", &run, 1).await;
    assert_eq!(
        materialized_triage(&store, &run, 1).await.as_deref(),
        Some("filed"),
        "the link write materialized filed against the open item"
    );

    // The tracker-side change OUTSIDE our write doors: the item closes.
    tracker.flip("denkhaus/work#9", "closed");

    // The filed page drops the row (live says closed) but still counts
    // the materialized membership — the corner the API description
    // names, not hidden. The get counter reads the DELTA over the link
    // write: the write door resolved once (its own materialization);
    // the feed must add only its page's candidate row.
    let resolved_before_feed = get_calls.load(std::sync::atomic::Ordering::SeqCst);
    let token = state.test_issue_worker_token_with_run_tools(&run);
    let request = Request::builder()
        .method(Method::GET)
        .uri(api("/observations?triage=filed"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .expect("feed request builds");
    let response = app.clone().oneshot(request).await.expect("request runs");
    let body = response_json(response, StatusCode::OK, "filed feed after the close").await;
    assert!(
        body["observations"].as_array().expect("feed").is_empty(),
        "the live overlay drops the closed row from the filed page: {body}"
    );
    assert_eq!(
        body["total"].as_i64(),
        Some(1),
        "the total counts MATERIALIZED membership — the row stays counted until a write \
         touches the record again: {body}"
    );
    assert_eq!(
        get_calls.load(std::sync::atomic::Ordering::SeqCst) - resolved_before_feed,
        1,
        "only the returned page's candidate row resolved live"
    );

    // The closed page cannot see it either: the materialized state still
    // says filed, and SQL matching never offers the row to the overlay.
    // The closed page's SQL offers NO row, so no resolution runs there.
    let resolved_before_closed = get_calls.load(std::sync::atomic::Ordering::SeqCst);
    let request = Request::builder()
        .method(Method::GET)
        .uri(api("/observations?triage=closed"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .expect("feed request builds");
    let response = app.clone().oneshot(request).await.expect("request runs");
    let body = response_json(response, StatusCode::OK, "closed feed after the close").await;
    assert_eq!(
        (
            body["total"].as_i64(),
            body["observations"].as_array().map(Vec::len)
        ),
        (Some(0), Some(0)),
        "the tracker-side close is invisible to the closed page until a write re-derives the \
         record — the documented corner: {body}"
    );
    assert_eq!(
        get_calls.load(std::sync::atomic::Ordering::SeqCst) - resolved_before_closed,
        0,
        "an empty candidate set resolves nothing — SQL decided already"
    );
}

/// The page-retention pin (denkhaus/work#1385, the rust-security
/// should-fix): a triage-filtered read resolves live state ONLY for the
/// page it returns — never for every match in the corpus. Three linked
/// records (distinct items) behind a one-row page must cost the FEED
/// exactly ONE tracker resolution. The old read-time walk retained every
/// match's full wire row and resolved every match's items before slicing
/// the page: one request's work scaled with the whole corpus. RED
/// against the walk (the feed resolved all three), green on the
/// materialized read (the feed resolves one; the link writes resolved
/// their own records once each at write time — the door cost the design
/// accepts).
#[tokio::test]
async fn a_triage_filtered_page_resolves_only_its_own_rows() {
    let (app, state, store, get_calls) = orchestration_app_counting();
    let run = RunId::new();
    seed_run(
        &store,
        run,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    let records = store.run_summary_store().platform_records();
    for text in [
        "linked painpoint one",
        "linked painpoint two",
        "linked painpoint three",
    ] {
        records
            .append(
                &run,
                &fabro_store::platform_records::PlatformRecord::ObservationRecorded(
                    fabro_store::platform_records::ObservationRecordedRecord {
                        category:  fabro_types::ObservationCategory::Painpoint,
                        text:      text.to_owned(),
                        execution: 1,
                        firing:    1,
                    },
                ),
                None,
            )
            .await
            .expect("observation seed");
    }
    seed_work_project(&state).await;
    link_record(&state, "denkhaus/work#9", &run, 1).await;
    link_record(&state, "denkhaus/work#11", &run, 2).await;
    link_record(&state, "denkhaus/work#12", &run, 3).await;

    // The writes above each resolved their own record's items (the
    // write door's materialization); the pin reads the FEED's delta.
    let resolved_before_feed = get_calls.load(std::sync::atomic::Ordering::SeqCst);
    let token = state.test_issue_worker_token_with_run_tools(&run);
    let request = Request::builder()
        .method(Method::GET)
        .uri(api("/observations?triage=filed&limit=1"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .expect("feed request builds");
    let response = app.oneshot(request).await.expect("request runs");
    let body = response_json(response, StatusCode::OK, "one-row filed page").await;
    assert_eq!(
        body["total"].as_i64(),
        Some(3),
        "the total is the exact materialized membership, not the page size: {body}"
    );
    assert_eq!(
        body["observations"].as_array().expect("feed").len(),
        1,
        "the page never retains more than its page_size: {body}"
    );
    assert_eq!(
        get_calls.load(std::sync::atomic::Ordering::SeqCst) - resolved_before_feed,
        1,
        "only the PAGE's row resolved live — the walk that resolved every match is gone"
    );
}

/// The park arm (work#1585): `filing_blocked` writes the DECISION only —
/// never a link row, the tracker was not asked — the record materializes
/// `filing_blocked`, the young park is DROPPED from the untriaged page
/// (the live overlay derives `filing_blocked`, not `untriaged`) while
/// the materialized total keeps counting it (the documented asymmetry),
/// the `filing_blocked` page serves the parked row, and a non-triager
/// worker is refused — the allowlist is action-independent.
#[tokio::test]
async fn the_manage_door_parks_a_failed_filing_for_the_ttl() {
    let (app, state, store) = orchestration_app();
    let recording = RunId::new();
    let triager = RunId::new();
    let develop = RunId::new();
    seed_run(
        &store,
        recording,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    seed_run(
        &store,
        triager,
        "triager",
        fabro_server::test_support::test_grants_triage_writer(),
        true,
    )
    .await;
    seed_run(
        &store,
        develop,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    let records = store.run_summary_store().platform_records();
    for text in ["parked painpoint", "untouched painpoint"] {
        records
            .append(
                &recording,
                &fabro_store::platform_records::PlatformRecord::ObservationRecorded(
                    fabro_store::platform_records::ObservationRecordedRecord {
                        category:  fabro_types::ObservationCategory::Painpoint,
                        text:      text.to_owned(),
                        execution: 1,
                        firing:    1,
                    },
                ),
                None,
            )
            .await
            .expect("observation seed");
    }
    seed_work_project(&state).await;
    let develop_token = state.test_issue_worker_token_with_run_tools(&develop);
    let triager_token = state.test_issue_worker_token_with_run_tools(&triager);
    let park_body = |token: &str, seq: u64| {
        Request::builder()
            .method(Method::POST)
            .uri(api("/observations/manage"))
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::to_vec(&json!({
                    "runId": recording.to_string(),
                    "seq": seq,
                    "action": "filing_blocked",
                    "reason": "GitHub filing rate-limited (403); the record parks for the TTL",
                }))
                .expect("park body serializes"),
            ))
            .expect("park request builds")
    };

    // A develop worker is NOT the triager: the refusal is
    // action-independent.
    let response = app
        .clone()
        .oneshot(park_body(&develop_token, 1))
        .await
        .expect("request runs");
    let body = response_json(response, StatusCode::FORBIDDEN, "develop worker refused").await;
    assert_eq!(body["errors"][0]["code"], "triage_manage_not_allowed");

    // The triager parks seq 1: the decision lands, the response names
    // the action and carries no item half.
    let response = app
        .clone()
        .oneshot(park_body(&triager_token, 1))
        .await
        .expect("request runs");
    let body = response_json(response, StatusCode::OK, "triager parks").await;
    assert_eq!(body["action"], "filing_blocked");
    assert_eq!(body["itemKey"], Value::Null, "a park writes no link");

    // The decision row landed; no link row did.
    let work = fabro_work::WorkStore::new(fabro_server::test_support::test_app_db_pool(&state));
    let decisions = work
        .decisions_for_run(&recording)
        .await
        .expect("decisions read");
    assert_eq!(
        decisions
            .iter()
            .find(|decision| decision.seq == 1)
            .map(|decision| decision.decision.as_str()),
        Some("filing_blocked"),
        "the park wrote the decision row: {decisions:?}"
    );
    assert!(
        work.linked_items_for_run(&recording)
            .await
            .expect("links read")
            .iter()
            .all(|link| link.seq != 1),
        "a park never writes a link row"
    );

    // The materialized column reads filing_blocked.
    assert_eq!(
        materialized_triage(&store, &recording, 1).await.as_deref(),
        Some("filing_blocked"),
        "the park write materializes filing_blocked for the linkless record"
    );

    // The filing_blocked page serves the young park.
    let parked = triage_feed_page(
        &app,
        &triager_token,
        "triage=filing_blocked&category=painpoint",
    )
    .await;
    assert_eq!(
        parked["total"].as_i64(),
        Some(1),
        "the parked record is the filing_blocked page's match: {parked}"
    );
    assert_eq!(parked["observations"][0]["text"], "parked painpoint");

    // The untriaged page DROPS the young park (its live derivation
    // reads filing_blocked) but keeps the untouched record — the drop
    // is per-row, not a page coincidence. The total counts the
    // MATERIALIZED membership, young parks included — the documented
    // asymmetry (the design names it; the retired gear admission gate of
    // work#1436 rode it).
    let untriaged =
        triage_feed_page(&app, &triager_token, "triage=untriaged&category=painpoint").await;
    let feed = untriaged["observations"].as_array().expect("feed array");
    assert!(
        !feed
            .iter()
            .any(|item| item["text"].as_str() == Some("parked painpoint")),
        "the young park is dropped from the untriaged page: {untriaged}"
    );
    assert!(
        feed.iter()
            .any(|item| item["text"].as_str() == Some("untouched painpoint")),
        "the untouched record stays served: {untriaged}"
    );
    assert_eq!(
        untriaged["total"].as_i64(),
        Some(2),
        "the total counts the materialized membership — the young park stays counted \
         until the TTL or a write moves it: {untriaged}"
    );
}

/// The park's release (work#1585): once the park decision is PAST the
/// 6-hour TTL the record re-derives `untriaged` and IS SERVED by the
/// untriaged page — no write door touches the record (the materialized
/// column still reads `filing_blocked`; the store carries no clock), the
/// derivation owns the TTL and the live overlay owns the correction.
/// This is the never-stuck property: a parked feed that could never
/// re-serve would strand the painpoint forever.
#[tokio::test]
async fn a_park_past_the_ttl_returns_to_the_untriaged_page() {
    let (app, state, store) = orchestration_app();
    let recording = RunId::new();
    let triager = RunId::new();
    seed_run(
        &store,
        recording,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    seed_run(
        &store,
        triager,
        "triager",
        fabro_server::test_support::test_grants_triage_writer(),
        true,
    )
    .await;
    store
        .run_summary_store()
        .platform_records()
        .append(
            &recording,
            &fabro_store::platform_records::PlatformRecord::ObservationRecorded(
                fabro_store::platform_records::ObservationRecordedRecord {
                    category:  fabro_types::ObservationCategory::Painpoint,
                    text:      "parked then expired painpoint".to_owned(),
                    execution: 1,
                    firing:    1,
                },
            ),
            None,
        )
        .await
        .expect("observation seed");
    seed_work_project(&state).await;
    let triager_token = state.test_issue_worker_token_with_run_tools(&triager);

    // The triager parks the record through the real write door.
    let request = Request::builder()
        .method(Method::POST)
        .uri(api("/observations/manage"))
        .header(header::AUTHORIZATION, format!("Bearer {triager_token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "runId": recording.to_string(),
                "seq": 1,
                "action": "filing_blocked",
                "reason": "filing rate-limited; parks for the TTL",
            }))
            .expect("park body serializes"),
        ))
        .expect("park request builds");
    let response = app.clone().oneshot(request).await.expect("request runs");
    response_json(response, StatusCode::OK, "triager parks").await;
    assert_eq!(
        materialized_triage(&store, &recording, 1).await.as_deref(),
        Some("filing_blocked"),
        "the park materialized"
    );

    // The TTL passes OUTSIDE any write door: the decision's clock moves
    // back past the park window. Nothing re-derives the materialized
    // column — the derive is the only TTL truth.
    let pool = fabro_server::test_support::test_app_db_pool(&state);
    // Seven hours: the park's 6-hour TTL (the derive's private const —
    // its ONE truth) plus an hour of margin.
    sqlx::query(
        "UPDATE observation_triage_decisions \
         SET decided_at_ms = decided_at_ms - ? WHERE run_id = ? AND seq = 1",
    )
    .bind(7 * 3_600_000i64)
    .bind(recording.to_string())
    .execute(&pool)
    .await
    .expect("decision aged");

    // The untriaged page serves the expired park: the widened SQL
    // membership offers the materialized filing_blocked row, the live
    // derivation reads untriaged again, and the wire names it honestly.
    let untriaged =
        triage_feed_page(&app, &triager_token, "triage=untriaged&category=painpoint").await;
    let feed = untriaged["observations"].as_array().expect("feed array");
    assert!(
        feed.iter()
            .any(|item| item["text"].as_str() == Some("parked then expired painpoint")),
        "the expired park returns to the untriaged page without a write touching it: {untriaged}"
    );
    assert_eq!(
        feed.iter()
            .find(|item| item["text"].as_str() == Some("parked then expired painpoint"))
            .map(|item| item["state"].as_str()),
        Some(Some("untriaged")),
        "the served row derives untriaged — the park is over: {untriaged}"
    );

    // The filing_blocked page drops the expired park (its live
    // derivation no longer matches) — the park is honest in both
    // directions.
    let parked = triage_feed_page(
        &app,
        &triager_token,
        "triage=filing_blocked&category=painpoint",
    )
    .await;
    assert!(
        parked["observations"].as_array().expect("feed").is_empty(),
        "the expired park falls off the filing_blocked page: {parked}"
    );
}

// --- The run-resolve door (denkhaus/work#2081) ---------------------------

/// Seed a run whose projection carries the given status and recorded
/// conclusion: the resolve door's inputs. The shape mirrors
/// [`seed_run`] (the writer-side grants read off the same projection
/// row), with the park and the conclusion the door judges.
async fn seed_parked_run(
    store: &Arc<fabro_store::Database>,
    run_id: RunId,
    workflow_slug: &str,
    grants: fabro_types::settings::run::RunGrantsSettings,
    status: RunStatus,
    conclusion: Option<fabro_types::Conclusion>,
) {
    let mut projection = fabro_types::RunProjection::new(
        format!("{workflow_slug} run"),
        fabro_types::RunSpec {
            run_id,
            settings: fabro_types::WorkflowSettings::default(),
            graph: fabro_types::RunGraph::new("test"),
            graph_source: None,
            workflow_slug: Some(workflow_slug.to_string()),
            workflow_version_id: None,
            target: None,
            automation: None,
            source_directory: None,
            labels: HashMap::new(),
            provenance: fabro_types::test_support::test_run_provenance(),
            definition_blob: None,
            spec_blob: None,
            git: None,
            fork_source_ref: None,
            admission: fabro_types::PetriAdmission::default(),
        },
        chrono::Utc::now(),
    );
    projection.status = status;
    projection.conclusion = conclusion;
    projection.spec.settings.run.grants = grants;
    let pool = store.run_summary_store().pool();
    let mut tx = pool.begin().await.expect("seed tx");
    fabro_store::RunSummaryStore::write_petri_run_row_on_connection(&mut tx, &run_id, &projection)
        .await
        .expect("seed run row");
    let projection_json = serde_json::to_string(&projection).expect("projection json");
    sqlx::query(
        "INSERT INTO petri_projection (run_id, projection_json, fold_json, positions_json, \
         stream_seq, updated_at_ms) VALUES (?, ?, '{}', '{}', 0, 0) \
         ON CONFLICT(run_id) DO UPDATE SET projection_json = excluded.projection_json",
    )
    .bind(run_id.to_string())
    .bind(projection_json)
    .execute(&mut *tx)
    .await
    .expect("seed projection row");
    tx.commit().await.expect("seed commit");
}

/// One resolve call as a workflow worker of `writer` against `target`.
async fn resolve_call(
    app: &axum::Router,
    token: &str,
    target: &RunId,
) -> axum::http::Response<Body> {
    let request = Request::builder()
        .method(Method::POST)
        .uri(api(&format!("/runs/{target}/resolve")))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .expect("resolve request builds");
    app.clone()
        .oneshot(request)
        .await
        .expect("resolve request runs")
}

/// The green-conclusion park the happy path settles.
fn green_conclusion() -> fabro_types::Conclusion {
    fabro_types::Conclusion::outcome_only(
        chrono::Utc::now(),
        fabro_types::StageOutcome::Succeeded,
        None,
    )
}

/// The failed-conclusion park with its recorded failure.
fn failed_conclusion() -> fabro_types::Conclusion {
    fabro_types::Conclusion::outcome_only(
        chrono::Utc::now(),
        fabro_types::StageOutcome::Failed {
            retry_requested: false,
        },
        Some(fabro_types::RunFailure {
            reason: fabro_types::FailureReason::WorkflowError,
            detail: fabro_types::FailureDetail::new(
                "the planner failed after five attempts",
                fabro_types::FailureCategory::Deterministic,
            ),
        }),
    )
}

/// The door settles a closed-item park's decisive case: a resumable
/// park whose worker concluded, resolved to the terminal verdict its
/// own recorded conclusion names — succeeded for a green conclusion —
/// and the fold carries the record (the idempotent re-drive answers
/// `resolved: false` with the settled status).
#[tokio::test]
async fn the_resolve_door_settles_a_green_park_to_succeeded() {
    let (app, state, store) = orchestration_app();
    let writer = RunId::new();
    let target = RunId::new();
    seed_parked_run(
        &store,
        writer,
        "adjudicator",
        fabro_server::test_support::test_grants_run_resolver(),
        RunStatus::Succeeded {
            reason: SuccessReason::Completed,
        },
        None,
    )
    .await;
    seed_parked_run(
        &store,
        target,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        RunStatus::Blocked {
            blocked_reason: fabro_types::BlockedReason::Parked,
        },
        Some(green_conclusion()),
    )
    .await;
    let writer_token = state.test_issue_worker_token_with_run_tools(&writer);

    let response = resolve_call(&app, &writer_token, &target).await;
    let body = response_json(response, StatusCode::OK, "resolver settles the park").await;
    assert_eq!(body["run_id"].as_str(), Some(target.to_string().as_str()));
    assert_eq!(body["park_settled"].as_bool(), Some(true));
    assert_eq!(
        body["terminal_status"].as_str(),
        Some("succeeded(completed)")
    );
    assert_eq!(body["by_run"].as_str(), Some(writer.to_string().as_str()));

    // The re-drive is idempotent: the run is terminal now, the door
    // answers 200 without writing — a stage retry after a resolved park
    // must never see a failure.
    let response = resolve_call(&app, &writer_token, &target).await;
    let body = response_json(response, StatusCode::OK, "re-drive stays green").await;
    assert_eq!(body["park_settled"].as_bool(), Some(false));
    assert_eq!(
        body["terminal_status"].as_str(),
        Some("succeeded(completed)")
    );
}

/// A failed conclusion resolves to the recorded failure's reason: the
/// soft-stop park (the planner-failed shape) settles failed.
#[tokio::test]
async fn the_resolve_door_settles_a_failed_conclusion_park() {
    let (app, state, store) = orchestration_app();
    let writer = RunId::new();
    let target = RunId::new();
    seed_parked_run(
        &store,
        writer,
        "adjudicator",
        fabro_server::test_support::test_grants_run_resolver(),
        RunStatus::Succeeded {
            reason: SuccessReason::Completed,
        },
        None,
    )
    .await;
    seed_parked_run(
        &store,
        target,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        RunStatus::Blocked {
            blocked_reason: fabro_types::BlockedReason::SoftStop,
        },
        Some(failed_conclusion()),
    )
    .await;
    let writer_token = state.test_issue_worker_token_with_run_tools(&writer);

    let response = resolve_call(&app, &writer_token, &target).await;
    let body = response_json(response, StatusCode::OK, "resolver settles the failed park").await;
    assert_eq!(body["park_settled"].as_bool(), Some(true));
    assert!(
        body["terminal_status"]
            .as_str()
            .expect("status")
            .starts_with("failed"),
        "the recorded failure's reason settles: {body}"
    );
}

/// The authorization matrix: a workflow without the `run_resolve` grant
/// is refused, and a run cannot resolve itself.
#[tokio::test]
async fn the_resolve_door_enforces_the_grant_and_the_self_refusal() {
    let (app, state, store) = orchestration_app();
    let writer = RunId::new();
    let target = RunId::new();
    seed_parked_run(
        &store,
        writer,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        RunStatus::Succeeded {
            reason: SuccessReason::Completed,
        },
        None,
    )
    .await;
    seed_parked_run(
        &store,
        target,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        RunStatus::Blocked {
            blocked_reason: fabro_types::BlockedReason::Parked,
        },
        Some(green_conclusion()),
    )
    .await;
    let writer_token = state.test_issue_worker_token_with_run_tools(&writer);

    let response = resolve_call(&app, &writer_token, &target).await;
    let body = response_json(response, StatusCode::FORBIDDEN, "no grant refuses").await;
    assert!(
        body["errors"][0]["detail"]
            .as_str()
            .expect("refusal detail")
            .contains("run_resolve"),
        "the refusal names the missing declaration: {body}"
    );

    // A granted run still cannot resolve itself.
    let resolver = RunId::new();
    seed_parked_run(
        &store,
        resolver,
        "adjudicator",
        fabro_server::test_support::test_grants_run_resolver(),
        RunStatus::Blocked {
            blocked_reason: fabro_types::BlockedReason::Parked,
        },
        Some(green_conclusion()),
    )
    .await;
    let resolver_token = state.test_issue_worker_token_with_run_tools(&resolver);
    let response = resolve_call(&app, &resolver_token, &resolver).await;
    let body = response_json(response, StatusCode::FORBIDDEN, "self-resolve refuses").await;
    assert!(
        body["errors"][0]["detail"]
            .as_str()
            .expect("refusal detail")
            .contains("cannot resolve itself"),
        "the self refusal teaches the door's scope: {body}"
    );
}

/// The shape guards: a live run (an active develop lap, never this
/// door's to write) and a conclusion-less park are typed refusals.
#[tokio::test]
async fn the_resolve_door_refuses_live_and_conclusionless_shapes() {
    let (app, state, store) = orchestration_app();
    let writer = RunId::new();
    let running = RunId::new();
    let bare_park = RunId::new();
    seed_parked_run(
        &store,
        writer,
        "adjudicator",
        fabro_server::test_support::test_grants_run_resolver(),
        RunStatus::Succeeded {
            reason: SuccessReason::Completed,
        },
        None,
    )
    .await;
    seed_parked_run(
        &store,
        running,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        RunStatus::Running,
        None,
    )
    .await;
    seed_parked_run(
        &store,
        bare_park,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        RunStatus::Blocked {
            blocked_reason: fabro_types::BlockedReason::Parked,
        },
        None,
    )
    .await;
    let writer_token = state.test_issue_worker_token_with_run_tools(&writer);

    let response = resolve_call(&app, &writer_token, &running).await;
    let body = response_json(response, StatusCode::CONFLICT, "live run refuses").await;
    assert!(
        body["errors"][0]["detail"]
            .as_str()
            .expect("refusal detail")
            .contains("resumable parks"),
        "the live-shape refusal names the park set: {body}"
    );

    let response = resolve_call(&app, &writer_token, &bare_park).await;
    let body = response_json(response, StatusCode::CONFLICT, "bare park refuses").await;
    assert!(
        body["errors"][0]["detail"]
            .as_str()
            .expect("refusal detail")
            .contains("no recorded conclusion"),
        "the verdict-less refusal never invents a verdict: {body}"
    );
}

/// The per-row removal door (denkhaus/work#1550): a user removes one
/// observation record by its append-only identity — the record row AND
/// its materialized triage state go together, the run's other records
/// stay, a worker principal is refused (the link/unlink posture — a
/// workflow never erases observation history), and an absent identity
/// is the manage door's 404 with its teaching code.
#[tokio::test]
async fn the_removal_door_deletes_one_record_for_a_user_only() {
    let (app, state, store) = orchestration_app();
    let run = RunId::new();
    seed_run(
        &store,
        run,
        "develop",
        fabro_types::settings::run::RunGrantsSettings::default(),
        true,
    )
    .await;
    let records = store.run_summary_store().platform_records();
    let observation = |text: &str| {
        fabro_store::platform_records::PlatformRecord::ObservationRecorded(
            fabro_store::platform_records::ObservationRecordedRecord {
                category:  fabro_types::ObservationCategory::Painpoint,
                text:      text.to_owned(),
                execution: 1,
                firing:    1,
            },
        )
    };
    let noise = records
        .append(&run, &observation("noise to clear"), None)
        .await
        .expect("noise seed");
    let signal = records
        .append(&run, &observation("signal to keep"), None)
        .await
        .expect("signal seed");
    let remove = |app: &axum::Router, token: &str, run: RunId, seq: i64| {
        let request = Request::builder()
            .method(Method::POST)
            .uri(api("/observations/remove"))
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::to_vec(&json!({
                    "runId": run.to_string(),
                    "seq": seq,
                }))
                .expect("remove body serializes"),
            ))
            .expect("remove request builds");
        let app = app.clone();
        async move { app.oneshot(request).await.expect("remove request runs") }
    };

    // A worker principal is refused: the door is the operator's, the
    // link/unlink posture — run workers never erase observation history.
    let worker_token = state.test_issue_worker_token_with_run_tools(&run);
    let response = remove(&app, &worker_token, run, noise.seq.cast_signed()).await;
    let body = response_json(response, StatusCode::FORBIDDEN, "worker refused").await;
    assert_eq!(
        body["errors"][0]["code"].as_str().expect("code"),
        "observation_remove_not_allowed",
        "the refusal carries its teaching code: {body}"
    );

    // The user removes the noise record: the response echoes the
    // identity, and BOTH halves of the stored record go.
    let user_token = fabro_server::test_support::TEST_DEV_TOKEN;
    let response = remove(&app, user_token, run, noise.seq.cast_signed()).await;
    let body = response_json(response, StatusCode::OK, "user removes").await;
    assert_eq!(body["runId"].as_str(), Some(run.to_string().as_str()));
    assert_eq!(body["seq"].as_i64(), Some(noise.seq.cast_signed()));
    let remaining = records
        .read_kind(
            &run,
            fabro_store::platform_records::PlatformRecordKind::ObservationRecorded,
        )
        .await
        .expect("records read")
        .iter()
        .map(|stored| stored.seq)
        .collect::<Vec<_>>();
    assert_eq!(remaining, vec![signal.seq], "only the signal record stays");
    assert_eq!(
        records
            .observation_triage_state(&run, noise.seq)
            .await
            .expect("the removed state reads"),
        None,
        "the materialized triage state dies with the record"
    );
    assert!(
        records
            .observation_triage_state(&run, signal.seq)
            .await
            .expect("the kept state reads")
            .is_some(),
        "the kept record keeps its materialized state"
    );

    // The per-run observations read serves the survivor only — the row
    // disappeared from every surface.
    let request = Request::builder()
        .method(Method::GET)
        .uri(api(&format!("/runs/{run}/observations")))
        .header(header::AUTHORIZATION, format!("Bearer {user_token}"))
        .body(Body::empty())
        .expect("observations request builds");
    let response = app.clone().oneshot(request).await.expect("request runs");
    let body = response_json(response, StatusCode::OK, "observations read").await;
    let observations = body["observations"].as_array().expect("observations");
    assert_eq!(observations.len(), 1, "the removed row is gone: {body}");
    assert!(
        observations[0]["text"]
            .as_str()
            .expect("text")
            .contains("signal to keep")
    );

    // An absent identity is the manage door's 404, teaching code and all.
    let response = remove(&app, user_token, run, noise.seq.cast_signed()).await;
    let body = response_json(response, StatusCode::NOT_FOUND, "absent record refuses").await;
    assert_eq!(
        body["errors"][0]["code"].as_str().expect("code"),
        "observation_not_found"
    );
}
