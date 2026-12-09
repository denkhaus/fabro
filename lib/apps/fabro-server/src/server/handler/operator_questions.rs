//! The operator-question door (denkhaus/work#2054): the server-side half
//! of the `fabro_ask_operator` run tool. A run's worker posts one
//! formulated question here; the door enforces the tool's policy frame —
//! the item-side interactive gating and the per-run budget — appends the
//! `operator_question.asked` platform record that surfaces the question
//! on the run's pending-question surface (the board's interview dock
//! renders it), and hands the worker the question's id. The operator
//! answers through the ordinary question answer door; the answer travels
//! to the waiting agent over the worker control channel exactly as a
//! gate answer does.
//!
//! The close door ends a question that never got its answer — the tool's
//! timeout fallback — so it leaves the pending surface and a late
//! operator answer is refused instead of queued forever.

use std::sync::Arc;

use axum::routing::post;
use fabro_api::types::{
    OperatorQuestionCloseRequest, OperatorQuestionCreateRequest, OperatorQuestionCreatedResponse,
};
use fabro_store::platform_records::{
    OperatorQuestionAskedRecord, OperatorQuestionClosedRecord, OperatorQuestionOptionRecord,
    PlatformRecord, PlatformRecordKind,
};
use fabro_tool::{FabroAskOperatorOption, FabroAskOperatorParams, OPERATOR_ASK_BUDGET_PER_RUN};

use super::super::{
    ApiError, AppState, IntoResponse, Json, RequireWorkerRunScoped, RequireWorkerRunSegment,
    Response, Router, RunId, State, StatusCode, run_records,
};

/// The tracker label that flags a work item as interactive: the item-side
/// gating (work#1974's grill decision). A run may ask its operator
/// questions only while it holds a live claim on an item carrying this
/// label — a declaration on the item, never an engine-side workflow name.
pub(crate) const INTERACTIVE_ITEM_LABEL: &str = "interactive";

/// The most characters a close reason may carry.
const MAX_OPERATOR_CLOSE_REASON_CHARS: usize = 64;

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/runs/{id}/operator-questions",
            post(create_operator_question),
        )
        .route(
            "/runs/{id}/operator-questions/{qid}/close",
            post(close_operator_question),
        )
}

#[allow(
    clippy::result_large_err,
    reason = "Door failures map to HTTP responses."
)]
async fn create_operator_question(
    RequireWorkerRunScoped(run_id): RequireWorkerRunScoped,
    State(state): State<Arc<AppState>>,
    Json(request): Json<OperatorQuestionCreateRequest>,
) -> Response {
    // The door re-validates what the tool already validated: the worker
    // posts over the run channel, but the bounds are the door's to hold.
    let validated = match validate_create_request(&request) {
        Ok(validated) => validated,
        Err(response) => return response,
    };

    let records = state.stores.run_summaries.platform_records();
    let asked = match records
        .read_kind(&run_id, PlatformRecordKind::OperatorQuestionAsked)
        .await
    {
        Ok(asked) => asked,
        Err(err) => return store_error_response(&run_id, &anyhow::Error::from(err)),
    };
    if asked.len() >= OPERATOR_ASK_BUDGET_PER_RUN {
        return ApiError::with_code(
            StatusCode::CONFLICT,
            format!(
                "The run has asked its operator {OPERATOR_ASK_BUDGET_PER_RUN} questions already; \
                 the operator-question budget is exhausted."
            ),
            "operator_question_budget",
        )
        .into_response();
    }

    if let Err(response) = require_interactive_claim(&state, &run_id).await {
        return response;
    }

    let record = OperatorQuestionAskedRecord {
        question_id:     format!("ask~{}", asked.len() + 1),
        question:        validated.question,
        options:         validated.options,
        context:         validated.context,
        stage:           request.stage.clone(),
        timeout_seconds: validated.timeout_seconds,
    };
    let question_id = record.question_id.clone();
    match run_records::append(
        &state,
        run_id,
        PlatformRecord::OperatorQuestionAsked(record),
    )
    .await
    {
        Ok(_) => Json(OperatorQuestionCreatedResponse { question_id }).into_response(),
        Err(err) => {
            ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response()
        }
    }
}

#[allow(
    clippy::result_large_err,
    reason = "Door failures map to HTTP responses."
)]
async fn close_operator_question(
    RequireWorkerRunSegment(run_id, qid): RequireWorkerRunSegment,
    State(state): State<Arc<AppState>>,
    Json(request): Json<OperatorQuestionCloseRequest>,
) -> Response {
    let reason = request.reason.trim();
    if reason.is_empty() {
        return ApiError::bad_request("The close reason is required.").into_response();
    }
    if reason.chars().count() > MAX_OPERATOR_CLOSE_REASON_CHARS {
        return ApiError::bad_request(format!(
            "The close reason must be at most {MAX_OPERATOR_CLOSE_REASON_CHARS} characters."
        ))
        .into_response();
    }
    let record = OperatorQuestionClosedRecord {
        question_id: qid,
        reason:      reason.to_string(),
    };
    match run_records::append(
        &state,
        run_id,
        PlatformRecord::OperatorQuestionClosed(record),
    )
    .await
    {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => {
            ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response()
        }
    }
}

/// The posted question, validated through the tool's own validation, as
/// the record carries it.
struct ValidatedOperatorQuestion {
    question:        String,
    options:         Vec<OperatorQuestionOptionRecord>,
    context:         Option<String>,
    timeout_seconds: u64,
}

/// Validate the posted question through the tool's own validation, and
/// return its parts as the record carries them.
#[allow(
    clippy::result_large_err,
    reason = "Validation failures map to HTTP responses."
)]
fn validate_create_request(
    request: &OperatorQuestionCreateRequest,
) -> Result<ValidatedOperatorQuestion, Response> {
    let params = FabroAskOperatorParams {
        question:        request.question.clone(),
        options:         request
            .options
            .iter()
            .map(|option| FabroAskOperatorOption {
                key:         option.key.clone(),
                label:       option.label.clone(),
                description: option.description.clone(),
            })
            .collect(),
        context:         request.operator_context.clone(),
        timeout_seconds: Some(request.timeout_seconds.max(0).unsigned_abs()),
    };
    let validated = match fabro_tool::ValidatedAskOperator::try_from(params) {
        Ok(validated) => validated,
        Err(err) => return Err(ApiError::bad_request(err.as_str().to_string()).into_response()),
    };
    Ok(ValidatedOperatorQuestion {
        question:        validated.question,
        options:         validated
            .options
            .into_iter()
            .map(|option| OperatorQuestionOptionRecord {
                key:         option.key,
                label:       option.label,
                description: option.description,
            })
            .collect(),
        context:         validated.context,
        timeout_seconds: validated.timeout_seconds,
    })
}

/// The item-side interactive gating: the run must hold a live claim on a
/// work item flagged `interactive`. No claim, no flagged item, no door.
async fn require_interactive_claim(state: &AppState, run_id: &RunId) -> Result<(), Response> {
    let Some(claim) = state
        .work_store()
        .active_claim_for_run(run_id)
        .await
        .map_err(|err| {
            ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response()
        })?
    else {
        return Err(ApiError::forbidden_with_code(
            "The operator-question door serves runs whose claimed work item is flagged \
             `interactive`; this run claims no work item."
                .to_string(),
            "operator_question_not_interactive",
        )
        .into_response());
    };
    let Some(project) = state
        .work_store()
        .project(&claim.project_id)
        .await
        .map_err(|err| {
            ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response()
        })?
    else {
        return Err(ApiError::forbidden_with_code(
            format!(
                "The operator-question door cannot resolve the claim's project {}; the run's \
                 claimed work item is not verifiably flagged `interactive`.",
                claim.project_id
            ),
            "operator_question_not_interactive",
        )
        .into_response());
    };
    let tracker = state
        .work_tracker_for_project(&project)
        .await
        .map_err(|err| {
            ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response()
        })?;
    let item = tracker
        .get(&project, &claim.item_key)
        .await
        .map_err(|err| {
            ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response()
        })?;
    let interactive = item.is_some_and(|item| {
        item.labels
            .iter()
            .any(|label| label.trim().eq_ignore_ascii_case(INTERACTIVE_ITEM_LABEL))
    });
    if !interactive {
        return Err(ApiError::forbidden_with_code(
            format!(
                "The operator-question door serves runs whose claimed work item is flagged \
                 `interactive`; {} is not flagged so.",
                claim.item_key
            ),
            "operator_question_not_interactive",
        )
        .into_response());
    }
    Ok(())
}

fn store_error_response(run_id: &RunId, err: &anyhow::Error) -> Response {
    ApiError::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("Reading the operator questions of run {run_id} failed: {err}"),
    )
    .into_response()
}
