use std::collections::HashMap;
use std::convert::Infallible;
use std::fmt::Write as _;
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use fabro_api::types::{
    CreateRunSessionRequest, PaginatedSessionEventList, PaginationMeta, SubmitTurnRequest,
};
use fabro_llm::lithos_catalog::Catalog;
use fabro_llm::{FabroClient, ModelSelectionError, selection};
use fabro_redact::SecretRedactor;
use fabro_store::{
    DEFAULT_MAX_TOKENS, MAX_MAX_TOKENS, PlatformRecord, ProjectedRunSession,
    SessionCapabilityRecord, SessionSummaryOrder, TRANSCRIPT_MAX_EVENTS, fold_session_transcript,
    project_run_session, project_run_sessions,
};
use fabro_tool::fabro_client::ClientBackend;
use fabro_types::session_event::{
    SessionAssistantDeltaProps, SessionAssistantMessageProps, SessionCapabilityChangedProps,
    SessionCreatedProps, SessionToolCallCompletedProps, SessionToolCallStartedProps,
    SessionTurnFailedCode, SessionTurnFailedProps, SessionTurnInterruptedProps,
    SessionTurnStartedProps, SessionTurnSucceededProps, SessionUserMessageProps,
};
use fabro_types::settings::ModelRef as SettingsModelRef;
use fabro_types::{
    AskFabroCapability, RunId, SessionDetail, SessionEvent, SessionEventBody, SessionId,
    SetSessionCapabilityRequest, TurnId,
};
use fabro_workflow::run_tools::register_named_fabro_run_tools;
use fabro_workflow::services::FabroRunToolServices;
use lithos_llm::catalog::{CatalogProvider, ProviderId};
use pebble_coding_agent::environment::{DenyExecEnvironment, Environment};
use pebble_coding_agent::events::{CodingAgentEvent, CodingEvent, ToolSummary};
use pebble_coding_agent::extensions::{
    EnvContext, SystemPromptContext, SystemPromptDecision, SystemPromptTransform,
};
use pebble_coding_agent::sandbox_driver::SandboxEnvironment;
use pebble_coding_agent::tools::{
    PermissionMiddleware, ToolPermission, ToolPermissionPolicy, canonical_tool_name,
};
use pebble_coding_agent::{CodingAgent, CodingAgentOptions, Error as AgentError, ResumeMode};
use serde_json::Value;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;
use tracing::{error, warn};

use super::super::session_runtime::{InterruptTurnError, SessionTurnLease, StartTurnError};
use super::super::{
    AppState, PaginationParams, clamp_page_limit, clamp_page_offset, default_page_limit,
    paginate_items, parse_run_id_path, run_records,
};
use crate::error::ApiError;
use crate::principal_middleware::{RequiredRunToolActor, RequiredSupervisorActor, RequiredUser};
use crate::sandbox_access;
use crate::worker_token::{WorkerScopeSet, issue_worker_token_with_scopes};

const SESSION_SSE_BUFFER_CAPACITY: usize = 1024;

const ASK_FABRO_SYSTEM_PROMPT: &str = include_str!("prompts/ask_fabro.md.j2");
const ASK_FABRO_SUPERVISOR_PROMPT: &str = include_str!("prompts/ask_fabro_supervisor.md.j2");

/// The read-only analyst's run-tool registry: the two run-inspection
/// doors every Ask Fabro session gets, whatever its posture. Session
/// archaeology (work#1679) is deliberately absent — it is supervisor
/// registry only.
pub(super) const ASK_FABRO_RUN_TOOL_NAMES: &[&str] = &[
    fabro_tool::FABRO_RUN_EVENTS_TOOL_NAME,
    fabro_tool::FABRO_RUN_GET_TOOL_NAME,
];

/// The audited run-tool registry of a full-access Ask Fabro session
/// (ADR-0046, audited by ADR-0054 / denkhaus/work#1755): every name
/// here passes its door from BOTH session shapes that hold it — the
/// runless supervisor (throwaway run id, supervisor scope, explicit
/// selectors) and the docked full-access session (the run's own token
/// with the supervisor scope). Write doors whose authorization rides
/// the WRITER run's `[run.grants]` declarations — `fabro_run_mark`,
/// `fabro_run_merge`, `fabro_work_close` — are DEAD LETTERS for any
/// Ask Fabro session and are absent (ADR-0054's matrix); so are the
/// stage-bound `fabro_observation_record` and the claim-bound
/// `fabro_work_next` / `fabro_work_update` / `fabro_work_release`,
/// which can never pass from the runless shape.
pub(super) const ASK_FABRO_SUPERVISOR_RUN_TOOL_NAMES: &[&str] = &[
    // Run control: run creation only — verdicts and merges stay with
    // the declared-grant runs and the human (ADR-0054).
    fabro_tool::FABRO_RUN_CREATE_TOOL_NAME,
    // The work tracker: reads plus the filing write; claim-bound verbs
    // (next/update/release) and the close door are worker-run doors an
    // Ask Fabro session cannot satisfy (ADR-0054).
    fabro_tool::FABRO_WORK_LIST_TOOL_NAME,
    fabro_tool::FABRO_WORK_SHOW_TOOL_NAME,
    fabro_tool::FABRO_WORK_CREATE_TOOL_NAME,
    fabro_tool::FABRO_WORK_COMMENTS_TOOL_NAME,
    fabro_tool::FABRO_WORK_RADIUS_TOOL_NAME,
    // Observations: reads only — recording belongs to a workflow stage
    // (ADR-0038), and triage decisions ride the `observation_triage`
    // grant the supervisor's throwaway run never has.
    fabro_tool::FABRO_OBSERVATION_FEED_TOOL_NAME,
    fabro_tool::FABRO_OBSERVATION_LIST_TOOL_NAME,
    // Cross-run inspection and steering.
    fabro_tool::FABRO_RUN_QUEUE_TOOL_NAME,
    fabro_tool::FABRO_RUN_SEARCH_TOOL_NAME,
    // Both wait tools (ADR-0016): the single-run long-poll
    // (`fabro_run_wait`) and the multi-run fan-in sweep
    // (`fabro_run_gather`, <=600 s) — the supervisor fan-in over many
    // child runs is one gather call instead of N waits.
    fabro_tool::FABRO_RUN_WAIT_TOOL_NAME,
    fabro_tool::FABRO_RUN_GATHER_TOOL_NAME,
    fabro_tool::FABRO_BLOB_TOOL_NAME,
    fabro_tool::FABRO_RUN_INTERACT_TOOL_NAME,
    // Session archaeology (ADR-0046 phase 2, work#1679): read doors into
    // the Ask Fabro sessions themselves. Supervisor registry ONLY — a
    // read-only analyst never sees them.
    fabro_tool::FABRO_SESSION_SEARCH_TOOL_NAME,
    fabro_tool::FABRO_SESSION_READ_TOOL_NAME,
    // Run content access (ADR-0046 phase 2, work#1680): the named run's
    // sandbox files (list + bounded read) and the diff inventory, with
    // explicit run selectors — the runless session has no ambient
    // anchor. Supervisor registry ONLY.
    fabro_tool::FABRO_RUN_FILES_TOOL_NAME,
    fabro_tool::FABRO_RUN_FILE_TOOL_NAME,
    fabro_tool::FABRO_RUN_DIFFS_TOOL_NAME,
];

type SessionSseSender = mpsc::Sender<Result<Event, Infallible>>;

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/runs/{run_id}/sessions",
            get(list_run_sessions).post(create_run_session),
        )
        .route("/sessions", get(list_all_sessions).post(create_session))
        .route("/sessions/search", get(search_sessions))
        .route(
            "/sessions/{id}",
            get(get_session)
                .delete(delete_session)
                .fallback(session_method_not_found),
        )
        .route("/sessions/{id}/events", get(list_session_events))
        .route("/sessions/{id}/transcript", get(read_session_transcript))
        .route("/sessions/{id}/attach", get(attach_session_events))
        .route(
            "/sessions/{id}/capability",
            post(set_session_capability).fallback(session_method_not_found),
        )
        .route(
            "/sessions/{id}/turns",
            post(submit_turn).fallback(session_method_not_found),
        )
        .route(
            "/sessions/{id}/turns/{turnId}/interrupt",
            post(interrupt_turn),
        )
}

#[derive(Debug, Clone, Copy, Default, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum RunSessionListOrder {
    #[default]
    UpdatedDesc,
    CreatedDesc,
}

#[derive(serde::Deserialize)]
struct ListRunSessionsParams {
    /// The page fields are declared here instead of a flattened
    /// `PaginationParams`: `serde(flatten)` buffers query values as raw
    /// strings, and a buffered string does not parse into `u32` — the
    /// doors 400'd on their own documented `page[limit]` (work#1469).
    #[serde(rename = "page[limit]", default = "default_page_limit")]
    limit:  u32,
    #[serde(rename = "page[offset]", default)]
    offset: u32,
    #[serde(default)]
    order:  RunSessionListOrder,
}

impl ListRunSessionsParams {
    fn pagination(&self) -> PaginationParams {
        PaginationParams {
            limit:  self.limit,
            offset: self.offset,
        }
    }
}

async fn list_run_sessions(
    _auth: RequiredUser,
    State(state): State<Arc<AppState>>,
    Path(run_id): Path<String>,
    Query(params): Query<ListRunSessionsParams>,
) -> Response {
    let run_id = match parse_run_id_path(&run_id) {
        Ok(id) => id,
        Err(response) => return response,
    };
    if let Err(response) = ensure_run(&state, run_id).await {
        return response;
    }
    match state.stores.session_events.list_for_run(run_id).await {
        Ok(events) => {
            let mut sessions = project_run_sessions(&events);
            match params.order {
                RunSessionListOrder::UpdatedDesc => sessions.sort_by(|left, right| {
                    right
                        .updated_at
                        .cmp(&left.updated_at)
                        .then_with(|| right.created_at.cmp(&left.created_at))
                        .then_with(|| right.id.cmp(&left.id))
                }),
                RunSessionListOrder::CreatedDesc => sessions.sort_by(|left, right| {
                    right
                        .created_at
                        .cmp(&left.created_at)
                        .then_with(|| right.id.cmp(&left.id))
                }),
            }
            let (data, has_more) = paginate_items(sessions, &params.pagination());
            Json(serde_json::json!({
                "data": data,
                "meta": { "has_more": has_more }
            }))
            .into_response()
        }
        Err(err) => store_error(&err).into_response(),
    }
}

/// The global session index (ADR-0046, work#1452): every session across all
/// runs with its run anchor, last activity and capability state — the
/// global chat page's resume picker reads this door. The page bound is the
/// store's SQL (work#1469): the store returns at most the page plus the
/// has-more probe, projected from a latest-event-per-session query instead
/// of loading every event's payload, and its ORDER BY is this handler's
/// former in-memory comparator.
async fn list_all_sessions(
    _auth: RequiredUser,
    State(state): State<Arc<AppState>>,
    Query(params): Query<ListRunSessionsParams>,
) -> Response {
    let order = match params.order {
        RunSessionListOrder::UpdatedDesc => SessionSummaryOrder::UpdatedDesc,
        RunSessionListOrder::CreatedDesc => SessionSummaryOrder::CreatedDesc,
    };
    // The same clamps `paginate_items` applied when the door paginated an
    // in-memory load.
    let limit = clamp_page_limit(params.limit);
    let offset = clamp_page_offset(params.offset);
    match state
        .stores
        .session_events
        .list_session_summaries(order, limit, offset)
        .await
    {
        Ok(page) => Json(serde_json::json!({
            "data": page.data,
            "meta": { "has_more": page.has_more }
        }))
        .into_response(),
        Err(err) => store_error(&err).into_response(),
    }
}

/// The session archaeology search door (ADR-0046 phase 2, work#1679):
/// `GET /api/v1/sessions/search?q=...` — sessions whose run anchor,
/// title, or recorded message text matches a keyword, last-activity
/// first. An authenticated user or a supervisor worker token may call
/// it; a plain run worker (a read-only session's token) is refused.
async fn search_sessions(
    _auth: RequiredSupervisorActor,
    State(state): State<Arc<AppState>>,
    Query(params): Query<SearchSessionsParams>,
) -> Response {
    let keyword = params.q.trim();
    if keyword.is_empty() {
        return ApiError::bad_request("Session search query must not be empty.").into_response();
    }
    let limit = clamp_page_limit(params.limit);
    let offset = clamp_page_offset(params.offset);
    match state
        .stores
        .session_events
        .search_session_summaries(keyword, SessionSummaryOrder::UpdatedDesc, limit, offset)
        .await
    {
        Ok(page) => Json(serde_json::json!({
            "data": page.data,
            "meta": { "has_more": page.has_more }
        }))
        .into_response(),
        Err(err) => store_error(&err).into_response(),
    }
}

/// The query parameters of the archaeology search door. The page fields
/// are declared here instead of a flattened `PaginationParams` for the
/// same raw-string reason `ListRunSessionsParams` documents.
#[derive(Debug, Clone, serde::Deserialize)]
struct SearchSessionsParams {
    q:      String,
    #[serde(rename = "page[limit]", default = "default_page_limit")]
    limit:  u32,
    #[serde(rename = "page[offset]", default)]
    offset: u32,
}

/// The session archaeology read door (ADR-0046 phase 2, work#1679):
/// `GET /api/v1/sessions/{id}/transcript` — one session's transcript
/// folded server-side into user and assistant messages, tool calls
/// counted, under a token budget. The fold is the frontend replay's
/// semantics; the budget keeps the supervisor's context bounded.
async fn read_session_transcript(
    _auth: RequiredSupervisorActor,
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(params): Query<TranscriptParams>,
) -> Response {
    let session_id = match parse_session_id(&id) {
        Ok(id) => id,
        Err(err) => return err.into_response(),
    };
    let run_id = match load_session_owner(&state, session_id).await {
        Ok(owner) => owner,
        Err(response) => return response,
    };
    // Page the events under the replay's ceiling instead of loading the
    // whole log: at most TRANSCRIPT_MAX_EVENTS events cross into the fold.
    let mut events = Vec::new();
    let mut next_seq = 1u32;
    while events.len() < TRANSCRIPT_MAX_EVENTS {
        let batch = match state
            .stores
            .session_events
            .list_from(session_id, next_seq, TRANSCRIPT_EVENT_PAGE)
            .await
        {
            Ok(batch) => batch,
            Err(err) => return store_error(&err).into_response(),
        };
        let last_seq = batch.last().map(|event| event.seq);
        let loaded = batch.len();
        events.extend(batch);
        match last_seq {
            Some(seq) if loaded == TRANSCRIPT_EVENT_PAGE => next_seq = seq.saturating_add(1),
            _ => break,
        }
    }
    let Some(session) = project_run_session(session_id, &events) else {
        return ApiError::not_found("Session not found.").into_response();
    };
    let transcript = fold_session_transcript(
        session_id,
        run_id,
        session.record.title,
        &events,
        params.max_tokens(),
    );
    Json(transcript).into_response()
}

/// One event page of the transcript door's bounded load.
const TRANSCRIPT_EVENT_PAGE: usize = 1000;

#[derive(Debug, Clone, Copy, serde::Deserialize)]
struct TranscriptParams {
    #[serde(default)]
    max_tokens: Option<u64>,
}

impl TranscriptParams {
    fn max_tokens(&self) -> u64 {
        self.max_tokens
            .unwrap_or(DEFAULT_MAX_TOKENS)
            .clamp(200, MAX_MAX_TOKENS)
    }
}

async fn create_run_session(
    // Ask-Fabro sessions are opened by users (web UI, `fabro ask`) and by
    // worker token carries the agent:run_tools scope.
    _auth: RequiredRunToolActor,
    State(state): State<Arc<AppState>>,
    Path(run_id): Path<String>,
    Json(request): Json<CreateRunSessionRequest>,
) -> Response {
    let run_id = match parse_run_id_path(&run_id) {
        Ok(id) => id,
        Err(response) => return response,
    };
    if let Err(response) = ensure_run(&state, run_id).await {
        return response;
    }
    let llm_result = match state.resolve_llm_client().await {
        Ok(result) => result,
        Err(err) => {
            return ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to resolve LLM providers: {err}"),
            )
            .into_response();
        }
    };
    let eligible = llm_result.provider_ids().into_iter().collect();
    let (provider, model) = match canonical_session_model(
        state.catalog().as_ref(),
        &eligible,
        request.model.as_deref(),
        request.provider.as_ref(),
    ) {
        Ok(selection) => selection,
        Err(err) => return err.into_response(),
    };

    let session_id = SessionId::new();
    let now = Utc::now();
    let event = match append_run_session_event(
        &state,
        Some(run_id),
        session_id,
        SessionEventBody::Created(SessionCreatedProps {
            title:      request.title,
            model:      Some(model),
            provider:   Some(provider),
            capability: AskFabroCapability::ReadOnly,
        }),
        now,
    )
    .await
    {
        Ok(event) => event,
        Err(err) => return store_error(&err).into_response(),
    };

    match project_run_session(session_id, &[event]) {
        Some(session) => (StatusCode::CREATED, Json(session.record)).into_response(),
        None => ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Session event projection failed.",
        )
        .into_response(),
    }
}

/// The request body of the runless session door (work#1677): the global
/// supervisor's conversation. A runless session starts full access —
/// the operator grant its grill recorded (2026-11-25). The model pin
/// precedence is `model` > the `ask.supervisor_model` setting (work#1690)
/// > the catalog default.
#[derive(Debug, serde::Deserialize)]
struct CreateSessionRequest {
    #[serde(default)]
    title:    Option<String>,
    #[serde(default)]
    model:    Option<String>,
    #[serde(default)]
    provider: Option<ProviderId>,
}

/// `POST /api/v1/sessions` — create a RUNLESS session (ADR-0046 phase 2,
/// work#1678): the global supervisor's conversation. No run anchor; the
/// conversation determines the context; the session starts in full access.
/// Only an authenticated user principal may create one: a worker token has
/// no standing to open a supervisor surface.
async fn create_session(
    _auth: RequiredUser,
    State(state): State<Arc<AppState>>,
    Json(request): Json<CreateSessionRequest>,
) -> Response {
    let llm_result = match state.resolve_llm_client().await {
        Ok(result) => result,
        Err(err) => {
            return ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to resolve LLM providers: {err}"),
            )
            .into_response();
        }
    };
    let eligible = llm_result.provider_ids().into_iter().collect();
    // The runless surface's model default (work#1690): an explicit request
    // pin wins, then the `ask.supervisor_model` setting, then the catalog
    // default. Run-scoped creation (create_run_session) keeps its own
    // readiness-seeded default and never reads this key.
    let supervisor_model = state.server_settings().ask.supervisor_model.clone();
    let (provider, model) = match create_session_model(
        state.catalog().as_ref(),
        &eligible,
        &request,
        supervisor_model.as_deref(),
    ) {
        Ok(selection) => selection,
        Err(err) => return err.into_response(),
    };

    let session_id = SessionId::new();
    let now = Utc::now();
    let event = match append_run_session_event(
        &state,
        None,
        session_id,
        SessionEventBody::Created(SessionCreatedProps {
            title:      request.title,
            model:      Some(model),
            provider:   Some(provider),
            capability: AskFabroCapability::FullAccess,
        }),
        now,
    )
    .await
    {
        Ok(event) => event,
        Err(err) => return store_error(&err).into_response(),
    };

    match project_run_session(session_id, &[event]) {
        Some(session) => (StatusCode::CREATED, Json(session.record)).into_response(),
        None => ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Session event projection failed.",
        )
        .into_response(),
    }
}

async fn get_session(
    _auth: RequiredUser,
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    let session_id = match parse_session_id(&id) {
        Ok(id) => id,
        Err(err) => return err.into_response(),
    };
    let (_, session) = match load_session(&state, session_id).await {
        Ok(context) => context,
        Err(response) => return response,
    };
    Json(SessionDetail::new(session.record, session.last_seq)).into_response()
}

/// Explicit deletion (work#1535): removes the session's events and its
/// stored conversation record — the session leaves the index and its
/// transcript is no longer reachable. Unlike the conversation reset door,
/// a deleted session is not kept readable; deleting an unknown id 404s.
/// Only an authenticated user principal may delete: a worker token (the
/// stage agent's `fabro_ask` caller) is refused.
async fn delete_session(
    _auth: RequiredUser,
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    let session_id = match parse_session_id(&id) {
        Ok(id) => id,
        Err(err) => return err.into_response(),
    };
    if let Err(response) = load_session_owner(&state, session_id).await {
        return response;
    }
    // A cached agent dies with the session: a later turn on this id must
    // rebuild fresh instead of resuming the deleted conversation.
    state.session_runtimes().invalidate_agent(session_id).await;
    // The same order as the run-deletion chain: the events first (the
    // index and the transcript die with them), then the durable record.
    if let Err(err) = state
        .stores
        .session_events
        .delete_for_session(session_id)
        .await
    {
        return store_error(&err).into_response();
    }
    if let Err(err) = state.stores.session_records.delete(session_id).await {
        return store_error(&err).into_response();
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn session_method_not_found() -> Response {
    StatusCode::NOT_FOUND.into_response()
}

/// The server-enforced capability flip (ADR-0046 scope 2): only an
/// authenticated user principal may flip an Ask Fabro session between
/// `read_only` and `full_access` — a worker token (the stage agent's
/// `fabro_ask` caller) is refused. The flip persists as the session's
/// `run.session.capability.changed` event and audits into the run stream
/// as a `session.capability` platform record; a turn already in flight
/// keeps the posture it was built under, and the next turn rebuilds the
/// agent under the new one.
async fn set_session_capability(
    actor: RequiredUser,
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(request): Json<SetSessionCapabilityRequest>,
) -> Response {
    let session_id = match parse_session_id(&id) {
        Ok(id) => id,
        Err(err) => return err.into_response(),
    };
    let (run_id, session) = match load_session(&state, session_id).await {
        Ok(context) => context,
        Err(response) => return response,
    };
    if session.record.capability == request.capability {
        return Json(SessionDetail::new(session.record, session.last_seq)).into_response();
    }
    let actor_login = Some(actor.0.login.clone());
    // The run-stream audit (ADR-0046): mirrored onto the run stream ONLY
    // when the session is run-anchored — a runless session has no run to
    // mirror onto, and platform records are run-keyed (the events
    // strategy). The session event below is the audit that always lands.
    if let Some(run_id) = run_id {
        let record = PlatformRecord::SessionCapability(SessionCapabilityRecord {
            session_id,
            capability: request.capability,
            actor: actor_login.clone(),
        });
        if let Err(err) = run_records::append(&state, run_id, record).await {
            error!(
                error = %err,
                run_id = %run_id,
                session_id = %session_id,
                "Failed to append the session capability record"
            );
            return ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to record the capability change: {err}"),
            )
            .into_response();
        }
    }
    let now = Utc::now();
    let event = match append_run_session_event(
        &state,
        run_id,
        session_id,
        SessionEventBody::CapabilityChanged(SessionCapabilityChangedProps {
            capability: request.capability,
            actor:      actor_login,
        }),
        now,
    )
    .await
    {
        Ok(event) => event,
        Err(err) => return store_error(&err).into_response(),
    };
    // The cached agent was built under the old posture; drop it so the
    // next turn rebuilds under the new capability.
    state.session_runtimes().invalidate_agent(session_id).await;
    let mut record = session.record;
    record.capability = request.capability;
    record.updated_at = now;
    Json(SessionDetail::new(record, event.seq)).into_response()
}

/// Query parameters for `/sessions/{id}/events`: the first sequence number
/// to include and the page size.
#[derive(serde::Deserialize)]
struct SessionEventListParams {
    #[serde(default)]
    since_seq: Option<u32>,
    #[serde(default)]
    limit:     Option<usize>,
}

impl SessionEventListParams {
    fn since_seq(&self) -> u32 {
        self.since_seq.unwrap_or(1).max(1)
    }

    fn limit(&self) -> usize {
        self.limit.unwrap_or(100).clamp(1, 1000)
    }
}

async fn list_session_events(
    _auth: RequiredUser,
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(params): Query<SessionEventListParams>,
) -> Response {
    let session_id = match parse_session_id(&id) {
        Ok(id) => id,
        Err(err) => return err.into_response(),
    };
    if let Err(response) = load_session_owner(&state, session_id).await {
        return response;
    }
    let limit = params.limit();
    match state
        .stores
        .session_events
        .list_from(session_id, params.since_seq(), limit.saturating_add(1))
        .await
    {
        Ok(mut data) => {
            let has_more = data.len() > limit;
            data.truncate(limit);
            Json(PaginatedSessionEventList {
                data,
                meta: PaginationMeta {
                    has_more,
                    total: None,
                },
            })
            .into_response()
        }
        Err(err) => store_error(&err).into_response(),
    }
}

#[derive(serde::Deserialize)]
struct AttachSessionParams {
    #[serde(default)]
    since_seq: Option<u32>,
}

async fn attach_session_events(
    _auth: RequiredUser,
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(params): Query<AttachSessionParams>,
) -> Response {
    const ATTACH_REPLAY_BATCH_LIMIT: usize = 256;

    let session_id = match parse_session_id(&id) {
        Ok(id) => id,
        Err(err) => return err.into_response(),
    };
    if let Err(response) = load_session_owner(&state, session_id).await {
        return response;
    }
    let start_seq = match params.since_seq {
        Some(seq) => seq.max(1),
        None => match state.stores.session_events.last_seq(session_id).await {
            Ok(last_seq) => last_seq.map_or(1, |seq| seq.saturating_add(1)),
            Err(err) => return store_error(&err).into_response(),
        },
    };
    let shutdown = state.shutdown_token();
    let (sender, receiver) = mpsc::channel(SESSION_SSE_BUFFER_CAPACITY);
    tokio::spawn(async move {
        let events = &state.stores.session_events;
        let mut next_seq = start_seq;
        // Subscribed before the replay, so an event committed between the
        // replay's last page and the live loop is not missed: the live loop
        // skips what the replay already sent by sequence number.
        let mut live = events.subscribe();
        'replay: loop {
            loop {
                let Ok(batch) = events
                    .list_from(session_id, next_seq, ATTACH_REPLAY_BATCH_LIMIT + 1)
                    .await
                else {
                    return;
                };
                let has_more = batch.len() > ATTACH_REPLAY_BATCH_LIMIT;
                for event in batch.into_iter().take(ATTACH_REPLAY_BATCH_LIMIT) {
                    next_seq = event.seq.saturating_add(1);
                    if !send_attach_sse_event(&sender, &shutdown, session_sse_event(&event)).await {
                        return;
                    }
                }
                if !has_more {
                    break;
                }
            }

            loop {
                tokio::select! {
                    biased;
                    () = shutdown.cancelled() => return,
                    () = sender.closed() => return,
                    next = live.recv() => match next {
                        Ok(event) => {
                            if event.session_id != session_id || event.seq < next_seq {
                                continue;
                            }
                            next_seq = event.seq.saturating_add(1);
                            if !send_attach_sse_event(
                                &sender,
                                &shutdown,
                                session_sse_event(&event),
                            )
                            .await
                            {
                                return;
                            }
                        }
                        // The subscriber fell behind the store's buffer; the
                        // table holds what it missed.
                        Err(RecvError::Lagged(_)) => continue 'replay,
                        Err(RecvError::Closed) => return,
                    }
                }
            }
        }
    });

    Sse::new(ReceiverStream::new(receiver))
        .keep_alive(KeepAlive::default())
        .into_response()
}

async fn submit_turn(
    // The stage agent's `fabro_ask` call submits its turn with a worker
    // token (fabro-43cf); users submit theirs through the web UI or CLI.
    _auth: RequiredRunToolActor,
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(request): Json<SubmitTurnRequest>,
) -> Response {
    let session_id = match parse_session_id(&id) {
        Ok(id) => id,
        Err(err) => return err.into_response(),
    };
    let (run_id, session) = match load_session(&state, session_id).await {
        Ok(context) => context,
        Err(response) => return response,
    };
    let input = request.input;

    let turn_id = match request.turn_id {
        Some(turn_id) => turn_id,
        None => TurnId::new(),
    };
    let turn_lease = match state.session_runtimes().reserve_turn(session_id, turn_id) {
        Ok(lease) => lease,
        Err(StartTurnError::ActiveTurn { turn_id }) => {
            let mut response = ApiError::with_code(
                StatusCode::CONFLICT,
                "Session already has an active turn.",
                "session_active_turn",
            )
            .into_response();
            if let Ok(value) = HeaderValue::from_str(&turn_id.to_string()) {
                response
                    .headers_mut()
                    .insert("x-fabro-active-turn-id", value);
            }
            return response;
        }
    };

    let (sender, receiver) = mpsc::channel(SESSION_SSE_BUFFER_CAPACITY);
    let now = Utc::now();
    for body in [
        SessionEventBody::TurnStarted(SessionTurnStartedProps {
            turn_id,
            input: input.clone(),
        }),
        SessionEventBody::UserMessage(SessionUserMessageProps {
            turn_id,
            text: input.clone(),
        }),
    ] {
        match append_and_send_event(&state, &sender, run_id, session_id, body, now).await {
            Ok(()) => {}
            Err(err) => {
                drop(turn_lease);
                return store_error(&err).into_response();
            }
        }
    }

    tokio::spawn(run_streaming_turn(
        state, run_id, session, turn_id, input, sender, turn_lease,
    ));
    let mut response = Sse::new(ReceiverStream::new(receiver))
        .keep_alive(KeepAlive::default())
        .into_response();
    if let Ok(value) = HeaderValue::from_str(&turn_id.to_string()) {
        response.headers_mut().insert("x-fabro-turn-id", value);
    }
    response
}

async fn interrupt_turn(
    _auth: RequiredUser,
    State(state): State<Arc<AppState>>,
    Path((id, turn_id)): Path<(String, String)>,
) -> Response {
    let session_id = match parse_session_id(&id) {
        Ok(id) => id,
        Err(err) => return err.into_response(),
    };
    let turn_id = match parse_turn_id(&turn_id) {
        Ok(id) => id,
        Err(err) => return err.into_response(),
    };
    let (run_id, _) = match load_session(&state, session_id).await {
        Ok(context) => context,
        Err(response) => return response,
    };
    let pending_interrupt = match state
        .session_runtimes()
        .request_interrupt(session_id, turn_id)
    {
        Ok(pending_interrupt) => pending_interrupt,
        Err(InterruptTurnError::NotActive) => {
            return ApiError::new(StatusCode::CONFLICT, "Turn is not active for this session.")
                .into_response();
        }
    };
    match append_run_session_event(
        &state,
        run_id,
        session_id,
        SessionEventBody::TurnInterrupted(SessionTurnInterruptedProps {
            turn_id,
            error: Some("Interrupted.".to_string()),
        }),
        Utc::now(),
    )
    .await
    {
        Ok(event) => {
            pending_interrupt.cancel();
            (StatusCode::ACCEPTED, Json(event)).into_response()
        }
        Err(err) => {
            drop(pending_interrupt);
            store_error(&err).into_response()
        }
    }
}

async fn run_streaming_turn(
    state: Arc<AppState>,
    run_id: Option<RunId>,
    session: ProjectedRunSession,
    turn_id: TurnId,
    input: String,
    sender: SessionSseSender,
    turn_lease: SessionTurnLease,
) {
    let session_id = session.record.id;
    if turn_lease.interrupt_requested() {
        let _ = append_and_send_event(
            &state,
            &sender,
            run_id,
            session_id,
            SessionEventBody::TurnInterrupted(SessionTurnInterruptedProps {
                turn_id,
                error: Some("Interrupted.".to_string()),
            }),
            Utc::now(),
        )
        .await;
        return;
    }

    let outcome = {
        let runtime_entry = turn_lease.entry();
        let mut slot = runtime_entry.lock_agent().await;
        if slot.agent.is_none() {
            let built = match run_id {
                Some(run_id) => build_agent(&state, run_id, &session).await,
                None => build_runless_agent(&state, &session).await,
            };
            match built {
                Ok(built) => {
                    slot.agent = Some(built.agent);
                    slot.guard = built.guard;
                }
                Err(err) => {
                    let shape = if run_id.is_some() {
                        "run-backed"
                    } else {
                        "runless"
                    };
                    error!(error = ?err, session_id = %session_id, turn_id = %turn_id, session_shape = shape, "Failed to build session runtime");
                    let _ = append_and_send_event(
                        &state,
                        &sender,
                        run_id,
                        session_id,
                        turn_failed_body(
                            turn_id,
                            err.to_string(),
                            None,
                            err.code(),
                            err.retryable(),
                        ),
                        Utc::now(),
                    )
                    .await;
                    return;
                }
            }
        }
        let agent = slot
            .agent
            .as_mut()
            .expect("session runtime slot should be loaded");
        let cancel_token = CancellationToken::new();
        turn_lease.attach_cancel_token(&cancel_token);
        let model_input = match run_id {
            Some(run_id) => match state.load_run_projection(&run_id).await {
                Ok(projection) => {
                    let snapshot = build_ask_fabro_run_snapshot(&projection, run_id);
                    build_ask_fabro_turn_input(&input, &snapshot)
                }
                Err(err) => {
                    warn!(
                        error = err.detail(),
                        session_id = %session_id,
                        turn_id = %turn_id,
                        "Failed to build Ask Fabro run snapshot"
                    );
                    let snapshot = format!(
                        "Run ID: {run_id}\nRun snapshot unavailable: failed to load current run projection."
                    );
                    build_ask_fabro_turn_input(&input, &snapshot)
                }
            },
            // A runless supervisor turn carries no run snapshot: the
            // conversation determines the context (work#1677).
            None => input,
        };
        let mut output = None;
        let result = Box::pin(drive_agent(
            &state,
            agent,
            run_id,
            session_id,
            turn_id,
            &model_input,
            &cancel_token,
            &sender,
            &mut output,
        ))
        .await;
        // The record is taken after the prompt's event barrier, so it holds
        // the whole turn. Persisting it after every turn is what makes the
        // session resumable by another process.
        if !matches!(result, Ok(Err(pebble_coding_agent::Error::SessionClosed))) {
            if let Err(err) = state
                .stores
                .session_records
                .put(session_id, run_id, &agent.to_record(), Utc::now())
                .await
            {
                error!(error = %err, session_id = %session_id, "Failed to persist Ask Fabro session record");
            }
        }
        TurnExecutionOutcome { result, output }
    };

    match outcome.result {
        Ok(Ok(())) => {
            let _ = append_and_send_event(
                &state,
                &sender,
                run_id,
                session_id,
                SessionEventBody::TurnSucceeded(SessionTurnSucceededProps {
                    turn_id,
                    output: outcome.output,
                }),
                Utc::now(),
            )
            .await;
            // A terminal run's session is turn-scoped (fabro-afab; the
            // legacy TurnScopedSandbox): the turn that restarted the
            // sandbox ends it here — the agent leaves the slot, the next
            // turn resumes from the persisted record, and the sandbox
            // stops. A live run's agent stays cached; its run owns the
            // sandbox.
            turn_lease.entry().evict_turn_scoped().await;
        }
        Ok(Err(err)) => {
            turn_lease.entry().clear_agent().await;
            let body = if matches!(err, AgentError::Interrupted(_)) {
                SessionEventBody::TurnInterrupted(SessionTurnInterruptedProps {
                    turn_id,
                    error: Some(err.to_string()),
                })
            } else {
                let code = agent_failure_code(&err);
                turn_failed_body(turn_id, err.to_string(), outcome.output, code, false)
            };
            let _ =
                append_and_send_event(&state, &sender, run_id, session_id, body, Utc::now()).await;
        }
        Err(err) => {
            turn_lease.entry().clear_agent().await;
            let _ = append_and_send_event(
                &state,
                &sender,
                run_id,
                session_id,
                turn_failed_body(
                    turn_id,
                    err.to_string(),
                    outcome.output,
                    SessionTurnFailedCode::AgentError,
                    false,
                ),
                Utc::now(),
            )
            .await;
        }
    }
}

struct TurnExecutionOutcome {
    result: anyhow::Result<Result<(), AgentError>>,
    output: Option<String>,
}

#[derive(Debug, thiserror::Error)]
enum AskFabroBuildError {
    #[error("{0}")]
    LlmUnconfigured(String),
    #[error("{0}")]
    ModelUnavailable(String),
    #[error("run has no sandbox available for Ask Fabro")]
    NoSandbox,
    #[error("run sandbox is unavailable for Ask Fabro: {0}")]
    SandboxUnavailable(#[source] anyhow::Error),
    #[error("failed to create Ask Fabro agent session: {0}")]
    Agent(#[source] anyhow::Error),
}

impl AskFabroBuildError {
    fn code(&self) -> SessionTurnFailedCode {
        match self {
            Self::NoSandbox => SessionTurnFailedCode::NoSandbox,
            Self::SandboxUnavailable(_) => SessionTurnFailedCode::SandboxUnavailable,
            Self::LlmUnconfigured(_) => SessionTurnFailedCode::LlmUnconfigured,
            Self::ModelUnavailable(_) => SessionTurnFailedCode::ModelUnavailable,
            Self::Agent(_) => SessionTurnFailedCode::AgentError,
        }
    }

    /// No Ask-Fabro build failure is retryable (work#1506): a reaped
    /// sandbox never comes back on retry — `attach_running_run_sandbox`
    /// is the one place that could revive a live run's sandbox, and it has
    /// already failed by the time `SandboxUnavailable` exists. Retrying the
    /// turn just re-fails in one second, so the turn event says
    /// `retryable: false` for every build failure.
    fn retryable(&self) -> bool {
        match self {
            // No variant survives a retry: LLM/model failures need
            // operator config, agent failures are session rebuilds the
            // next turn performs anyway, and a reaped sandbox never
            // comes back — `attach_running_run_sandbox` is the one place
            // that could revive a live run's sandbox, and it has already
            // failed by the time `SandboxUnavailable` exists. Retrying
            // the turn just re-fails in one second.
            Self::LlmUnconfigured(_)
            | Self::ModelUnavailable(_)
            | Self::NoSandbox
            | Self::SandboxUnavailable(_)
            | Self::Agent(_) => false,
        }
    }
}

/// One built Ask Fabro agent with the liveness guard over the run sandbox
/// it was built on (fabro-afab): the guard is terminal exactly when the
/// run had already ended, and the turn that loads the agent stops that
/// sandbox again when it ends.
struct BuiltSessionAgent {
    agent: CodingAgent,
    /// The sandbox liveness guard. `None` for a runless session (work#1677):
    /// the supervisor attaches no sandbox at all.
    guard: Option<sandbox_access::InspectionSandbox>,
}

/// The Ask Fabro agent for a RUNLESS session (work#1677): the global
/// supervisor. No run projection, no sandbox — the agent runs in the
/// deny-exec environment and acts purely through its platform tools over
/// the minted supervisor token. A runless session starts full access
/// (the operator grant its grill recorded, 2026-11-25).
async fn build_runless_agent(
    state: &AppState,
    session: &ProjectedRunSession,
) -> Result<BuiltSessionAgent, AskFabroBuildError> {
    let catalog = state.catalog();
    let llm_result = state.resolve_llm_client().await.map_err(|err| {
        AskFabroBuildError::LlmUnconfigured(format!("LLM credentials are not configured: {err}"))
    })?;
    for (provider, issue) in &llm_result.auth_issues {
        warn!(provider = %provider, error = ?issue, "LLM provider unavailable due to auth issue");
    }
    for issue in &llm_result.build_issues {
        warn!(provider = %issue.provider, error = ?issue.cause, "LLM provider unavailable due to build issue");
    }
    let (provider_id, model) = selected_session_model(&catalog, &llm_result, session)?;
    if !llm_result.has_provider(&provider_id) {
        let message = format!("LLM credentials not configured for provider '{provider_id}'");
        return if session.record.model.is_some() {
            Err(AskFabroBuildError::ModelUnavailable(message))
        } else {
            Err(AskFabroBuildError::LlmUnconfigured(message))
        };
    }

    // The supervisor token: the supervisor scope is what the run-scoped
    // guards read, and it accepts ANY run — the token's run_id claim is a
    // fresh throwaway id that names no real run. Strict-equality worker
    // doors can never match it, so the sentinel grants nothing beyond the
    // scope the grill's capability decision already carries.
    // Work doors read the supervisor scope: since denkhaus/work#1709 the
    // session's explicit project id is authoritative for them, and an
    // omitted project gets a teaching error instead of a lookup of this
    // throwaway run id.
    let worker_token = issue_worker_token_with_scopes(
        state.worker_token_keys(),
        &RunId::new(),
        WorkerScopeSet::run_worker_supervisor(),
    )
    .map_err(|err| {
        AskFabroBuildError::Agent(anyhow::Error::new(err).context("failed to sign worker token"))
    })?;
    let target = state
        .self_server_target()
        .map_err(AskFabroBuildError::Agent)?;
    let api_client = fabro_client::Client::builder()
        .target(target)
        .credential(fabro_client::Credential::Worker(worker_token))
        .connect()
        .await
        .map_err(AskFabroBuildError::Agent)?;
    // The backend is never run-scoped: the supervisor reaches every run.
    let backend = ClientBackend::new(Arc::new(api_client));
    let services = FabroRunToolServices {
        backend:        Arc::new(backend),
        // No ambient anchor: a runless session's tools take explicit run
        // selectors.
        current_run_id: None,
        stage:          None,
    };
    let mut tool_names = ASK_FABRO_RUN_TOOL_NAMES.to_vec();
    tool_names.extend_from_slice(ASK_FABRO_SUPERVISOR_RUN_TOOL_NAMES);
    let mut ask_tools = register_named_fabro_run_tools(&services, &tool_names);
    ask_tools.push(super::fork_ask_docs::docs_tool());
    let selector = format!("{provider_id}/{model}");

    let stored = state
        .stores
        .session_records
        .get(session.record.id)
        .await
        .map_err(|err| AskFabroBuildError::Agent(anyhow::Error::new(err)))?;
    let builder = match stored {
        Some(stored) => {
            let mut record = stored.record;
            if let Ok(Some(last_seq)) = state
                .stores
                .session_events
                .last_seq(session.record.id)
                .await
            {
                record.resume_after(u64::from(last_seq));
            }
            CodingAgent::resume(
                llm_result.client,
                Arc::new(DenyExecEnvironment::new("/ask-fabro-supervisor")),
                record,
                ResumeMode::RecordedModel,
            )
        }
        None => CodingAgent::builder(
            llm_result.client,
            Arc::new(DenyExecEnvironment::new("/ask-fabro-supervisor")),
        )
        .model(selector)
        .options(CodingAgentOptions::default().with_context_compaction(true)),
    };
    let agent = builder
        .tools(ask_tools)
        .tool_middleware(Arc::new(PermissionMiddleware::new(Arc::new(
            AskFabroToolPolicy {
                capability: session.record.capability,
            },
        ))))
        .system_prompt_transform(Arc::new(AskFabroPrompt {
            capability: session.record.capability,
            runless:    true,
        }))
        .redactor(Arc::new(SecretRedactor))
        .build()
        .await
        .map_err(|err| AskFabroBuildError::Agent(anyhow::Error::new(err)))?;
    Ok(BuiltSessionAgent { agent, guard: None })
}

/// The Ask Fabro agent for `session`: resumed from its stored record when a
/// turn has been persisted, built fresh otherwise.
async fn build_agent(
    state: &AppState,
    run_id: RunId,
    session: &ProjectedRunSession,
) -> Result<BuiltSessionAgent, AskFabroBuildError> {
    let catalog = state.catalog();
    let llm_result = state.resolve_llm_client().await.map_err(|err| {
        AskFabroBuildError::LlmUnconfigured(format!("LLM credentials are not configured: {err}"))
    })?;
    for (provider, issue) in &llm_result.auth_issues {
        warn!(provider = %provider, error = ?issue, "LLM provider unavailable due to auth issue");
    }
    for issue in &llm_result.build_issues {
        warn!(provider = %issue.provider, error = ?issue.cause, "LLM provider unavailable due to build issue");
    }
    let (provider_id, model) = selected_session_model(&catalog, &llm_result, session)?;
    if !llm_result.has_provider(&provider_id) {
        let message = format!("LLM credentials not configured for provider '{provider_id}'");
        return if session.record.model.is_some() {
            Err(AskFabroBuildError::ModelUnavailable(message))
        } else {
            Err(AskFabroBuildError::LlmUnconfigured(message))
        };
    }

    let projection = state
        .load_run_projection(&run_id)
        .await
        .map_err(|err| AskFabroBuildError::Agent(anyhow::anyhow!("{}", err.detail())))?;
    let sandbox_record = projection
        .sandbox
        .as_ref()
        .ok_or(AskFabroBuildError::NoSandbox)?;
    let sandbox_instance = sandbox_record.instance().ok_or_else(|| {
        AskFabroBuildError::SandboxUnavailable(anyhow::anyhow!("run sandbox was not created"))
    })?;
    let access = state
        .provider_access()
        .await
        .map_err(|err| AskFabroBuildError::Agent(anyhow::Error::new(err)))?;
    let handle = sandbox_access::attach_running_run_sandbox(&access, sandbox_instance, run_id)
        .await
        .map_err(AskFabroBuildError::SandboxUnavailable)?;
    // The activation above may have restarted the run's sandbox. A live
    // run owns that liveness; a terminal run's sandbox runs only for as
    // long as this agent does, so the guard wraps the handle before
    // anything below can still fail (every such failure drops the guard
    // and its Drop stops the sandbox again — fabro-afab, the legacy
    // turn-scoped terminal-run session).
    let guard = if projection.is_terminal() {
        // The eviction stop serializes through the run's gate against
        // access-time windows (fabro-2c17).
        Some(sandbox_access::InspectionSandbox::terminal(
            Arc::clone(&handle),
            Some(sandbox_access::run_sandbox_gate(&run_id)),
        ))
    } else {
        Some(sandbox_access::InspectionSandbox::live(Arc::clone(&handle)))
    };
    let environment: Arc<dyn Environment> = Arc::new(
        SandboxEnvironment::attach(handle, &sandbox_instance.runtime.working_directory)
            .await
            .map_err(|err| AskFabroBuildError::SandboxUnavailable(anyhow::Error::new(err)))?,
    );

    // Give the Ask Fabro agent access to read-only run-inspection tools scoped
    // to its owning run. The session reaches the local HTTP API via a same-run
    // worker token; the scoped backend rejects accidental cross-run tool calls
    // and the server's auth middleware remains a backstop for direct HTTP.
    // The run tools require the agent:run_tools capability on worker tokens.
    // The session stays read-only: the permission middleware denies every tool
    // outside the allowed list, so the broader transport scope cannot be
    // reached through the analyst.
    //
    // A full-access session (ADR-0046) is the supervisor: its token carries
    // the agent:supervisor capability and its backend drops the run-scope
    // pin, so cross-run tool calls stop being rejected — the conversation's
    // own run stays the anchor `current_run_id` names.
    let capability = session.record.capability;
    let scopes = if capability == AskFabroCapability::FullAccess {
        WorkerScopeSet::run_worker_supervisor()
    } else {
        WorkerScopeSet::run_worker_with_agent_run_tools()
    };
    let worker_token = issue_worker_token_with_scopes(state.worker_token_keys(), &run_id, scopes)
        .map_err(|err| {
        AskFabroBuildError::Agent(anyhow::Error::new(err).context("failed to sign worker token"))
    })?;
    let target = state
        .self_server_target()
        .map_err(AskFabroBuildError::Agent)?;
    let api_client = fabro_client::Client::builder()
        .target(target)
        .credential(fabro_client::Credential::Worker(worker_token))
        .connect()
        .await
        .map_err(AskFabroBuildError::Agent)?;
    let mut backend = ClientBackend::new(Arc::new(api_client));
    if capability == AskFabroCapability::ReadOnly {
        backend = backend.with_run_scope(run_id);
    }
    let services = FabroRunToolServices {
        backend:        Arc::new(backend),
        current_run_id: Some(run_id),
        // An Ask Fabro session serves no workflow stage: the observation
        // recorder refuses there (ADR-0038), so it is not in the ask set
        // either.
        stage:          None,
    };
    let mut tool_names = ASK_FABRO_RUN_TOOL_NAMES.to_vec();
    if capability == AskFabroCapability::FullAccess {
        tool_names.extend_from_slice(ASK_FABRO_SUPERVISOR_RUN_TOOL_NAMES);
    }
    let mut ask_tools = register_named_fabro_run_tools(&services, &tool_names);
    // Fork feature (fabro-43cf): the analyst also reads the embedded
    // platform docs corpus — the target run's checkout is a foreign repo
    // to Fabro's own docs.
    ask_tools.push(super::fork_ask_docs::docs_tool());
    let selector = format!("{provider_id}/{model}");

    // A resumed session continues its stored conversation on the model it
    // recorded; a record whose events outran it (a crash between the event
    // append and the record write) is moved past the session's last
    // sequence so the stream never reuses a number.
    let stored = state
        .stores
        .session_records
        .get(session.record.id)
        .await
        .map_err(|err| AskFabroBuildError::Agent(anyhow::Error::new(err)))?;
    let builder = match stored {
        Some(stored) => {
            let mut record = stored.record;
            if let Ok(Some(last_seq)) = state
                .stores
                .session_events
                .last_seq(session.record.id)
                .await
            {
                record.resume_after(u64::from(last_seq));
            }
            CodingAgent::resume(
                llm_result.client,
                environment,
                record,
                ResumeMode::RecordedModel,
            )
        }
        None => CodingAgent::builder(llm_result.client, environment)
            .model(selector)
            .options(
                CodingAgentOptions::default()
                    // A short-lived analyst has no project memory or skills of
                    // its own; the prompt says what it may do.
                    .with_context_compaction(true),
            ),
    };
    let agent = builder
        .tools(ask_tools)
        // The capability-stateful policy hides and refuses every other
        // tool: read-only gets exactly the read tools and the two run
        // tools; full access adds the supervisor registry (ADR-0046).
        .tool_middleware(Arc::new(PermissionMiddleware::new(Arc::new(
            AskFabroToolPolicy { capability },
        ))))
        .system_prompt_transform(Arc::new(AskFabroPrompt {
            capability,
            runless: false,
        }))
        .redactor(Arc::new(SecretRedactor))
        .build()
        .await
        .map_err(|err| AskFabroBuildError::Agent(anyhow::Error::new(err)))?;
    Ok(BuiltSessionAgent { agent, guard })
}

fn selected_session_model(
    catalog: &Catalog,
    llm_result: &FabroClient,
    session: &ProjectedRunSession,
) -> Result<(ProviderId, String), AskFabroBuildError> {
    let eligible = llm_result
        .provider_ids()
        .into_iter()
        .collect::<std::collections::HashSet<_>>();
    let record = &session.record;
    let selected = selection::resolve_selection(
        catalog,
        record.model.as_deref(),
        record.provider.as_ref(),
        &eligible,
    )
    .map_err(|error| {
        // A missing default with no provider pin means no LLM is
        // configured at all; every other failure is about the requested
        // model/provider.
        if record.provider.is_none() && matches!(error, ModelSelectionError::NoDefaultModel { .. })
        {
            AskFabroBuildError::LlmUnconfigured(error.to_string())
        } else {
            AskFabroBuildError::ModelUnavailable(error.to_string())
        }
    })?;
    Ok((selected.provider, selected.model))
}

/// The runless door's model resolution (work#1690): the explicit request
/// pin wins, then the `ask.supervisor_model` setting, then the catalog
/// default. The setting is deploy-rendered config, so unlike a request pin
/// (whose unknown selectors pass through verbatim) it is validated against
/// the catalog HERE: creation fails with a teaching 400 naming the key,
/// not on the operator's first message.
fn create_session_model(
    catalog: &Catalog,
    eligible: &std::collections::HashSet<ProviderId>,
    request: &CreateSessionRequest,
    supervisor_model: Option<&str>,
) -> Result<(ProviderId, String), ApiError> {
    let setting_pinned = request.model.is_none() && supervisor_model.is_some();
    if setting_pinned && supervisor_model.is_some_and(|value| value.trim().is_empty()) {
        return Err(ApiError::bad_request(
            "ask.supervisor_model must not be empty.",
        ));
    }
    let requested = request.model.as_deref().or(supervisor_model);
    let selection =
        match canonical_session_model(catalog, eligible, requested, request.provider.as_ref()) {
            Ok(selection) => selection,
            Err(error) => {
                return Err(if setting_pinned {
                    supervisor_model_error(&error)
                } else {
                    error
                });
            }
        };
    if setting_pinned {
        // The strict creation-time check (work#1690): the resolved pair
        // must name a real offering on an enabled provider. This is where
        // a bare unknown selector lands, because the request path would
        // have passed it through verbatim.
        let known = catalog
            .enabled_provider(selection.0.as_str())
            .is_some_and(|provider| provider.offering(selection.1.as_str()).is_some());
        if !known {
            return Err(unknown_supervisor_model_error(
                catalog,
                eligible,
                supervisor_model.expect("setting_pinned implies the setting is set"),
            ));
        }
    }
    Ok(selection)
}

/// Prefixes a resolution failure with the setting that supplied the value,
/// so a 400 about the session model names `ask.supervisor_model` as its
/// origin (work#1690).
fn supervisor_model_error(error: &ApiError) -> ApiError {
    ApiError::bad_request(format!("ask.supervisor_model: {}", error.detail()))
}

/// The teaching 400 for a setting that names no catalog offering
/// (work#1690): the message names the key, quotes the offending value,
/// and lists the `provider:model` pairs the eligible providers offer.
fn unknown_supervisor_model_error(
    catalog: &Catalog,
    eligible: &std::collections::HashSet<ProviderId>,
    value: &str,
) -> ApiError {
    let mut models: Vec<String> = catalog
        .enabled_providers()
        .into_iter()
        .filter(|provider| eligible.contains(provider.id()))
        .flat_map(CatalogProvider::offerings)
        .map(|offering| format!("{}:{}", offering.provider.id(), offering.model.id()))
        .collect();
    models.sort();
    models.dedup();
    ApiError::bad_request(format!(
        "ask.supervisor_model names unknown model '{}'; available models: {}",
        value.trim(),
        models.join(", ")
    ))
}

fn canonical_session_model(
    catalog: &Catalog,
    eligible: &std::collections::HashSet<ProviderId>,
    requested: Option<&str>,
    explicit_provider: Option<&ProviderId>,
) -> Result<(ProviderId, String), ApiError> {
    let explicit_provider = explicit_provider
        .map(|provider| {
            enabled_provider_id(catalog, provider.as_str()).ok_or_else(|| {
                session_selection_error(&ModelSelectionError::UnknownProvider {
                    provider: provider.to_string(),
                })
            })
        })
        .transpose()?;
    let Some(requested) = requested else {
        let selected =
            selection::resolve_selection(catalog, None, explicit_provider.as_ref(), eligible)
                .map_err(|error| session_selection_error(&error))?;
        return Ok((selected.provider, selected.model));
    };
    let requested = requested.trim();
    if requested.is_empty() {
        return Err(ApiError::bad_request("Session model must not be empty."));
    }
    // An aggregator's wire id (`openai/gpt-5.6-sol` on OpenRouter) is matched
    // whole on a pinned provider before its prefix is read as a provider.
    if let Some(explicit) = explicit_provider.as_ref().filter(|p| eligible.contains(*p)) {
        if let Some(entry) = catalog
            .enabled_provider(explicit.as_str())
            .and_then(|provider| provider.offering(requested))
        {
            return Ok((explicit.clone(), entry.model.id().to_string()));
        }
    }
    let model_ref = requested
        .parse::<SettingsModelRef>()
        .map_err(|err| ApiError::bad_request(err.to_string()))?
        .qualify(catalog);
    let (qualified_provider, selector) = match model_ref {
        SettingsModelRef::Qualified { provider, selector } => {
            let provider = enabled_provider_id(catalog, &provider).ok_or_else(|| {
                session_selection_error(&ModelSelectionError::UnknownProvider { provider })
            })?;
            // When the prefixed provider is not ready, the whole string may
            // still be an eligible aggregator's wire id for the same model.
            if explicit_provider.is_none() && !eligible.contains(&provider) {
                if let Some(found) = api_model_on_eligible(catalog, requested, eligible) {
                    return Ok(found);
                }
            }
            if let Some(explicit) = explicit_provider.as_ref() {
                if explicit != &provider {
                    return Err(ApiError::bad_request(format!(
                        "Session provider pin '{explicit}' conflicts with model reference provider \
                         '{provider}'."
                    )));
                }
            }
            (Some(provider), selector)
        }
        SettingsModelRef::Bare(selector) => {
            if explicit_provider.is_none() && catalog.enabled_provider(&selector).is_some() {
                let detail = if catalog.is_model_selector(&selector) {
                    format!(
                        "Session model reference '{selector}' is ambiguous between a provider and \
                         a model selector; supply `provider` or use `provider:model`."
                    )
                } else {
                    format!(
                        "Session model reference '{selector}' names a provider; include a model ID."
                    )
                };
                return Err(ApiError::bad_request(detail));
            }
            (None, selector)
        }
    };
    let provider = qualified_provider.as_ref().or(explicit_provider.as_ref());
    let selected = selection::resolve_selection(catalog, Some(&selector), provider, eligible)
        .map_err(|error| session_selection_error(&error))?;
    Ok((selected.provider, selected.model))
}

/// The highest-priority eligible provider offering `api_model` as a wire id.
fn api_model_on_eligible(
    catalog: &Catalog,
    api_model: &str,
    eligible: &std::collections::HashSet<ProviderId>,
) -> Option<(ProviderId, String)> {
    catalog
        .enabled_providers()
        .into_iter()
        .filter(|provider| eligible.contains(provider.id()))
        .find_map(|provider| {
            provider
                .offerings()
                .find(|model| model.model.api_model() == api_model)
                .map(|model| (provider.id().clone(), model.model.id().to_string()))
        })
}

/// The catalog id of an enabled provider named by id or alias.
fn enabled_provider_id(catalog: &Catalog, selector: &str) -> Option<ProviderId> {
    catalog
        .enabled_provider(selector)
        .map(|provider| provider.id().clone())
}

fn session_selection_error(error: &ModelSelectionError) -> ApiError {
    ApiError::bad_request(error.to_string())
}

/// The Ask Fabro tool policy, capability-stateful (ADR-0046): read-only
/// hides every write, shell, web, and run-control tool from the model and
/// refuses them if called anyway; full access (the supervisor) adds the
/// widened run-tool registry while sandbox writes, shell, and web stay
/// denied.
pub(super) struct AskFabroToolPolicy {
    pub(super) capability: AskFabroCapability,
}

impl ToolPermissionPolicy for AskFabroToolPolicy {
    fn permission(
        &self,
        _session: &pebble_coding_agent::SessionScope,
        tool: &pebble_agent::ToolDescriptor,
    ) -> ToolPermission {
        if ask_fabro_allows_tool(tool.id().as_str(), self.capability) {
            ToolPermission::Allow
        } else {
            let reason = match self.capability {
                AskFabroCapability::ReadOnly => {
                    "denied by tool access policy: Ask Fabro is read-only".to_string()
                }
                AskFabroCapability::FullAccess => {
                    "denied by tool access policy: Ask Fabro supervisor allows only the granted \
                     run tools"
                        .to_string()
                }
            };
            ToolPermission::Deny { reason }
        }
    }
}

/// Whether Ask Fabro may call `tool_name` under `capability`, resolved
/// through the canonical name so a profile with its own vocabulary (the
/// Kimi profile uses `Read`/`Grep`/`Glob`) is not denied its whole tool
/// set.
pub(super) fn ask_fabro_allows_tool(tool_name: &str, capability: AskFabroCapability) -> bool {
    match canonical_tool_name(tool_name) {
        "read_file" | "grep" | "glob" => true,
        name => {
            ASK_FABRO_RUN_TOOL_NAMES.contains(&name)
                || (capability == AskFabroCapability::FullAccess
                    && ASK_FABRO_SUPERVISOR_RUN_TOOL_NAMES.contains(&name))
                || name == super::fork_ask_docs::FORK_ASK_DOCS_TOOL_NAME
        }
    }
}

/// The Ask Fabro system prompt, capability-stateful (ADR-0046): read-only
/// keeps the analyst contract; full access replaces it with the supervisor
/// prompt, which mandates an explicit confirmation before irreversible
/// actions (`fabro_run_create` is the one that remains granted —
/// `fabro_run_merge` left the registry with the ADR-0054 audit). A
/// runless supervisor (work#1677) gets the global variant: no "this run is
/// your default anchor" clause — the conversation determines the context.
struct AskFabroPrompt {
    capability: AskFabroCapability,
    runless:    bool,
}

impl SystemPromptTransform for AskFabroPrompt {
    fn transform(&self, context: SystemPromptContext<'_>) -> SystemPromptDecision {
        let prompt = match (self.capability, self.runless) {
            (AskFabroCapability::ReadOnly, _) => {
                build_ask_fabro_system_prompt(context.environment(), context.tools())
            }
            (AskFabroCapability::FullAccess, true) => {
                build_ask_fabro_supervisor_global_system_prompt(
                    context.environment(),
                    context.tools(),
                )
            }
            (AskFabroCapability::FullAccess, false) => {
                build_ask_fabro_supervisor_system_prompt(context.environment(), context.tools())
            }
        };
        SystemPromptDecision::Replace(prompt)
    }
}

fn render_ask_fabro_tool_guidance(tools: &[ToolSummary], capability: AskFabroCapability) -> String {
    let mut tools: Vec<&ToolSummary> = tools
        .iter()
        .filter(|tool| ask_fabro_allows_tool(&tool.name, capability))
        .collect();
    tools.sort_by(|left, right| left.name.cmp(&right.name));
    tools
        .into_iter()
        .map(|tool| format!("- `{}`: {}", tool.name, tool.description))
        .collect::<Vec<_>>()
        .join("\n")
}

fn render_ask_fabro_env_block(environment: &EnvContext) -> String {
    let mut lines = vec![
        "<environment>".to_string(),
        format!("Working directory: {}", environment.working_directory),
        format!("Is git repository: {}", environment.is_git_repo),
    ];
    if let Some(branch) = &environment.git_branch {
        lines.push(format!("Git branch: {branch}"));
    }
    lines.push(format!("Platform: {}", environment.platform));
    lines.push(format!("OS version: {}", environment.os_version));
    if !environment.current_date.is_empty() {
        lines.push(format!("Today's date: {}", environment.current_date));
    }
    if !environment.model.is_empty() {
        lines.push(format!("Model: {}", environment.model));
    }
    lines.push("</environment>".to_string());
    lines.join("\n")
}

fn render_ask_fabro_prompt(
    template_name: &str,
    template: &str,
    environment: &EnvContext,
    tools: &[ToolSummary],
    capability: AskFabroCapability,
) -> String {
    // `tool_guidance` is passed as a template variable rather than interpolated
    // into the template text: it carries tool names and descriptions that can
    // come from MCP servers, and MiniJinja does not re-render substituted
    // values, so arbitrary `{{ ... }}` in a tool description stays inert.
    let inputs = HashMap::from([
        (
            "env_block".to_string(),
            toml::Value::String(render_ask_fabro_env_block(environment)),
        ),
        (
            "tool_guidance".to_string(),
            toml::Value::String(render_ask_fabro_tool_guidance(tools, capability)),
        ),
    ]);
    let ctx = fabro_template::TemplateContext::new().with_inputs(inputs);
    fabro_template::render_named(template_name, template, &ctx)
        .unwrap_or_else(|err| panic!("embedded Ask Fabro prompt failed to render: {err}"))
}

pub(super) fn build_ask_fabro_system_prompt(
    environment: &EnvContext,
    tools: &[ToolSummary],
) -> String {
    render_ask_fabro_prompt(
        "ask_fabro.md.j2",
        ASK_FABRO_SYSTEM_PROMPT,
        environment,
        tools,
        AskFabroCapability::ReadOnly,
    )
}

pub(super) fn build_ask_fabro_supervisor_system_prompt(
    environment: &EnvContext,
    tools: &[ToolSummary],
) -> String {
    render_ask_fabro_prompt(
        "ask_fabro_supervisor.md.j2",
        ASK_FABRO_SUPERVISOR_PROMPT,
        environment,
        tools,
        AskFabroCapability::FullAccess,
    )
}

const ASK_FABRO_SUPERVISOR_GLOBAL_PROMPT: &str =
    include_str!("prompts/ask_fabro_supervisor_global.md.j2");

pub(super) fn build_ask_fabro_supervisor_global_system_prompt(
    environment: &EnvContext,
    tools: &[ToolSummary],
) -> String {
    render_ask_fabro_prompt(
        "ask_fabro_supervisor_global.md.j2",
        ASK_FABRO_SUPERVISOR_GLOBAL_PROMPT,
        environment,
        tools,
        AskFabroCapability::FullAccess,
    )
}

fn build_ask_fabro_run_snapshot(projection: &fabro_types::RunProjection, run_id: RunId) -> String {
    let mut lines = Vec::new();
    let graph = &projection.spec().graph;
    lines.push(format!("Run ID: {run_id}"));
    lines.push(format!("Goal: {}", graph.goal()));
    lines.push(format!("Status: {}", projection.status()));

    let total_non_meta = graph
        .nodes
        .keys()
        .filter(|node_id| !graph.is_boundary(node_id))
        .count();
    let completed_non_meta = projection
        .iter_stages()
        .filter(|(stage_id, stage)| {
            !graph.is_boundary(stage_id.node_id()) && stage.effective_state().is_terminal()
        })
        .count();
    lines.push(format!(
        "Progress: {completed_non_meta} of {total_non_meta} non-meta stages completed"
    ));

    let recent_stages = projection
        .iter_stages()
        .filter(|(stage_id, _)| !graph.is_boundary(stage_id.node_id()))
        .collect::<Vec<_>>();
    let recent_stages = recent_stages
        .iter()
        .rev()
        .take(5)
        .copied()
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>();
    if !recent_stages.is_empty() {
        lines.push(String::new());
        lines.push("Recent stages:".to_string());
        for (stage_id, stage) in recent_stages {
            lines.push(format!("- {}", ask_fabro_stage_summary(stage_id, stage)));
        }
    }

    if let Some((_, record)) = projection.pending_interviews().iter().next() {
        lines.push(String::new());
        lines.push("Pending human input:".to_string());
        let question_id = if record.question.id.trim().is_empty() {
            "question"
        } else {
            record.question.id.as_str()
        };
        lines.push(format!("- {question_id}: awaiting response"));
    }

    lines.push(String::new());
    lines.push("Use this snapshot as orientation only. For exact, current, or disputed details, inspect run events with `fabro_run_events`.".to_string());
    lines.join("\n")
}

fn ask_fabro_stage_summary(
    stage_id: &fabro_types::StageId,
    stage: &fabro_types::StageProjection,
) -> String {
    let mut line = format!("{}: {}", stage_id.node_id(), stage.effective_state());
    if let Some(handler) = stage
        .handler
        .as_ref()
        .map(ToString::to_string)
        .filter(|handler| !handler.is_empty())
    {
        let _ = write!(line, ", {handler}");
    }
    if let Some(model) = &stage.model {
        let _ = write!(line, ", model {}", model.model_id);
    }
    if let Some(completion) = &stage.completion {
        if let Some(reason) = completion.failure_reason.as_deref() {
            let _ = write!(line, ", reason: {reason}");
        }
    }
    line
}

fn build_ask_fabro_turn_input(input: &str, snapshot: &str) -> String {
    format!(
        "\
Use the following run snapshot as orientation for this turn. Treat it as possibly stale. For exact or current details, inspect run events with `fabro_run_events`.

<run_snapshot>
{snapshot}
</run_snapshot>

User question:
{input}"
    )
}

async fn drive_agent(
    state: &AppState,
    agent: &mut CodingAgent,
    run_id: Option<RunId>,
    session_id: SessionId,
    turn_id: TurnId,
    input: &str,
    cancel_token: &CancellationToken,
    sender: &SessionSseSender,
    output: &mut Option<String>,
) -> anyhow::Result<Result<(), AgentError>> {
    let mut receiver = agent.subscribe();
    let prompt = agent.prompt_with_cancellation(input, cancel_token);
    tokio::pin!(prompt);
    // Same fabro-629b guard as run_publish: a closed channel is
    // Ready(Err) on every poll — an unguarded arm spins this loop hot for
    // the rest of the agent turn. Park the arm and let the prompt decide.
    let mut events_open = true;

    loop {
        tokio::select! {
            report = &mut prompt => {
                while let Ok(event) = receiver.try_recv() {
                    record_turn_output(output, &event);
                    Box::pin(persist_agent_event(
                        state, run_id, session_id, turn_id, event, sender,
                    ))
                    .await?;
                }
                return Ok(report.result.map(|_| ()));
            }
            event = receiver.recv(), if events_open => {
                match event {
                    Ok(event) => {
                        record_turn_output(output, &event);
                        Box::pin(persist_agent_event(
                            state, run_id, session_id, turn_id, event, sender,
                        ))
                        .await?;
                    }
                    Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => events_open = false,
                }
            }
        }
    }
}

fn record_turn_output(output: &mut Option<String>, event: &CodingAgentEvent) {
    if let CodingEvent::AssistantMessage { text, .. } = &event.event {
        *output = Some(text.clone());
    }
}

fn turn_failed_body(
    turn_id: TurnId,
    error: String,
    output: Option<String>,
    code: SessionTurnFailedCode,
    retryable: bool,
) -> SessionEventBody {
    SessionEventBody::TurnFailed(SessionTurnFailedProps {
        turn_id,
        error,
        output,
        code,
        retryable,
    })
}

fn agent_failure_code(err: &AgentError) -> SessionTurnFailedCode {
    match err {
        AgentError::ToolExecution(message)
            if message.contains("denied") || message.contains("not allowed") =>
        {
            SessionTurnFailedCode::ToolDenied
        }
        _ => SessionTurnFailedCode::AgentError,
    }
}

async fn persist_agent_event(
    state: &AppState,
    run_id: Option<RunId>,
    session_id: SessionId,
    turn_id: TurnId,
    event: CodingAgentEvent,
    sender: &SessionSseSender,
) -> anyhow::Result<()> {
    let ts = event.timestamp.into();
    let Some(body) = agent_event_payload(turn_id, event.event) else {
        return Ok(());
    };
    append_and_send_event(state, sender, run_id, session_id, body, ts)
        .await
        .map_err(Into::into)
}

fn agent_event_payload(event_turn_id: TurnId, event: CodingEvent) -> Option<SessionEventBody> {
    match event {
        CodingEvent::AssistantMessage {
            text, model, usage, ..
        } => Some(SessionEventBody::AssistantMessage(
            SessionAssistantMessageProps {
                turn_id: event_turn_id,
                text,
                model: Some(model),
                usage: serde_json::to_value(usage).unwrap_or(Value::Null),
            },
        )),
        CodingEvent::TextDelta { delta } => Some(SessionEventBody::AssistantDelta(
            SessionAssistantDeltaProps {
                turn_id: event_turn_id,
                delta,
            },
        )),
        CodingEvent::ToolCallStarted {
            tool_name,
            tool_call_id,
            arguments,
        } => Some(SessionEventBody::ToolCallStarted(
            SessionToolCallStartedProps {
                turn_id: event_turn_id,
                tool_name,
                tool_call_id,
                arguments,
            },
        )),
        CodingEvent::ToolCallCompleted {
            tool_name,
            tool_call_id,
            output,
            is_error,
            output_bytes_observed,
            output_bytes_retained,
            output_bytes_omitted,
            ..
        } => Some(SessionEventBody::ToolCallCompleted(
            SessionToolCallCompletedProps {
                turn_id: event_turn_id,
                tool_name,
                tool_call_id,
                output,
                is_error,
                output_bytes_observed: Some(
                    u64::try_from(output_bytes_observed).unwrap_or(u64::MAX),
                ),
                output_bytes_retained: Some(
                    u64::try_from(output_bytes_retained).unwrap_or(u64::MAX),
                ),
                output_bytes_omitted: Some(u64::try_from(output_bytes_omitted).unwrap_or(u64::MAX)),
            },
        )),
        _ => None,
    }
}

async fn append_and_send_event(
    state: &AppState,
    sender: &SessionSseSender,
    run_id: Option<RunId>,
    session_id: SessionId,
    body: SessionEventBody,
    ts: DateTime<Utc>,
) -> fabro_store::Result<()> {
    let event = append_run_session_event(state, run_id, session_id, body, ts).await?;
    send_sse_event(sender, &event).await;
    Ok(())
}

async fn append_run_session_event(
    state: &AppState,
    run_id: Option<RunId>,
    session_id: SessionId,
    body: SessionEventBody,
    ts: DateTime<Utc>,
) -> fabro_store::Result<SessionEvent> {
    state
        .stores
        .session_events
        .append(run_id, session_id, body, ts)
        .await
}

async fn send_sse_event(sender: &SessionSseSender, event: &SessionEvent) -> bool {
    sender.send(Ok(session_sse_event(event))).await.is_ok()
}

fn session_sse_event(event: &SessionEvent) -> Event {
    let data = serde_json::to_string(event).unwrap_or_else(|_| "null".to_string());
    Event::default()
        .id(event.seq.to_string())
        .event(event.event_name())
        .data(data)
}

async fn send_attach_sse_event(
    sender: &SessionSseSender,
    shutdown: &CancellationToken,
    event: Event,
) -> bool {
    tokio::select! {
        biased;
        () = shutdown.cancelled() => false,
        () = sender.closed() => false,
        result = sender.send(Ok(event)) => result.is_ok(),
    }
}

/// The session as its events describe it, with the run that anchors it —
/// `None` for a runless session (work#1677).
async fn load_session(
    state: &AppState,
    session_id: SessionId,
) -> Result<(Option<RunId>, ProjectedRunSession), Response> {
    let run_id = load_session_owner(state, session_id).await?;
    let events = state
        .stores
        .session_events
        .list_from(session_id, 1, usize::MAX)
        .await
        .map_err(|err| store_error(&err).into_response())?;
    match project_run_session(session_id, &events) {
        Some(session) => Ok((run_id, session)),
        None => Err(ApiError::not_found("Session not found.").into_response()),
    }
}

/// The run that anchors `session_id`, from the session's creation event.
/// `Ok(None)` names a runless session; a session with no creation event
/// 404s.
async fn load_session_owner(
    state: &AppState,
    session_id: SessionId,
) -> Result<Option<RunId>, Response> {
    match state.stores.session_events.owner(session_id).await {
        Ok(Some(owner)) => Ok(owner),
        Ok(None) => Err(ApiError::not_found("Session not found.").into_response()),
        Err(err) => Err(store_error(&err).into_response()),
    }
}

async fn ensure_run(state: &AppState, run_id: RunId) -> Result<(), Response> {
    match state.stores.run_summaries.contains(&run_id).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(ApiError::not_found("Run not found.").into_response()),
        Err(err) => Err(store_error(&err).into_response()),
    }
}

fn store_error(err: &fabro_store::Error) -> ApiError {
    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, err.to_string())
}

fn parse_session_id(value: &str) -> Result<SessionId, ApiError> {
    value
        .parse()
        .map_err(|err| ApiError::bad_request(format!("Invalid session ID: {err}")))
}

fn parse_turn_id(value: &str) -> Result<TurnId, ApiError> {
    value
        .parse()
        .map_err(|err| ApiError::bad_request(format!("Invalid turn ID: {err}")))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use fabro_types::{PetriAdmission, test_support};
    use pebble_coding_agent::events::{ToolCategory, ToolSource};

    use super::*;

    fn tool_summary(name: &str) -> ToolSummary {
        ToolSummary {
            name:        name.to_string(),
            description: format!("{name} test tool"),
            source:      ToolSource::Native,
            category:    ToolCategory::Other,
            invoked:     false,
        }
    }

    fn ask_fabro_test_tools() -> Vec<ToolSummary> {
        [
            "read_file",
            "grep",
            "glob",
            "write_file",
            "edit_file",
            "shell",
            "web_search",
            "web_fetch",
            fabro_tool::FABRO_RUN_CREATE_TOOL_NAME,
            fabro_tool::FABRO_RUN_EVENTS_TOOL_NAME,
            fabro_tool::FABRO_RUN_GET_TOOL_NAME,
            fabro_tool::FABRO_RUN_INTERACT_TOOL_NAME,
            fabro_tool::FABRO_RUN_PAIR_TOOL_NAME,
        ]
        .into_iter()
        .map(tool_summary)
        .collect()
    }

    /// OpenAI and OpenRouter both offer `gpt-5.6-sol` under the `gpt-56-sol`
    /// alias; both ship enabled, and the overlay makes it the default on
    /// each.
    fn portable_session_catalog() -> Catalog {
        fabro_llm::test_support::test_catalog_with_overlay(
            r#"
[providers.openai]
default_model = "gpt-5.6-sol"

[providers.openrouter]
default_model = "gpt-5.6-sol"
enabled = true

"#,
        )
    }

    #[test]
    fn canonical_session_model_uses_readiness_priority_and_explicit_pins() {
        let catalog = portable_session_catalog();
        let openai = lithos_llm::catalog::builtin::openai();
        let openrouter = ProviderId::new("openrouter");

        assert_eq!(
            canonical_session_model(
                &catalog,
                &std::collections::HashSet::from([openai.clone()]),
                Some("gpt-56-sol"),
                None,
            )
            .unwrap(),
            (openai.clone(), "gpt-5.6-sol".to_string())
        );
        assert_eq!(
            canonical_session_model(
                &catalog,
                &std::collections::HashSet::from([openrouter.clone()]),
                Some("gpt-56-sol"),
                None,
            )
            .unwrap(),
            (openrouter.clone(), "gpt-5.6-sol".to_string())
        );
        let both = std::collections::HashSet::from([openai.clone(), openrouter.clone()]);
        assert_eq!(
            canonical_session_model(&catalog, &both, Some("gpt-56-sol"), None).unwrap(),
            (openai, "gpt-5.6-sol".to_string())
        );
        assert_eq!(
            canonical_session_model(&catalog, &both, Some("gpt-56-sol"), Some(&openrouter),)
                .unwrap(),
            (openrouter.clone(), "gpt-5.6-sol".to_string())
        );
        assert_eq!(
            canonical_session_model(&catalog, &both, Some("openrouter:gpt-56-sol"), None,).unwrap(),
            (openrouter.clone(), "gpt-5.6-sol".to_string())
        );
        assert_eq!(
            canonical_session_model(&catalog, &both, Some("openrouter:openai/gpt-5.6-sol"), None,)
                .unwrap(),
            (openrouter, "gpt-5.6-sol".to_string())
        );
    }

    #[test]
    fn canonical_session_model_preserves_unknown_passthrough_on_selected_provider() {
        let catalog = portable_session_catalog();
        let openai = lithos_llm::catalog::builtin::openai();
        let openrouter = ProviderId::new("openrouter");
        let both = std::collections::HashSet::from([openai.clone(), openrouter.clone()]);

        assert_eq!(
            canonical_session_model(&catalog, &both, Some("future-model"), Some(&openrouter),)
                .unwrap(),
            (openrouter, "future-model".to_string())
        );
        assert_eq!(
            canonical_session_model(&catalog, &both, Some("future-model"), None).unwrap(),
            (openai, "future-model".to_string())
        );
    }

    /// A colon in a model ID does not make it provider-qualified. Ollama
    /// `name:tag` values and Bedrock ARNs must still reach the provider.
    #[test]
    fn canonical_session_model_passes_through_colon_bearing_model_ids() {
        let catalog = portable_session_catalog();
        let openai = lithos_llm::catalog::builtin::openai();
        let openrouter = ProviderId::new("openrouter");
        let both = std::collections::HashSet::from([openai.clone(), openrouter.clone()]);

        assert_eq!(
            canonical_session_model(
                &catalog,
                &both,
                Some("future-model:latest"),
                Some(&openrouter),
            )
            .unwrap(),
            (openrouter, "future-model:latest".to_string())
        );
        assert_eq!(
            canonical_session_model(&catalog, &both, Some("future-model:latest"), None).unwrap(),
            (openai, "future-model:latest".to_string())
        );
    }

    #[test]
    fn canonical_session_model_rejects_an_unavailable_explicit_provider() {
        let catalog = portable_session_catalog();
        let error = canonical_session_model(
            &catalog,
            &std::collections::HashSet::from([lithos_llm::catalog::builtin::openai()]),
            Some("gpt-56-sol"),
            Some(&ProviderId::new("openrouter")),
        )
        .unwrap_err();

        assert_eq!(error.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn canonical_session_model_normalizes_legacy_builtin_selector_before_qualification() {
        let catalog = portable_session_catalog();
        let openai = lithos_llm::catalog::builtin::openai();
        let openrouter = ProviderId::new("openrouter");
        let both = std::collections::HashSet::from([openai.clone(), openrouter.clone()]);

        assert_eq!(
            canonical_session_model(&catalog, &both, Some("openai/gpt-5.6-sol"), None,).unwrap(),
            (openai, "gpt-5.6-sol".to_string())
        );
        assert_eq!(
            canonical_session_model(
                &catalog,
                &both,
                Some("openai/gpt-5.6-sol"),
                Some(&openrouter),
            )
            .unwrap(),
            (openrouter.clone(), "gpt-5.6-sol".to_string())
        );
        assert_eq!(
            canonical_session_model(
                &catalog,
                &std::collections::HashSet::from([openrouter.clone()]),
                Some("openai/gpt-5.6-sol"),
                None,
            )
            .unwrap(),
            (openrouter, "gpt-5.6-sol".to_string())
        );
    }

    #[test]
    fn canonical_session_model_treats_colon_qualified_model_as_a_pin() {
        let catalog = portable_session_catalog();
        let openrouter = ProviderId::new("openrouter");

        assert_eq!(
            canonical_session_model(
                &catalog,
                &catalog.enabled_provider_ids().into_iter().collect(),
                Some("openrouter:gpt-56-sol"),
                None,
            )
            .unwrap(),
            (openrouter, "gpt-5.6-sol".to_string())
        );
    }

    #[test]
    fn canonical_session_model_rejects_conflicting_non_legacy_provider_pins() {
        let catalog = portable_session_catalog();
        let error = canonical_session_model(
            &catalog,
            &catalog.enabled_provider_ids().into_iter().collect(),
            Some("openrouter:gpt-56-sol"),
            Some(&lithos_llm::catalog::builtin::openai()),
        )
        .unwrap_err();

        assert_eq!(error.status(), StatusCode::BAD_REQUEST);
        assert!(
            error
                .into_response_entry()
                .detail
                .contains("conflicts with model reference provider")
        );
    }

    fn supervisor_request(model: Option<&str>) -> CreateSessionRequest {
        CreateSessionRequest {
            title:    None,
            model:    model.map(str::to_owned),
            provider: None,
        }
    }

    fn eligible_openai_only() -> std::collections::HashSet<ProviderId> {
        std::collections::HashSet::from([lithos_llm::catalog::builtin::openai()])
    }

    /// The creation resolution (work#1690): no request pin and no setting
    /// keeps the catalog default — today's behavior, unchanged.
    #[test]
    fn create_session_model_keeps_the_catalog_default_when_nothing_is_pinned() {
        let catalog = portable_session_catalog();
        let expected =
            canonical_session_model(&catalog, &eligible_openai_only(), None, None).unwrap();

        assert_eq!(
            create_session_model(
                &catalog,
                &eligible_openai_only(),
                &supervisor_request(None),
                None
            )
            .unwrap(),
            expected
        );
    }

    /// The setting pins the session model when the request names none;
    /// selectors resolve through the same canonical path as a request pin.
    #[test]
    fn create_session_model_pins_the_setting_when_the_request_names_no_model() {
        let catalog = portable_session_catalog();
        let openai = lithos_llm::catalog::builtin::openai();
        let openrouter = ProviderId::new("openrouter");

        assert_eq!(
            create_session_model(
                &catalog,
                &eligible_openai_only(),
                &supervisor_request(None),
                Some("gpt-56-sol"),
            )
            .unwrap(),
            (openai, "gpt-5.6-sol".to_string())
        );
        // A provider-qualified setting pins its provider too.
        assert_eq!(
            create_session_model(
                &catalog,
                &catalog.enabled_provider_ids().into_iter().collect(),
                &supervisor_request(None),
                Some("openrouter:gpt-56-sol"),
            )
            .unwrap(),
            (openrouter, "gpt-5.6-sol".to_string())
        );
    }

    /// An explicit request model wins over the setting; the request path
    /// keeps its passthrough policy untouched.
    #[test]
    fn create_session_model_prefers_the_request_pin_over_the_setting() {
        let catalog = portable_session_catalog();
        let openai = lithos_llm::catalog::builtin::openai();

        assert_eq!(
            create_session_model(
                &catalog,
                &eligible_openai_only(),
                &supervisor_request(Some("future-model")),
                Some("gpt-56-sol"),
            )
            .unwrap(),
            (openai, "future-model".to_string())
        );
    }

    /// The decided validation posture (work#1690): a setting naming an
    /// unknown model id fails creation with a teaching 400 that names the
    /// key, the offending value, and the models an eligible provider offers
    /// — the request path would have passed the same string through.
    #[test]
    fn create_session_model_rejects_an_unknown_setting_model_with_a_teaching_400() {
        let catalog = portable_session_catalog();
        let error = create_session_model(
            &catalog,
            &eligible_openai_only(),
            &supervisor_request(None),
            Some("future-model"),
        )
        .unwrap_err();
        let status = error.status();
        let detail = error.into_response_entry().detail;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(detail.contains("ask.supervisor_model"), "got: {detail}");
        assert!(detail.contains("future-model"), "got: {detail}");
        assert!(
            detail.contains("openai:gpt-5.6-sol"),
            "the teaching must list real alternatives: {detail}"
        );
    }

    /// A setting value that fails resolution otherwise (a provider name
    /// without a model id, or a known model with no eligible offering)
    /// still names the key it came from.
    #[test]
    fn create_session_model_names_the_key_when_the_setting_fails_resolution() {
        let catalog = portable_session_catalog();

        // A bare provider name is not a model id.
        let error = create_session_model(
            &catalog,
            &eligible_openai_only(),
            &supervisor_request(None),
            Some("openrouter"),
        )
        .unwrap_err();
        assert_eq!(error.status(), StatusCode::BAD_REQUEST);
        assert!(
            error
                .into_response_entry()
                .detail
                .contains("ask.supervisor_model")
        );

        // A known selector with no eligible offering.
        let error = create_session_model(
            &catalog,
            &std::collections::HashSet::new(),
            &supervisor_request(None),
            Some("gpt-56-sol"),
        )
        .unwrap_err();
        let status = error.status();
        let detail = error.into_response_entry().detail;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            detail.contains("ask.supervisor_model") && detail.contains("gpt-56-sol"),
            "got: {detail}"
        );
    }

    /// An empty setting value is a loud 400 naming the key, not a silent
    /// fallback to the catalog default.
    #[test]
    fn create_session_model_rejects_an_empty_setting_value() {
        let catalog = portable_session_catalog();
        let error = create_session_model(
            &catalog,
            &eligible_openai_only(),
            &supervisor_request(None),
            Some("   "),
        )
        .unwrap_err();
        let status = error.status();
        let detail = error.into_response_entry().detail;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            detail.contains("ask.supervisor_model") && detail.contains("empty"),
            "got: {detail}"
        );
    }

    #[test]
    fn agent_event_payload_maps_text_delta_to_session_assistant_delta() {
        let turn_id = TurnId::new();
        let body = agent_event_payload(turn_id, CodingEvent::TextDelta {
            delta: "Hello".to_string(),
        });

        match body {
            Some(SessionEventBody::AssistantDelta(props)) => {
                assert_eq!(props.turn_id, turn_id);
                assert_eq!(props.delta, "Hello");
            }
            other => panic!("expected assistant delta event, got {other:?}"),
        }
    }

    #[test]
    fn agent_event_payload_drops_reasoning_delta() {
        let turn_id = TurnId::new();
        let body = agent_event_payload(turn_id, CodingEvent::ReasoningDelta {
            delta: "The user just said hello.".to_string(),
        });

        assert!(body.is_none(), "reasoning delta should not be visible");
    }

    #[test]
    fn ask_fabro_tool_policy_allows_only_expected_tools() {
        for tool_name in [
            "read_file",
            "grep",
            "glob",
            fabro_tool::FABRO_RUN_EVENTS_TOOL_NAME,
            fabro_tool::FABRO_RUN_GET_TOOL_NAME,
        ] {
            assert!(
                ask_fabro_allows_tool(tool_name, AskFabroCapability::ReadOnly),
                "{tool_name}"
            );
        }
        // A profile vocabulary alias resolves to its canonical tool.
        assert!(ask_fabro_allows_tool("Read", AskFabroCapability::ReadOnly));

        for tool_name in [
            "write_file",
            "edit_file",
            "shell",
            "web_search",
            "web_fetch",
            fabro_tool::FABRO_RUN_CREATE_TOOL_NAME,
            fabro_tool::FABRO_RUN_INTERACT_TOOL_NAME,
            fabro_tool::FABRO_RUN_PAIR_TOOL_NAME,
        ] {
            assert!(
                !ask_fabro_allows_tool(tool_name, AskFabroCapability::ReadOnly),
                "{tool_name}"
            );
        }
    }

    #[test]
    fn ask_fabro_tool_policy_denies_with_a_reason_the_model_can_read() {
        let scope = pebble_coding_agent::SessionScope::root(pebble_coding_agent::SessionId::new(
            "ses_test",
        ));
        let descriptor = |name: &str| {
            pebble_agent::ToolDescriptor::new(
                pebble_agent::ToolId::try_new(name).expect("tool id"),
                lithos_llm::types::ToolDefinition::function(
                    name.to_string(),
                    format!("{name} test tool"),
                    serde_json::json!({"type": "object"}),
                ),
            )
        };

        assert_eq!(
            AskFabroToolPolicy {
                capability: AskFabroCapability::ReadOnly,
            }
            .permission(&scope, &descriptor("read_file")),
            ToolPermission::Allow
        );
        let read_only_policy = AskFabroToolPolicy {
            capability: AskFabroCapability::ReadOnly,
        };
        match read_only_policy.permission(&scope, &descriptor("shell")) {
            ToolPermission::Deny { reason } => {
                assert!(reason.contains("denied by tool access policy"), "{reason}");
            }
            other => panic!("shell should be denied, got {other:?}"),
        }
    }

    #[test]
    fn ask_fabro_prompt_lists_effective_tools_without_denied_tools() {
        let prompt = build_ask_fabro_system_prompt(
            &EnvContext {
                working_directory: "/workspace".to_string(),
                ..EnvContext::default()
            },
            &ask_fabro_test_tools(),
        );

        for tool_name in [
            "read_file",
            "grep",
            "glob",
            fabro_tool::FABRO_RUN_EVENTS_TOOL_NAME,
            fabro_tool::FABRO_RUN_GET_TOOL_NAME,
        ] {
            assert!(
                prompt.contains(&format!("`{tool_name}`")),
                "prompt should list {tool_name}"
            );
        }

        for hidden_tool in [
            "write_file",
            "edit_file",
            "shell",
            "web_search",
            "web_fetch",
            fabro_tool::FABRO_RUN_CREATE_TOOL_NAME,
            fabro_tool::FABRO_RUN_INTERACT_TOOL_NAME,
        ] {
            assert!(
                !prompt.contains(hidden_tool),
                "prompt should not mention hidden tool {hidden_tool}"
            );
        }
        assert!(prompt.contains("Working directory: /workspace"));
        assert!(prompt.contains("read-only"));
        assert!(prompt.contains("run-scoped"));
        assert!(prompt.contains("interactive read-only"));
        assert!(prompt.contains("Use the provided run snapshot for orientation"));
        assert!(prompt.contains("Use `fabro_run_events` for current status"));
        assert!(prompt.contains("Use workspace file tools only when the question asks"));
    }

    #[test]
    fn ask_fabro_prompt_keeps_tool_descriptions_inert() {
        let mut tool = tool_summary("read_file");
        tool.description = "{{ inputs.env_block }}".to_string();

        let prompt = build_ask_fabro_system_prompt(&EnvContext::default(), &[tool]);

        assert!(prompt.contains("- `read_file`: {{ inputs.env_block }}"));
        assert_eq!(prompt.matches("<environment>").count(), 1);
    }

    #[test]
    fn ask_fabro_run_snapshot_summarizes_goal_progress_and_recent_stages() {
        let run_id = RunId::new();
        let now = Utc::now();
        let mut graph = fabro_types::RunGraph::new("test");
        graph.goal = "Ship the feature".to_string();
        for node_id in ["start", "plan", "code", "test", "review", "deploy", "exit"] {
            let kind = match node_id {
                "start" => fabro_types::StageHandler::Start,
                "exit" => fabro_types::StageHandler::Exit,
                "test" => fabro_types::StageHandler::Command,
                _ => fabro_types::StageHandler::Agent,
            };
            graph
                .nodes
                .insert(node_id.to_string(), fabro_types::RunGraphNode {
                    label: node_id.to_string(),
                    kind,
                });
        }
        let spec = fabro_types::RunSpec {
            run_id,
            settings: fabro_types::WorkflowSettings::default(),
            graph,
            graph_source: None,
            workflow_slug: None,
            workflow_version_id: None,
            target: None,
            automation: None,
            source_directory: None,
            labels: HashMap::default(),
            provenance: test_support::test_run_provenance(),
            definition_blob: None,
            spec_blob: None,
            git: None,
            fork_source_ref: None,
            admission: PetriAdmission::default(),
        };
        let mut projection = fabro_types::RunProjection::new(String::new(), spec, now);
        for (index, node_id) in ["start", "plan", "code", "test", "review", "deploy"]
            .iter()
            .enumerate()
        {
            let handler = projection.spec.graph.node(node_id).map(|node| node.kind);
            let stage = projection.stage_entry(
                node_id,
                1,
                std::num::NonZeroU32::new(u32::try_from(index + 1).unwrap()).unwrap(),
            );
            stage.handler = handler;
            stage.state = if *node_id == "deploy" {
                fabro_types::StageState::Running
            } else {
                fabro_types::StageState::Succeeded
            };
            if *node_id == "test" {
                stage.completion = Some(fabro_types::StageCompletion {
                    outcome:        fabro_types::StageOutcome::Failed {
                        retry_requested: false,
                    },
                    notes:          None,
                    failure_reason: Some("tests failed".to_string()),
                    timestamp:      now,
                });
                stage.state = fabro_types::StageState::Failed;
            }
        }

        let snapshot = build_ask_fabro_run_snapshot(&projection, run_id);

        assert!(snapshot.contains(&format!("Run ID: {run_id}")));
        assert!(snapshot.contains("Goal: Ship the feature"));
        assert!(snapshot.contains("Progress: 4 of 5 non-meta stages completed"));
        assert!(!snapshot.contains("start"));
        assert!(snapshot.contains("- plan: succeeded, agent"));
        assert!(snapshot.contains("- test: failed, command, reason: tests failed"));
        assert!(snapshot.contains("- deploy: running, agent"));
        assert!(snapshot.contains("Use this snapshot as orientation only."));
    }

    #[test]
    fn ask_fabro_turn_input_wraps_snapshot_without_losing_user_question() {
        let input =
            build_ask_fabro_turn_input("Why did it fail?", "Run ID: run_123\nGoal: Fix tests");

        assert!(input.contains("<run_snapshot>"));
        assert!(input.contains("Run ID: run_123"));
        assert!(input.contains("Treat it as possibly stale"));
        assert!(input.ends_with("User question:\nWhy did it fail?"));
    }

    /// A sandbox-unavailable build failure is terminal, not retryable
    /// (work#1506): a reaped sandbox never comes back on retry, so the
    /// turn event must say `retryable: false` instead of inviting a
    /// one-second re-fail.
    #[test]
    fn ask_fabro_build_failures_are_not_retryable() {
        let err = AskFabroBuildError::SandboxUnavailable(anyhow::anyhow!(
            "Failed to reconnect docker sandbox '3bd9c7d9786da6e35c'"
        ));
        assert_eq!(err.code(), SessionTurnFailedCode::SandboxUnavailable);
        assert!(!err.retryable());

        let err = AskFabroBuildError::NoSandbox;
        assert_eq!(err.code(), SessionTurnFailedCode::NoSandbox);
        assert!(!err.retryable());
    }
}

/// Ask Fabro across turns and processes: a second turn resumes the stored
/// pebble record, and a record whose cursor fell behind the run's event log
/// (a crash between the two writes) is moved past the log before it answers.
#[cfg(test)]
mod resume_tests {
    use std::sync::Arc;

    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use fabro_config::daemon::ServerDaemon;
    use fabro_config::{RunEnvironmentLayer, RunLayer, Storage};
    use fabro_static::EnvVars;
    use fabro_test::{TwinScenario, TwinScenarios, twin_openai};
    use fabro_types::{RunId, SessionId};
    use pebble_coding_agent::state::SESSION_RECORD_FORMAT_VERSION;
    use tower::ServiceExt;

    use crate::server::{AppState, spawn_scheduler};
    use crate::test_support::{
        TestAppStateBuilder, build_test_router, default_test_server_settings,
        llm_overlay_with_provider_base_url,
    };

    const MODEL: &str = "gpt-5.4-mini";
    const DOT: &str = r#"digraph Test {
    graph [goal="Test"]
    start [shape=Mdiamond]
    exit  [shape=Msquare]
    start -> exit
}"#;

    fn api(path: &str) -> String {
        format!("/api/v1{path}")
    }

    async fn json_response(
        app: &axum::Router,
        request: Request<Body>,
        expected: StatusCode,
    ) -> serde_json::Value {
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(
            status,
            expected,
            "unexpected status, body {}",
            String::from_utf8_lossy(&bytes)
        );
        if bytes.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("response should be JSON")
        }
    }

    fn post_json(path: &str, body: &serde_json::Value) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(api(path))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    fn get_json(path: &str) -> Request<Body> {
        Request::builder()
            .uri(api(path))
            .body(Body::empty())
            .unwrap()
    }

    /// A server whose `openai` provider is the twin under `namespace`, whose
    /// runs execute in place, and whose own address Ask Fabro can resolve.
    fn twin_backed_state(base_url: String, namespace: &str) -> Arc<AppState> {
        let api_key = namespace.to_string();
        let state = TestAppStateBuilder::new()
            .runtime_settings(default_test_server_settings(), RunLayer {
                environment: Some(RunEnvironmentLayer {
                    id: Some("local".to_string()),
                    ..RunEnvironmentLayer::default()
                }),
                ..RunLayer::default()
            })
            .max_concurrent_runs(2)
            // A registry factory runs the dry run in this process, so no
            // worker executable is needed.
            .in_process_execution()
            .llm_overlay(llm_overlay_with_provider_base_url("openai", base_url))
            .vault_entries([(EnvVars::OPENAI_API_KEY, namespace.to_string())])
            .env_lookup(move |name| (name == EnvVars::OPENAI_API_KEY).then(|| api_key.clone()))
            .build();
        let runtime_directory = Storage::new(state.server_storage_dir()).runtime_directory();
        ServerDaemon::new(
            std::process::id(),
            fabro_config::bind::Bind::Tcp("127.0.0.1:32277".parse().unwrap()),
            runtime_directory.log_path(),
        )
        .write(&runtime_directory)
        .expect("test server record should be written");
        state
    }

    /// A completed local dry run, so the session has a sandbox to reconnect.
    async fn completed_run(app: &axum::Router, workspace: &std::path::Path) -> RunId {
        let path = fabro_types::WorkflowPath::new("workflow.fabro").unwrap();
        let version = fabro_types::WorkflowVersion::new(
            path.clone(),
            std::collections::BTreeMap::from([(path, DOT.to_string())]),
            std::collections::BTreeMap::new(),
        )
        .unwrap();
        let id = crate::test_support::test_register_workflow_version(app, &version, None).await;
        let intent = serde_json::json!({"workflow_version_id": id, "target": {"kind": "folder", "path": workspace}, "environment_id": "local", "args": {"dry_run": true}});
        let created = json_response(app, post_json("/runs", &intent), StatusCode::CREATED).await;
        let run_id = created["id"].as_str().unwrap().to_string();
        let start = Request::builder()
            .method("POST")
            .uri(api(&format!("/runs/{run_id}/start")))
            .body(Body::empty())
            .unwrap();
        json_response(app, start, StatusCode::OK).await;
        for _ in 0..500 {
            let get = Request::builder()
                .method("GET")
                .uri(api(&format!("/runs/{run_id}")))
                .body(Body::empty())
                .unwrap();
            let run = json_response(app, get, StatusCode::OK).await;
            match run["lifecycle"]["status"]["kind"].as_str() {
                Some("succeeded") => return run_id.parse().unwrap(),
                Some("failed") => panic!("the dry run failed: {run}"),
                _ => tokio::time::sleep(std::time::Duration::from_millis(10)).await,
            }
        }
        panic!("run {run_id} did not complete");
    }

    /// Submits one turn and returns the streamed session events.
    async fn turn(
        app: &axum::Router,
        session_id: SessionId,
        input: &str,
    ) -> Vec<serde_json::Value> {
        let response = app
            .clone()
            .oneshot(post_json(
                &format!("/sessions/{session_id}/turns"),
                &serde_json::json!({ "input": input }),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body = String::from_utf8(bytes.to_vec()).unwrap();
        let events: Vec<serde_json::Value> = body
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|data| serde_json::from_str(data).unwrap())
            .collect();
        assert!(
            events
                .iter()
                .any(|event| event["event"] == "run.session.turn.succeeded"),
            "the turn should succeed: {events:#?}"
        );
        events
    }

    /// A record written by an older build is refused, not read: pebble checks
    /// the format version before it reads the route, and fabro turns that
    /// refusal into a turn failure naming both versions. Old runs get no
    /// migration, so this is what a session persisted before the record
    /// format moved sees on its next turn.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stored_record_in_an_older_format_fails_the_turn_naming_both_versions() {
        let twin = twin_openai().await;
        let namespace = format!("{}::{}", module_path!(), line!());
        TwinScenarios::new(namespace.clone())
            .scenario(
                TwinScenario::responses(MODEL)
                    .input_contains("First question")
                    .text("First answer"),
            )
            .load(twin)
            .await;
        let state = twin_backed_state(twin.base_url.clone(), &namespace);
        spawn_scheduler(Arc::clone(&state));
        let app = build_test_router(Arc::clone(&state));
        let workspace = tempfile::tempdir().unwrap();
        let run_id = completed_run(&app, workspace.path()).await;

        let created = json_response(
            &app,
            post_json(
                &format!("/runs/{run_id}/sessions"),
                &serde_json::json!({ "title": "Ask Fabro", "model": MODEL }),
            ),
            StatusCode::CREATED,
        )
        .await;
        let session_id: SessionId = created["id"].as_str().unwrap().parse().unwrap();

        turn(&app, session_id, "First question").await;
        let stored = state
            .stores
            .session_records
            .get(session_id)
            .await
            .unwrap()
            .expect("the first turn persists the record");

        // The record as an older build wrote it: the previous format version.
        // The store parses it, and the version check refuses it on resume.
        let previous = SESSION_RECORD_FORMAT_VERSION - 1;
        let mut older = stored.record.clone();
        older.format_version = previous;
        state
            .stores
            .session_records
            .put(session_id, Some(run_id), &older, chrono::Utc::now())
            .await
            .unwrap();
        state
            .session_runtimes()
            .load_or_create_runtime(session_id)
            .clear_agent()
            .await;

        let response = app
            .clone()
            .oneshot(post_json(
                &format!("/sessions/{session_id}/turns"),
                &serde_json::json!({ "input": "Second question" }),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body = String::from_utf8(bytes.to_vec()).unwrap();
        let events: Vec<serde_json::Value> = body
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|data| serde_json::from_str(data).unwrap())
            .collect();
        let failed = events
            .iter()
            .find(|event| event["event"] == "run.session.turn.failed")
            .unwrap_or_else(|| panic!("the resumed turn fails: {events:#?}"));
        assert_eq!(failed["properties"]["code"], "agent_error");
        assert_eq!(failed["properties"]["retryable"], false);
        let error = failed["properties"]["error"].as_str().unwrap();
        let expected = format!(
            "session record format version {previous} is not supported (this build requires {SESSION_RECORD_FORMAT_VERSION})"
        );
        assert!(
            error.contains(&expected),
            "the failure names both versions: {error}"
        );
        assert!(
            !events
                .iter()
                .any(|event| event["event"] == "run.session.turn.succeeded"),
            "a refused record runs no turn: {events:#?}"
        );

        // The stored record is untouched, so a build that reads its format
        // can still resume it.
        let after = state
            .stores
            .session_records
            .get(session_id)
            .await
            .unwrap()
            .expect("the refused record stays stored");
        assert_eq!(after.record.format_version, previous);
    }

    /// A finished run's session is turn-scoped (fabro-afab; the legacy
    /// TurnScopedSandbox): the turn that reactivated the run's stopped
    /// sandbox evicts its agent when it ends, and the next turn resumes
    /// from the persisted record the way a new process would.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_successful_turn_on_a_terminal_run_evicts_the_turn_scoped_agent() {
        let twin = twin_openai().await;
        let namespace = format!("{}::{}", module_path!(), line!());
        TwinScenarios::new(namespace.clone())
            .scenario(
                TwinScenario::responses(MODEL)
                    .input_contains("First question")
                    .text("First answer"),
            )
            .scenario(
                TwinScenario::responses(MODEL)
                    .input_contains("Second question")
                    .text("Second answer"),
            )
            .load(twin)
            .await;
        let state = twin_backed_state(twin.base_url.clone(), &namespace);
        spawn_scheduler(Arc::clone(&state));
        let app = build_test_router(Arc::clone(&state));
        let workspace = tempfile::tempdir().unwrap();
        let run_id = completed_run(&app, workspace.path()).await;

        let created = json_response(
            &app,
            post_json(
                &format!("/runs/{run_id}/sessions"),
                &serde_json::json!({ "title": "Ask Fabro", "model": MODEL }),
            ),
            StatusCode::CREATED,
        )
        .await;
        let session_id: SessionId = created["id"].as_str().unwrap().parse().unwrap();

        turn(&app, session_id, "First question").await;
        let entry = state.session_runtimes().load_or_create_runtime(session_id);
        assert!(
            !entry.has_agent(),
            "a terminal run's agent is not cached past its turn"
        );

        turn(&app, session_id, "Second question").await;
        assert!(
            !entry.has_agent(),
            "every turn on a terminal run ends with an empty slot"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_resumed_session_continues_its_conversation_past_the_event_log() {
        let twin = twin_openai().await;
        let namespace = format!("{}::{}", module_path!(), line!());
        TwinScenarios::new(namespace.clone())
            .scenario(
                TwinScenario::responses(MODEL)
                    .input_contains("First question")
                    .text("First answer"),
            )
            .scenario(
                TwinScenario::responses(MODEL)
                    .input_contains("Second question")
                    .text("Second answer"),
            )
            .load(twin)
            .await;
        let state = twin_backed_state(twin.base_url.clone(), &namespace);
        spawn_scheduler(Arc::clone(&state));
        let app = build_test_router(Arc::clone(&state));
        let workspace = tempfile::tempdir().unwrap();
        let run_id = completed_run(&app, workspace.path()).await;

        let created = json_response(
            &app,
            post_json(
                &format!("/runs/{run_id}/sessions"),
                &serde_json::json!({ "title": "Ask Fabro", "model": MODEL }),
            ),
            StatusCode::CREATED,
        )
        .await;
        let session_id: SessionId = created["id"].as_str().unwrap().parse().unwrap();

        turn(&app, session_id, "First question").await;
        let after_first = state
            .stores
            .session_records
            .get(session_id)
            .await
            .unwrap()
            .expect("the first turn persists the record");
        assert!(
            after_first.record.last_event_seq > 0,
            "the record carries the committed event cursor"
        );

        // The crash: the run's events were written, the record's cursor was
        // not. Drop the agent so the next turn resumes from the stale record
        // the way a new process would.
        let mut stale = after_first.record.clone();
        stale.last_event_seq = 0;
        state
            .stores
            .session_records
            .put(session_id, Some(run_id), &stale, chrono::Utc::now())
            .await
            .unwrap();
        state
            .session_runtimes()
            .load_or_create_runtime(session_id)
            .clear_agent()
            .await;
        let log_head_before_resume = state
            .stores
            .session_events
            .last_seq(session_id)
            .await
            .unwrap()
            .expect("the session has events");

        turn(&app, session_id, "Second question").await;

        let after_second = state
            .stores
            .session_records
            .get(session_id)
            .await
            .unwrap()
            .expect("the second turn persists the record");
        assert!(
            after_second.record.last_event_seq > u64::from(log_head_before_resume),
            "the resumed session numbers past the log head {log_head_before_resume}, got {}",
            after_second.record.last_event_seq
        );
        assert!(
            after_second.record.last_event_seq > after_first.record.last_event_seq,
            "the cursor only moves forward"
        );
        assert_eq!(
            after_second.record.messages.len(),
            2 * after_first.record.messages.len(),
            "the record holds both turns"
        );

        // The run's title generator also calls the model; the turns are the
        // streamed requests. The twin logs the user side of the input, so the
        // resumed turn shows as carrying the first question ahead of the
        // second.
        let logs = twin.request_logs(&namespace).await;
        let turns: Vec<&str> = logs["requests"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|request| request["stream"] == true)
            .map(|request| request["input_text"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(turns.len(), 2, "one model call per turn: {logs}");
        assert!(
            !turns[0].contains("Second question"),
            "the first turn knows nothing of the second, got {}",
            turns[0]
        );
        let first_at = turns[1]
            .find("User question: First question")
            .expect("the resumed turn replays the first question");
        let second_at = turns[1]
            .find("User question: Second question")
            .expect("the resumed turn ends with the second question");
        assert!(first_at < second_at, "got {}", turns[1]);
    }

    /// The runless door (work#1678): `POST /api/v1/sessions` creates a
    /// session with NO run anchor that starts full access, a turn succeeds
    /// end to end with the supervisor registry, every wire frame carries a
    /// null run_id, and the global index lists the conversation with its
    /// null anchor.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_runless_session_starts_full_access_and_turns_without_a_run() {
        let twin = twin_openai().await;
        let namespace = format!("{}::{}", module_path!(), line!());
        TwinScenarios::new(namespace.clone())
            .scenario(
                TwinScenario::responses(MODEL)
                    .input_contains("Status check")
                    .text("Supervisor answer"),
            )
            .load(twin)
            .await;
        let state = twin_backed_state(twin.base_url.clone(), &namespace);
        spawn_scheduler(Arc::clone(&state));
        let app = build_test_router(Arc::clone(&state));

        let created = json_response(
            &app,
            post_json("/sessions", &serde_json::json!({"title": "Global"})),
            StatusCode::CREATED,
        )
        .await;
        assert_eq!(
            created["run_id"],
            serde_json::Value::Null,
            "a runless session carries no run anchor: {created}"
        );
        assert_eq!(
            created["capability"], "full_access",
            "a runless session starts full access: {created}"
        );
        let session_id: SessionId = created["id"].as_str().unwrap().parse().unwrap();

        let events = turn(&app, session_id, "Status check").await;
        assert!(
            events.iter().all(|event| event["run_id"].is_null()),
            "every frame of a runless turn carries a null run_id: {events:#?}"
        );

        // The durable record persists with no run anchor.
        let stored = state
            .stores
            .session_records
            .get(session_id)
            .await
            .unwrap()
            .expect("the turn persists the record");
        assert_eq!(stored.run_id, None);

        // The global index lists the conversation with its null anchor.
        let list = json_response(&app, get_json("/sessions"), StatusCode::OK).await;
        let mine = list["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|session| session["id"] == created["id"])
            .expect("the index lists the runless session");
        assert_eq!(mine["run_id"], serde_json::Value::Null);
        assert_eq!(mine["capability"], "full_access");

        // The anchor read door names the session runless, not missing.
        let owner = state
            .stores
            .session_events
            .owner(session_id)
            .await
            .unwrap()
            .expect("the session exists");
        assert_eq!(owner, None, "a runless session owns no run");
    }
}

/// The runless door's `ask.supervisor_model` resolution (work#1690): the
/// setting pins the session model at creation, the request pin wins over
/// it, and an unset key keeps the catalog default. These tests build app
/// states with fixture settings and hit the doors directly; no model turns
/// run, so no twin is needed — client resolution is offline.
#[cfg(test)]
mod creation_default_tests {
    use std::sync::Arc;

    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use fabro_config::{RunLayer, ServerSettingsBuilder};
    use fabro_static::EnvVars;
    use tower::ServiceExt;

    use crate::server::AppState;
    use crate::test_support::{TestAppStateBuilder, build_test_router};

    /// A server whose `openai` provider holds a credential (so it is
    /// eligible) and whose settings carry the given `[ask]` TOML.
    fn state_with_ask(ask_toml: &str) -> Arc<AppState> {
        let settings = ServerSettingsBuilder::from_toml(&format!(
            r#"
_version = 1

[server.auth]
methods = ["dev-token"]

{ask_toml}
"#
        ))
        .expect("fixture settings should resolve");
        TestAppStateBuilder::new()
            .runtime_settings(settings, RunLayer::default())
            .vault_entries([(EnvVars::OPENAI_API_KEY, "test-openai-api-key".to_string())])
            .env_lookup(|name| {
                (name == EnvVars::OPENAI_API_KEY).then(|| "test-openai-api-key".to_string())
            })
            .build()
    }

    async fn post_session(
        app: &axum::Router,
        body: &serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/sessions")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json = serde_json::from_slice(&bytes).expect("the door answers with JSON");
        (status, json)
    }

    /// The setting pins the runless session's model at creation.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_runless_door_pins_ask_supervisor_model_at_creation() {
        let state = state_with_ask("[ask]\nsupervisor_model = \"gpt-5.6-terra\"");
        let app = build_test_router(Arc::clone(&state));

        let (status, created) = post_session(&app, &serde_json::json!({})).await;
        assert_eq!(status, StatusCode::CREATED, "got: {created}");
        assert_eq!(
            created["model"], "gpt-5.6-terra",
            "the setting pins the runless session's model: {created}"
        );
        assert_eq!(created["provider"], "openai", "got: {created}");
    }

    /// An unset key is today's behavior: the session resolves the same
    /// catalog default the AskFabro readiness door serves.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_runless_door_keeps_the_catalog_default_when_the_key_is_unset() {
        let state = state_with_ask("");
        let app = build_test_router(Arc::clone(&state));

        let expected = state
            .ask_fabro_readiness()
            .await
            .default_model
            .expect("the fixture server has an eligible default");
        let (status, created) = post_session(&app, &serde_json::json!({})).await;
        assert_eq!(status, StatusCode::CREATED, "got: {created}");
        assert_eq!(
            created["model"], expected,
            "an unset key keeps the catalog default: {created}"
        );
    }

    /// The explicit request pin wins over the setting.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_explicit_request_model_wins_over_the_setting() {
        let state = state_with_ask("[ask]\nsupervisor_model = \"gpt-5.6-terra\"");
        let app = build_test_router(Arc::clone(&state));

        let (status, created) =
            post_session(&app, &serde_json::json!({"model": "gpt-5.6-sol"})).await;
        assert_eq!(status, StatusCode::CREATED, "got: {created}");
        assert_eq!(
            created["model"], "gpt-5.6-sol",
            "the request pin wins over the setting: {created}"
        );
    }

    /// The decided validation posture: a setting naming an unknown model
    /// id fails creation with a teaching 400 naming the key — not on the
    /// operator's first message.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unknown_setting_model_yields_a_teaching_400_at_creation() {
        let state = state_with_ask("[ask]\nsupervisor_model = \"gpt-9-typo\"");
        let app = build_test_router(Arc::clone(&state));

        let (status, body) = post_session(&app, &serde_json::json!({})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "got: {body}");
        let detail = body["errors"][0]["detail"].as_str().unwrap_or_default();
        assert!(detail.contains("ask.supervisor_model"), "got: {detail}");
        assert!(detail.contains("gpt-9-typo"), "got: {detail}");
        assert!(
            detail.contains("openai:gpt-5.6-sol"),
            "the teaching lists real alternatives: {detail}"
        );
    }

    /// The `GET /settings` door serves the new namespace from the fixture
    /// settings.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_settings_door_serves_the_ask_namespace() {
        let state = state_with_ask("[ask]\nsupervisor_model = \"gpt-5.6-terra\"");
        let app = build_test_router(Arc::clone(&state));

        let response = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/settings")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let settings: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            settings["ask"]["supervisor_model"], "gpt-5.6-terra",
            "the settings door serves the ask namespace: {settings}"
        );
    }
}
