//! Fork terminal taxonomy on Petri's projection fold (fabro-6655, W1-3).
//!
//! Upstream's conclusion only knows Completed / Cancelled / WorkflowError.
//! The fork extends the vocabulary without touching engine semantics:
//!
//! - `Succeeded { PublishBlocked }` (fabro-67e5): the run finished its graph
//!   green, but the pull-request publish failed. The remediation text tells the
//!   operator whether the run branch was pushed (work safe remotely) or not
//!   (work preserved in checkpoints).
//! - `Succeeded { Boundary }` and the `Blocked { Parked | SoftStop }` exit
//!   kinds (fabro-08b4, fabro-b907/ADR-0010; soft re-shaped by work#1995) dock
//!   here when W3-2 maps the Attractor failure tiers onto this seam.
//!
//! Both call sites are one-line seams: `coordinator::conclude` asks for
//! the success reason, and the fold's `PullRequestFailed` handler
//! re-classifies an already-concluded success (records can arrive after
//! the conclusion).

use chrono::{DateTime, Utc};
use fabro_types::{
    FailureCategory, FailureDetail, FailureReason, RunFailure, RunStatus, SuccessReason,
};

/// Whether the projection's pull-request creation has failed (the publish
/// half of a completed run).
pub(crate) fn publish_creation_failed(creation: Option<&fabro_types::PullRequestCreation>) -> bool {
    creation.is_some_and(|creation| creation.error.is_some())
}

/// Build the publish-blocked failure detail for the conclusion (fabro-67e5
/// remediation text, adapted: Petri records carry the creation error).
pub(crate) fn publish_blocked_failure(creation_error: &str, at: DateTime<Utc>) -> RunFailure {
    let _ = at;
    RunFailure {
        reason: FailureReason::PublishFailed,
        detail: FailureDetail::new(
            format!(
                "Work done, publish blocked — the pull request could not be created: \
                 {creation_error}. Retry the run or open the pull request manually; the \
                 run branch and checkpoints preserve the work."
            ),
            FailureCategory::TransientInfra,
        ),
    }
}

/// Re-classify an already-concluded success when the publish failure record
/// arrives after the conclusion (the fold processes records in order, and
/// `pull_request.failed` can trail `ExecutionFinished`).
pub(crate) fn reclassify_publish_blocked(
    projection: &mut fabro_types::RunProjection,
    at: DateTime<Utc>,
) {
    let status = projection.status;
    if let RunStatus::Succeeded {
        reason: SuccessReason::Completed,
    } = status
    {
        projection.status = RunStatus::Succeeded {
            reason: SuccessReason::PublishBlocked,
        };
        let error = projection
            .pull_request_creation
            .as_ref()
            .and_then(|creation| creation.error.clone())
            .unwrap_or_else(|| "unknown error".to_string());
        if let Some(conclusion) = projection.conclusion.as_mut() {
            conclusion.failure = Some(publish_blocked_failure(&error, at));
        }
        apply_status_note(projection, at);
    }
}

/// Keep `status_updated_at` fresh on re-classification.
fn apply_status_note(projection: &mut fabro_types::RunProjection, at: DateTime<Utc>) {
    projection.status_updated_at = at;
}

/// Fork seam (fabro-b00c, user decision 2026-09-25 — engine-side): a green
/// conclusion over a recorded leg failure is refused. Petri surfaces the
/// failure a catch-all edge consumed in the invocation result; only the
/// plain Completed success is downgraded — PublishBlocked set its own
/// reason above, and the x.kind exit edges below are an explicit graph
/// decision that consumes the failure deliberately. A parent whose child
/// died must never read as a clean success.
pub fn refuses_green_conclusion(run_status: &RunStatus, recorded_failure: Option<&str>) -> bool {
    matches!(run_status, RunStatus::Succeeded {
        reason: SuccessReason::Completed,
    }) && recorded_failure.is_some_and(|message| !message.is_empty())
}

/// Whether a recorded failure message parks the run as quota-blocked
/// (fabro-2e7b, generalized by fabro-6ac5): a provider usage-window reset
/// (long window or naive ETA) blocks the whole lane regardless of the
/// conclusion the graph's routing produced — even a designed soft or
/// conditional exit cannot claim success while the window is closed, and a
/// green run that never reached its work must park, not stand. The
/// pre-fire provider gate owns the recovery through rewind.
pub fn parks_on_rate_limit(run_status: &RunStatus, recorded_failure: Option<&str>) -> bool {
    use fabro_llm::LONG_RATE_LIMIT_WINDOW;
    use fabro_llm::gateway::{RateLimitWindow, reset_window};

    if matches!(run_status, RunStatus::Blocked { .. }) {
        return false;
    }
    let Some(message) = recorded_failure.filter(|message| !message.is_empty()) else {
        return false;
    };
    reset_window(message, std::time::SystemTime::now()).is_some_and(|window| {
        matches!(window, RateLimitWindow::UnknownEta)
            || matches!(window, RateLimitWindow::Reopens(wait) if wait > LONG_RATE_LIMIT_WINDOW)
    })
}
