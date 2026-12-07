//! The supervisor's pull request create door (`fabro_run_pull_request_create`,
//! denkhaus/work#1753, ADR-0056).
//!
//! Door symmetry: the tool twin of `fabro pr create` on the CLI facade,
//! over the SAME async door (`POST /runs/{id}/pull_request`) with the
//! SAME authorization — `RequireRunScoped` accepts the supervisor worker
//! token for any run, exactly as the CLI's User principal passes today.
//! The door is 202-accepted and the creation runs server-side after the
//! call returns, so this tool follows the `fabro_run_wait` polling
//! pattern: fire the (idempotent-for-pending) request, poll the
//! creation's status endpoint at the server's own retry interval, and
//! answer `pending` on timeout — the agent re-calls to continue waiting,
//! never sleep-polls on its own.

use std::sync::Arc;
use std::time::Duration;

use fabro_types::{PullRequestCreation, PullRequestCreationStatus, RunId};
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::time::{Instant, sleep};

use super::common::{FabroToolBackend, ToolError, ToolResult};

/// The poll interval the server's Retry-After header names (1 s): the
/// tool matches the CLI facade's client poll cadence.
const POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Default wait before the tool answers `pending`: the door's creation
/// typically settles well inside two minutes.
pub const DEFAULT_PULL_REQUEST_CREATE_TIMEOUT_MS: u64 = 120_000;
/// The wait ceiling: beyond ten minutes is refused, the same bound class
/// as the long-poll family.
pub const MAX_PULL_REQUEST_CREATE_TIMEOUT_MS: u64 = 600_000;

/// `fabro_run_pull_request_create`: durably request a pull request for a
/// completed run, then wait bounded time for the outcome.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabroRunPullRequestCreateParams {
    /// The TARGET run: the completed run whose pull request is created.
    /// The run's full id — a blank value is refused.
    pub run:        String,
    /// The LLM model override for the pull request body generation;
    /// omit it to use the run's `[run.pull_request] model` or the
    /// catalog default. A blank value is refused.
    pub model:      Option<String>,
    /// Regenerate the pull request body even when the run's diff is
    /// empty. Defaults to false.
    #[serde(default)]
    pub force:      bool,
    /// How long to wait for the creation to settle before answering
    /// `pending`, in milliseconds. Defaults to 120000; at most 600000 —
    /// beyond the bound is refused. On `pending`, call again to continue
    /// waiting.
    #[serde(rename = "timeoutMs")]
    pub timeout_ms: Option<u64>,
}

/// A validated create: the parsed target run id (a PRESENT-but-blank
/// value is refused), a trimmed non-blank model or none, and the timeout
/// clamped-or-refused inside its window.
#[derive(Debug, PartialEq, Eq)]
pub struct ValidatedRunPullRequestCreate {
    pub run:        RunId,
    pub model:      Option<String>,
    pub force:      bool,
    pub timeout_ms: u64,
}

impl TryFrom<FabroRunPullRequestCreateParams> for ValidatedRunPullRequestCreate {
    type Error = ToolError;

    fn try_from(params: FabroRunPullRequestCreateParams) -> Result<Self, Self::Error> {
        let trimmed = params.run.trim();
        if trimmed.is_empty() {
            return Err(ToolError::message(
                "run must not be blank; pass the completed run id whose pull request is created",
            ));
        }
        let run = trimmed
            .parse()
            .map_err(|error| ToolError::message(format!("`{trimmed}` is not a run id: {error}")))?;
        let model = match params.model.as_deref() {
            Some(value) => {
                let trimmed = value.trim();
                if trimmed.is_empty() {
                    return Err(ToolError::message(
                        "model must not be blank; omit it to use the run's configured model",
                    ));
                }
                Some(trimmed.to_string())
            }
            None => None,
        };
        let timeout_ms = params
            .timeout_ms
            .unwrap_or(DEFAULT_PULL_REQUEST_CREATE_TIMEOUT_MS);
        if timeout_ms == 0 || timeout_ms > MAX_PULL_REQUEST_CREATE_TIMEOUT_MS {
            return Err(ToolError::message(format!(
                "timeoutMs must be at least 1 and at most {MAX_PULL_REQUEST_CREATE_TIMEOUT_MS} \
                 (beyond the bounds is refused)"
            )));
        }
        Ok(Self {
            run,
            model,
            force: params.force,
            timeout_ms,
        })
    }
}

/// The create outcome as the pass reads it: `created` carries the pull
/// request URL, `pending` names the creation id and tells the caller to
/// re-call. A failed creation surfaces as the tool error.
#[derive(Debug, serde::Serialize)]
pub struct RunPullRequestCreateResult {
    /// `created` or `pending`.
    pub outcome:      String,
    /// The target run's id.
    pub run:          String,
    /// The creation request's id (its poll identity).
    pub creation:     String,
    /// The created pull request's HTML URL (present on `created`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pull_request: Option<String>,
    /// The generation model the creation used.
    pub model:        String,
    /// The server's error when the creation failed (present only in the
    /// error arm's message, never on a success).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error:        Option<String>,
}

/// Fire the pull request creation and wait bounded time for the outcome
/// (the tool twin of `fabro pr create`). Re-calling while a creation is
/// pending is safe: the door returns the pending creation unchanged.
pub async fn run_pull_request_create(
    backend: Arc<dyn FabroToolBackend>,
    params: ValidatedRunPullRequestCreate,
) -> ToolResult<RunPullRequestCreateResult> {
    let ValidatedRunPullRequestCreate {
        run,
        model,
        force,
        timeout_ms,
    } = params;
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut creation = backend
        .run_pull_request_request(&run, force, model.as_deref())
        .await
        .map_err(|err| ToolError::from_anyhow(&err))?;
    loop {
        match creation.status {
            PullRequestCreationStatus::Pending => {
                if Instant::now() >= deadline {
                    return Ok(pending_result(&run, &creation));
                }
                sleep(POLL_INTERVAL).await;
                creation = backend
                    .run_pull_request_creation(&run)
                    .await
                    .map_err(|err| ToolError::from_anyhow(&err))?;
            }
            PullRequestCreationStatus::Succeeded => {
                let link = creation.pull_request.clone().ok_or_else(|| {
                    ToolError::message(format!(
                        "pull request creation {} succeeded without a pull request record",
                        creation.id
                    ))
                })?;
                return Ok(RunPullRequestCreateResult {
                    outcome:      "created".to_string(),
                    run:          run.to_string(),
                    creation:     creation.id.to_string(),
                    pull_request: Some(link.html_url()),
                    model:        creation.model,
                    error:        None,
                });
            }
            PullRequestCreationStatus::Failed => {
                return Err(ToolError::message(format!(
                    "pull request creation failed: {}",
                    creation
                        .error
                        .as_deref()
                        .unwrap_or("the server did not provide an error")
                )));
            }
        }
    }
}

fn pending_result(run: &RunId, creation: &PullRequestCreation) -> RunPullRequestCreateResult {
    RunPullRequestCreateResult {
        outcome:      "pending".to_string(),
        run:          run.to_string(),
        creation:     creation.id.to_string(),
        pull_request: None,
        model:        creation.model.clone(),
        error:        None,
    }
}

/// The one-line rendering: the outcome and where the pull request lives,
/// or the re-call guidance on pending.
pub fn run_pull_request_create_text(result: &RunPullRequestCreateResult) -> String {
    match result.outcome.as_str() {
        "created" => format!(
            "pull request for run {}: {}",
            result.run,
            result.pull_request.as_deref().unwrap_or("-")
        ),
        _ => format!(
            "pull request creation {} for run {} is still pending — call again to continue \
             waiting; the door returns the pending creation unchanged",
            result.creation, result.run
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_blank_run_refuses_teaching_the_target() {
        let error = ValidatedRunPullRequestCreate::try_from(FabroRunPullRequestCreateParams {
            run:        "   ".to_string(),
            model:      None,
            force:      false,
            timeout_ms: None,
        })
        .expect_err("a blank run must fail");
        assert!(
            error.to_string().contains("completed run id"),
            "the refusal teaches the target: {error}"
        );
    }

    #[test]
    fn a_non_run_id_refuses_with_the_parse_error() {
        let error = ValidatedRunPullRequestCreate::try_from(FabroRunPullRequestCreateParams {
            run:        "nope".to_string(),
            model:      None,
            force:      false,
            timeout_ms: None,
        })
        .expect_err("a non-run id must fail");
        assert!(
            error.to_string().contains("not a run id"),
            "the refusal names the shape: {error}"
        );
    }

    #[test]
    fn a_blank_model_refuses_and_a_present_one_is_trimmed() {
        let error = ValidatedRunPullRequestCreate::try_from(FabroRunPullRequestCreateParams {
            run:        "01KRBZW4DW0000000000000011".to_string(),
            model:      Some("   ".to_string()),
            force:      false,
            timeout_ms: None,
        })
        .expect_err("a blank model must fail");
        assert!(
            error
                .to_string()
                .contains("omit it to use the run's configured model"),
            "the refusal teaches the default: {error}"
        );

        let validated = ValidatedRunPullRequestCreate::try_from(FabroRunPullRequestCreateParams {
            run:        "01KRBZW4DW0000000000000011".to_string(),
            model:      Some("  anthropic/claude  ".to_string()),
            force:      true,
            timeout_ms: None,
        })
        .expect("a present model validates");
        assert_eq!(validated.model.as_deref(), Some("anthropic/claude"));
        assert!(validated.force);
        assert_eq!(validated.timeout_ms, DEFAULT_PULL_REQUEST_CREATE_TIMEOUT_MS);
    }

    #[test]
    fn the_timeout_window_is_defaulted_clamped_by_refusal() {
        let refused = ValidatedRunPullRequestCreate::try_from(FabroRunPullRequestCreateParams {
            run:        "01KRBZW4DW0000000000000011".to_string(),
            model:      None,
            force:      false,
            timeout_ms: Some(MAX_PULL_REQUEST_CREATE_TIMEOUT_MS + 1),
        })
        .expect_err("beyond the ceiling is refused");
        assert!(
            refused.to_string().contains("beyond the bounds is refused"),
            "the refusal names the window: {refused}"
        );
        let refused = ValidatedRunPullRequestCreate::try_from(FabroRunPullRequestCreateParams {
            run:        "01KRBZW4DW0000000000000011".to_string(),
            model:      None,
            force:      false,
            timeout_ms: Some(0),
        })
        .expect_err("zero is refused");
        assert!(refused.to_string().contains("beyond the bounds"));
    }

    #[test]
    fn the_text_renderers_name_outcome_and_url_or_the_recall_guidance() {
        let created = RunPullRequestCreateResult {
            outcome:      "created".to_string(),
            run:          "01KRBZW4DW0000000000000011".to_string(),
            creation:     "01MC".to_string(),
            pull_request: Some("https://github.com/denkhaus/fabro/pull/501".to_string()),
            model:        "anthropic/claude".to_string(),
            error:        None,
        };
        assert_eq!(
            run_pull_request_create_text(&created),
            "pull request for run 01KRBZW4DW0000000000000011: \
             https://github.com/denkhaus/fabro/pull/501"
        );

        let pending = RunPullRequestCreateResult {
            outcome:      "pending".to_string(),
            run:          "01KRBZW4DW0000000000000011".to_string(),
            creation:     "01MC".to_string(),
            pull_request: None,
            model:        "anthropic/claude".to_string(),
            error:        None,
        };
        let text = run_pull_request_create_text(&pending);
        assert!(
            text.contains("still pending") && text.contains("call again"),
            "the pending text teaches the re-call: {text}"
        );
    }
}
