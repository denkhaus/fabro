//! The platform's publish of a finished run's branch (fabro-ac40).
//!
//! The petri rework dropped the legacy engine's run-branch push: a
//! successful run's work stays in the server's checkpoint (the snapshot
//! repositories and the `run.diff` blob), and the standalone runner does
//! no Git operations by design. This supervisor closes the gap from the
//! platform side, durably:
//!
//! - a run that reached terminal success with `[run.run_branch] push` gets its
//!   EXACT final commit (the `run.diff` head) pushed from the run's snapshot
//!   repository to the origin under its run branch (`fabro/run/<id>`),
//!   authenticated with the server's GitHub credentials — the same push the
//!   manual bridge performed, now in-process and idempotent (a retry of an
//!   already-pushed branch is "everything up-to-date");
//! - the outcome is a `run.branch_published` platform record: published,
//!   skipped (with a machine-readable reason), or terminally failed after
//!   bounded retries. Any outcome settles the debt, so the candidate set stays
//!   bounded;
//! - when the run's `[run.pull_request] enabled` is set, a successful publish
//!   requests the pull request itself, exactly as `POST
//!   /runs/{id}/pull_request` does: a `pull_request.requested` record the pull
//!   request supervisor picks up.
//!
//! Candidates come from a store scan (succeeded runs with a repository,
//! no outcome record, finished after a boot-time cutoff that keeps
//! pre-feature backlogs untouched) plus the projector's signals, so a
//! run finishing while the server lives is published without waiting
//! for the scan interval, and a run that finished during a restart is
//! picked up by the scan's lookback.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, bail};
use chrono::{DateTime, Utc};
use fabro_config::Storage;
use fabro_store::RunProjection;
use fabro_store::platform_records::{
    PlatformRecord, PlatformRecordKind, PullRequestRequestedRecord, RunBranchPublishOutcome,
    RunBranchPublishedRecord, RunLifecycleKind, RunLifecycleRecord, RunNoticeRecord,
};
use fabro_types::{
    BlockedReason, PUBLISH_SWEEP_SOURCE, PullRequestCreationId, RunId, RunNoticeCode,
    RunNoticeLevel, RunStatus, SuccessReason,
};
use tokio::process::Command as TokioCommand;
use tokio::sync::broadcast::error::RecvError;
use tokio::task::{self, JoinHandle};
use tokio::{fs, time};
use tracing::{Instrument as _, info, info_span, warn};

use super::fork_bounded_work_supervisor::{
    BoundedWorkConfig, ScanFn, WorkerFn, can_dispatch, run_bounded_work_supervisor,
};
use super::{AppState, run_records};

/// How often the scan re-reads the store for publish candidates.
pub(crate) const PUBLISH_SCAN_INTERVAL: Duration = Duration::from_secs(30);
/// How far back a booting server adopts finished runs: a run that
/// completed within this window before startup is still published, older
/// backlogs are deliberately left alone (fabro-ac40 landed with them).
pub(crate) const PUBLISH_BACKLOG_LOOKBACK: Duration = Duration::from_hours(2);
/// How many runs one scan hands to workers at most.
pub(crate) const PUBLISH_SCAN_LIMIT: u32 = 128;
/// Publishes waiting for a worker at most; the store scan re-offers what
/// does not fit.
pub(crate) const PUBLISH_QUEUE_CAPACITY: usize = MAX_CONCURRENT_PUBLISHES * 8;
/// Publishes in flight at once; the work is a local git push, so the
/// bound guards token mints and GitHub pressure, not CPU.
const MAX_CONCURRENT_PUBLISHES: usize = 2;
/// Push attempts before a publish is recorded terminally failed —
/// replication lag and transient git failures get their chance, matching
/// the pull request creation budget.
const PUBLISH_ATTEMPTS: u32 = 3;
const PUBLISH_RETRY_DELAY: Duration = Duration::from_secs(2);
/// How long the in-place transient retry waits before its one extra
/// push: the GitHub 5xx window (the "Internal Server Error" rejection
/// class, denkhaus/work#1952) outlives the fast attempt budget's short
/// backoffs, so the publish takes one delayed shot before it gives up
/// and strands the run.
const PUBLISH_TRANSIENT_RETRY_DELAY: Duration = Duration::from_secs(30);

/// Whether a push failure reads as a transient upstream error — the
/// GitHub 5xx rejection and connection-failure class. The in-place
/// retry takes one more shot at these before the publish gives up.
fn push_error_is_transient(error: &str) -> bool {
    const MARKERS: [&str; 12] = [
        "error: 502",
        "error: 503",
        "error: 504",
        "http 502",
        "http 503",
        "http 504",
        "bad gateway",
        "service unavailable",
        "gateway timeout",
        "internal server error",
        "connection reset by peer",
        "could not resolve host",
    ];
    let lower = error.to_ascii_lowercase();
    MARKERS.iter().any(|marker| lower.contains(marker))
}

/// Push permission the minted installation token requests.
fn push_permissions() -> serde_json::Value {
    serde_json::json!({ "contents": "write" })
}

impl AppState {
    pub(super) fn enqueue_run_publish(&self, run_id: RunId) -> bool {
        self.run_publish_work.enqueue(run_id, Utc::now())
    }

    /// The lane's scan interval: a test-support build honors the
    /// injected override (the loop test settles within seconds,
    /// denkhaus/work#2313); production always takes the constant.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn run_publish_scan_interval_or_default(&self) -> Duration {
        self.run_publish_scan_interval_override
            .unwrap_or(PUBLISH_SCAN_INTERVAL)
    }

    /// The production twin: no override field exists outside test
    /// builds, so the constant is the whole answer.
    #[cfg(not(any(test, feature = "test-support")))]
    pub(crate) fn run_publish_scan_interval_or_default(&self) -> Duration {
        let _ = self;
        PUBLISH_SCAN_INTERVAL
    }
}

/// The snapshots directory of a run: its scratch root's `petri`
/// subdirectory, where the checkpoint hooks publish every workspace's
/// bare snapshot repository.
pub(crate) fn snapshots_dir(state: &AppState, run_id: &RunId) -> PathBuf {
    Storage::new(state.server_storage_dir())
        .run_scratch(run_id)
        .root()
        .join("petri")
        .join("snapshots")
}

/// The snapshot repository under `dir` that holds `head_sha`, if any:
/// each candidate is probed with `git cat-file -e`.
pub(crate) async fn find_snapshot_repository(dir: &Path, head_sha: &str) -> Option<PathBuf> {
    let mut entries = fs::read_dir(dir).await.ok()?;
    let mut repositories = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        if path.extension().is_some_and(|extension| extension == "git") && path.is_dir() {
            repositories.push(path);
        }
    }
    for repository in repositories {
        let output = TokioCommand::new("git")
            .arg("--git-dir")
            .arg(&repository)
            .args(["cat-file", "-e", &format!("{head_sha}^{{commit}}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
        if matches!(output, Ok(status) if status.success()) {
            return Some(repository);
        }
    }
    None
}

/// Push `head_sha` from the snapshot repository to the origin under the
/// run branch, authenticated through the credential helper so the token
/// never appears in argv, the URL, or rendered errors. Shared with the
/// resolve push door, which pushes from its own scratch repository the
/// same way (ADR-0047).
pub(in crate::server) async fn push_snapshot_commit(
    repository: &Path,
    origin_url: &str,
    head_sha: &str,
    run_branch: &str,
    token: &str,
) -> Result<(), String> {
    let refspec = format!("{head_sha}:refs/heads/{run_branch}");
    let mut command = TokioCommand::new("git");
    fabro_github::apply_probe_git_env(&mut command, token);
    let output = command
        .arg("--git-dir")
        .arg(repository)
        .args(["push", origin_url, &refspec])
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|err| format!("spawning git push failed: {err}"))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    Err(format!(
        "git push failed (exit {}): {}",
        output.status.code().unwrap_or(-1),
        stderr.trim()
    ))
}

/// The origin's current branch head, or `None` when the branch does not
/// exist. The token travels only through the credential-helper
/// environment, never argv or URL. Shared by the publish sweep's strand
/// check (denkhaus/work#1952). The error is internal transport (the
/// error-handling strategy): only the outcome RECORD projects it into a
/// rendered message.
pub(in crate::server) async fn origin_branch_head(
    https_origin: &str,
    token: &str,
    run_branch: &str,
) -> anyhow::Result<Option<String>> {
    let refspec = format!("refs/heads/{run_branch}");
    let mut command = TokioCommand::new("git");
    fabro_github::apply_probe_git_env(&mut command, token);
    let output = command
        .args(["ls-remote", https_origin, &refspec])
        .stdin(Stdio::null())
        .output()
        .await
        .context("spawning git ls-remote failed")?;
    if !output.status.success() {
        bail!(
            "git ls-remote failed (exit {}): {}",
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(stdout
        .lines()
        .next()
        .and_then(|line| line.split('\t').next())
        .map(str::trim)
        .map(str::to_string)
        .filter(|sha| !sha.is_empty()))
}

/// Why a push token could not be minted: the integration is not
/// configured at all (a skip), or minting failed (a fault).
pub(in crate::server) enum TokenMint {
    Unavailable,
    Failed(String),
}

/// The GitHub token a push authenticates with: the server's credentials
/// resolve a bearer token scoped to the repository with contents write.
/// Returns the normalized https origin beside it. Shared with the
/// resolve push door (ADR-0047) — one credential source for every
/// server-side push.
pub(in crate::server) async fn mint_push_token(
    state: &AppState,
    origin_url: &str,
) -> Result<(String, String), TokenMint> {
    let settings = state.server_settings();
    let creds = state
        .github_credentials(&settings.server.integrations.github)
        .await
        .map_err(|err| TokenMint::Failed(err.to_string()))?
        .ok_or(TokenMint::Unavailable)?;
    let https_url = fabro_github::ssh_url_to_https(origin_url);
    let client = state
        .http_client()
        .map_err(|err| TokenMint::Failed(err.to_string()))?;
    // The owner/repo tuple only matters where the resolution MINTS a
    // token (the App integration needs the repository scope); a static
    // token (Pat, Installation) resolves against ANY origin — the token
    // rides the credential-helper environment and the forge answers —
    // so its pair stays empty by contract, never silently.
    let (owner, repo) = if creds.mints_installation_token() {
        fabro_github::parse_github_owner_repo(&https_url)
            .map_err(|err| TokenMint::Failed(format!("{err:#}")))?
    } else {
        (String::new(), String::new())
    };
    let verb = if owner.is_empty() {
        "resolving"
    } else {
        "minting"
    };
    let token = creds
        .resolve_bearer_token(
            &client,
            &owner,
            &repo,
            state.github_api_base_url.as_str(),
            push_permissions(),
        )
        .await
        .map_err(|err| TokenMint::Failed(format!("{verb} a push token failed: {err:#}")))?;
    Ok((https_url, token))
}

/// What the publish owes for a run, decided from its projection.
#[derive(Debug)]
enum PublishDecision<'a> {
    /// The run has not reached terminal success yet: nothing is decided
    /// and nothing is recorded — the scan revisits it when it has.
    Wait,
    /// Push the final commit from the snapshot repository.
    Push {
        origin_url: &'a str,
        run_branch: &'a str,
        head_sha:   &'a str,
    },
    /// Nothing to do; `reason` names why, machine-readably.
    Skip { reason: &'static str },
}

fn decide_publish(run_state: &RunProjection) -> PublishDecision<'_> {
    let Some(conclusion) = run_state.conclusion.as_ref() else {
        return PublishDecision::Wait;
    };
    if !conclusion.status.is_successful() {
        // A run that finished any other way owes nothing; one still
        // running is not decided here at all.
        return if run_state.status.is_terminal() {
            PublishDecision::Skip {
                reason: "run_not_successful",
            }
        } else {
            PublishDecision::Wait
        };
    }
    let settings = &run_state.spec.settings.run;
    if !settings.run_branch.push {
        return PublishDecision::Skip {
            reason: "run_branch_push_disabled",
        };
    }
    let Some(origin_url) = run_state.spec.repo_origin_url() else {
        return PublishDecision::Skip {
            reason: "no_repo_origin",
        };
    };
    let Some(run_branch) = run_state
        .start
        .as_ref()
        .and_then(|start| start.run_branch.as_deref())
    else {
        return PublishDecision::Skip {
            reason: "no_run_branch",
        };
    };
    let Some(head_sha) = conclusion
        .final_git_commit_sha
        .as_deref()
        .filter(|sha| !sha.trim().is_empty())
    else {
        return PublishDecision::Skip {
            reason: "no_final_commit",
        };
    };
    let diff_empty = conclusion
        .diff
        .patch
        .as_deref()
        .is_none_or(|patch| patch.trim().is_empty());
    if diff_empty {
        return PublishDecision::Skip {
            reason: "empty_diff",
        };
    }
    PublishDecision::Push {
        origin_url,
        run_branch,
        head_sha,
    }
}

/// Whether the committed projection shows the run finished successfully:
/// the precondition for doing any publish work at all.
fn terminally_green(run_state: &RunProjection) -> bool {
    run_state
        .conclusion
        .as_ref()
        .is_some_and(|conclusion| conclusion.status.is_successful())
}

/// Whether the run already carries a publish outcome record.
async fn publish_settled(state: &AppState, run_id: &RunId) -> anyhow::Result<bool> {
    Ok(!state
        .stores
        .run_summaries
        .platform_records()
        .read_kind(run_id, PlatformRecordKind::RunBranchPublished)
        .await?
        .is_empty())
}

/// Publish one run's branch, or record why that is not owed. The outer
/// `Err` is an infrastructure failure the supervisor may retry; the
/// outcome record makes the publish itself durable either way.
pub(super) async fn process_run_publish(state: &AppState, run_id: RunId) -> anyhow::Result<()> {
    // The cheap precheck reads the committed projection without waiting
    // on the projector: a run that is not terminally green yet — the
    // common case for a live run's signals — is left entirely alone, so
    // the worker never spins on a settle or writes an early outcome.
    match state
        .stores
        .run_summaries
        .load_petri_projection(&run_id)
        .await
    {
        Ok(Some(committed)) if terminally_green(&committed) => {}
        Ok(_) => return Ok(()),
        Err(err) => return Err(err.into()),
    }
    let _publish_guard = state.run_publish_work.locks().lock(run_id).await;
    if publish_settled(state, &run_id).await? {
        return Ok(());
    }
    let Some(run_state) = run_records::projection(state, run_id).await? else {
        return Ok(());
    };
    // The projection load waited for the projector; a concurrent worker
    // may have settled the run in between.
    if publish_settled(state, &run_id).await? {
        return Ok(());
    }
    publish_from_projection(state, &run_state, run_id).await
}

/// The decide-push-record tail of a publish: decide from the settled
/// projection, push with attempts, append the outcome record, request
/// the pull request on success. Shared by the supervisor's worker and
/// the publish sweep's re-drive (denkhaus/work#1952). The caller owns
/// the run's publish lock and its precheck doors.
async fn publish_from_projection(
    state: &AppState,
    run_state: &RunProjection,
    run_id: RunId,
) -> anyhow::Result<()> {
    let recorded_branch = || {
        run_state
            .start
            .as_ref()
            .and_then(|start| start.run_branch.clone())
            .unwrap_or_default()
    };
    let recorded_sha = || {
        run_state
            .conclusion
            .as_ref()
            .and_then(|conclusion| conclusion.final_git_commit_sha.clone())
            .unwrap_or_default()
    };
    let (run_branch, head_sha, outcome) = match decide_publish(run_state) {
        PublishDecision::Wait => return Ok(()),
        PublishDecision::Skip { reason } => {
            info!(run_id = %run_id, reason, "Run branch publish skipped");
            (
                recorded_branch(),
                recorded_sha(),
                RunBranchPublishOutcome::Skipped {
                    reason: reason.to_string(),
                },
            )
        }
        PublishDecision::Push {
            origin_url,
            run_branch,
            head_sha,
        } => {
            let outcome =
                push_with_attempts(state, &run_id, origin_url, run_branch, head_sha).await;
            (run_branch.to_string(), head_sha.to_string(), outcome)
        }
    };
    let published = matches!(outcome, RunBranchPublishOutcome::Published);
    run_records::append(
        state,
        run_id,
        PlatformRecord::RunBranchPublished(RunBranchPublishedRecord {
            run_branch,
            head_sha,
            outcome,
        }),
    )
    .await?;
    if published {
        request_pull_request_if_enabled(state, &run_id).await;
    }
    Ok(())
}

/// The bounded push: attempts with a short backoff, the last error in
/// the terminal failure.
async fn push_with_attempts(
    state: &AppState,
    run_id: &RunId,
    origin_url: &str,
    run_branch: &str,
    head_sha: &str,
) -> RunBranchPublishOutcome {
    let Some(repository) = find_snapshot_repository(&snapshots_dir(state, run_id), head_sha).await
    else {
        return RunBranchPublishOutcome::Failed {
            error: format!(
                "no snapshot repository under the run's scratch holds commit {head_sha}"
            ),
        };
    };
    let (https_origin, token) = match mint_push_token(state, origin_url).await {
        Ok(minted) => minted,
        Err(TokenMint::Unavailable) => {
            return RunBranchPublishOutcome::Skipped {
                reason: "github_credentials_unavailable".to_string(),
            };
        }
        Err(TokenMint::Failed(error)) => return RunBranchPublishOutcome::Failed { error },
    };
    push_with_budget(
        &repository,
        &https_origin,
        head_sha,
        run_branch,
        &token,
        run_id,
        PUBLISH_RETRY_DELAY,
        PUBLISH_TRANSIENT_RETRY_DELAY,
    )
    .await
}

/// The push budget itself: the fast retry backoff, then the transient
/// complement's one delayed extra attempt (denkhaus/work#1952). The
/// delays are parameters so tests compress the clock; production takes
/// the module constants.
async fn push_with_budget(
    repository: &Path,
    https_origin: &str,
    head_sha: &str,
    run_branch: &str,
    token: &str,
    run_id: &RunId,
    retry_delay: Duration,
    transient_delay: Duration,
) -> RunBranchPublishOutcome {
    for attempt in 1..PUBLISH_ATTEMPTS {
        match push_snapshot_commit(repository, https_origin, head_sha, run_branch, token).await {
            Ok(()) => return published(run_id, run_branch, head_sha),
            Err(error) => {
                warn!(
                    run_id = %run_id,
                    attempt,
                    error = ?error,
                    "Run branch push failed; retrying after a short backoff"
                );
                time::sleep(retry_delay).await;
            }
        }
    }
    match push_snapshot_commit(repository, https_origin, head_sha, run_branch, token).await {
        Ok(()) => published(run_id, run_branch, head_sha),
        // The transient complement (denkhaus/work#1952): a GitHub 5xx
        // window outlives the fast budget — one in-place retry after a
        // window-scale delay, then the failure is terminal.
        Err(error) if push_error_is_transient(&error) => {
            warn!(
                run_id = %run_id,
                error = ?error,
                "Run branch push failed with a transient error; one in-place retry after a longer window"
            );
            time::sleep(transient_delay).await;
            match push_snapshot_commit(repository, https_origin, head_sha, run_branch, token).await
            {
                Ok(()) => published(run_id, run_branch, head_sha),
                Err(error) => RunBranchPublishOutcome::Failed { error },
            }
        }
        Err(error) => RunBranchPublishOutcome::Failed { error },
    }
}

fn published(run_id: &RunId, run_branch: &str, head_sha: &str) -> RunBranchPublishOutcome {
    info!(
        run_id = %run_id,
        run_branch,
        head_sha,
        "Run branch published: the final commit pushed to the origin"
    );
    RunBranchPublishOutcome::Published
}

// ── The publish strand sweep (denkhaus/work#1952)
// ──────────────────────────────────────
//
// The reconciler's cadence calls [`redrive_stranded_run`] for every run
// whose branch publish is stranded: a terminal success whose latest
// publish outcome is a failure (the first drive gave up on it), and the
// runs this sweep's breaker parked. The machinery — the push site, the
// records, the park flip — lives here beside the supervisor it
// complements; the arm in `work_reconciler` owns the cadence and the
// report.

/// How many failed re-drives open the breaker: the run flips to the
/// publish park and the sweep drops to the low cadence for it.
const PUBLISH_REDRIVE_FAILURE_LIMIT: u32 = 3;
/// How long a publish-parked run waits before its next re-drive: the
/// breaker's low cadence. A strand the breaker has not opened yet
/// re-drives on the reconciler's own pass interval.
const PUBLISH_PARK_RETRY: Duration = Duration::from_hours(1);

/// Per-run re-drive bookkeeping (denkhaus/work#1952): the consecutive
/// failed re-drives of a strand (the breaker), and the earliest instant
/// the run may be re-driven again (the parked cadence). The reconciler
/// keeps no other per-run state; like the label-GC schedule, the
/// schedule lives beside the pass in the app state.
#[derive(Debug, Default)]
pub(crate) struct PublishSweepSchedule {
    runs: Mutex<HashMap<RunId, PublishSweepRun>>,
}

/// One run's breaker state.
#[derive(Debug, Clone, Copy, Default)]
struct PublishSweepRun {
    /// Consecutive failed re-drives since the last success.
    failures:        u32,
    /// Earliest instant the run may be re-driven again; `None` re-drives
    /// on every pass.
    next_attempt_at: Option<DateTime<Utc>>,
}

impl PublishSweepSchedule {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<RunId, PublishSweepRun>> {
        // A panic in the short critical section poisons the lock; the
        // map is a cadence cache, so the last intact state is the right
        // thing to keep serving.
        self.runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether the run may be re-driven at `now`.
    fn is_due(&self, run_id: RunId, now: DateTime<Utc>) -> bool {
        self.lock()
            .get(&run_id)
            .is_none_or(|run| run.next_attempt_at.is_none_or(|at| now >= at))
    }

    /// Count one failed re-drive at `now`. `parked` schedules the next
    /// re-drive at the low cadence (the run flipped, or was flipped
    /// earlier); an un-flipped strand retries on the next pass. Returns
    /// the failure count after the increment.
    fn record_failure(&self, run_id: RunId, now: DateTime<Utc>, parked: bool) -> u32 {
        let mut runs = self.lock();
        let run = runs.entry(run_id).or_default();
        run.failures = run.failures.saturating_add(1);
        run.next_attempt_at = parked.then(|| now + PUBLISH_PARK_RETRY);
        run.failures
    }

    /// Schedule the run's next re-drive at the parked cadence without
    /// touching its breaker count: the flip path's follow-up.
    fn schedule_park_retry(&self, run_id: RunId, now: DateTime<Utc>) {
        if let Some(run) = self.lock().get_mut(&run_id) {
            run.next_attempt_at = Some(now + PUBLISH_PARK_RETRY);
        }
    }

    /// A successful re-drive: the breaker resets and the run re-drives
    /// on the pass cadence again.
    fn record_success(&self, run_id: RunId) {
        self.lock().remove(&run_id);
    }
}

/// What one re-drive pass decided for a stranded run.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum PublishRedrive {
    /// The strand is gone: the final commit is on the origin under the
    /// run branch — pushed by this drive, or found there already (the
    /// out-of-band bridge). `restored` names a run the sweep's park
    /// channel resumed to succeeded.
    Published { restored: bool },
    /// The breaker opened: the run flipped to the publish park.
    Parked,
    /// Nothing to do this pass: not due, decision skipped, credentials
    /// unavailable, or an origin branch that moved under a human hand.
    Idle,
}

/// Whether the projection stands in the sweep's park shape. A run the
/// sweep parked is `Blocked { parked }` with a green conclusion — the
/// engine's deadlock parks carry failed conclusions, so the terminal
/// precheck never reaches them.
fn is_publish_parked(run_state: &RunProjection) -> bool {
    matches!(run_state.status, RunStatus::Blocked {
        blocked_reason: BlockedReason::Parked,
    })
}

/// Re-drive one stranded run's branch publish (denkhaus/work#1952).
///
/// The CHECK: the run is terminal success (the cheap committed
/// projection read), names its run branch (the decision needs one), and
/// the origin branch is missing — the forge read, one `git ls-remote`
/// per candidate per pass. A branch that already carries the expected
/// head (the out-of-band bridge) heals the record instead of pushing; a
/// branch that moved under a human hand is left alone.
///
/// The ACTION: the publish's own machinery re-pushes the final commit
/// from the snapshot repository. On a failure that reaches the breaker
/// limit, the run flips to the publish park (`Blocked { parked }`, the
/// failure as the cause) — resumable, because the parked set stays on
/// the sweep at the low cadence and a successful re-drive restores the
/// succeeded verdict.
///
/// The VISIBILITY: the strand is named once per episode as a
/// `run.notice` record on the run's stream; every drive appends its
/// outcome record.
pub(super) async fn redrive_stranded_run(
    state: &AppState,
    run_id: RunId,
) -> anyhow::Result<PublishRedrive> {
    let now = Utc::now();
    if !state.run_publish_sweep.is_due(run_id, now) {
        return Ok(PublishRedrive::Idle);
    }
    // The same cheap precheck the supervisor's worker takes: only a
    // terminally green run is re-driven. A parked run's conclusion
    // stays green, so the parked retry set passes this door.
    match state
        .stores
        .run_summaries
        .load_petri_projection(&run_id)
        .await
    {
        Ok(Some(committed)) if terminally_green(&committed) => {}
        Ok(_) => return Ok(PublishRedrive::Idle),
        Err(err) => return Err(err.into()),
    }
    let _publish_guard = state.run_publish_work.locks().lock(run_id).await;
    let Some(run_state) = run_records::projection(state, run_id).await? else {
        return Ok(PublishRedrive::Idle);
    };
    let PublishDecision::Push {
        origin_url,
        run_branch,
        head_sha,
    } = decide_publish(&run_state)
    else {
        // A skip decision has no strand to heal: the first drive would
        // have recorded Skipped, not Failed.
        return Ok(PublishRedrive::Idle);
    };
    let parked = is_publish_parked(&run_state);
    let (https_origin, token) = match mint_push_token(state, origin_url).await {
        Ok(minted) => minted,
        // No GitHub integration configured: the sweep cannot even read
        // the origin; the next pass asks again.
        Err(TokenMint::Unavailable) => return Ok(PublishRedrive::Idle),
        Err(TokenMint::Failed(error)) => {
            return fail_redrive(state, run_id, run_branch, &error, parked).await;
        }
    };
    match origin_branch_head(&https_origin, &token, run_branch).await {
        Err(error) => {
            // An unreadable forge state is no basis to act on: skip the
            // pass without counting a drive that never happened.
            warn!(
                run_id = %run_id,
                error = ?error,
                "publish sweep: reading the origin branch failed"
            );
            Ok(PublishRedrive::Idle)
        }
        Ok(Some(current_head)) if current_head == head_sha => {
            // The publish's goal already holds on the origin — the
            // out-of-band bridge healed the strand. Settle the debt so
            // the run leaves the sweep, and resume a parked run.
            info!(
                run_id = %run_id,
                run_branch = %run_branch,
                head_sha,
                "publish sweep: the run branch is already on the origin at the expected head"
            );
            record_publish_settled(state, run_id, run_branch, head_sha, parked).await?;
            Ok(PublishRedrive::Published { restored: parked })
        }
        Ok(Some(_foreign_head)) => {
            // The origin branch exists at another head: a human moved
            // it; the sweep does not fight that.
            Ok(PublishRedrive::Idle)
        }
        Ok(None) => {
            // The strand is real: the origin branch is missing. Name it
            // once per episode, then re-drive the publish.
            notice_strand_once(state, run_id, run_branch).await;
            match push_with_attempts(state, &run_id, origin_url, run_branch, head_sha).await {
                RunBranchPublishOutcome::Published => {
                    state.run_publish_sweep.record_success(run_id);
                    record_publish_settled(state, run_id, run_branch, head_sha, parked).await?;
                    Ok(PublishRedrive::Published { restored: parked })
                }
                RunBranchPublishOutcome::Skipped { reason } => {
                    info!(
                        run_id = %run_id,
                        reason = %reason,
                        "publish sweep: the re-drive skipped"
                    );
                    Ok(PublishRedrive::Idle)
                }
                RunBranchPublishOutcome::Failed { error } => {
                    fail_redrive(state, run_id, run_branch, &error, parked).await
                }
            }
        }
    }
}

/// One failed re-drive: count it on the breaker, and flip the run to the
/// publish park once the limit is reached — a succeeded run only; a
/// flipped run stays parked (its own retry schedule owns the rest).
async fn fail_redrive(
    state: &AppState,
    run_id: RunId,
    run_branch: &str,
    error: &str,
    parked: bool,
) -> anyhow::Result<PublishRedrive> {
    let now = Utc::now();
    let failures = state.run_publish_sweep.record_failure(run_id, now, parked);
    let flip_due = !parked && failures >= PUBLISH_REDRIVE_FAILURE_LIMIT;
    warn!(
        run_id = %run_id,
        run_branch = %run_branch,
        failures,
        error = ?error,
        "publish sweep: the re-drive failed"
    );
    if flip_due {
        flip_to_publish_park(state, run_id, run_branch, error).await?;
        // From now on the parked run retries at the low cadence, not on
        // the next pass.
        state.run_publish_sweep.schedule_park_retry(run_id, now);
        return Ok(PublishRedrive::Parked);
    }
    Ok(PublishRedrive::Idle)
}

/// The park flip: a `blocked` lifecycle transition to the parked shape
/// with the publish failure as the cause, folded against the transition
/// matrix's publish channel. The blocked column carries the run from
/// here on; a later successful re-drive resumes it to succeeded.
async fn flip_to_publish_park(
    state: &AppState,
    run_id: RunId,
    run_branch: &str,
    error: &str,
) -> anyhow::Result<()> {
    let mut record = RunLifecycleRecord::new(RunLifecycleKind::Blocked);
    record.status = Some(RunStatus::Blocked {
        blocked_reason: BlockedReason::Parked,
    });
    record.reason = Some(format!(
        "the run branch {run_branch} could not be published after \
         {PUBLISH_REDRIVE_FAILURE_LIMIT} re-drives: {error}"
    ));
    record.source = Some(PUBLISH_SWEEP_SOURCE.to_string());
    run_records::lifecycle(state, run_id, record).await?;
    warn!(
        run_id = %run_id,
        run_branch = %run_branch,
        "publish sweep: the run flipped to the publish park"
    );
    Ok(())
}

/// The resume: restore the succeeded verdict a publish park deferred —
/// the succeeded status the run's own stream carries (the flip froze it,
/// FREEZE IS TRUTH keeps the conclusion), written as a `succeeded`
/// lifecycle transition through the publish channel.
async fn restore_from_publish_park(state: &AppState, run_id: RunId) -> anyhow::Result<()> {
    let restored = latest_succeeded_status(state, run_id)
        .await
        .unwrap_or(RunStatus::Succeeded {
            reason: SuccessReason::Completed,
        });
    let mut record = RunLifecycleRecord::new(RunLifecycleKind::Succeeded);
    record.status = Some(restored);
    record.source = Some(PUBLISH_SWEEP_SOURCE.to_string());
    run_records::lifecycle(state, run_id, record).await?;
    info!(
        run_id = %run_id,
        status = %restored,
        "publish sweep: the run resumed from the publish park"
    );
    Ok(())
}

/// The run's latest succeeded lifecycle status: the verdict a publish
/// park restores. `None` when the stream carries no succeeded
/// transition to read.
async fn latest_succeeded_status(state: &AppState, run_id: RunId) -> Option<RunStatus> {
    let records = state
        .stores
        .run_summaries
        .platform_records()
        .read_kind(&run_id, PlatformRecordKind::RunLifecycle)
        .await
        .ok()?;
    records
        .into_iter()
        .rev()
        .find_map(|stored| match stored.record {
            PlatformRecord::RunLifecycle(record)
                if record.transition == RunLifecycleKind::Succeeded =>
            {
                record.status
            }
            _ => None,
        })
}

/// Name the strand on the run's stream, once per EPISODE: a `run.notice`
/// record with the `publish_stranded` code. An episode is the span since
/// the latest successful publish outcome — a heal resets the marker, so
/// a re-strand after a healed publish warns again (the review's spec
/// seat finding). The latest failed outcome record carries the cause the
/// notice quotes.
async fn notice_strand_once(state: &AppState, run_id: RunId, run_branch: &str) {
    let records = state.stores.run_summaries.platform_records();
    let (notices, outcomes) = match tokio::try_join!(
        records.read_kind(&run_id, PlatformRecordKind::RunNotice),
        records.read_kind(&run_id, PlatformRecordKind::RunBranchPublished),
    ) {
        Ok(both) => both,
        Err(error) => {
            warn!(
                run_id = %run_id,
                error = ?error,
                "publish sweep: the notice read failed; naming the strand again"
            );
            (Vec::new(), Vec::new())
        }
    };
    // The episode marker: a strand notice recorded AFTER the latest
    // successful publish. `seq` is the stream order, so "after" reads
    // off the sequence, not the wall clock.
    let settled_seq = outcomes
        .iter()
        .filter_map(|stored| match &stored.record {
            PlatformRecord::RunBranchPublished(published)
                if published.outcome == RunBranchPublishOutcome::Published =>
            {
                Some(stored.seq)
            }
            _ => None,
        })
        .max()
        .unwrap_or(0);
    let named_this_episode = notices.iter().any(|stored| {
        stored.seq > settled_seq
            && matches!(
                &stored.record,
                PlatformRecord::RunNotice(notice)
                    if notice.code == RunNoticeCode::PublishStranded.to_string()
            )
    });
    if named_this_episode {
        return;
    }
    let cause = outcomes
        .iter()
        .rev()
        .find_map(|stored| match &stored.record {
            PlatformRecord::RunBranchPublished(published) => match &published.outcome {
                RunBranchPublishOutcome::Failed { error } => Some(error.clone()),
                _ => None,
            },
            _ => None,
        })
        .unwrap_or_else(|| "the last publish outcome carries no error".to_string());
    let notice = PlatformRecord::RunNotice(RunNoticeRecord {
        level:   RunNoticeLevel::Warn,
        code:    RunNoticeCode::PublishStranded.to_string(),
        message: format!(
            "the run branch {run_branch} is missing on the origin while the run is succeeded: \
             {cause}"
        ),
    });
    if let Err(error) = run_records::append(state, run_id, notice).await {
        warn!(
            run_id = %run_id,
            error = ?error,
            "publish sweep: the strand notice could not be appended"
        );
    }
}

/// Settle a healed or re-published strand: the outcome record (the
/// latest publish outcome is what the stranded query reads), and the
/// resume of a parked run through the publish channel. The pull request
/// follows on success, exactly as the supervisor's publish does.
async fn record_publish_settled(
    state: &AppState,
    run_id: RunId,
    run_branch: &str,
    head_sha: &str,
    parked: bool,
) -> anyhow::Result<()> {
    run_records::append(
        state,
        run_id,
        PlatformRecord::RunBranchPublished(RunBranchPublishedRecord {
            run_branch: run_branch.to_string(),
            head_sha:   head_sha.to_string(),
            outcome:    RunBranchPublishOutcome::Published,
        }),
    )
    .await?;
    if parked {
        restore_from_publish_park(state, run_id).await?;
    }
    request_pull_request_if_enabled(state, &run_id).await;
    Ok(())
}

/// Request the run's pull request the settings ask for, after a
/// successful publish: the same `pull_request.requested` record the
/// `POST /runs/{id}/pull_request` handler appends, handed to the pull
/// request supervisor.
pub(crate) async fn request_pull_request_if_enabled(state: &AppState, run_id: &RunId) {
    let run_state = match run_records::projection(state, *run_id).await {
        Ok(Some(run_state)) => run_state,
        Ok(None) => return,
        Err(err) => {
            warn!(run_id = %run_id, error = ?err, "could not read the run to request its pull request");
            return;
        }
    };
    if !run_state
        .spec
        .settings
        .run
        .pull_request
        .as_ref()
        .is_some_and(|settings| settings.enabled)
    {
        return;
    }
    // The create lock keeps the endpoint and this request from racing on
    // the same append; under it, the projection is the latest word.
    let _create_guard = state.pull_request_creation_work.locks().lock(*run_id).await;
    let Ok(Some(run_state)) = run_records::projection(state, *run_id).await else {
        return;
    };
    // A pull request is a review vehicle for success-terminated runs. A
    // failed run must not open one even when a boundary conclusion
    // remains under the failure (a quota-park SoftStop rewrites the run
    // to Failed; observed: run 01M4KMWYRQDJ54ZSS08NJNH74N — PR #391,
    // auto-merge enabled 6s after the failed exit, for work that never
    // reached tester/reviewer). The pushed run branch stays as the
    // salvage instrument; the manual endpoint's force override is the
    // deliberate salvage-PR path.
    if !matches!(run_state.status, fabro_types::RunStatus::Succeeded { .. }) {
        info!(
            run_id = %run_id,
            status = ?run_state.status,
            "run did not end succeeded — skipping the automatic pull request"
        );
        return;
    }
    if run_state.pull_request.is_some()
        || run_state
            .pull_request_creation
            .as_ref()
            .is_some_and(fabro_types::PullRequestCreation::is_pending)
    {
        return;
    }
    let Some(model) = publish_pr_model(state, &run_state).await else {
        warn!(
            run_id = %run_id,
            "pull request enabled but no model is available for its generation; skipping the automatic request"
        );
        return;
    };
    let creation_id = PullRequestCreationId::new();
    if let Err(err) = run_records::append(
        state,
        *run_id,
        PlatformRecord::PullRequestRequested(PullRequestRequestedRecord {
            creation_id,
            model,
            force: false,
        }),
    )
    .await
    {
        warn!(run_id = %run_id, error = ?err, "could not append the pull request request");
        return;
    }
    let Ok(Some(run_state)) = run_records::projection(state, *run_id).await else {
        return;
    };
    if let Some(creation) = run_state
        .pull_request_creation
        .as_ref()
        .filter(|creation| creation.id == creation_id && creation.is_pending())
    {
        info!(run_id = %run_id, "Publish requested the run's pull request");
        state.enqueue_pull_request_creation(*run_id, creation.requested_at);
        state.notify_pull_request_scheduler();
    }
}

/// The model a publish-requested pull request generates with: the
/// configured `[run.pull_request] model`, else the catalog default.
async fn publish_pr_model(state: &AppState, run_state: &RunProjection) -> Option<String> {
    if let Some(model) = run_state
        .spec
        .settings
        .run
        .pull_request
        .as_ref()
        .and_then(|settings| settings.model.clone())
    {
        return Some(model);
    }
    let catalog = state.catalog();
    let configured = state.ready_llm_provider_ids().await;
    catalog
        .default_offering_for(&configured)
        .map(|entry| entry.model.id().to_string())
}

/// The scan: candidates are succeeded repository runs without an
/// outcome record, finished after the cutoff, each candidate carrying its
/// completion instant (the liveness signal's settle age,
/// denkhaus/work#2313). The AppState queue deduplicates, so a signal that
/// raced a scan cannot double-enqueue. A candidate the queue refuses is
/// counted and named in one warn per pass — a lane that cannot accept its
/// own work must not be silent (the dead-dispatch signature the
/// publish-lane incident showed).
async fn recover_publish_candidates(
    state: &AppState,
    cutoff_ms: i64,
    active: &HashMap<task::Id, RunId>,
    failures: &HashMap<RunId, u32>,
) -> anyhow::Result<()> {
    let candidates = state
        .stores
        .run_summaries
        .list_run_publish_candidates(cutoff_ms, PUBLISH_SCAN_LIMIT)
        .await?;
    let mut enqueued = 0;
    let mut refused = 0;
    for (run_id, _completed_at_ms) in candidates {
        if !can_dispatch(&run_id, active, failures) {
            continue;
        }
        if !state.enqueue_run_publish(run_id) {
            refused += 1;
            continue;
        }
        enqueued += 1;
    }
    if refused > 0 {
        // Degraded, not dead: the queue is full, so dispatch is wedged
        // or the candidate set outran the bound. The workers keep
        // draining, the scan re-offers — but the wedge must be visible
        // in the production log (denkhaus/work#2313).
        warn!(
            refused,
            enqueued,
            "Run publish scan: the queue refused candidates; \
             dispatch is wedged or the candidate set outran the bound"
        );
    }
    if enqueued > 0 {
        tracing::debug!(enqueued, "Recovered run branch publish candidates");
    }
    Ok(())
}

/// Whether a projector signal is worth a publish worker: the run's
/// committed projection already shows terminal success. Live runs' steady
/// stream of signals is dropped here.
async fn signal_is_publishable(state: &AppState, run_id: &RunId) -> bool {
    matches!(
        state.stores.run_summaries.load_petri_projection(run_id).await,
        Ok(Some(ref committed)) if terminally_green(committed)
    )
}

/// The boot cutoff: finished runs older than the lookback stay
/// unpublished on purpose.
fn boot_cutoff_ms(started_at: chrono::DateTime<chrono::Utc>) -> i64 {
    (started_at - chrono::Duration::from_std(PUBLISH_BACKLOG_LOOKBACK).unwrap_or_default())
        .timestamp_millis()
}

pub(crate) fn spawn_run_publish_supervisor(state: Arc<AppState>) -> JoinHandle<()> {
    // The boot announcement is the deploy check (denkhaus/work#2313):
    // a production boot whose log never carries this line lost the
    // publish lane before it started — visible minutes after deploy,
    // not hours later through the queue.
    info!(
        scan_interval_secs = state.run_publish_scan_interval_or_default().as_secs(),
        backlog_lookback_hours = (PUBLISH_BACKLOG_LOOKBACK.as_secs() / 3_600),
        "Run branch publish supervisor started"
    );
    // The projector signals after every committed pass; a run that
    // finishes while the server lives is published without waiting for
    // the scan. The forwarder keeps the supervisor loop itself free of
    // lane-specific wake sources (work#1458: one loop shape).
    tokio::spawn(run_publish_signal_forwarder(Arc::clone(&state)));

    let scan_state = Arc::clone(&state);
    let cutoff_ms = boot_cutoff_ms(Utc::now());
    let scan: ScanFn = Arc::new(
        move |active: &HashMap<task::Id, RunId>, failures: &HashMap<RunId, u32>| {
            let state = Arc::clone(&scan_state);
            Box::pin(async move {
                let result = recover_publish_candidates(&state, cutoff_ms, active, failures).await;
                // The liveness stamp (denkhaus/work#2313): every
                // completed pass — failed ones included, a failing scan
                // is a live loop — feeds the line-health verdict.
                state.publish_lane_clock.record_scan(Utc::now());
                result
            })
        },
    );
    let worker_state = Arc::clone(&state);
    let worker: WorkerFn = Arc::new(move |run_id| {
        let state = Arc::clone(&worker_state);
        Box::pin(
            async move { process_run_publish(&state, run_id).await }
                .instrument(info_span!("run_publish", run_id = %run_id)),
        )
    });
    let scan_interval = state.run_publish_scan_interval_or_default();
    tokio::spawn(
        async move {
            run_bounded_work_supervisor(
                state.shutdown_token(),
                &state.run_publish_work,
                BoundedWorkConfig {
                    concurrency: MAX_CONCURRENT_PUBLISHES,
                    scan_interval,
                },
                "run_publish",
                scan,
                worker,
            )
            .await;
        }
        .instrument(info_span!("run_publish_supervisor")),
    )
}

/// Forwards projector signals into the publish lane: a publishable
/// signal enqueues its run and wakes the supervisor; a lagged signal
/// (missed commits) asks for a rescan. A dropped projector sender makes
/// recv() Ready(Err(Closed)) on EVERY poll — an unguarded arm then spins
/// without a single await (fabro-629b). The guard parks the arm once the
/// channel is gone; the supervisor's scan interval keeps the lane alive.
async fn run_publish_signal_forwarder(state: Arc<AppState>) {
    let shutdown = state.shutdown_token();
    let mut signals = state.petri_projector.subscribe();
    let mut signals_open = true;

    loop {
        tokio::select! {
            () = shutdown.cancelled() => break,
            signaled = signals.recv(), if signals_open => {
                match signaled {
                    Ok(run_id) => {
                        if signal_is_publishable(&state, &run_id).await
                            && state.run_publish_work.enqueue(run_id, Utc::now())
                        {
                            state.run_publish_work.notify();
                        }
                    }
                    Err(RecvError::Lagged(_)) => {
                        state.run_publish_work.request_scan();
                    }
                    Err(RecvError::Closed) => signals_open = false,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use fabro_types::test_support as types_support;

    use super::*;

    #[test]
    fn boot_cutoff_subtracts_the_lookback() {
        let now = chrono::Utc::now();
        let cutoff = boot_cutoff_ms(now);
        let expected = (now - chrono::Duration::from_std(PUBLISH_BACKLOG_LOOKBACK).unwrap())
            .timestamp_millis();
        assert_eq!(cutoff, expected);
    }

    /// The transient classification (denkhaus/work#1952): the GitHub 5xx
    /// rejection class and connection failures take the in-place retry;
    /// a refusal (the hook's reject, an auth failure) does not.
    #[test]
    fn push_error_is_transient_matches_the_5xx_class() {
        for transient in [
            "git push failed (exit 128): fatal: unable to access 'https://github.com/acme/': \
             The requested URL returned error: 502",
            "remote: error: 503 the forge stumbled",
            "git push failed (exit 128): fatal: unable to access: Bad Gateway",
            "error: RPC failed; HTTP 504 curl 22",
            "fatal: unable to access: Internal Server Error",
            "fatal: Could not read from remote repository: connection reset by peer",
        ] {
            assert!(
                push_error_is_transient(transient),
                "expected a transient classification: {transient}"
            );
        }
        for terminal in [
            "remote: reject: the forge refuses this push",
            "git push failed (exit 128): fatal: Authentication failed",
            "error: failed to push some refs (pre-receive hook declined)",
            "! [remote rejected] the branch (denied)",
        ] {
            assert!(
                !push_error_is_transient(terminal),
                "expected a terminal classification: {terminal}"
            );
        }
    }

    /// The in-place complement (denkhaus/work#1952): a push that fails
    /// the whole fast budget with a transient error takes ONE delayed
    /// extra attempt before the publish gives up — and the extra attempt
    /// lands the branch. The hook counts its pushes: three 502
    /// rejections, then success, so only the delayed retry publishes.
    /// The budget's delays are parameters, so the test compresses the
    /// clock without touching the production constants.
    #[tokio::test]
    async fn a_transient_push_error_gets_one_in_place_retry() {
        let dir = tempfile::tempdir().unwrap();
        let origin = dir.path().join("origin.git");
        git(dir.path(), &[
            "init",
            "--bare",
            "-q",
            &origin.to_string_lossy(),
        ]);
        let count_file = dir.path().join("push-count");
        fixture_write(
            &origin.join("hooks").join("pre-receive"),
            &format!(
                "#!/bin/sh\ncount=\"$(cat {count_file:?} 2>/dev/null || echo 0)\"\n\
                 count=$((count + 1))\necho \"$count\" > {count_file:?}\n\
                 if [ \"$count\" -le 3 ]; then\n  echo 'error: 502 the forge stumbled' >&2\n  exit 1\nfi\nexit 0\n"
            ),
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                origin.join("hooks").join("pre-receive"),
                std::fs::Permissions::from_mode(0o755),
            )
            .expect("hook made executable");
        }

        // The snapshot repository holding the final commit.
        let snapshots = dir.path().join("snapshots");
        std::fs::create_dir_all(&snapshots).expect("snapshots dir created");
        git(&snapshots, &["init", "--bare", "-q", "holding.git"]);
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).expect("work dir created");
        git(&work, &["init", "-q", "-b", "main"]);
        fixture_write(&work.join("answer.txt"), "42");
        git(&work, &["add", "."]);
        git(&work, &["commit", "-q", "-m", "the final commit"]);
        let head = git(&work, &["rev-parse", "HEAD"]);
        git(&work, &[
            "push",
            "-q",
            snapshots.join("holding.git").to_string_lossy().as_ref(),
            "main",
        ]);

        let outcome = push_with_budget(
            &snapshots.join("holding.git"),
            &origin.to_string_lossy(),
            &head,
            "fabro/run/01TRANSIENT",
            "a-test-token",
            &RunId::new(),
            Duration::from_millis(5),
            Duration::from_millis(10),
        )
        .await;

        assert!(
            matches!(outcome, RunBranchPublishOutcome::Published),
            "the delayed in-place retry lands the branch: {outcome:?}"
        );
        let pushes: u32 = fixture_read(&count_file)
            .trim()
            .parse()
            .expect("a push count");
        assert_eq!(pushes, 4, "three fast attempts plus the one delayed retry");
        let pushed = git(&origin, &["rev-parse", "refs/heads/fabro/run/01TRANSIENT"]);
        assert_eq!(pushed, head, "the delayed attempt pushed the commit");
    }

    /// A terminal (non-transient) push failure gets NO delayed extra
    /// attempt: the budget exhausts and the failure is final.
    #[tokio::test]
    async fn a_terminal_push_error_gives_up_after_the_fast_budget() {
        let dir = tempfile::tempdir().unwrap();
        let origin = dir.path().join("origin.git");
        git(dir.path(), &[
            "init",
            "--bare",
            "-q",
            &origin.to_string_lossy(),
        ]);
        let count_file = dir.path().join("push-count");
        fixture_write(
            &origin.join("hooks").join("pre-receive"),
            &format!(
                "#!/bin/sh\ncount=\"$(cat {count_file:?} 2>/dev/null || echo 0)\"\n\
                 count=$((count + 1))\necho \"$count\" > {count_file:?}\n\
                 echo 'reject: the forge refuses this push' >&2\nexit 1\n"
            ),
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                origin.join("hooks").join("pre-receive"),
                std::fs::Permissions::from_mode(0o755),
            )
            .expect("hook made executable");
        }

        let snapshots = dir.path().join("snapshots");
        std::fs::create_dir_all(&snapshots).expect("snapshots dir created");
        git(&snapshots, &["init", "--bare", "-q", "holding.git"]);
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).expect("work dir created");
        git(&work, &["init", "-q", "-b", "main"]);
        fixture_write(&work.join("answer.txt"), "42");
        git(&work, &["add", "."]);
        git(&work, &["commit", "-q", "-m", "the final commit"]);
        let head = git(&work, &["rev-parse", "HEAD"]);
        git(&work, &[
            "push",
            "-q",
            snapshots.join("holding.git").to_string_lossy().as_ref(),
            "main",
        ]);

        let outcome = push_with_budget(
            &snapshots.join("holding.git"),
            &origin.to_string_lossy(),
            &head,
            "fabro/run/01TERMINAL",
            "a-test-token",
            &RunId::new(),
            Duration::from_millis(5),
            Duration::from_millis(10),
        )
        .await;

        let RunBranchPublishOutcome::Failed { error } = outcome else {
            panic!("a terminal rejection stays failed: {outcome:?}");
        };
        assert!(
            error.contains("the forge refuses this push"),
            "the failure carries the push error: {error}"
        );
        let pushes: u32 = fixture_read(&count_file)
            .trim()
            .parse()
            .expect("a push count");
        assert_eq!(pushes, 3, "the fast budget only — no delayed retry");
    }

    /// `git` in a directory, its stdout. The fixture builder is
    /// synchronous on purpose: it arranges repositories before the
    /// async code under test runs.
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture arrangement; the code under test uses tokio"
    )]
    fn git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.test")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.test")
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    /// A fixture file's contents. Synchronous fixture arrangement, like
    /// [`git`].
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture arrangement; the code under test uses tokio"
    )]
    fn fixture_write(path: &Path, contents: &str) {
        std::fs::write(path, contents).expect("fixture writes");
    }

    /// A fixture file's contents, read back. Synchronous fixture
    /// arrangement, like [`git`].
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture arrangement; the code under test uses tokio"
    )]
    fn fixture_read(path: &Path) -> String {
        std::fs::read_to_string(path).expect("fixture reads")
    }

    /// A bare snapshot-style repository holding one commit with a file,
    /// beside an empty sibling the discovery must skip. Synchronous
    /// fixture arrangement, like [`git`].
    fn snapshot_fixture(dir: &Path) -> std::path::PathBuf {
        let snapshots = dir.join("snapshots");
        std::fs::create_dir_all(&snapshots).unwrap();
        git(&snapshots, &["init", "--bare", "-q", "holding.git"]);
        git(&snapshots, &["init", "--bare", "-q", "empty.git"]);
        let work = dir.join("work");
        std::fs::create_dir_all(&work).unwrap();
        git(&work, &["init", "-q", "-b", "main"]);
        fixture_write(&work.join("answer.txt"), "42");
        git(&work, &["add", "."]);
        git(&work, &["commit", "-q", "-m", "the final commit"]);
        let holding = snapshots.join("holding.git");
        git(&work, &[
            "push",
            "-q",
            holding.to_string_lossy().as_ref(),
            "main",
        ]);
        holding
    }

    #[tokio::test]
    async fn find_snapshot_repository_finds_the_one_holding_the_commit() {
        let dir = tempfile::tempdir().unwrap();
        let holding = snapshot_fixture(dir.path());
        let work = dir.path().join("work");
        let head = git(&work, &["rev-parse", "HEAD"]);

        let found = find_snapshot_repository(&dir.path().join("snapshots"), &head).await;
        assert_eq!(found.as_deref(), Some(holding.as_path()));
        assert!(
            find_snapshot_repository(&dir.path().join("snapshots"), "deadbeef")
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn push_snapshot_commit_pushes_the_final_commit_as_the_run_branch() {
        let dir = tempfile::tempdir().unwrap();
        let holding = snapshot_fixture(dir.path());
        let work = dir.path().join("work");
        let head = git(&work, &["rev-parse", "HEAD"]);
        let origin = dir.path().join("origin.git");
        git(dir.path(), &[
            "init",
            "--bare",
            "-q",
            &origin.to_string_lossy(),
        ]);

        push_snapshot_commit(
            &holding,
            &origin.to_string_lossy(),
            &head,
            "fabro/run/01TEST",
            "a-test-token",
        )
        .await
        .expect("the snapshot push succeeds");

        let pushed = git(&origin, &["rev-parse", "refs/heads/fabro/run/01TEST"]);
        assert_eq!(pushed, head);

        // The push is idempotent: a retry of the same refspec is
        // everything-up-to-date, not a failure.
        push_snapshot_commit(
            &holding,
            &origin.to_string_lossy(),
            &head,
            "fabro/run/01TEST",
            "a-test-token",
        )
        .await
        .expect("the retry succeeds");
    }

    fn projection_for_decide(push: bool) -> RunProjection {
        let mut spec = types_support::test_run_spec();
        spec.settings.run.run_branch.push = push;
        spec.git = Some(fabro_types::GitContext {
            origin_url: "https://github.com/acme/widgets.git".to_string(),
            branch:     "main".to_string(),
            sha:        None,
            dirty:      fabro_types::DirtyStatus::Clean,
        });
        let mut projection = RunProjection::new("decide".to_string(), spec, chrono::Utc::now());
        projection.status = fabro_types::RunStatus::Succeeded {
            reason: fabro_types::SuccessReason::Completed,
        };
        projection.start = Some(fabro_types::StartRecord {
            start_time: chrono::Utc::now(),
            run_branch: Some("fabro/run/01TEST".to_string()),
            base_sha:   Some("base".to_string()),
        });
        projection.conclusion = Some(fabro_types::Conclusion {
            timestamp:            chrono::Utc::now(),
            status:               fabro_types::StageOutcome::Succeeded,
            timing:               fabro_types::RunTiming::wall_only(1_000),
            failure:              None,
            final_git_commit_sha: Some("abc123".to_string()),
            stages:               Vec::new(),
            usage:                None,
            total_retries:        0,
            diff:                 fabro_types::RunDiff {
                patch:   Some("diff --git a/x b/x".to_string()),
                summary: None,
            },
        });
        projection
    }

    #[test]
    fn decide_publish_pushes_a_green_repository_run() {
        let projection = projection_for_decide(true);
        match decide_publish(&projection) {
            PublishDecision::Push {
                origin_url,
                run_branch,
                head_sha,
            } => {
                assert_eq!(origin_url, "https://github.com/acme/widgets.git");
                assert_eq!(run_branch, "fabro/run/01TEST");
                assert_eq!(head_sha, "abc123");
            }
            other => panic!("expected a push, got {other:?}"),
        }
    }

    #[test]
    fn decide_publish_skips_when_push_is_disabled() {
        let projection = projection_for_decide(false);
        match decide_publish(&projection) {
            PublishDecision::Skip { reason } => assert_eq!(reason, "run_branch_push_disabled"),
            other => panic!("expected a skip, got {other:?}"),
        }
    }

    #[test]
    fn decide_publish_waits_on_a_run_without_a_conclusion() {
        let mut projection = projection_for_decide(true);
        projection.conclusion = None;
        match decide_publish(&projection) {
            PublishDecision::Wait => {}
            other => panic!("expected a wait, got {other:?}"),
        }
    }

    #[test]
    fn decide_publish_skips_an_empty_diff() {
        let mut projection = projection_for_decide(true);
        projection.conclusion.as_mut().unwrap().diff.patch = None;
        match decide_publish(&projection) {
            PublishDecision::Skip { reason } => assert_eq!(reason, "empty_diff"),
            other => panic!("expected a skip, got {other:?}"),
        }
    }

    /// A seeded succeeded repository run whose projection the worker
    /// reads back: `push` disabled so the loop settles the run as a
    /// Skipped record with no git and no credentials — the loop test
    /// (denkhaus/work#2313 arm 2) exercises scan → enqueue → dispatch →
    /// worker → record, not the push machinery (its own tests cover
    /// that).
    fn owed_run_projection(
        run_id: RunId,
        push: bool,
        completed_at: chrono::DateTime<Utc>,
    ) -> RunProjection {
        let mut spec = types_support::test_run_spec();
        spec.settings.run.run_branch.push = push;
        spec.git = Some(fabro_types::GitContext {
            origin_url: "https://github.com/acme/widgets.git".to_string(),
            branch:     "main".to_string(),
            sha:        None,
            dirty:      fabro_types::DirtyStatus::Clean,
        });
        let mut projection = RunProjection::new(format!("run-{run_id}"), spec, completed_at);
        projection.status = fabro_types::RunStatus::Succeeded {
            reason: fabro_types::SuccessReason::Completed,
        };
        projection.start = Some(fabro_types::StartRecord {
            start_time: completed_at - chrono::Duration::minutes(5),
            run_branch: Some("fabro/run/01TEST".to_string()),
            base_sha:   Some("base".to_string()),
        });
        projection.conclusion = Some(fabro_types::Conclusion {
            timestamp:            completed_at,
            status:               fabro_types::StageOutcome::Succeeded,
            timing:               fabro_types::RunTiming::wall_only(1_000),
            failure:              None,
            final_git_commit_sha: Some("abc123".to_string()),
            stages:               Vec::new(),
            usage:                None,
            total_retries:        0,
            diff:                 fabro_types::RunDiff {
                patch:   Some("diff --git a/x b/x".to_string()),
                summary: None,
            },
        });
        projection
    }

    /// Seed one run's committed view: the `runs` row (the scan's
    /// candidate query) AND the `petri_projection` row (the worker's
    /// precheck and decision read) in one transaction, the same shape
    /// the projector commits.
    async fn seed_committed_run(state: &AppState, projection: &RunProjection, run_id: &RunId) {
        let pool = state.stores.run_summaries.pool();
        let mut tx = pool.begin().await.expect("seed tx");
        fabro_store::RunSummaryStore::write_petri_run_row_on_connection(
            &mut tx, run_id, projection,
        )
        .await
        .expect("run row seed");
        let projection_json = serde_json::to_string(projection).expect("projection json");
        sqlx::query(
            "INSERT INTO petri_projection (run_id, projection_json, fold_json, \
             positions_json, stream_seq, updated_at_ms) VALUES (?, ?, '{}', '{}', 0, 0) \
             ON CONFLICT(run_id) DO UPDATE SET projection_json = excluded.projection_json",
        )
        .bind(run_id.to_string())
        .bind(projection_json)
        .execute(&mut *tx)
        .await
        .expect("projection row seed");
        tx.commit().await.expect("seed commit");
    }

    /// THE LOOP (denkhaus/work#2313 arm 2): the supervisor spawned over
    /// the test app state scans the store, dispatches a planted owed
    /// run and settles it with a `run.branch_published` record — the
    /// scan→record path that hid the production incident, now through
    /// the loop, not direct function calls. The scan interval is
    /// injected (100 ms) so the test settles in seconds; the record's
    /// skip reason pins the decision the worker made.
    #[tokio::test]
    async fn the_supervisor_loop_settles_a_planted_owed_run() {
        use std::time::Duration;

        let state = crate::test_support::TestAppStateBuilder::new()
            .env_lookup(|_| None)
            .run_publish_scan_interval(Duration::from_millis(100))
            .build();
        let run_id = RunId::new();
        let projection = owed_run_projection(run_id, false, chrono::Utc::now());
        seed_committed_run(&state, &projection, &run_id).await;

        let supervisor = spawn_run_publish_supervisor(Arc::clone(&state));

        // The scan settles the run within a few injected intervals; the
        // poll bound is two orders of magnitude above that.
        let record = time::timeout(Duration::from_secs(10), async {
            loop {
                let records = state
                    .stores
                    .run_summaries
                    .platform_records()
                    .read_kind(&run_id, PlatformRecordKind::RunBranchPublished)
                    .await
                    .expect("publish records read");
                if let Some(stored) = records.first() {
                    break stored.clone();
                }
                time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the loop settles the run inside the poll bound");

        let PlatformRecord::RunBranchPublished(published) = &record.record else {
            panic!(
                "expected a run.branch_published record, got {:?}",
                record.record
            );
        };
        let RunBranchPublishOutcome::Skipped { reason } = &published.outcome else {
            panic!("expected the skip outcome, got {:?}", published.outcome);
        };
        assert_eq!(reason.as_str(), "run_branch_push_disabled");
        // Exactly one outcome: the debt is settled once, the scan does
        // not re-offer a settled run.
        let records = state
            .stores
            .run_summaries
            .platform_records()
            .read_kind(&run_id, PlatformRecordKind::RunBranchPublished)
            .await
            .expect("publish records read");
        assert_eq!(records.len(), 1, "one outcome settles the debt");

        // The scan stamped the lane's liveness clock: the watchdog's
        // verdict reads a live lane.
        assert!(
            state.publish_lane_clock.last_pass().is_some(),
            "the scan stamps the publish lane clock"
        );

        state.shutdown_token().cancel();
        let _ = supervisor.await;
    }

    /// The loop leaves a NOT-owed run alone: a push-ENABLED green run
    /// (whose push machinery this test cannot and does not drive) is
    /// still a scan candidate — this pins the opposite edge, a failed
    /// run, which the scan never offers and the loop never records.
    #[tokio::test]
    async fn the_supervisor_loop_ignores_a_failed_run() {
        use std::time::Duration;

        let state = crate::test_support::TestAppStateBuilder::new()
            .env_lookup(|_| None)
            .run_publish_scan_interval(Duration::from_millis(100))
            .build();
        let run_id = RunId::new();
        let mut projection = owed_run_projection(run_id, false, chrono::Utc::now());
        projection.status = fabro_types::RunStatus::Failed {
            reason: fabro_types::FailureReason::WorkflowError,
        };
        projection.conclusion = None;
        seed_committed_run(&state, &projection, &run_id).await;

        let supervisor = spawn_run_publish_supervisor(Arc::clone(&state));
        // Several injected scans plus margin: no record may appear.
        time::sleep(Duration::from_millis(1_500)).await;
        let records = state
            .stores
            .run_summaries
            .platform_records()
            .read_kind(&run_id, PlatformRecordKind::RunBranchPublished)
            .await
            .expect("publish records read");
        assert!(
            records.is_empty(),
            "a failed run is never a candidate: {records:?}"
        );

        state.shutdown_token().cancel();
        let _ = supervisor.await;
    }
}
