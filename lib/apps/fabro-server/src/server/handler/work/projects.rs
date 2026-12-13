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

use super::{not_found, resolve_caller_project, store_error};
use crate::error::ApiError;
use crate::principal_middleware::{RequestAuth, RequiredRunManagementActor, RequiredUser};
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

/// The project retrieve door (denkhaus/work#1910): a READ with the work
/// routes' own posture — a user reads any project (unchanged); the run's
/// worker reads ONLY its own project (the run-target binding the work
/// doors already enforce), every other id refusing 403. The listing and
/// every write stay user-only. The worker arm is what a channel-token
/// CLI read needs: a bare-number selector (`fabro work show 12 --project
/// fabro`) composes the full key client-side from the project's tracker
/// repository, and before this door opened that composition hit the
/// user-only wall — the merger resolve pass could read the item door
/// only with the full key, so the whole facade read as OAuth-gated from
/// inside a run sandbox.
pub(in crate::server::handler) async fn retrieve_project(
    auth: RequiredRunManagementActor,
    RequestAuth(auth_slot): RequestAuth,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
) -> Result<Response, ApiError> {
    let caller = resolve_caller_project(&state, &auth, &auth_slot, &project_id).await?;
    let project = caller.project().clone();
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
    use crate::principal_middleware::{RequestAuth, RequiredRunManagementActor, RequiredUser};
    use crate::server::AppState;
    use crate::test_support::TestAppStateBuilder;

    fn operator_user() -> UserPrincipal {
        UserPrincipal {
            identity:    IdpIdentity::new("https://issuer.test", "operator")
                .expect("issuer and subject are non-empty"),
            login:       "operator".to_string(),
            auth_method: AuthMethod::DevToken,
            avatar_url:  None,
        }
    }

    fn operator() -> RequiredRunManagementActor {
        RequiredRunManagementActor(fabro_types::Principal::User(operator_user()))
    }

    /// An empty auth slot for direct handler calls whose caller is a user.
    fn plain_auth_slot() -> RequestAuth {
        RequestAuth(crate::principal_middleware::AuthContextSlot::initial())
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
            RequiredUser(operator_user()),
            State(Arc::clone(state)),
            Path(project_id.to_string()),
        )
        .await
        .map(|response| response.into_response().status())
    }

    async fn read(state: &Arc<AppState>, project_id: &str) -> Result<StatusCode, ApiError> {
        retrieve_project(
            operator(),
            plain_auth_slot(),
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

/// The retrieve door's worker posture (denkhaus/work#1910): the
/// work-route binding applied to the project read — the run's worker
/// reads its OWN project (the row a bare-number CLI selector composes
/// the full item key from, the read a channel-token sandbox could not
/// make before), a foreign project refuses 403, and `self` resolves the
/// run-target binding like every work door.
#[cfg(test)]
mod project_retrieve_posture_tests {
    use std::sync::Arc;

    use axum::extract::{Path, State};
    use axum::response::IntoResponse as _;
    use fabro_static::EnvVars;
    use fabro_types::Principal;

    use super::retrieve_project;
    use crate::principal_middleware::{RequestAuth, RequiredRunManagementActor};
    use crate::server::AppState;
    use crate::test_support::{TestAppStateBuilder, create_test_run_with_target};

    async fn state_with_fabro_project() -> Arc<AppState> {
        let state = TestAppStateBuilder::new()
            .env_lookup(|_| None)
            .vault_entries([(EnvVars::OPENAI_API_KEY, "test-openai-api-key")])
            .build();
        state
            .work_store()
            .upsert_project(&fabro_work::WorkProject {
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
            })
            .await
            .unwrap();
        state
    }

    async fn retrieve(
        state: &Arc<AppState>,
        auth: RequiredRunManagementActor,
        project_id: &str,
    ) -> Result<String, String> {
        let response = retrieve_project(
            auth,
            RequestAuth(crate::principal_middleware::AuthContextSlot::initial()),
            State(Arc::clone(state)),
            Path(project_id.to_string()),
        )
        .await;
        match response {
            Ok(response) => {
                let response = response.into_response();
                let status = response.status();
                let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .expect("retrieve body");
                Ok(format!("{} {}", status, String::from_utf8_lossy(&body)))
            }
            Err(error) => Err(format!("{} {}", error.status(), error)),
        }
    }

    /// The run's worker reads its OWN project row — the read a
    /// channel-token CLI selector needs (work#1910): the answer carries
    /// the tracker repository the bare-number composition builds the
    /// full key from.
    #[tokio::test]
    async fn a_worker_reads_its_own_project_row() {
        let state = state_with_fabro_project().await;
        let run_id = create_test_run_with_target(&state, "denkhaus/fabro", "denkhaus").await;
        let answer = retrieve(
            &state,
            RequiredRunManagementActor(Principal::Worker { run_id }),
            "fabro",
        )
        .await
        .expect("the own-project read serves the worker");
        assert!(
            answer.starts_with("200 "),
            "the own project serves the worker: {answer}"
        );
        assert!(
            answer.contains("denkhaus/work"),
            "the row carries the tracker repo the bare-number selector composes against: {answer}"
        );
    }

    /// A foreign project id refuses the worker with the scope boundary —
    /// the same 403 the work doors answer, never the row.
    #[tokio::test]
    async fn a_foreign_project_refuses_the_worker() {
        let state = state_with_fabro_project().await;
        let run_id = create_test_run_with_target(&state, "denkhaus/fabro", "denkhaus").await;
        let answer = retrieve(
            &state,
            RequiredRunManagementActor(Principal::Worker { run_id }),
            "other",
        )
        .await
        .expect_err("a foreign project is beyond the worker's scope");
        assert!(
            answer.starts_with("403 "),
            "the refusal names the boundary: {answer}"
        );
    }

    /// `self` resolves through the run's target binding exactly like the
    /// work doors — the channel grammar's project id.
    #[tokio::test]
    async fn self_resolves_the_runs_own_project() {
        let state = state_with_fabro_project().await;
        let run_id = create_test_run_with_target(&state, "denkhaus/fabro", "denkhaus").await;
        let answer = retrieve(
            &state,
            RequiredRunManagementActor(Principal::Worker { run_id }),
            "self",
        )
        .await
        .expect("`self` resolves the run's project");
        assert!(
            answer.starts_with("200 "),
            "`self` serves the run's own project: {answer}"
        );
    }

    /// A user keeps the unrestricted read — any project id, unchanged.
    #[tokio::test]
    async fn a_user_reads_any_project_unchanged() {
        let state = state_with_fabro_project().await;
        let answer = retrieve(
            &state,
            RequiredRunManagementActor(Principal::User(fabro_types::UserPrincipal {
                identity:    fabro_types::IdpIdentity::new("https://issuer.test", "operator")
                    .expect("issuer and subject are non-empty"),
                login:       "operator".to_string(),
                auth_method: fabro_types::AuthMethod::DevToken,
                avatar_url:  None,
            })),
            "fabro",
        )
        .await
        .expect("the user read is unchanged");
        assert!(
            answer.starts_with("200 "),
            "a user reads any project: {answer}"
        );
    }
}
