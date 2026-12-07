//! The work-project registry doors (arch gate 108, denkhaus/work#1937):
//! project list, retrieve, upsert, and the delete door.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use fabro_api::types::{
    WorkProject as ApiWorkProject, WorkProjectListResponse, WorkProjectUpsertRequest,
};
use fabro_work::WorkProject;

use super::{not_found, store_error};
use crate::error::ApiError;
use crate::principal_middleware::RequiredUser;
use crate::server::AppState;

pub(in crate::server::handler) async fn list_projects(
    _auth: RequiredUser,
    State(state): State<Arc<AppState>>,
) -> Result<Response, ApiError> {
    let projects = state.work_store().projects().await.map_err(store_error)?;
    let response = WorkProjectListResponse {
        data: projects.into_iter().map(api_project).collect(),
    };
    Ok(Json(response).into_response())
}

pub(in crate::server::handler) async fn retrieve_project(
    _auth: RequiredUser,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
) -> Result<Response, ApiError> {
    let project = state
        .work_store()
        .project(&project_id)
        .await
        .map_err(store_error)?
        .ok_or_else(|| not_found("work project", &project_id))?;
    Ok(Json(api_project(project)).into_response())
}

pub(in crate::server::handler) async fn upsert_project(
    _auth: RequiredUser,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
    Json(request): Json<WorkProjectUpsertRequest>,
) -> Result<Response, ApiError> {
    validate_project_id(&project_id)?;
    if project_id == "self" {
        return Err(ApiError::bad_request(
            "project id `self` is reserved for run-scoped project resolution",
        ));
    }
    validate_project(&request)?;
    let project = WorkProject {
        project_id:               project_id.clone(),
        display_name:             request.display_name,
        tracker_provider:         request.tracker_provider,
        tracker_repo:             request.tracker_repo,
        target_repo:              request.target_repo,
        project_label:            request.project_label,
        lane_labels:              request.lane_labels.into_iter().collect::<BTreeMap<_, _>>(),
        claim_label_prefix:       request
            .claim_label_prefix
            .unwrap_or_else(|| fabro_work::DEFAULT_CLAIM_LABEL_PREFIX.to_owned()),
        claim_comment_enabled:    request.claim_comment_enabled.unwrap_or(false),
        backpressure_open_pr_cap: request.backpressure_open_pr_cap.unwrap_or(0),
    };
    state
        .work_store()
        .upsert_project(&project)
        .await
        .map_err(store_error)?;
    Ok(Json(api_project(project)).into_response())
}

/// The project delete door (denkhaus/work#1832): an operator action —
/// the `RequiredUser` extractor refuses a worker principal before this
/// body runs, so no run tool reaches it and none exists (ADR-0019). The
/// store refuses, fail-closed, while the project holds a live claim; the
/// teaching refusal names the count and the release door. Otherwise the
/// store removes the record with everything scoped to it in one
/// transaction, and the observations whose links went with it re-derive
/// their materialized triage state once (the write doors' contract,
/// work#1385). The tracker repository is deliberately not touched:
/// archiving it stays an operator decision.
pub(in crate::server::handler) async fn delete_project(
    _auth: RequiredUser,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
) -> Result<Response, ApiError> {
    let deletion = state
        .work_store()
        .delete_project(&project_id)
        .await
        .map_err(store_error)?
        .ok_or_else(|| not_found("work project", &project_id))?;
    for (run_id, seq) in &deletion.links {
        super::super::observation_triage::rederive_and_materialize(&state, run_id, *seq).await;
    }
    tracing::info!(
        project_id = %project_id,
        claims = deletion.claims,
        links = deletion.links.len(),
        "work project deleted; the tracker repository is untouched (archiving it is an operator          decision)"
    );
    Ok(StatusCode::NO_CONTENT.into_response())
}

fn validate_project_id(project_id: &str) -> Result<(), ApiError> {
    let valid = !project_id.is_empty()
        && project_id.len() <= 63
        && project_id
            .chars()
            .next()
            .is_some_and(|first| first.is_ascii_lowercase() || first.is_ascii_digit())
        && project_id
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-');
    if valid {
        Ok(())
    } else {
        Err(ApiError::bad_request(
            "projectId must match ^[a-z0-9][a-z0-9-]{0,62}$",
        ))
    }
}

fn validate_project(request: &WorkProjectUpsertRequest) -> Result<(), ApiError> {
    for (field, value) in [
        ("displayName", &request.display_name),
        ("trackerProvider", &request.tracker_provider),
        ("trackerRepo", &request.tracker_repo),
        ("projectLabel", &request.project_label),
    ] {
        if value.trim().is_empty() {
            return Err(ApiError::bad_request(format!("{field} must not be empty")));
        }
    }
    if request
        .claim_label_prefix
        .as_deref()
        .is_some_and(|prefix| prefix.trim().is_empty())
    {
        return Err(ApiError::bad_request("claimLabelPrefix must not be empty"));
    }
    Ok(())
}

fn api_project(project: WorkProject) -> ApiWorkProject {
    ApiWorkProject {
        backpressure_open_pr_cap: project.backpressure_open_pr_cap,
        claim_comment_enabled:    project.claim_comment_enabled,
        claim_label_prefix:       project.claim_label_prefix,
        display_name:             project.display_name,
        lane_labels:              project.lane_labels.into_iter().collect(),
        project_id:               project.project_id,
        project_label:            project.project_label,
        target_repo:              project.target_repo,
        tracker_provider:         project.tracker_provider,
        tracker_repo:             project.tracker_repo,
    }
}

/// The project delete door (denkhaus/work#1832): fail-closed on live
/// claims, and total otherwise — the record and the view go, a later read
/// answers not-found.
#[cfg(test)]
mod project_delete_tests {
    use std::sync::Arc;

    use axum::extract::{Path, State};
    use axum::http::StatusCode;
    use axum::response::IntoResponse as _;
    use fabro_static::EnvVars;
    use fabro_types::{AuthMethod, IdpIdentity, RunId, UserPrincipal};

    use super::{delete_project, retrieve_project};
    use crate::error::ApiError;
    use crate::principal_middleware::RequiredUser;
    use crate::server::AppState;
    use crate::test_support::TestAppStateBuilder;

    fn operator() -> RequiredUser {
        RequiredUser(UserPrincipal {
            identity:    IdpIdentity::new("https://issuer.test", "operator")
                .expect("issuer and subject are non-empty"),
            login:       "operator".to_string(),
            auth_method: AuthMethod::DevToken,
            avatar_url:  None,
        })
    }

    fn state() -> Arc<AppState> {
        TestAppStateBuilder::new()
            .env_lookup(|_| None)
            .vault_entries([(EnvVars::OPENAI_API_KEY, "test-openai-api-key")])
            .build()
    }

    fn project() -> fabro_work::WorkProject {
        fabro_work::WorkProject {
            project_id:               "fabro".to_string(),
            display_name:             "Fabro".to_string(),
            tracker_provider:         "github".to_string(),
            tracker_repo:             "denkhaus/work".to_string(),
            target_repo:              Some("denkhaus/fabro".to_string()),
            project_label:            "project:fabro".to_string(),
            lane_labels:              [("loop".to_string(), "lane:loop".to_string())]
                .into_iter()
                .collect(),
            claim_label_prefix:       "fabro:run:".to_string(),
            claim_comment_enabled:    false,
            backpressure_open_pr_cap: 0,
        }
    }

    async fn seed_project(state: &Arc<AppState>) {
        state.work_store().upsert_project(&project()).await.unwrap();
    }

    async fn delete(state: &Arc<AppState>, project_id: &str) -> Result<StatusCode, ApiError> {
        delete_project(
            operator(),
            State(Arc::clone(state)),
            Path(project_id.to_string()),
        )
        .await
        .map(|response| response.into_response().status())
    }

    async fn read(state: &Arc<AppState>, project_id: &str) -> Result<StatusCode, ApiError> {
        retrieve_project(
            operator(),
            State(Arc::clone(state)),
            Path(project_id.to_string()),
        )
        .await
        .map(|response| response.into_response().status())
    }

    /// A live claim refuses the deletion; the refusal names the count and
    /// the remedy, and the project stands untouched.
    #[tokio::test]
    async fn a_live_claim_refuses_the_deletion_and_teaches_the_remedy() {
        let state = state();
        seed_project(&state).await;
        let store = state.work_store();
        let granted = store
            .grant(&fabro_work::GrantRequest {
                project_id: "fabro".to_string(),
                item_key:   "denkhaus/work#1".to_string(),
                run_id:     RunId::new(),
                lane:       "loop".to_string(),
            })
            .await
            .unwrap();
        assert!(matches!(granted, fabro_work::GrantOutcome::Granted(_)));
        let terminal = match store
            .grant(&fabro_work::GrantRequest {
                project_id: "fabro".to_string(),
                item_key:   "denkhaus/work#2".to_string(),
                run_id:     RunId::new(),
                lane:       "loop".to_string(),
            })
            .await
            .unwrap()
        {
            fabro_work::GrantOutcome::Granted(claim) => claim,
            other => panic!("the fixture grant wins: {other:?}"),
        };
        store
            .release(&terminal.claim_id, "test history")
            .await
            .unwrap();

        let error = delete(&state, "fabro")
            .await
            .expect_err("a live claim refuses the deletion");

        assert_eq!(error.status(), StatusCode::CONFLICT);
        let text = error.to_string();
        assert!(
            text.contains("1 live claim"),
            "the refusal names the count: {text}"
        );
        assert!(
            text.contains("fabro work release"),
            "the refusal names the remedy: {text}"
        );
        assert_eq!(
            read(&state, "fabro").await.unwrap(),
            StatusCode::OK,
            "nothing moved"
        );
    }

    /// No live claim: the door removes the record and its view, and the
    /// next read answers not-found. A second delete answers not-found too.
    #[tokio::test]
    async fn a_project_without_live_claims_is_deleted_and_reads_not_found() {
        let state = state();
        seed_project(&state).await;
        let store = state.work_store();
        let views = fabro_work::WorkItemViewStore::new(state.db_pool.clone());
        views
            .record_universe("fabro", &["denkhaus/work#1".to_string()])
            .await
            .unwrap();
        assert!(!views.universe("fabro").await.unwrap().is_empty());
        assert_eq!(
            read(&state, "fabro").await.unwrap(),
            StatusCode::OK,
            "the fixture project reads before the delete"
        );

        assert_eq!(
            delete(&state, "fabro").await.unwrap(),
            StatusCode::NO_CONTENT
        );

        assert_eq!(
            read(&state, "fabro")
                .await
                .expect_err("the record is gone")
                .status(),
            StatusCode::NOT_FOUND
        );
        assert!(views.universe("fabro").await.unwrap().is_empty());
        assert!(store.projects().await.unwrap().is_empty());
        assert_eq!(
            delete(&state, "fabro")
                .await
                .expect_err("a second delete finds nothing")
                .status(),
            StatusCode::NOT_FOUND
        );
    }
}
