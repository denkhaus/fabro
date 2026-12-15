use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::{Arc, Mutex};

use axum::extract::{FromRequestParts, Path, Request, State};
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use fabro_types::{
    AuthMethod, BlobHash, IdpIdentity, Principal, RunId, SessionId, StageId, UserPrincipal,
};
use jsonwebtoken::decode_header;
use strum::IntoStaticStr;

use crate::auth::{AuthErrorCode, JwtError, REFRESH_TOKEN_PREFIX};
use crate::error::ApiError;
use crate::jwt_auth::{self, AuthMode, ConfiguredAuth};
use crate::server::handler::orchestration::grants_for_writer;
use crate::server::{AppState, parse_blob_hash_path, parse_run_id_path, parse_stage_id_path};
use crate::worker_token::{self, WORKER_TOKEN_KID, WorkerScopeSet};

#[derive(Clone, Debug)]
pub(crate) struct RequestAuthContext {
    pub principal:         Option<Principal>,
    pub auth_status:       AuthStatus,
    pub auth_error_code:   Option<AuthErrorCode>,
    pub user_profile:      Option<UserProfile>,
    pub worker_scopes:     WorkerScopeSet,
    /// The session the worker token was minted for (work#1699), when the
    /// token carries the claim — the door-side audit's key. `None` for a
    /// sessionless worker token and for every non-worker principal.
    pub worker_session_id: Option<SessionId>,
}

#[derive(Clone, Debug)]
pub(crate) struct UserProfile {
    pub name:       String,
    pub email:      String,
    pub avatar_url: String,
    pub user_url:   String,
}

pub(crate) fn non_empty_avatar_url(avatar_url: &str) -> Option<String> {
    (!avatar_url.is_empty()).then(|| avatar_url.to_string())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub(crate) enum AuthStatus {
    Missing,
    Invalid,
    Expired,
    Authenticated,
}

#[derive(Clone)]
pub(crate) struct AuthContextSlot(pub(crate) Arc<Mutex<RequestAuthContext>>);

// Route handlers intentionally use either this slot handle or a guard extractor
// such as RequiredUser/RequireRunScoped. A loose RequestPrincipal extractor
// would make it easy to read a principal without enforcing the route's guard.
pub(crate) struct RequestAuth(pub(crate) AuthContextSlot);

pub(crate) struct RequiredUser(pub(crate) UserPrincipal);
pub(crate) struct RequiredRunManagementActor(pub(crate) Principal);
pub(crate) struct RequiredRunToolActor(pub(crate) Principal);
pub(crate) struct RequireRunScoped(pub(crate) RunId);
pub(crate) struct RequireWorkerRunScoped(pub(crate) RunId);
/// The operator-question door's actor (denkhaus/work#2054): the run's
/// own worker token carrying the `agent:run_tools` capability — the
/// same capability the run tools themselves require — so a plain worker
/// token (no run tools) cannot ask the run's operator anything.
pub(crate) struct RequireRunToolsWorker(pub(crate) RunId);
/// The run-content read doors' actor with the declared grant
/// (denkhaus/work#2326): the logged-in user, the run's own worker, a
/// worker token carrying the supervisor capability (ADR-0046) reaching
/// any run, and a worker token carrying the `agent:run_tools`
/// capability whose own run declares `run_content_read` under
/// `[run.grants]` (ADR-0052) — the workflow declares the cross-run
/// content-read capability, this door enforces it, and the response
/// stays under the supervisor read bounds (`CrossRunWorkerRead`). Every
/// other cross-run worker is refused with the reason, so the refusal
/// tells policy apart from run state. Serves the checkpoint-record,
/// run.diff, checkpoint-timeline and blob-page doors behind
/// `fabro_run_diffs` and `fabro_blob`.
pub(crate) struct RequireRunGrantedReader(pub(crate) RunId);
/// The blob-page variant of [`RequireRunGrantedReader`]: the same actor
/// arms, with the blob hash parsed off the path segment.
pub(crate) struct RequireRunGrantedBlob(pub(crate) RunId, pub(crate) BlobHash);
/// The run-diff read doors' actor (work#1760): the logged-in user, the
/// run's own worker (the run-self read scope — a reviewer stage reads
/// its own run's diff inventory through the checkpoint timeline door
/// and the per-file `fabro_run_files` / `fabro_run_file` doors), or a
/// worker token carrying the supervisor capability (ADR-0046) reaching
/// any run. A cross-run worker without the capability is refused with
/// the reason, so the refusal tells policy apart from run state.
pub(crate) struct RequireRunSelfReader(pub(crate) RunId);
/// Marks a request whose actor is a worker token reading a run OTHER
/// than its own (ADR-0046, widened by denkhaus/work#2326). The handler
/// then applies the cross-run bounds: the record kinds and blobs the
/// diff inventory needs, and the per-response byte ceiling. The guards
/// admit only two cross-run worker classes — the supervisor capability
/// and a run whose workflow declares `run_content_read` — so every
/// cross-run worker read is bounded. Absent for a user and for a run's
/// own worker, who keep their read as it was.
pub(crate) struct CrossRunWorkerRead;
/// A worker-scoped route with one more path segment after the run id, handed
/// back as its text for the handler to parse.
pub(crate) struct RequireWorkerRunSegment(pub(crate) RunId, pub(crate) String);

/// The worker principal's mint-time session claim (work#1699): the
/// session the calling worker token was minted for, when it carries one.
/// `None` for a sessionless worker token and for every non-worker
/// principal — a door reading it audits the call into the named session
/// and nothing otherwise.
pub(crate) struct WorkerMintedSession(pub(crate) Option<SessionId>);

impl<S: Send + Sync> FromRequestParts<S> for WorkerMintedSession {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        let slot = auth_slot_from_parts(parts);
        let context = slot.0.lock().expect("auth context lock poisoned");
        Ok(Self(match &context.principal {
            Some(Principal::Worker { .. }) => context.worker_session_id,
            _ => None,
        }))
    }
}
pub(crate) struct RequireRunManagementTarget(pub(crate) RunId, pub(crate) Principal);
pub(crate) struct RequireRunStageScoped(pub(crate) RunId, pub(crate) String);
pub(crate) struct RequireCommandLog(pub(crate) RunId, pub(crate) StageId);

#[derive(Clone, Debug)]
pub(crate) struct AuthenticatedUser {
    pub principal: UserPrincipal,
    pub profile:   UserProfile,
}

impl RequestAuthContext {
    #[must_use]
    pub(crate) fn initial() -> Self {
        Self {
            principal:         None,
            auth_status:       AuthStatus::Missing,
            auth_error_code:   None,
            user_profile:      None,
            worker_scopes:     WorkerScopeSet::default(),
            worker_session_id: None,
        }
    }

    #[must_use]
    pub(crate) fn authenticated(principal: Principal, user_profile: Option<UserProfile>) -> Self {
        Self {
            principal: Some(principal),
            auth_status: AuthStatus::Authenticated,
            auth_error_code: None,
            user_profile,
            worker_scopes: WorkerScopeSet::default(),
            worker_session_id: None,
        }
    }

    #[must_use]
    pub(crate) fn authenticated_worker(
        run_id: RunId,
        scopes: WorkerScopeSet,
        session_id: Option<SessionId>,
    ) -> Self {
        Self {
            principal:         Some(Principal::Worker { run_id }),
            auth_status:       AuthStatus::Authenticated,
            auth_error_code:   None,
            user_profile:      None,
            worker_scopes:     scopes,
            worker_session_id: session_id,
        }
    }

    #[must_use]
    pub(crate) fn authenticated_user(
        identity: IdpIdentity,
        login: String,
        auth_method: AuthMethod,
        profile: UserProfile,
    ) -> Self {
        let principal = Principal::user_with_avatar(
            identity,
            login,
            auth_method,
            non_empty_avatar_url(&profile.avatar_url),
        );
        Self::authenticated(principal, Some(profile))
    }

    #[must_use]
    pub(crate) fn rejected(status: AuthStatus, code: Option<AuthErrorCode>) -> Self {
        Self {
            principal:         None,
            auth_status:       status,
            auth_error_code:   code,
            user_profile:      None,
            worker_scopes:     WorkerScopeSet::default(),
            worker_session_id: None,
        }
    }

    #[must_use]
    pub(crate) fn invalid() -> Self {
        Self::rejected(AuthStatus::Invalid, Some(AuthErrorCode::Unauthorized))
    }
}

impl AuthStatus {
    #[must_use]
    pub(crate) fn as_str(self) -> &'static str {
        self.into()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct RequestAuthLogContext {
    pub principal:       Option<Principal>,
    pub auth_status:     AuthStatus,
    pub auth_error_code: Option<AuthErrorCode>,
}

impl AuthContextSlot {
    #[must_use]
    pub(crate) fn initial() -> Self {
        Self(Arc::new(Mutex::new(RequestAuthContext::initial())))
    }

    pub(crate) fn replace(&self, context: RequestAuthContext) {
        *self.0.lock().expect("auth context lock poisoned") = context;
    }

    #[must_use]
    pub(crate) fn snapshot(&self) -> RequestAuthContext {
        self.0.lock().expect("auth context lock poisoned").clone()
    }

    #[must_use]
    pub(crate) fn log_snapshot(&self) -> RequestAuthLogContext {
        let context = self.0.lock().expect("auth context lock poisoned");
        RequestAuthLogContext {
            principal:       context.principal.clone(),
            auth_status:     context.auth_status,
            auth_error_code: context.auth_error_code,
        }
    }
}

impl<S: Send + Sync> FromRequestParts<S> for RequestAuth {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        let slot = parts
            .extensions
            .get::<AuthContextSlot>()
            .cloned()
            .unwrap_or_else(AuthContextSlot::initial);
        Ok(Self(slot))
    }
}

impl<S: Send + Sync> FromRequestParts<S> for RequiredUser {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        let slot = parts
            .extensions
            .get::<AuthContextSlot>()
            .cloned()
            .unwrap_or_else(AuthContextSlot::initial);
        require_user(&slot).map(Self)
    }
}

impl<S: Send + Sync> FromRequestParts<S> for RequiredRunManagementActor {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        let slot = parts
            .extensions
            .get::<AuthContextSlot>()
            .cloned()
            .unwrap_or_else(AuthContextSlot::initial);
        require_run_management_actor(&slot).map(Self)
    }
}

impl<S: Send + Sync> FromRequestParts<S> for RequiredRunToolActor {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        let slot = parts
            .extensions
            .get::<AuthContextSlot>()
            .cloned()
            .unwrap_or_else(AuthContextSlot::initial);
        require_run_management_actor(&slot).map(Self)
    }
}

/// The session-archaeology actor (ADR-0046 phase 2, denkhaus/work#1679):
/// an authenticated user, or a worker token carrying the supervisor
/// capability — the minted token of a full-access Ask Fabro session's
/// backend. A plain run worker (a read-only session's
/// `agent:run_tools` token) is refused: the archaeology doors are the
/// supervisor registry's data plane. The same actor gate serves the
/// work-comment write door (denkhaus/work#1753): the supervisor's
/// writes carry the principal so the comment body's mandatory
/// provenance block names the actor behind the forge account.
pub(crate) struct RequiredSupervisorActor(pub(crate) fabro_types::Principal);

impl<S: Send + Sync> FromRequestParts<S> for RequiredSupervisorActor {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        let slot = parts
            .extensions
            .get::<AuthContextSlot>()
            .cloned()
            .unwrap_or_else(AuthContextSlot::initial);
        require_supervisor_actor(&slot).map(Self)
    }
}

impl FromRequestParts<Arc<AppState>> for RequireRunScoped {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        let Path(id): Path<String> = Path::from_request_parts(parts, state)
            .await
            .map_err(IntoResponse::into_response)?;
        let run_id = parse_run_id_path(&id)?;
        require_worker_or_user_for_run(&auth_slot_from_parts(parts), &run_id)
            .map_err(IntoResponse::into_response)?;
        Ok(Self(run_id))
    }
}

/// The run-title update actor (fabro-9711/ADR-0030): a user, or the run's
/// own worker — the agent tool session retitling its run through
/// `fabro_run_set_title`.
pub(crate) struct RequiredRunTitleActor(pub(crate) Principal);

impl FromRequestParts<Arc<AppState>> for RequiredRunTitleActor {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        let Path(id): Path<String> = Path::from_request_parts(parts, state)
            .await
            .map_err(IntoResponse::into_response)?;
        let run_id = parse_run_id_path(&id)?;
        let slot = auth_slot_from_parts(parts);
        let Some(principal) = slot.snapshot().principal else {
            return Err(ApiError::unauthorized().into_response());
        };
        require_worker_or_user_for_run(&slot, &run_id).map_err(IntoResponse::into_response)?;
        Ok(Self(principal))
    }
}

impl FromRequestParts<Arc<AppState>> for RequireWorkerRunScoped {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        let Path(id): Path<String> = Path::from_request_parts(parts, state)
            .await
            .map_err(IntoResponse::into_response)?;
        let run_id = parse_run_id_path(&id)?;
        require_worker_for_run(&auth_slot_from_parts(parts), &run_id)
            .map_err(IntoResponse::into_response)?;
        Ok(Self(run_id))
    }
}

impl FromRequestParts<Arc<AppState>> for RequireRunToolsWorker {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        let Path(id): Path<String> = Path::from_request_parts(parts, state)
            .await
            .map_err(IntoResponse::into_response)?;
        let run_id = parse_run_id_path(&id)?;
        let slot = auth_slot_from_parts(parts);
        let context = slot.0.lock().expect("auth context lock poisoned");
        let allowed = matches!(
            (&context.principal, context.worker_scopes.has_agent_run_tools()),
            (Some(Principal::Worker { run_id: token_run }), true) if token_run == &run_id
        );
        drop(context);
        if !allowed {
            return Err(ApiError::forbidden_with_code(
                "Access denied: the operator question door serves the run's own worker token \
                 carrying the run-tools capability."
                    .to_string(),
                "worker_run_tools_scope_required",
            )
            .into_response());
        }
        Ok(Self(run_id))
    }
}

impl FromRequestParts<Arc<AppState>> for RequireRunGrantedReader {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        let Path(id): Path<String> = Path::from_request_parts(parts, state)
            .await
            .map_err(IntoResponse::into_response)?;
        let run_id = parse_run_id_path(&id)?;
        require_granted_reader(state, &auth_slot_from_parts(parts), &run_id)
            .await
            .map_err(IntoResponse::into_response)?;
        Ok(Self(run_id))
    }
}

impl FromRequestParts<Arc<AppState>> for RequireRunGrantedBlob {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        let Path((id, blob_hash)): Path<(String, String)> = Path::from_request_parts(parts, state)
            .await
            .map_err(IntoResponse::into_response)?;
        let run_id = parse_run_id_path(&id)?;
        let blob_hash = parse_blob_hash_path(&blob_hash)?;
        require_granted_reader(state, &auth_slot_from_parts(parts), &run_id)
            .await
            .map_err(IntoResponse::into_response)?;
        Ok(Self(run_id, blob_hash))
    }
}

/// The run-content read doors' actor check with the declared grant
/// (denkhaus/work#2326), the shared guard behind
/// [`RequireRunGrantedReader`] and [`RequireRunGrantedBlob`]: the
/// logged-in user, the run's own worker, and a worker token carrying
/// the supervisor capability (ADR-0046) pass as before. A cross-run
/// worker token carrying the `agent:run_tools` capability — the run
/// channel's stamp on every stage session — passes only when its OWN
/// run declares `run_content_read = true` under `[run.grants]`
/// (ADR-0052): the workflow declares the cross-run content-read
/// capability, this door enforces it, and the response stays under the
/// supervisor read bounds (`CrossRunWorkerRead` bounds every cross-run
/// worker read). Every other cross-run worker keeps the teaching
/// refusal, so the answer tells policy apart from run state.
async fn require_granted_reader(
    state: &Arc<AppState>,
    slot: &AuthContextSlot,
    route_run_id: &RunId,
) -> Result<(), ApiError> {
    // The context lock is a std Mutex: copy the decision inputs out and
    // drop the guard before the grant read awaits.
    let (principal, scopes) = {
        let context = slot.0.lock().expect("auth context lock poisoned");
        (context.principal.clone(), context.worker_scopes)
    };
    match principal {
        Some(Principal::User(_)) => Ok(()),
        Some(Principal::Worker { run_id }) if run_id == *route_run_id => Ok(()),
        Some(Principal::Worker { .. }) if scopes.has_supervisor() => Ok(()),
        // The declared-grant arm (denkhaus/work#2326): a stage session's
        // worker reads another run's content only through its own
        // workflow's declaration.
        Some(Principal::Worker { run_id }) if scopes.has_agent_run_tools() => {
            let grants = grants_for_writer(state, &run_id).await?;
            if grants.run_content_read {
                return Ok(());
            }
            Err(ApiError::forbidden_with_code(
                format!(
                    "Access denied: this worker token is bound to run {run_id} whose workflow \
                     does not declare `run_content_read = true` under `[run.grants]`, so it \
                     cannot read run {route_run_id}'s content."
                ),
                "run_content_read_grant_required",
            ))
        }
        Some(Principal::Worker { run_id }) => Err(ApiError::forbidden_with_code(
            format!(
                "Access denied: this worker token is bound to run {run_id} and lacks the \
                 supervisor capability, so it cannot read run {route_run_id}."
            ),
            "worker_run_scope_mismatch",
        )),
        None | Some(_) => {
            let context = slot.0.lock().expect("auth context lock poisoned");
            Err(auth_rejection(context.auth_status, context.auth_error_code))
        }
    }
}

impl FromRequestParts<Arc<AppState>> for RequireRunSelfReader {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        let Path(id): Path<String> = Path::from_request_parts(parts, state)
            .await
            .map_err(IntoResponse::into_response)?;
        let run_id = parse_run_id_path(&id)?;
        require_run_self_reader(&auth_slot_from_parts(parts), &run_id)
            .map_err(IntoResponse::into_response)?;
        Ok(Self(run_id))
    }
}

// The trait stays qualified: importing it makes every Path extraction
// in this module ambiguous between the required and the optional impl.
#[allow(
    clippy::absolute_paths,
    reason = "importing OptionalFromRequestParts makes Path extraction ambiguous"
)]
impl axum::extract::OptionalFromRequestParts<Arc<AppState>> for CrossRunWorkerRead {
    type Rejection = Infallible;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Option<Self>, Self::Rejection> {
        let Ok(Path(params)) =
            <Path<HashMap<String, String>> as FromRequestParts<Arc<AppState>>>::from_request_parts(
                parts, state,
            )
            .await
        else {
            return Ok(None);
        };
        let Some(route_run_id) = params.get("id").and_then(|id| id.parse::<RunId>().ok()) else {
            return Ok(None);
        };
        let slot = auth_slot_from_parts(parts);
        let context = slot.0.lock().expect("auth context lock poisoned");
        Ok(match &context.principal {
            // Every cross-run WORKER read is bounded (denkhaus/work#2326
            // widened this from the supervisor-only marker): the
            // guards admit only the supervisor capability and a run
            // whose workflow declares `run_content_read`, so both
            // classes pay the same per-response ceiling.
            Some(Principal::Worker { run_id }) if *run_id != route_run_id => Some(Self),
            _ => None,
        })
    }
}

impl FromRequestParts<Arc<AppState>> for RequireWorkerRunSegment {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        let Path((id, segment)): Path<(String, String)> = Path::from_request_parts(parts, state)
            .await
            .map_err(IntoResponse::into_response)?;
        let run_id = parse_run_id_path(&id)?;
        require_worker_for_run(&auth_slot_from_parts(parts), &run_id)
            .map_err(IntoResponse::into_response)?;
        Ok(Self(run_id, segment))
    }
}

impl FromRequestParts<Arc<AppState>> for RequireRunManagementTarget {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        let Path(params): Path<HashMap<String, String>> = Path::from_request_parts(parts, state)
            .await
            .map_err(IntoResponse::into_response)?;
        let Some(id) = params.get("id") else {
            return Err(
                ApiError::new(StatusCode::BAD_REQUEST, "Run ID path parameter missing.")
                    .into_response(),
            );
        };
        let run_id = parse_run_id_path(id)?;
        let actor = require_run_management_target(&auth_slot_from_parts(parts), &run_id)
            .map_err(IntoResponse::into_response)?;
        Ok(Self(run_id, actor))
    }
}

impl FromRequestParts<Arc<AppState>> for RequireRunStageScoped {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        let Path((id, stage_id)): Path<(String, String)> = Path::from_request_parts(parts, state)
            .await
            .map_err(IntoResponse::into_response)?;
        let run_id = parse_run_id_path(&id)?;
        require_worker_or_user_for_run(&auth_slot_from_parts(parts), &run_id)
            .map_err(IntoResponse::into_response)?;
        Ok(Self(run_id, stage_id))
    }
}

impl FromRequestParts<Arc<AppState>> for RequireCommandLog {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        let Path((id, stage_id)): Path<(String, String)> = Path::from_request_parts(parts, state)
            .await
            .map_err(IntoResponse::into_response)?;
        let run_id = parse_run_id_path(&id)?;
        let stage_id = parse_stage_id_path(&stage_id)?;
        require_worker_or_user_for_run(&auth_slot_from_parts(parts), &run_id)
            .map_err(IntoResponse::into_response)?;
        Ok(Self(run_id, stage_id))
    }
}

pub(crate) async fn principal_middleware(
    State(state): State<Arc<AppState>>,
    mut req: Request,
    next: Next,
) -> Response {
    let slot = req
        .extensions()
        .get::<AuthContextSlot>()
        .cloned()
        .unwrap_or_else(|| {
            let slot = AuthContextSlot::initial();
            req.extensions_mut().insert(slot.clone());
            slot
        });

    let context = classify_request(&req, state.as_ref());
    slot.replace(context);
    next.run(req).await
}

fn auth_slot_from_parts(parts: &Parts) -> AuthContextSlot {
    parts
        .extensions
        .get::<AuthContextSlot>()
        .cloned()
        .unwrap_or_else(AuthContextSlot::initial)
}

pub(crate) fn require_user(slot: &AuthContextSlot) -> Result<UserPrincipal, ApiError> {
    let context = slot.0.lock().expect("auth context lock poisoned");
    match &context.principal {
        Some(Principal::User(user)) => Ok(user.clone()),
        None | Some(_) => Err(auth_rejection(context.auth_status, context.auth_error_code)),
    }
}

pub(crate) fn require_authenticated_user(
    slot: &AuthContextSlot,
) -> Result<AuthenticatedUser, ApiError> {
    let context = slot.snapshot();
    match context.principal {
        Some(Principal::User(principal)) => {
            let Some(profile) = context.user_profile else {
                return Err(ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Authenticated user profile missing.",
                ));
            };
            Ok(AuthenticatedUser { principal, profile })
        }
        None | Some(_) => Err(auth_rejection(context.auth_status, context.auth_error_code)),
    }
}

pub(crate) fn require_run_management_actor(slot: &AuthContextSlot) -> Result<Principal, ApiError> {
    let context = slot.0.lock().expect("auth context lock poisoned");
    match &context.principal {
        Some(Principal::User(user)) => Ok(Principal::User(user.clone())),
        Some(Principal::Worker { run_id }) if context.worker_scopes.has_agent_run_tools() => {
            Ok(Principal::Worker { run_id: *run_id })
        }
        Some(Principal::Worker { .. }) => Err(ApiError::forbidden()),
        None | Some(_) => Err(auth_rejection(context.auth_status, context.auth_error_code)),
    }
}

/// The archaeology doors' actor check: users pass, workers need the
/// supervisor capability (see [`RequiredSupervisorActor`]).
pub(crate) fn require_supervisor_actor(slot: &AuthContextSlot) -> Result<Principal, ApiError> {
    let context = slot.0.lock().expect("auth context lock poisoned");
    match &context.principal {
        Some(Principal::User(user)) => Ok(Principal::User(user.clone())),
        Some(Principal::Worker { run_id }) if context.worker_scopes.has_supervisor() => {
            Ok(Principal::Worker { run_id: *run_id })
        }
        Some(Principal::Worker { run_id }) => Err(ApiError::forbidden_with_code(
            format!(
                "Access denied: this worker token is bound to run {run_id} and lacks the \
                 supervisor capability this door requires."
            ),
            "worker_supervisor_scope_required",
        )),
        None | Some(_) => Err(auth_rejection(context.auth_status, context.auth_error_code)),
    }
}

/// The request's worker scopes (empty for every non-worker caller). The
/// work routes read them to tell a runless supervisor token (ADR-0046:
/// its run id names no run) from a run's own worker.
pub(crate) fn request_worker_scopes(slot: &AuthContextSlot) -> WorkerScopeSet {
    let context = slot.0.lock().expect("auth context lock poisoned");
    if matches!(context.principal, Some(Principal::Worker { .. })) {
        context.worker_scopes
    } else {
        WorkerScopeSet::default()
    }
}

fn require_worker_or_user_for_run(
    slot: &AuthContextSlot,
    route_run_id: &RunId,
) -> Result<(), ApiError> {
    let context = slot.0.lock().expect("auth context lock poisoned");
    match &context.principal {
        Some(Principal::User(_)) => Ok(()),
        // A supervisor worker (ADR-0046: a full-access Ask Fabro session's
        // backend) may reach any run — the widened scope is exactly the
        // cross-run read the supervisor mode grants.
        Some(Principal::Worker { run_id })
            if run_id == route_run_id || context.worker_scopes.has_supervisor() =>
        {
            Ok(())
        }
        Some(Principal::Worker { .. }) => Err(ApiError::forbidden()),
        None | Some(_) => Err(auth_rejection(context.auth_status, context.auth_error_code)),
    }
}

fn require_worker_for_run(slot: &AuthContextSlot, route_run_id: &RunId) -> Result<(), ApiError> {
    let context = slot.0.lock().expect("auth context lock poisoned");
    match &context.principal {
        Some(Principal::Worker { run_id }) if run_id == route_run_id => Ok(()),
        Some(Principal::Worker { run_id }) => Err(ApiError::forbidden_with_code(
            format!(
                "Access denied: this worker token is bound to run {run_id} and cannot reach run \
                 {route_run_id}; reading another run needs the supervisor capability."
            ),
            "worker_run_scope_mismatch",
        )),
        Some(Principal::User(_)) => Err(ApiError::forbidden()),
        None | Some(_) => Err(auth_rejection(context.auth_status, context.auth_error_code)),
    }
}

/// The run-diff read doors' actor check (work#1760): a user passes, the
/// run's own worker passes (the run-self read scope — a run may read
/// its own diff inventory), and a worker token carrying the supervisor
/// capability passes for any run (ADR-0046). A cross-run worker without
/// the capability is refused with the reason.
fn require_run_self_reader(slot: &AuthContextSlot, route_run_id: &RunId) -> Result<(), ApiError> {
    let context = slot.0.lock().expect("auth context lock poisoned");
    match &context.principal {
        Some(Principal::User(_)) => Ok(()),
        Some(Principal::Worker { run_id })
            if run_id == route_run_id || context.worker_scopes.has_supervisor() =>
        {
            Ok(())
        }
        Some(Principal::Worker { run_id }) => Err(ApiError::forbidden_with_code(
            format!(
                "Access denied: this worker token is bound to run {run_id} and lacks the \
                 supervisor capability, so it cannot read run {route_run_id}'s diff inventory."
            ),
            "worker_run_scope_mismatch",
        )),
        None | Some(_) => Err(auth_rejection(context.auth_status, context.auth_error_code)),
    }
}

fn require_run_management_target(
    slot: &AuthContextSlot,
    route_run_id: &RunId,
) -> Result<Principal, ApiError> {
    let context = slot.0.lock().expect("auth context lock poisoned");
    match &context.principal {
        Some(Principal::User(user)) => Ok(Principal::User(user.clone())),
        Some(Principal::Worker { run_id })
            if run_id == route_run_id || context.worker_scopes.has_agent_run_tools() =>
        {
            Ok(Principal::Worker { run_id: *run_id })
        }
        Some(Principal::Worker { .. }) => Err(ApiError::forbidden()),
        None | Some(_) => Err(auth_rejection(context.auth_status, context.auth_error_code)),
    }
}

fn classify_request(req: &Request, state: &AppState) -> RequestAuthContext {
    let AuthMode::Enabled(config) = req
        .extensions()
        .get::<AuthMode>()
        .expect("AuthMode extension must be added to the router");

    let token = match jwt_auth::bearer_token_from_headers(req.headers()) {
        None => return RequestAuthContext::initial(),
        Some(Err(_)) => {
            return RequestAuthContext::rejected(
                AuthStatus::Invalid,
                Some(AuthErrorCode::Unauthorized),
            );
        }
        Some(Ok(token)) => token,
    };

    if token.starts_with(REFRESH_TOKEN_PREFIX) {
        return RequestAuthContext::rejected(
            AuthStatus::Invalid,
            Some(AuthErrorCode::Unauthorized),
        );
    }
    if !jwt_auth::looks_like_jwt(token) {
        return RequestAuthContext::rejected(
            AuthStatus::Invalid,
            Some(AuthErrorCode::AccessTokenInvalid),
        );
    }

    let Ok(header) = decode_header(token) else {
        return RequestAuthContext::rejected(
            AuthStatus::Invalid,
            Some(AuthErrorCode::AccessTokenInvalid),
        );
    };

    if header.kid.as_deref() == Some(WORKER_TOKEN_KID) {
        return match worker_token::decode_worker_token(token, state.worker_token_keys()) {
            Ok(decoded) => RequestAuthContext::authenticated_worker(
                decoded.run_id,
                decoded.scopes,
                decoded.session_id,
            ),
            Err(JwtError::AccessTokenExpired) => RequestAuthContext::rejected(
                AuthStatus::Expired,
                Some(AuthErrorCode::AccessTokenExpired),
            ),
            Err(JwtError::AccessTokenInvalid) => RequestAuthContext::rejected(
                AuthStatus::Invalid,
                Some(AuthErrorCode::AccessTokenInvalid),
            ),
        };
    }

    classify_user_token(token, config)
}

fn classify_user_token(token: &str, config: &ConfiguredAuth) -> RequestAuthContext {
    let auth = match jwt_auth::authenticate_jwt_bearer(token, config) {
        Ok(auth) => auth,
        Err(err) if err.code() == Some(AuthErrorCode::AccessTokenExpired.as_str()) => {
            return RequestAuthContext::rejected(
                AuthStatus::Expired,
                Some(AuthErrorCode::AccessTokenExpired),
            );
        }
        Err(err) if err.code() == Some(AuthErrorCode::AccessTokenInvalid.as_str()) => {
            return RequestAuthContext::rejected(
                AuthStatus::Invalid,
                Some(AuthErrorCode::AccessTokenInvalid),
            );
        }
        Err(_) => {
            return RequestAuthContext::rejected(
                AuthStatus::Invalid,
                Some(AuthErrorCode::Unauthorized),
            );
        }
    };
    let profile = UserProfile {
        name:       auth.name,
        email:      auth.email,
        avatar_url: auth.avatar_url,
        user_url:   auth.user_url,
    };
    RequestAuthContext::authenticated_user(auth.identity, auth.login, auth.auth_method, profile)
}

fn auth_rejection(status: AuthStatus, code: Option<AuthErrorCode>) -> ApiError {
    match (status, code) {
        (AuthStatus::Expired | AuthStatus::Invalid, Some(code)) => {
            ApiError::unauthorized_with_code("Authentication required.", code.as_str())
        }
        _ => ApiError::unauthorized(),
    }
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Request, header};
    use chrono::Duration;
    use fabro_static::EnvVars;
    use fabro_types::settings::ServerAuthMethod;
    use fabro_types::{AuthMethod, IdpIdentity, RunId};
    use jsonwebtoken::EncodingKey;
    use uuid::Uuid;

    use super::*;
    use crate::auth::{self, AuthErrorCode};
    use crate::worker_token::{
        WORKER_RUN_TOOLS_SCOPE, WORKER_TOKEN_ISSUER, WORKER_TOKEN_SCOPE, WorkerScopeSet,
        WorkerTokenClaims, worker_token_header,
    };

    const TEST_JWT_ISSUER: &str = "https://fabro.example";

    fn auth_mode_for_state(state: &AppState) -> AuthMode {
        let secret = state
            .server_secret(EnvVars::SESSION_SECRET)
            .expect("test state should have session secret");
        AuthMode::Enabled(ConfiguredAuth {
            methods:    vec![ServerAuthMethod::Github],
            dev_token:  None,
            jwt_key:    Some(auth::derive_jwt_key(secret.as_bytes()).unwrap()),
            jwt_issuer: Some(TEST_JWT_ISSUER.to_string()),
        })
    }

    fn request_with_bearer(token: Option<&str>, auth_mode: AuthMode) -> Request<Body> {
        let mut builder = Request::builder().uri("/api/v1/auth/me");
        if let Some(token) = token {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let mut request = builder.body(Body::empty()).unwrap();
        request.extensions_mut().insert(auth_mode);
        request
    }

    fn user_subject() -> auth::JwtSubject {
        auth::JwtSubject {
            identity:    IdpIdentity::new("https://github.com", "12345").unwrap(),
            login:       "octocat".to_string(),
            name:        "The Octocat".to_string(),
            email:       "octocat@example.com".to_string(),
            avatar_url:  "https://example.com/octocat.png".to_string(),
            user_url:    "https://github.com/octocat".to_string(),
            auth_method: AuthMethod::Github,
        }
    }

    fn issue_user_token(state: &AppState, ttl: Duration) -> String {
        let secret = state
            .server_secret(EnvVars::SESSION_SECRET)
            .expect("test state should have session secret");
        let key = auth::derive_jwt_key(secret.as_bytes()).unwrap();
        auth::issue(&key, TEST_JWT_ISSUER, &user_subject(), ttl)
    }

    fn issue_user_token_with_other_secret() -> String {
        let key = auth::derive_jwt_key(b"other-principal-middleware-secret-0001").unwrap();
        auth::issue(
            &key,
            TEST_JWT_ISSUER,
            &user_subject(),
            Duration::minutes(10),
        )
    }

    fn issue_worker_claims(state: &AppState, run_id: RunId, exp: u64, scope: &str) -> String {
        let secret = state
            .server_secret(EnvVars::SESSION_SECRET)
            .expect("test state should have session secret");
        issue_worker_claims_with_secret(secret.as_bytes(), run_id, exp, scope)
    }

    fn issue_worker_claims_with_secret(
        secret: &[u8],
        run_id: RunId,
        exp: u64,
        scope: &str,
    ) -> String {
        let worker_key = auth::derive_worker_jwt_key(secret).unwrap();
        let claims = WorkerTokenClaims {
            iss: WORKER_TOKEN_ISSUER.to_string(),
            iat: 1,
            exp,
            run_id: run_id.to_string(),
            scope: scope.to_string(),
            jti: Uuid::new_v4().simple().to_string(),
            session_id: None,
        };
        jsonwebtoken::encode(
            &worker_token_header(),
            &claims,
            &EncodingKey::from_secret(&worker_key),
        )
        .unwrap()
    }

    fn classify_token(token: Option<&str>) -> RequestAuthContext {
        let state = crate::test_support::test_app_state();
        let request = request_with_bearer(token, auth_mode_for_state(state.as_ref()));
        classify_request(&request, state.as_ref())
    }

    #[test]
    fn classifies_valid_user_jwt_as_user_principal() {
        let state = crate::test_support::test_app_state();
        let token = issue_user_token(state.as_ref(), Duration::minutes(10));
        let request = request_with_bearer(Some(&token), auth_mode_for_state(state.as_ref()));

        let context = classify_request(&request, state.as_ref());

        assert_eq!(context.auth_status, AuthStatus::Authenticated);
        assert!(matches!(context.principal, Some(Principal::User(_))));
        assert!(context.user_profile.is_some());
    }

    #[test]
    fn classifies_expired_user_jwt_as_expired() {
        let state = crate::test_support::test_app_state();
        let token = issue_user_token(state.as_ref(), Duration::seconds(-60));
        let request = request_with_bearer(Some(&token), auth_mode_for_state(state.as_ref()));

        let context = classify_request(&request, state.as_ref());

        assert_eq!(context.auth_status, AuthStatus::Expired);
        assert_eq!(
            context.auth_error_code,
            Some(AuthErrorCode::AccessTokenExpired)
        );
    }

    #[test]
    fn classifies_invalid_user_jwt_signature_as_invalid() {
        let context = classify_token(Some(&issue_user_token_with_other_secret()));

        assert_eq!(context.auth_status, AuthStatus::Invalid);
        assert_eq!(
            context.auth_error_code,
            Some(AuthErrorCode::AccessTokenInvalid)
        );
    }

    #[test]
    fn routes_worker_kid_to_worker_verifier() {
        let state = crate::test_support::test_app_state();
        let run_id = RunId::new();
        let token = crate::worker_token::issue_worker_token_with_scopes(
            state.worker_token_keys(),
            &run_id,
            crate::worker_token::WorkerScopeSet::run_worker(),
        )
        .unwrap();
        let request = request_with_bearer(Some(&token), auth_mode_for_state(state.as_ref()));

        let context = classify_request(&request, state.as_ref());

        assert_eq!(context.auth_status, AuthStatus::Authenticated);
        assert_eq!(context.principal, Some(Principal::Worker { run_id }));
        assert!(!context.worker_scopes.has_agent_run_tools());
        assert_eq!(
            context.worker_session_id, None,
            "a sessionless launch token carries no session claim"
        );
    }

    /// work#1699: the mint-time session claim rides the worker token into
    /// the request's auth context, so a door handler can key its
    /// door-call audit event to the session the token was minted for.
    #[test]
    fn classifies_worker_session_claim() {
        let state = crate::test_support::test_app_state();
        let run_id = RunId::new();
        let session_id = fabro_types::SessionId::new();
        let token = crate::worker_token::issue_worker_token_for_session(
            state.worker_token_keys(),
            &run_id,
            crate::worker_token::WorkerScopeSet::run_worker_supervisor(),
            session_id,
        )
        .unwrap();
        let request = request_with_bearer(Some(&token), auth_mode_for_state(state.as_ref()));

        let context = classify_request(&request, state.as_ref());

        assert_eq!(context.principal, Some(Principal::Worker { run_id }));
        assert_eq!(context.worker_session_id, Some(session_id));
    }

    #[test]
    fn classifies_run_tools_worker_scope() {
        let state = crate::test_support::test_app_state();
        let run_id = RunId::new();
        let token = issue_worker_claims(
            state.as_ref(),
            run_id,
            u64::MAX / 2,
            &format!("{WORKER_TOKEN_SCOPE} {WORKER_RUN_TOOLS_SCOPE}"),
        );
        let request = request_with_bearer(Some(&token), auth_mode_for_state(state.as_ref()));

        let context = classify_request(&request, state.as_ref());

        assert_eq!(context.auth_status, AuthStatus::Authenticated);
        assert_eq!(context.principal, Some(Principal::Worker { run_id }));
        assert!(context.worker_scopes.has_agent_run_tools());
    }

    #[test]
    fn classifies_expired_worker_jwt_as_expired_not_invalid() {
        let state = crate::test_support::test_app_state();
        let token = issue_worker_claims(state.as_ref(), RunId::new(), 2, WORKER_TOKEN_SCOPE);
        let request = request_with_bearer(Some(&token), auth_mode_for_state(state.as_ref()));

        let context = classify_request(&request, state.as_ref());

        assert_eq!(context.auth_status, AuthStatus::Expired);
        assert_eq!(
            context.auth_error_code,
            Some(AuthErrorCode::AccessTokenExpired)
        );
    }

    #[test]
    fn classifies_invalid_worker_jwt_signature_as_invalid() {
        let state = crate::test_support::test_app_state();
        let token = issue_worker_claims_with_secret(
            b"other-principal-middleware-secret-0001",
            RunId::new(),
            u64::MAX / 2,
            WORKER_TOKEN_SCOPE,
        );
        let request = request_with_bearer(Some(&token), auth_mode_for_state(state.as_ref()));

        let context = classify_request(&request, state.as_ref());

        assert_eq!(context.auth_status, AuthStatus::Invalid);
        assert_eq!(
            context.auth_error_code,
            Some(AuthErrorCode::AccessTokenInvalid)
        );
    }

    #[test]
    fn classifies_wrong_scope_worker_jwt_as_invalid() {
        let state = crate::test_support::test_app_state();
        let token = issue_worker_claims(state.as_ref(), RunId::new(), u64::MAX / 2, "wrong:scope");
        let request = request_with_bearer(Some(&token), auth_mode_for_state(state.as_ref()));

        let context = classify_request(&request, state.as_ref());

        assert_eq!(context.auth_status, AuthStatus::Invalid);
        assert_eq!(
            context.auth_error_code,
            Some(AuthErrorCode::AccessTokenInvalid)
        );
    }

    #[test]
    fn classifies_refresh_token_at_protected_endpoint_as_unauthorized() {
        let context = classify_token(Some("fabro_refresh_secret"));

        assert_eq!(context.auth_status, AuthStatus::Invalid);
        assert_eq!(context.auth_error_code, Some(AuthErrorCode::Unauthorized));
    }

    #[test]
    fn classifies_malformed_bearer_as_invalid_access_token() {
        let context = classify_token(Some("not-a-jwt"));

        assert_eq!(context.auth_status, AuthStatus::Invalid);
        assert_eq!(
            context.auth_error_code,
            Some(AuthErrorCode::AccessTokenInvalid)
        );
    }

    #[test]
    fn classifies_missing_bearer_as_missing() {
        let context = classify_token(None);

        assert_eq!(context.auth_status, AuthStatus::Missing);
        assert_eq!(context.auth_error_code, None);
        assert_eq!(context.principal, None);
    }

    #[test]
    fn run_scoped_guard_preserves_expired_auth_error_code() {
        let context = RequestAuthContext::rejected(
            AuthStatus::Expired,
            Some(AuthErrorCode::AccessTokenExpired),
        );

        let slot = AuthContextSlot::initial();
        slot.replace(context);
        let err = require_worker_or_user_for_run(&slot, &RunId::new()).unwrap_err();

        assert_eq!(err.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(err.code(), Some("access_token_expired"));
    }

    #[test]
    fn run_scoped_guard_preserves_invalid_auth_error_code() {
        let context = RequestAuthContext::rejected(
            AuthStatus::Invalid,
            Some(AuthErrorCode::AccessTokenInvalid),
        );

        let slot = AuthContextSlot::initial();
        slot.replace(context);
        let err = require_worker_or_user_for_run(&slot, &RunId::new()).unwrap_err();

        assert_eq!(err.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(err.code(), Some("access_token_invalid"));
    }

    fn test_user_principal() -> Principal {
        Principal::user(
            IdpIdentity::new("https://github.com", "12345").unwrap(),
            "octocat".to_string(),
            AuthMethod::Github,
        )
    }

    #[test]
    fn run_management_actor_accepts_users_and_run_tools_workers() {
        let user_slot = AuthContextSlot::initial();
        let user = test_user_principal();
        user_slot.replace(RequestAuthContext::authenticated(user.clone(), None));
        assert_eq!(require_run_management_actor(&user_slot).unwrap(), user);

        let run_id = RunId::new();
        let worker_slot = AuthContextSlot::initial();
        worker_slot.replace(RequestAuthContext::authenticated_worker(
            run_id,
            WorkerScopeSet::run_worker_with_agent_run_tools(),
            None,
        ));

        assert_eq!(
            require_run_management_actor(&worker_slot).unwrap(),
            Principal::Worker { run_id },
        );
    }

    #[test]
    fn run_management_actor_rejects_base_worker_scope() {
        let run_id = RunId::new();
        let slot = AuthContextSlot::initial();
        slot.replace(RequestAuthContext::authenticated_worker(
            run_id,
            WorkerScopeSet::run_worker(),
            None,
        ));

        let err = require_run_management_actor(&slot).unwrap_err();

        assert_eq!(err.status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn run_management_target_accepts_users() {
        let slot = AuthContextSlot::initial();
        let user = test_user_principal();
        slot.replace(RequestAuthContext::authenticated(user.clone(), None));

        assert_eq!(
            require_run_management_target(&slot, &RunId::new()).unwrap(),
            user,
        );
    }

    #[test]
    fn run_management_target_accepts_same_run_base_worker() {
        let run_id = RunId::new();
        let slot = AuthContextSlot::initial();
        slot.replace(RequestAuthContext::authenticated_worker(
            run_id,
            WorkerScopeSet::run_worker(),
            None,
        ));

        assert_eq!(
            require_run_management_target(&slot, &run_id).unwrap(),
            Principal::Worker { run_id },
        );
    }

    #[test]
    fn run_management_target_accepts_cross_run_with_run_tools_scope() {
        let token_run_id = RunId::new();
        let route_run_id = RunId::new();
        let slot = AuthContextSlot::initial();
        slot.replace(RequestAuthContext::authenticated_worker(
            token_run_id,
            WorkerScopeSet::run_worker_with_agent_run_tools(),
            None,
        ));

        assert_eq!(
            require_run_management_target(&slot, &route_run_id).unwrap(),
            Principal::Worker {
                run_id: token_run_id,
            },
        );
    }

    #[test]
    fn run_management_target_rejects_cross_run_base_worker() {
        let token_run_id = RunId::new();
        let route_run_id = RunId::new();
        let slot = AuthContextSlot::initial();
        slot.replace(RequestAuthContext::authenticated_worker(
            token_run_id,
            WorkerScopeSet::run_worker(),
            None,
        ));

        let err = require_run_management_target(&slot, &route_run_id).unwrap_err();

        assert_eq!(err.status(), StatusCode::FORBIDDEN);
    }
}
