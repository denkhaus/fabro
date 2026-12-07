//! The PR re-request recovery door's proof (denkhaus/work#1769): a run
//! whose branch is published but whose pull request creation failed
//! terminally — the stranded specimen was run 01M8KNNYPNTSAFVTPCF5KKDJQY
//! ("Unexpected status 403 reading branch") — gains a pull request
//! through the platform door (`POST /runs/{id}/pull_request`) with no
//! manual server-side intervention.
//!
//! Everything between the door and the created PR is the REAL pipeline:
//! the pull request creation supervisor (spawned, not called), the
//! projection fold over `pull_request.requested` / `failed` / `created`
//! records, `RunPrInputs::extract`, remote-head verification, LLM PR
//! content generation against the twin-openai script, and pull request
//! creation on a scripted mock GitHub. Only the forge is a mock — the
//! same seam every GitHub-door test in this crate uses.
//!
//! Phases:
//! 1. the first door request lands while GitHub answers the branch read with
//!    the incident's 403: the supervisor records a terminal
//!    `pull_request.failed` and no pull request exists;
//! 2. the transient 403 clears (the mock flips), and a SECOND door request —
//!    the recovery the item demands — is accepted (202, not a refusal) and the
//!    supervisor drives it to a `pull_request.created` record with the link
//!    folded onto the projection.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use chrono::Utc;
use fabro_store::platform_records::{
    PlatformRecord, PlatformRecordKind, PullRequestFailedRecord, RunBranchPublishOutcome,
    RunBranchPublishedRecord, StoredPlatformRecord,
};
use fabro_test::{TwinScenario, TwinScenarios, twin_openai};
use fabro_types::settings::run::RunGrantsSettings;
use fabro_types::test_support::test_run_provenance;
use fabro_types::{
    Conclusion, DirtyStatus, GitContext, PetriAdmission, PullRequestCreationStatus, RunDiff,
    RunGraph, RunId, RunProjection, RunSpec, RunStatus, StageOutcome, StartRecord, SuccessReason,
};
use httpmock::MockServer;
use serde_json::json;
use tokio::time::{sleep, timeout};
use tower::ServiceExt;

use super::AppState;
use crate::test_support::{
    build_test_router, create_github_token_app_state_with_env_lookup_and_llm_catalog_settings,
    llm_overlay_with_provider_base_url,
};

/// The namespace the LLM client's bearer travels under: the vault's
/// `OPENAI_API_KEY`, as `create_github_token_app_state…` seeds it.
const TWIN_NAMESPACE: &str = "test-openai-api-key";

/// The forged remote head the published branch and the conclusion agree
/// on: `run.branch_published.head_sha` == `final_git_commit_sha` == the
/// mocked branch read's commit.
const HEAD_SHA: &str = "788058e788058e788058e788058e788058e78805";

const OWNER: &str = "denkhaus";
const REPO: &str = "fabro";
const BASE_BRANCH: &str = "denkhaus";
const PR_NUMBER: u64 = 1779;

/// A patch with real work in it — not the run's own journal, so the
/// bookkeeping-only refusal never fires.
const PATCH: &str = "\
diff --git a/lib/a.rs b/lib/a.rs
--- a/lib/a.rs
+++ b/lib/a.rs
@@ -1 +1 @@
-fn old() {}
+fn new() {}
";

/// Seed the stranded specimen's post-fold production state: a succeeded
/// run whose branch is published (recorded) and whose conclusion carries
/// a real diff and the final commit, but no pull request. Modeled on
/// `merge_door_tests::seed_run`'s direct row writes.
async fn seed_published_run_without_pr(state: &Arc<AppState>, run_id: &RunId) -> String {
    let run_branch = format!("fabro/run/{run_id}");
    let mut projection = RunProjection::new(
        "PR recovery door run".to_string(),
        RunSpec {
            run_id:              *run_id,
            settings:            fabro_types::WorkflowSettings::default(),
            graph:               RunGraph::new("develop"),
            graph_source:        None,
            workflow_slug:       Some("develop".to_string()),
            workflow_version_id: None,
            target:              None,
            automation:          None,
            source_directory:    None,
            labels:              HashMap::new(),
            provenance:          test_run_provenance(),
            definition_blob:     None,
            spec_blob:           None,
            git:                 Some(GitContext {
                origin_url: format!("https://github.com/{OWNER}/{REPO}.git"),
                branch:     BASE_BRANCH.to_string(),
                sha:        Some(HEAD_SHA.to_string()),
                dirty:      DirtyStatus::Clean,
            }),
            fork_source_ref:     None,
            admission:           PetriAdmission::default(),
        },
        Utc::now(),
    );
    projection.spec.settings.run.grants = RunGrantsSettings::default();
    projection.status = RunStatus::Succeeded {
        reason: SuccessReason::Completed,
    };
    projection.start = Some(StartRecord {
        start_time: Utc::now(),
        run_branch: Some(run_branch.clone()),
        base_sha:   Some(HEAD_SHA.to_string()),
    });
    projection.conclusion = Some(Conclusion {
        timestamp:            Utc::now(),
        status:               StageOutcome::Succeeded,
        timing:               fabro_types::RunTiming::default(),
        failure:              None,
        final_git_commit_sha: Some(HEAD_SHA.to_string()),
        stages:               Vec::new(),
        usage:                None,
        total_retries:        0,
        diff:                 RunDiff {
            patch:   Some(PATCH.to_string()),
            summary: None,
        },
    });
    let pool = state.stores.run_summaries.pool();
    let mut tx = pool.begin().await.expect("seed tx");
    fabro_store::RunSummaryStore::write_petri_run_row_on_connection(&mut tx, run_id, &projection)
        .await
        .expect("run row seed writes");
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
    .expect("projection row seed");
    tx.commit().await.expect("seed tx commits");

    // The branch IS published — the precondition the recovery door rides.
    super::run_records::append(
        state.as_ref(),
        *run_id,
        PlatformRecord::RunBranchPublished(RunBranchPublishedRecord {
            run_branch: run_branch.clone(),
            head_sha:   HEAD_SHA.to_string(),
            outcome:    RunBranchPublishOutcome::Published,
        }),
    )
    .await
    .expect("branch published record seeds");

    run_branch
}

/// POST the door for `run_id` (the run's own worker token carries the
/// run-scoped authorization the route demands) and return the response.
async fn request_pr_creation(state: &Arc<AppState>, run_id: &RunId) -> axum::http::Response<Body> {
    let app = build_test_router(Arc::clone(state));
    let token = state.test_issue_worker_token_with_run_tools(run_id);
    app.oneshot(
        Request::builder()
            .method("POST")
            .uri(format!("/api/v1/runs/{run_id}/pull_request"))
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"force": false}"#))
            .expect("door request builds"),
    )
    .await
    .expect("door request runs")
}

async fn records_of_kind(
    state: &Arc<AppState>,
    run_id: &RunId,
    kind: PlatformRecordKind,
) -> Vec<StoredPlatformRecord> {
    state
        .stores
        .run_summaries
        .platform_records()
        .read_kind(run_id, kind)
        .await
        .expect("the records read")
}

/// Poll until the run holds at least one record of `kind` — the
/// supervisor is a background task, so its writes land asynchronously.
async fn wait_for_record(
    state: &Arc<AppState>,
    run_id: &RunId,
    kind: PlatformRecordKind,
) -> Vec<StoredPlatformRecord> {
    timeout(Duration::from_secs(20), async {
        loop {
            let records = records_of_kind(state, run_id, kind).await;
            if !records.is_empty() {
                return records;
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("run {run_id} never recorded a {kind:?} record within 20s"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_terminally_failed_creation_after_a_published_branch_gains_a_pr_through_the_door() {
    let github = MockServer::start();
    let twin = twin_openai().await;
    let state = create_github_token_app_state_with_env_lookup_and_llm_catalog_settings(
        Some("ghu_test"),
        Some(github.base_url()),
        |_| None,
        llm_overlay_with_provider_base_url("openai", twin.base_url.clone()),
    );

    // Script the model the door itself will resolve (the same catalog
    // call the handler makes), so a catalog change cannot silently
    // desync the twin script from the request.
    let provider_ids = state.ready_llm_provider_ids().await;
    let model = state
        .catalog()
        .default_offering_for(&provider_ids)
        .expect("the test catalog offers a default model for the ready providers")
        .model
        .id()
        .to_string();
    let pr_content = json!({
        "title": "Recover the stranded run",
        "body": "Created through the PR re-request door after a transient forge 403.",
    })
    .to_string();
    TwinScenarios::new(TWIN_NAMESPACE)
        .scenario(TwinScenario::chat_completions(model.clone()).text(pr_content.clone()))
        .scenario(TwinScenario::responses(model).text(pr_content))
        .load(twin)
        .await;

    let run_id = RunId::new();
    let run_branch = seed_published_run_without_pr(&state, &run_id).await;

    // Phase 1 — the incident's shape: GitHub answers the branch read
    // with a transient 403, so the first creation dies terminally.
    let mut branch_read_refused = github.mock(|when, then| {
        when.method("GET")
            .path(format!("/repos/{OWNER}/{REPO}/branches/{run_branch}"));
        then.status(403);
    });

    // The REAL supervisor, spawned as the server spawns it: the door
    // only appends and enqueues; this task does the creating.
    let supervisor = super::spawn_pull_request_creation_supervisor(Arc::clone(&state));

    let first = request_pr_creation(&state, &run_id).await;
    assert_eq!(
        first.status(),
        StatusCode::ACCEPTED,
        "the first door request is accepted",
    );

    let failed = wait_for_record(&state, &run_id, PlatformRecordKind::PullRequestFailed).await;
    let failure = failed
        .last()
        .map(|stored| {
            let PlatformRecord::PullRequestFailed(PullRequestFailedRecord { error, .. }) =
                &stored.record
            else {
                panic!("the record should be a pull_request.failed record");
            };
            error.clone()
        })
        .expect("a failure record exists");
    assert!(
        failure.contains("403"),
        "the terminal failure should name the forge 403 (got: {failure})",
    );
    let projection = super::run_records::projection(state.as_ref(), run_id)
        .await
        .expect("the projection reads")
        .expect("the run's projection exists");
    assert_eq!(
        projection
            .pull_request_creation
            .as_ref()
            .expect("a creation exists")
            .status,
        PullRequestCreationStatus::Failed,
        "the first creation is terminally failed, not pending",
    );
    assert!(
        projection.pull_request.is_none(),
        "no pull request exists after the terminal failure",
    );

    // Phase 2 — the 403 clears: the branch read answers the published
    // head, and the recovery door's second request must be ACCEPTED and
    // driven to a created pull request.
    branch_read_refused.delete();
    github.mock(|when, then| {
        when.method("GET")
            .path(format!("/repos/{OWNER}/{REPO}/branches/{run_branch}"));
        then.status(200).json_body(json!({
            "name": run_branch,
            "commit": { "sha": HEAD_SHA },
        }));
    });
    github.mock(|when, then| {
        when.method("GET")
            .path(format!("/repos/{OWNER}/{REPO}/pulls"));
        then.status(200).json_body(json!([]));
    });
    github.mock(|when, then| {
        when.method("POST")
            .path(format!("/repos/{OWNER}/{REPO}/pulls"));
        then.status(201).json_body(json!({
            "number": PR_NUMBER,
            "html_url": format!("https://github.com/{OWNER}/{REPO}/pull/{PR_NUMBER}"),
            "node_id": "PR_recovery_node",
        }));
    });

    let second = request_pr_creation(&state, &run_id).await;
    assert_eq!(
        second.status(),
        StatusCode::ACCEPTED,
        "the recovery door re-request is accepted after a terminal failure",
    );

    wait_for_record(&state, &run_id, PlatformRecordKind::PullRequestCreated).await;
    let projection = super::run_records::projection(state.as_ref(), run_id)
        .await
        .expect("the projection reads")
        .expect("the run's projection exists");
    let pull_request = projection
        .pull_request
        .as_ref()
        .expect("the PR was created");
    assert_eq!(pull_request.number, PR_NUMBER);
    assert_eq!(pull_request.owner, OWNER);
    assert_eq!(pull_request.repo, REPO);
    assert_eq!(
        projection
            .pull_request_creation
            .as_ref()
            .expect("a creation exists")
            .status,
        PullRequestCreationStatus::Succeeded,
        "the re-requested creation succeeds",
    );

    // The audit trail the door's recovery leaves behind: two requests,
    // one terminal failure, one creation.
    assert_eq!(
        records_of_kind(&state, &run_id, PlatformRecordKind::PullRequestRequested)
            .await
            .len(),
        2,
        "the door appended a fresh pull_request.requested record",
    );
    assert_eq!(
        records_of_kind(&state, &run_id, PlatformRecordKind::PullRequestFailed)
            .await
            .len(),
        1,
    );
    assert_eq!(
        records_of_kind(&state, &run_id, PlatformRecordKind::PullRequestCreated)
            .await
            .len(),
        1,
    );

    supervisor.abort();
}
