use std::collections::HashMap;
use std::sync::Arc;

use axum::http::HeaderMap;
use axum_extra::extract::Query as ExtraQuery;
use chrono::{DateTime, Utc};
use fabro_admission::run_manifest;
use fabro_automation::{
    Automation, AutomationDraft, AutomationId, AutomationOverlapPolicy, AutomationReplace,
    AutomationStoreError, QuietCause, QuietCauseFacts, QuietCauseParams,
};
use fabro_environment::EnvironmentId;
use fabro_store::{RunSummaryListQuery, RunSummaryVisibility};
use fabro_types::{AutomationRef, RunId, RunStatus};
use fabro_util::error as error_util;
use serde::Serialize;

use super::super::automation_fire::{AutomationFireRecord, AutomationFireSource, emit_and_record};
use super::super::{
    ApiError, AppState, IntoResponse, Json, PaginationParams, Path, RequiredUser, Response, Router,
    State, StatusCode, clamp_page_limit, clamp_page_offset, get,
};
use super::{json_with_etag_response, lifecycle, parse_required_if_match, runs};
use crate::automation_materializer::AutomationRunMaterializeInput;
use crate::principal_middleware::{RequiredRunManagementActor, RequiredRunToolActor};

#[derive(Serialize)]
struct AutomationListResponse {
    data: Vec<Automation>,
    meta: AutomationListMeta,
}

#[derive(Serialize)]
struct AutomationListMeta {
    total: usize,
}

/// The manual fire's query surface (work#1374): `force=true` overrides
/// the automation's `on_overlap=skip` refusal while a previous run is
/// still non-terminal. The check is server-side — a client-side check
/// would race the active-run lookup (TOCTOU).
#[derive(serde::Deserialize, Default)]
struct AutomationRunFireQuery {
    #[serde(default)]
    force: Option<bool>,
}

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/automations",
            get(list_automations).post(create_automation),
        )
        .route(
            "/automations/{id}/runs",
            get(list_automation_runs).post(create_automation_run),
        )
        .route(
            "/automations/{id}",
            get(get_automation)
                .put(replace_automation)
                .delete(delete_automation),
        )
}

/// The listing is a run-management read (denkhaus/work#1165): the
/// watchdog's stall check reads the gear rows from its run sandbox, whose
/// principal is a run worker, not a user. The rows carry ids, workflow
/// names, schedule state and last error — nothing sensitive. Every write
/// door below stays user-only.
async fn list_automations(
    _auth: RequiredRunManagementActor,
    State(state): State<Arc<AppState>>,
) -> Result<Response, ApiError> {
    let mut data = state.automation_store().list().await?;
    stamp_trigger_read_models(state.as_ref(), &mut data).await;
    let total = data.len();
    Ok((
        StatusCode::OK,
        Json(AutomationListResponse {
            data,
            meta: AutomationListMeta { total },
        }),
    )
        .into_response())
}

/// Stamp every automation's schedule triggers with the two derived
/// read-model verdicts: the quiet-cause verdict (denkhaus/work#1459 —
/// "why is the schedule quiet", classified once server-side where the
/// trigger facts meet the run history) and the health state
/// (denkhaus/work#1931 — the DECLARED policy evaluated over the run
/// history and the trigger's own facts, incl. the in-flight lap the
/// lap-latency alarm reads). The CLI drift flags, the status door and
/// the scheduler's watchdogs consume the verdicts instead of each
/// re-deriving them. A failed run read leaves the verdicts unstamped
/// (`None`, healthy-shaped) rather than refusing the listing: the
/// definition rows stay readable even when the history door is down.
async fn stamp_trigger_read_models(state: &AppState, automations: &mut [Automation]) {
    let now = Utc::now();
    let runs = match state.stores.run_summaries.list_all(now).await {
        Ok(runs) => runs,
        Err(err) => {
            tracing::warn!(
                error = ?err,
                "Quiet-cause verdicts skipped: run history could not be listed"
            );
            return;
        }
    };
    let mut last_success: HashMap<String, DateTime<Utc>> = HashMap::new();
    let mut newest_attempt: HashMap<String, DateTime<Utc>> = HashMap::new();
    for run in &runs {
        let Some(automation_ref) = &run.automation else {
            continue;
        };
        let created_at = run.timestamps.created_at;
        let attempt = newest_attempt
            .entry(automation_ref.id.clone())
            .or_insert(created_at);
        if created_at > *attempt {
            *attempt = created_at;
        }
        if matches!(run.lifecycle.status, RunStatus::Succeeded { .. }) {
            let success = last_success
                .entry(automation_ref.id.clone())
                .or_insert(created_at);
            if created_at > *success {
                *success = created_at;
            }
        }
    }
    // The health facts need the in-flight lap too — derived from the same
    // run list the quiet-cause facts come from (the store's
    // active-run rule minus the concluded quota park).
    let health_facts =
        super::super::automation_health::health_facts_from_runs(automations, &runs, now);
    for automation in automations.iter_mut() {
        let key = automation.id.to_string();
        let facts = QuietCauseFacts {
            now,
            last_success: last_success.get(&key).copied(),
            newest_attempt: newest_attempt.get(&key).copied(),
        };
        QuietCause::stamp_automation(automation, &facts, &QuietCauseParams::default());
        if let Some(health_facts) = health_facts.get(&key) {
            fabro_automation::ScheduleHealth::stamp_automation(automation, health_facts);
        }
    }
}

async fn list_automation_runs(
    _auth: RequiredUser,
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    ExtraQuery(pagination): ExtraQuery<PaginationParams>,
) -> Response {
    let id = match parse_path_id(id) {
        Ok(id) => id,
        Err(err) => return err.into_response(),
    };
    match state.automation_store().exists(&id).await {
        Ok(true) => {}
        Ok(false) => {
            return ApiError::not_found(format!("automation not found: {id}")).into_response();
        }
        Err(err) => return ApiError::from(err).into_response(),
    }

    let query = RunSummaryListQuery {
        automation_id: Some(id.to_string()),
        visibility: RunSummaryVisibility::All,
        limit: clamp_page_limit(pagination.limit),
        offset: clamp_page_offset(pagination.offset),
        ..RunSummaryListQuery::default()
    };
    runs::run_summary_page_response(&state, &query).await
}

async fn create_automation_run(
    RequiredRunToolActor(actor): RequiredRunToolActor,
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    ExtraQuery(params): ExtraQuery<AutomationRunFireQuery>,
) -> Response {
    let id = match parse_path_id(id) {
        Ok(id) => id,
        Err(err) => return err.into_response(),
    };
    let automation = match state.automation_store().get(&id).await {
        Ok(Some(automation)) => automation,
        Ok(None) => {
            return ApiError::not_found(format!("automation not found: {id}")).into_response();
        }
        Err(err) => return ApiError::from(err).into_response(),
    };
    let Some(api_trigger) = automation.enabled_api_trigger() else {
        return ApiError::with_code(
            StatusCode::CONFLICT,
            "automation has no enabled API trigger",
            "automation_api_trigger_disabled",
        )
        .into_response();
    };
    // on_overlap=skip gates manual fires too (work#1374, the
    // 2026-11-16 double-merger): the API trigger is not a bypass — a
    // still-non-terminal sibling lap refuses the fire unless the
    // caller forces it. The scheduler's scheduled fires already skip
    // through the same policy.
    if automation.effective_overlap_policy() == fabro_automation::AutomationOverlapPolicy::Skip
        && !params.force.unwrap_or(false)
    {
        match state
            .stores
            .run_summaries
            .active_run_for_automation(id.as_str())
            .await
        {
            Ok(Some(active)) => {
                return ApiError::with_code(
                    StatusCode::CONFLICT,
                    format!(
                        "an active run ({active}) of this automation is still non-terminal \
                         (on_overlap=skip) — pass force=true to fire anyway"
                    ),
                    "automation_overlap_skip",
                )
                .into_response();
            }
            Ok(None) => {}
            Err(err) => {
                // Fail-safe (the fabro-fb16 arm): an undecidable overlap
                // state must not silently become a fire — refuse.
                return ApiError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    format!("the overlap check failed; refusing to fire: {err}"),
                )
                .into_response();
            }
        }
    }
    let api_trigger_id = api_trigger.id.to_string();
    let environment_id = match resolve_automation_environment(
        state.as_ref(),
        automation.environment_id.as_deref(),
        StatusCode::CONFLICT,
    ) {
        Ok(environment_id) => environment_id,
        Err(err) => return err.into_response(),
    };
    let Some(target) = automation.git_target().cloned() else {
        return ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Stored automation target is not Git-backed",
        )
        .into_response();
    };

    let run_id = RunId::new();
    let materialized = match state
        .materialize_automation_run(AutomationRunMaterializeInput {
            automation_id: automation.id.clone(),
            target,
            workflow_source: automation.workflow_source.clone(),
            workflow: automation.workflow.clone(),
            run_id,
            temp_root: state.automation_temp_root(),
        })
        .await
    {
        Ok(materialized) => materialized,
        Err(err) => {
            let message = error_util::collect_chain(&err).join(": ");
            return ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, message).into_response();
        }
    };
    let automation_ref = AutomationRef {
        id:              automation.id.to_string(),
        name:            Some(automation.name.clone()),
        trigger_id:      Some(api_trigger_id),
        workflow_source: materialized.workflow_source.clone(),
    };

    let response = Box::pin(runs::create_run_from_intent(
        Arc::clone(&state),
        runs::CreateRunFromIntentRequest {
            intent: materialized.into_run_intent(environment_id),
            explicit_run_id: Some(run_id),
            actor: actor.clone(),
            headers,
            automation: Some(automation_ref),
        },
    ))
    .await;

    // An automation's API trigger should both create and start the run; otherwise
    // the run sits in `Submitted` forever because the scheduler only claims
    // `Runnable`. Mirror what the UI does for a manual create-then-start flow.
    if response.status().is_success() {
        // Fire-path observability (denkhaus/work#1948): the fire path
        // logs the CALLER — subject, source, automation id — as one
        // structured record, so an off-slot fire names its actor in one
        // log query instead of hiding behind a run that only carries an
        // automation ref. The same facts land on the run's stream as an
        // `automation.fired` platform record (denkhaus/work#2224), so
        // the attribution survives log rotation.
        emit_and_record(state.as_ref(), &AutomationFireRecord {
            automation_id: &automation.id,
            trigger_id:    &api_trigger.id,
            run_id:        &run_id,
            source:        AutomationFireSource::Api,
            due_at:        None,
            caller:        &actor,
        })
        .await;
        if let Err(err) = lifecycle::queue_run_start(state.as_ref(), run_id, false, actor).await {
            tracing::warn!(
                %run_id,
                automation_id = %automation.id,
                error = ?err,
                "Created automation run but failed to start it",
            );
        }
    }

    response
}

async fn create_automation(
    _auth: RequiredUser,
    State(state): State<Arc<AppState>>,
    Json(mut draft): Json<AutomationDraft>,
) -> Result<Response, ApiError> {
    draft.environment_id = Some(resolve_automation_environment(
        state.as_ref(),
        draft.environment_id.as_deref(),
        StatusCode::UNPROCESSABLE_ENTITY,
    )?);
    let Some(work_project) = draft
        .work_project
        .as_deref()
        .map(str::trim)
        .filter(|project| !project.is_empty())
    else {
        return Err(ApiError::with_code(
            StatusCode::UNPROCESSABLE_ENTITY,
            "automation work_project is required",
            "automation_work_project_required",
        ));
    };
    require_bound_work_project(state.as_ref(), work_project).await?;
    // A definition written through the API always carries a visible overlap
    // policy: an omitted `on_overlap` becomes an explicit `Skip` instead of
    // an untagged `None`, so replaces never silently drop the field
    // (fabro-2093). Fire stays explicit user intent.
    draft.on_overlap = Some(draft.on_overlap.unwrap_or(AutomationOverlapPolicy::Skip));
    let automation = state.automation_store().create(draft).await?;
    state.notify_automation_scheduler();
    Ok((StatusCode::CREATED, Json(automation)).into_response())
}

async fn get_automation(
    _auth: RequiredUser,
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let id = parse_path_id(id)?;
    match state.automation_store().get(&id).await? {
        Some(mut automation) => {
            stamp_trigger_read_models(state.as_ref(), std::slice::from_mut(&mut automation)).await;
            Ok(automation_with_etag_response(StatusCode::OK, automation))
        }
        None => Err(ApiError::not_found(format!("automation not found: {id}"))),
    }
}

async fn replace_automation(
    _auth: RequiredUser,
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(mut replacement): Json<AutomationReplace>,
) -> Result<Response, ApiError> {
    let id = parse_path_id(id)?;
    let expected = parse_required_if_match(&headers, "automation", &id)?;
    replacement.environment_id = Some(resolve_automation_environment(
        state.as_ref(),
        replacement.environment_id.as_deref(),
        StatusCode::UNPROCESSABLE_ENTITY,
    )?);
    // A replace that omits the binding keeps the stored one, so partial
    // edits (pausing a schedule) never silently unbind a firing automation.
    if replacement.work_project.is_none() {
        replacement.work_project = state
            .automation_store()
            .get(&id)
            .await?
            .and_then(|current| current.work_project);
    }
    if let Some(work_project) = replacement.work_project.as_deref() {
        require_bound_work_project(state.as_ref(), work_project).await?;
    }
    // See create_automation: replaces persist a visible overlap policy.
    replacement.on_overlap = Some(
        replacement
            .on_overlap
            .unwrap_or(AutomationOverlapPolicy::Skip),
    );
    let automation = state
        .automation_store()
        .replace(&id, &expected, replacement)
        .await?;
    state.notify_automation_scheduler();
    Ok(automation_with_etag_response(StatusCode::OK, automation))
}

async fn delete_automation(
    _auth: RequiredUser,
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let id = parse_path_id(id)?;
    let expected = parse_required_if_match(&headers, "automation", &id)?;
    state.automation_store().delete(&id, &expected).await?;
    state.notify_automation_scheduler();
    Ok(StatusCode::NO_CONTENT.into_response())
}

fn parse_path_id(id: String) -> Result<AutomationId, ApiError> {
    AutomationId::new(id)
        .map_err(|err| ApiError::bad_request(format!("invalid automation id: {err}")))
}

pub(in crate::server) fn resolve_automation_environment(
    state: &AppState,
    value: Option<&str>,
    status: StatusCode,
) -> Result<String, ApiError> {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return Err(ApiError::with_code(
            status,
            "automation environment is required",
            "automation_environment_required",
        ));
    };
    let id = value.parse::<EnvironmentId>().map_err(|_| {
        ApiError::with_code(
            status,
            "automation environment id is invalid",
            "automation_environment_invalid",
        )
    })?;
    let Some(environment) = state.environment_store().get(&id) else {
        return Err(ApiError::with_code(
            status,
            format!("automation environment not found: {id}"),
            "automation_environment_not_found",
        ));
    };
    if !environment.settings.provider.clones_workspace() {
        return Err(ApiError::with_code(
            status,
            format!(
                "automation environment `{id}` is incompatible; Git-backed automations require Docker or Daytona"
            ),
            "automation_environment_incompatible",
        ));
    }
    let provider = environment.settings.provider.clone();
    if let Some(message) =
        run_manifest::sandbox_provider_policy_error(&state.server_settings(), &provider)
    {
        return Err(ApiError::with_code(
            status,
            message,
            "automation_environment_provider_disabled",
        ));
    }
    if !state
        .sandbox_inventory()
        .kinds()
        .any(|kind| *kind == provider)
    {
        return Err(ApiError::with_code(
            status,
            format!("sandbox provider `{provider}` is not ready on this server"),
            "automation_environment_provider_unavailable",
        ));
    }
    Ok(id.to_string())
}

/// fabro-f1a9: an automation names the work project its runs claim through.
/// The save path validates the binding so a typo cannot ship an automation
/// the scheduler would then refuse to fire (the overnight outage class: a
/// dead tracker binding burning scheduled runs).
async fn require_bound_work_project(state: &AppState, project_id: &str) -> Result<(), ApiError> {
    let project = state
        .work_store()
        .project(project_id)
        .await
        .map_err(|error| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("work store operation failed: {error}"),
            )
        })?;
    match project {
        Some(project)
            if !project.tracker_provider.trim().is_empty()
                && !project.tracker_repo.trim().is_empty() =>
        {
            Ok(())
        }
        Some(_) => Err(ApiError::with_code(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("work project `{project_id}` has no tracker wiring"),
            "automation_work_project_unconfigured",
        )),
        None => Err(ApiError::with_code(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("work project not found: {project_id}"),
            "automation_work_project_not_found",
        )),
    }
}

fn automation_with_etag_response(status: StatusCode, automation: Automation) -> Response {
    let revision = automation.revision.clone();
    json_with_etag_response(status, "automation", &revision, automation)
}

impl From<AutomationStoreError> for ApiError {
    fn from(err: AutomationStoreError) -> Self {
        match err {
            AutomationStoreError::NotFound { id } => {
                Self::not_found(format!("automation not found: {id}"))
            }
            AutomationStoreError::EnvironmentNotFound { environment } => Self::with_code(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("automation environment not found: {environment}"),
                "automation_environment_not_found",
            ),
            AutomationStoreError::AlreadyExists { id } => Self::new(
                StatusCode::CONFLICT,
                format!("automation already exists: {id}"),
            ),
            AutomationStoreError::StaleRevision { id, .. } => Self::new(
                StatusCode::CONFLICT,
                format!("automation revision is stale: {id}"),
            ),
            AutomationStoreError::Validation { source } => {
                Self::new(StatusCode::UNPROCESSABLE_ENTITY, source.to_string())
            }
            err => {
                tracing::error!(error = ?err, "Automation store operation failed");
                Self::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "automation store operation failed",
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use crate::server::AppState;
    use crate::test_support::{TestAppStateBuilder, build_test_router};

    /// A state whose registry holds the named, fully wired projects.
    async fn app_with_projects(projects: &[&str]) -> (Arc<AppState>, axum::Router) {
        let state = TestAppStateBuilder::new().build();
        for project_id in projects {
            state
                .stores
                .work
                .upsert_project(&fabro_work::WorkProject {
                    project_id:               (*project_id).to_owned(),
                    display_name:             (*project_id).to_owned(),
                    tracker_provider:         "github".to_owned(),
                    tracker_repo:             "denkhaus/work".to_owned(),
                    target_repo:              None,
                    project_label:            format!("project:{project_id}"),
                    lane_labels:              BTreeMap::new(),
                    claim_label_prefix:       "fabro:run:".to_owned(),
                    claim_comment_enabled:    false,
                    backpressure_open_pr_cap: 0,
                })
                .await
                .expect("test project upserts");
        }
        (Arc::clone(&state), build_test_router(state))
    }

    fn create_body(id: &str, work_project: Option<&str>) -> Value {
        let mut body = json!({
            "id": id,
            "name": id,
            "environment_id": "default",
            "target": { "kind": "git", "repo": "fabro-sh/fabro", "branch": "main" },
            "workflow": "workflow.fabro",
            "triggers": [{ "id": "manual", "type": "api", "enabled": true }],
        });
        if let Some(project) = work_project {
            body["work_project"] = json!(project);
        }
        body
    }

    fn replace_body(work_project: Option<&str>) -> Value {
        let mut body = json!({
            "name": "renamed",
            "environment_id": "default",
            "target": { "kind": "git", "repo": "fabro-sh/fabro", "branch": "main" },
            "workflow": "workflow.fabro",
            "triggers": [{ "id": "manual", "type": "api", "enabled": true }],
        });
        if let Some(project) = work_project {
            body["work_project"] = json!(project);
        }
        body
    }

    async fn send(app: &axum::Router, request: Request<Body>) -> (StatusCode, Value) {
        let response = app.clone().oneshot(request).await.expect("router answers");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body reads");
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("json body")
        };
        (status, value)
    }

    /// The machine-readable code of the first error entry, if any.
    fn error_code(body: &Value) -> Option<&str> {
        body["errors"][0]["code"].as_str()
    }

    fn post(body: &Value) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri("/api/v1/automations")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .expect("request builds")
    }

    fn put(id: &str, revision: Option<&str>, body: &Value) -> Request<Body> {
        let mut builder = Request::builder()
            .method("PUT")
            .uri(format!("/api/v1/automations/{id}"))
            .header("content-type", "application/json");
        if let Some(revision) = revision {
            builder = builder.header("if-match", format!("\"{revision}\""));
        }
        builder
            .body(Body::from(body.to_string()))
            .expect("request builds")
    }

    /// fabro-f1a9: creating an automation names the work project its runs
    /// claim through, and the named project must be registered and wired.
    #[tokio::test]
    async fn create_requires_a_registered_wired_work_project() {
        let (_state, app) = app_with_projects(&["fabro"]).await;

        let (status, body) = send(&app, post(&create_body("unbound", None))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(error_code(&body), Some("automation_work_project_required"));

        let (status, body) = send(&app, post(&create_body("absent", Some("absent")))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(error_code(&body), Some("automation_work_project_not_found"));

        let (status, body) = send(&app, post(&create_body("bound", Some("fabro")))).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["work_project"], "fabro");
    }

    /// A replace that omits the binding preserves the stored one (a pause
    /// must never unbind a firing automation), and a replace naming an
    /// unregistered project is refused.
    #[tokio::test]
    async fn replace_keeps_the_stored_binding_and_refuses_an_unknown_one() {
        let (_state, app) = app_with_projects(&["fabro"]).await;
        let (status, created) = send(&app, post(&create_body("nightly", Some("fabro")))).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let revision = created["revision"].as_str().expect("revision").to_owned();

        let (status, replaced) =
            send(&app, put("nightly", Some(&revision), &replace_body(None))).await;
        assert_eq!(status, StatusCode::OK, "{replaced}");
        assert_eq!(replaced["work_project"], "fabro");
        let revision = replaced["revision"].as_str().expect("revision").to_owned();

        let (status, body) = send(
            &app,
            put("nightly", Some(&revision), &replace_body(Some("absent"))),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(error_code(&body), Some("automation_work_project_not_found"));
    }

    /// denkhaus/work#1165: the read/write split of the automations surface.
    /// A run-worker principal — what every run sandbox presents, the
    /// watchdog's stall check among them — CAN list automations, and CANNOT
    /// write them: the pause/unpause path is a schedule replace (PUT), and
    /// `RequiredUser` refuses a worker structurally (401, never a user).
    /// A worker without the agent-run-tools scope is refused on the list
    /// read too (403): the relaxation is scoped, not a blanket worker read.
    fn run_worker_bearer(state: &AppState, agent_run_tools: bool) -> String {
        let scopes = if agent_run_tools {
            crate::worker_token::WorkerScopeSet::run_worker_with_agent_run_tools()
        } else {
            crate::worker_token::WorkerScopeSet::run_worker()
        };
        crate::worker_token::issue_worker_token_with_scopes(
            state.worker_token_keys(),
            &fabro_types::RunId::new(),
            scopes,
        )
        .expect("worker token should issue")
    }

    #[tokio::test]
    async fn a_run_worker_with_run_tools_can_list_automations() {
        let (state, app) = app_with_projects(&["fabro"]).await;
        let (status, _body) = send(&app, post(&create_body("watched", Some("fabro")))).await;
        assert_eq!(status, StatusCode::CREATED);

        let bearer = run_worker_bearer(&state, true);
        let (status, body) = send(
            &app,
            Request::builder()
                .method("GET")
                .uri("/api/v1/automations")
                .header("authorization", format!("Bearer {bearer}"))
                .body(Body::empty())
                .expect("request builds"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["meta"]["total"], 1, "{body}");
        assert_eq!(body["data"][0]["id"], "watched", "{body}");
    }

    /// The quiet-cause verdict rides the list read model
    /// (denkhaus/work#1459): an enabled schedule with no run history
    /// carries `drift_lag`, a disabled one `disabled`, and a manual-only
    /// automation nothing (api triggers carry no verdict).
    #[tokio::test]
    async fn list_automations_carries_the_quiet_cause_verdict() {
        let (state, app) = app_with_projects(&["fabro"]).await;
        let schedule_body = |id: &str, enabled: bool| {
            let mut body = create_body(id, Some("fabro"));
            body["triggers"] = json!([
                { "id": "manual", "type": "api", "enabled": true },
                { "id": "schedule", "type": "schedule", "enabled": enabled, "expression": "*/15 * * * *" }
            ]);
            body
        };
        let (status, _body) = send(&app, post(&schedule_body("watched", true))).await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, _body) = send(&app, post(&schedule_body("paused", false))).await;
        assert_eq!(status, StatusCode::CREATED);

        let (status, body) = send(
            &app,
            Request::builder()
                .method("GET")
                .uri("/api/v1/automations")
                .header(
                    "authorization",
                    format!("Bearer {}", run_worker_bearer(&state, true)),
                )
                .body(Body::empty())
                .expect("request builds"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let rows = body["data"].as_array().expect("the list carries rows");
        let quiet_cause = |id: &str| {
            rows.iter()
                .find(|row| row["id"] == json!(id))
                .expect("the row exists")["triggers"][1]["quiet_cause"]
                .clone()
        };
        assert_eq!(quiet_cause("watched"), json!("drift_lag"));
        assert_eq!(quiet_cause("paused"), json!("disabled"));
    }

    #[tokio::test]
    async fn a_run_worker_without_run_tools_is_refused_the_list_read() {
        let (state, app) = app_with_projects(&[]).await;
        let bearer = run_worker_bearer(&state, false);
        let (status, _body) = send(
            &app,
            Request::builder()
                .method("GET")
                .uri("/api/v1/automations")
                .header("authorization", format!("Bearer {bearer}"))
                .body(Body::empty())
                .expect("request builds"),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn a_run_worker_cannot_pause_or_rewrite_schedules() {
        let (state, app) = app_with_projects(&["fabro"]).await;
        let (status, created) = send(&app, post(&create_body("nightly", Some("fabro")))).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let revision = created["revision"].as_str().expect("revision").to_owned();

        let bearer = run_worker_bearer(&state, true);
        let (status, body) = send(
            &app,
            Request::builder()
                .method("PUT")
                .uri("/api/v1/automations/nightly")
                .header("authorization", format!("Bearer {bearer}"))
                .header("if-match", format!("\"{revision}\""))
                .header("content-type", "application/json")
                .body(Body::from(replace_body(None).to_string()))
                .expect("request builds"),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");

        let (status, body) = send(
            &app,
            Request::builder()
                .method("POST")
                .uri("/api/v1/automations")
                .header("authorization", format!("Bearer {bearer}"))
                .header("content-type", "application/json")
                .body(Body::from(create_body("sneaky", Some("fabro")).to_string()))
                .expect("request builds"),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    }
}
