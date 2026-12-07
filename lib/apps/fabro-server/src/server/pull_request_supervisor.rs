//! Background processing for durably accepted pull request creations.
//!
//! `POST /runs/{id}/pull_request` records a `pull_request.creation_requested`
//! event and returns 202; this supervisor finds pending creations (including
//! after a server restart), runs them under a bounded worker pool, and
//! records a durable success or failure result.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use fabro_store::platform_records::{
    PlatformRecord, PullRequestCreatedRecord, PullRequestFailedRecord,
};
use fabro_types::{PullRequestCreation, PullRequestCreationId, RunId};
use tokio::task::{self, JoinHandle};
use tokio::time;
use tracing::{Instrument as _, info_span, warn};

use super::fork_bounded_work_supervisor::{
    BoundedWorkConfig, ScanFn, WorkerFn, can_dispatch, run_bounded_work_supervisor,
};
use super::handler::pull_requests::{
    RunPrInputs, load_server_github_credentials, server_github_context,
};
use super::{AppState, pull_request, run_records};

const PULL_REQUEST_CREATION_TIMEOUT: Duration = Duration::from_mins(10);
const PULL_REQUEST_CREATION_SCAN_INTERVAL: Duration = Duration::from_secs(30);
const MAX_CONCURRENT_PULL_REQUEST_CREATIONS: usize = 4;
/// Waiting creations at most; the scan re-offers what does not fit.
pub(crate) const PULL_REQUEST_CREATION_QUEUE_CAPACITY: usize =
    MAX_CONCURRENT_PULL_REQUEST_CREATIONS * 4;

impl AppState {
    pub(super) fn enqueue_pull_request_creation(
        &self,
        run_id: RunId,
        requested_at: chrono::DateTime<chrono::Utc>,
    ) -> bool {
        self.pull_request_creation_work
            .enqueue(run_id, requested_at)
    }
}

async fn append_pull_request_creation_failure(
    state: &AppState,
    run_id: &RunId,
    creation_id: PullRequestCreationId,
    error: String,
) -> anyhow::Result<()> {
    let still_pending = run_records::projection(state, *run_id)
        .await?
        .is_some_and(|projection| is_pending_creation(&projection, creation_id));
    if !still_pending {
        return Ok(());
    }
    run_records::append(
        state,
        *run_id,
        PlatformRecord::PullRequestFailed(PullRequestFailedRecord {
            creation_id: Some(creation_id),
            error,
        }),
    )
    .await?;
    Ok(())
}

fn is_pending_creation(
    projection: &fabro_store::RunProjection,
    creation_id: PullRequestCreationId,
) -> bool {
    projection
        .pull_request_creation
        .as_ref()
        .is_some_and(|creation| creation.id == creation_id && creation.is_pending())
}

pub(in crate::server) async fn process_pull_request_creation(
    state: Arc<AppState>,
    run_id: RunId,
) -> anyhow::Result<()> {
    let _create_guard = state.pull_request_creation_work.locks().lock(run_id).await;
    let Some(run_state) = run_records::projection(&state, run_id).await? else {
        return Ok(());
    };
    let Some(creation) = run_state
        .pull_request_creation
        .as_ref()
        .filter(|creation| creation.is_pending())
        .cloned()
    else {
        return Ok(());
    };

    match attempt_pull_request_creation(&state, &run_id, &run_state, &creation).await? {
        Ok(()) => Ok(()),
        Err(error) => {
            append_pull_request_creation_failure(&state, &run_id, creation.id, error).await
        }
    }
}

/// One end-to-end creation attempt. The inner `Err` is a durable creation
/// failure for the caller to record; the inner `Ok` covers success and
/// shutdown-interrupted attempts (which stay pending). The outer `Err` is an
/// infrastructure failure — nothing was recorded, so the supervisor may retry.
async fn attempt_pull_request_creation(
    state: &AppState,
    run_id: &RunId,
    run_state: &fabro_store::RunProjection,
    creation: &PullRequestCreation,
) -> anyhow::Result<Result<(), String>> {
    let inputs = match RunPrInputs::extract(run_state, creation.force) {
        Ok(inputs) => inputs,
        Err(err) => return Ok(Err(err.detail().to_string())),
    };
    let creds = match load_server_github_credentials(state).await {
        Ok(creds) => creds,
        Err(err) => return Ok(Err(err.detail().to_string())),
    };
    let github = match server_github_context(state, &creds) {
        Ok(github) => github,
        Err(err) => return Ok(Err(err.detail().to_string())),
    };
    let catalog = state.catalog();
    // The run's `[run.pull_request]` settings shape the creation
    // (fabro-ac40): a workflow that asks for a ready (non-draft) PR with
    // auto-merge gets one, the defaults stay a draft without auto-merge.
    let pr_settings = run_state.spec.settings.run.pull_request.clone();
    let draft = pr_settings.as_ref().is_none_or(|settings| settings.draft);
    let auto_merge = pr_settings
        .as_ref()
        .filter(|settings| settings.auto_merge)
        .map(|settings| pull_request::AutoMergeOptions {
            merge_strategy: settings.merge_strategy,
        });
    let request = pull_request::OpenPullRequestRequest {
        github,
        origin_url: &inputs.normalized_origin,
        base_branch: inputs.base_branch,
        head_branch: inputs.run_branch,
        expected_head_sha: inputs.final_git_sha,
        goal: inputs.goal,
        diff: inputs.diff,
        model: &creation.model,
        draft,
        auto_merge,
        llm_source: Arc::clone(&state.llm_source),
        catalog,
        conclusion: Some(inputs.conclusion),
        run_state: Some(run_state),
    };
    let shutdown = state.shutdown_token();
    let result = tokio::select! {
        () = shutdown.cancelled() => return Ok(Ok(())),
        result = time::timeout(PULL_REQUEST_CREATION_TIMEOUT, pull_request::open_pull_request(request)) => result,
    };
    let created_pull_request = match result {
        Ok(Ok(created)) => created,
        Ok(Err(err)) => return Ok(Err(err)),
        Err(_) => {
            return Ok(Err(format!(
                "Pull request creation timed out after {} minutes.",
                PULL_REQUEST_CREATION_TIMEOUT.as_secs() / 60
            )));
        }
    };

    let still_pending = run_records::projection(state, *run_id)
        .await?
        .is_some_and(|projection| {
            projection.pull_request.is_none() && is_pending_creation(&projection, creation.id)
        });
    if still_pending {
        let link = &created_pull_request.link;
        run_records::append(
            state,
            *run_id,
            PlatformRecord::PullRequestCreated(PullRequestCreatedRecord {
                number: link.number,
                owner: link.owner.clone(),
                repo: link.repo.clone(),
                html_url: link.html_url(),
                head_sha: Some(inputs.final_git_sha.to_string()),
                draft,
                operation: None,
            }),
        )
        .await?;
    }
    Ok(Ok(()))
}

pub(crate) fn spawn_pull_request_creation_supervisor(state: Arc<AppState>) -> JoinHandle<()> {
    let scan_state = Arc::clone(&state);
    let scan: ScanFn = Arc::new(
        move |active: &HashMap<task::Id, RunId>, failures: &HashMap<RunId, u32>| {
            let state = Arc::clone(&scan_state);
            Box::pin(async move {
                recover_pending_pull_request_creations(&state, active, failures).await
            })
        },
    );
    let worker_state = Arc::clone(&state);
    let worker: WorkerFn = Arc::new(move |run_id| {
        let state = Arc::clone(&worker_state);
        Box::pin(
            process_pull_request_creation(state, run_id)
                .instrument(info_span!("pull_request_creation", run_id = %run_id)),
        )
    });
    tokio::spawn(
        async move {
            run_bounded_work_supervisor(
                state.shutdown_token(),
                &state.pull_request_creation_work,
                BoundedWorkConfig {
                    concurrency:   MAX_CONCURRENT_PULL_REQUEST_CREATIONS,
                    scan_interval: PULL_REQUEST_CREATION_SCAN_INTERVAL,
                },
                "pull_request_creation",
                scan,
                worker,
            )
            .await;
        }
        .instrument(info_span!("pull_request_creation_supervisor")),
    )
}

pub(super) async fn recover_pending_pull_request_creations(
    state: &AppState,
    active: &HashMap<task::Id, RunId>,
    failures: &HashMap<RunId, u32>,
) -> anyhow::Result<()> {
    let candidates = state
        .stores
        .run_summaries
        .list_pull_request_creation_candidate_run_ids()
        .await?;
    let candidate_count = candidates.len();
    let mut pending = Vec::new();
    let mut load_errors = 0_usize;

    for run_id in candidates {
        if !can_dispatch(&run_id, active, failures) {
            continue;
        }
        let projection = match run_records::projection(state, run_id).await {
            Ok(Some(projection)) => projection,
            Ok(None) => continue,
            Err(error) => {
                load_errors += 1;
                warn!(%run_id, %error, "Failed to load pull request creation candidate");
                continue;
            }
        };
        let Some(creation) = projection
            .pull_request_creation
            .as_ref()
            .filter(|creation| creation.is_pending())
        else {
            continue;
        };
        pending.push((creation.requested_at, run_id));
    }

    pending.sort_unstable();
    let pending_count = pending.len();
    let enqueued = pending
        .into_iter()
        .filter(|(requested_at, run_id)| {
            state.enqueue_pull_request_creation(*run_id, *requested_at)
        })
        .count();
    tracing::debug!(
        candidate_count,
        pending_count,
        enqueued,
        load_errors,
        "Recovered pending pull request creations"
    );
    Ok(())
}
