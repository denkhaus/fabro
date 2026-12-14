use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use axum::body::Body;
use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderValue, header};
use chrono::Utc;
use fabro_redact::SecretRedactor;
use fabro_types::session_event::{SessionEventBody, SessionToolDoor, SessionToolDoorCallProps};
use fabro_types::{RunSandboxInstance, SandboxProviderKind};
use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use futures_util::stream::{StreamExt as _, unfold};
use pebble_coding_agent::sandbox_driver::{display_for_log, resolve_path};
use sandbox_driver::{
    ExecSpec, FileKind, Filesystem, ListeningPort, PtyOptions, PtySize, Sandbox, Services as _,
};
use tokio::sync::OwnedMutexGuard;
use tokio_util::io::ReaderStream;

use super::super::ask_fabro_runtime::append_run_session_event;
use super::super::{
    ApiError, AppState, Bytes, HeaderMap, IntoResponse, Json, NamedTempFile, Path,
    PreviewUrlRequest, PreviewUrlResponse, Query, RequiredUser, Response, Router, RunId,
    SandboxDetails, SandboxFileEntry, SandboxFileListResponse, SandboxService,
    SandboxServiceListResponse, SandboxToolFileResponse, SshAccessRequest, SshAccessResponse,
    State, StatusCode, VncPreviewResponse, fs, get, octet_stream_response, parse_run_id_path, post,
    reject_if_archived,
};
use crate::principal_middleware::{RequireRunSelfReader, WorkerMintedSession};
use crate::run_files_fallback;
use crate::run_files_security::{SUPERVISOR_READ_MAX_BYTES, is_sensitive};
use crate::sandbox_access::{self, ProviderAccess};

/// The deepest directory walk a supervisor tool listing may ask for —
/// the tool clamps to the same bound client-side
/// (`fabro_tool::RUN_FILES_MAX_DEPTH`).
const TOOL_LIST_MAX_DEPTH: usize = 4;

const MAX_TERMINAL_CONTROL_BYTES: usize = 4096;
const DEFAULT_VNC_NO_VNC_PORT: u16 = 6080;
const DEFAULT_VNC_TTL_SECS: i32 = 3600;
/// Header a Daytona unsigned preview needs; surfaced as the response token.
const PREVIEW_TOKEN_HEADER: &str = "x-daytona-preview-token";
const LIST_SANDBOX_SERVICES_FAILURE_LABEL: &str = "sandbox service discovery";
// Daytona's signed preview points at the noVNC service root, which serves a
// directory listing. Force the iframe to the actual viewer page with
// autoconnect+scale so the user lands on the desktop, not a file index.
const VNC_VIEWER_PATH: &str = "/vnc.html";
const VNC_VIEWER_AUTOCONNECT: (&str, &str) = ("autoconnect", "true");
const VNC_VIEWER_RESIZE: (&str, &str) = ("resize", "scale");

/// The provider-side steps behind a VNC preview, so the response shaping can
/// be tested without a sandbox.
trait VncSandbox {
    /// Starts the desktop and returns the signed viewer URL the provider
    /// hands out for it.
    fn vnc_viewer_url(&self) -> BoxFuture<'_, anyhow::Result<String>>;
}

impl VncSandbox for Arc<dyn Sandbox> {
    fn vnc_viewer_url(&self) -> BoxFuture<'_, anyhow::Result<String>> {
        async move {
            let vnc = self.vnc().ok_or_else(|| {
                anyhow::anyhow!("Sandbox provider does not support VNC previews.")
            })?;
            vnc.vnc_connection()
                .await
                .map(|connection| connection.url)
                .context("Failed to open a VNC preview")
        }
        .boxed()
    }
}

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/runs/{id}/preview", post(generate_preview_url))
        .route("/runs/{id}/ssh", post(create_ssh_access))
        .route("/runs/{id}/terminal", get(run_terminal))
        .route("/runs/{id}/sandbox", get(retrieve_run_sandbox))
        .route("/runs/{id}/sandbox/vnc", post(create_sandbox_vnc_preview))
        .route("/runs/{id}/sandbox/services", get(list_sandbox_services))
        .route("/runs/{id}/sandbox/files", get(list_sandbox_files))
        .route(
            "/runs/{id}/sandbox/tool-files",
            get(list_sandbox_tool_files),
        )
        .route("/runs/{id}/sandbox/tool-file", get(get_sandbox_tool_file))
        .route("/runs/{id}/sandbox/archive", get(get_sandbox_archive))
        .route(
            "/runs/{id}/sandbox/file",
            get(get_sandbox_file).put(put_sandbox_file),
        )
}

async fn retrieve_run_sandbox(
    _auth: RequiredUser,
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    let id = match parse_run_id_path(&id) {
        Ok(id) => id,
        Err(response) => return response,
    };
    let record = match load_run_sandbox_instance(&state, &id).await {
        Ok(record) => record,
        Err(response) => return response,
    };
    let access = match load_provider_access(&state).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    // The record and the status the driver reports for it, in whatever
    // state the sandbox is: a stopped sandbox is described, not started.
    let details = async {
        let sandbox = sandbox_access::attach_run_sandbox(&access, &record, id).await?;
        let status = sandbox.describe().await.with_context(|| {
            format!(
                "Failed to describe {} sandbox '{}'",
                record.provider, record.runtime.id
            )
        })?;
        anyhow::Ok(SandboxDetails {
            sandbox: record.clone(),
            status,
        })
    }
    .await;
    match details {
        Ok(details) => Json::<SandboxDetails>(details).into_response(),
        Err(err) => ApiError::new(StatusCode::CONFLICT, format!("{err:#}")).into_response(),
    }
}

#[derive(serde::Deserialize)]
struct SandboxFilesParams {
    path:  String,
    #[serde(default)]
    depth: Option<usize>,
}

#[derive(serde::Deserialize)]
struct SandboxFileParams {
    path: String,
}

/// The supervisor tool-listing door's query (work#1680): the path is
/// OPTIONAL — the empty listing root is the run's working directory.
#[derive(serde::Deserialize)]
struct SandboxToolFilesParams {
    #[serde(default)]
    path:  Option<String>,
    #[serde(default)]
    depth: Option<usize>,
}

#[derive(Debug, PartialEq, Eq)]
enum TerminalClientMessage {
    Resize(PtySize),
    Close,
}

#[derive(serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum TerminalClientControl {
    Resize { cols: u16, rows: u16 },
    Close,
}

fn parse_terminal_control_message(text: &str) -> Result<TerminalClientMessage, &'static str> {
    if text.len() > MAX_TERMINAL_CONTROL_BYTES {
        return Err("Terminal control message is too large.");
    }
    match serde_json::from_str::<TerminalClientControl>(text) {
        Ok(TerminalClientControl::Resize { cols, rows }) if cols > 0 && rows > 0 => {
            Ok(TerminalClientMessage::Resize(PtySize { cols, rows }))
        }
        Ok(TerminalClientControl::Resize { .. }) => {
            Err("Terminal resize dimensions must be greater than zero.")
        }
        Ok(TerminalClientControl::Close) => Ok(TerminalClientMessage::Close),
        Err(_) => Err("Invalid terminal control message."),
    }
}

fn terminal_server_text(message_type: &str, message: Option<&str>) -> WsMessage {
    let payload = match message {
        Some(message) => serde_json::json!({ "type": message_type, "message": message }),
        None => serde_json::json!({ "type": message_type }),
    };
    WsMessage::Text(payload.to_string().into())
}

#[expect(
    clippy::disallowed_types,
    reason = "The Origin header URL is parsed only for same-origin validation and is never logged."
)]
fn origin_allowed(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get("origin").and_then(|value| value.to_str().ok()) else {
        return true;
    };
    let Some(host) = headers.get("host").and_then(|value| value.to_str().ok()) else {
        return false;
    };
    let Ok(origin_url) = url::Url::parse(origin) else {
        return false;
    };
    // Parse the Host header through the origin's scheme so default-port
    // normalization is symmetric: browsers omit the port from Host for default
    // scheme ports (e.g. `Host: example.com` on HTTPS) but always include
    // scheme+host in Origin.
    let Ok(host_url) = url::Url::parse(&format!("{}://{host}", origin_url.scheme())) else {
        return false;
    };
    origin_url.host_str() == host_url.host_str()
        && origin_url.port_or_known_default() == host_url.port_or_known_default()
}

async fn run_terminal(
    _auth: RequiredUser,
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let id = match parse_run_id_path(&id) {
        Ok(id) => id,
        Err(response) => return response,
    };
    if !origin_allowed(&headers) {
        return ApiError::new(StatusCode::FORBIDDEN, "WebSocket origin is not allowed.")
            .into_response();
    }
    ws.on_upgrade(move |socket| terminal_websocket(socket, state, id))
}

async fn terminal_websocket(mut socket: WebSocket, state: Arc<AppState>, id: RunId) {
    let record = match load_run_sandbox_instance(&state, &id).await {
        Ok(record) => record,
        Err(response) => {
            let message = terminal_error_from_status(response.status());
            let _ = socket
                .send(terminal_server_text("error", Some(&message)))
                .await;
            return;
        }
    };
    let access = match load_provider_access(&state).await {
        Ok(value) => value,
        Err(response) => {
            let _ = socket
                .send(terminal_server_text(
                    "error",
                    Some("Secret store unavailable."),
                ))
                .await;
            tracing::error!(status = %response.status(), "Loading Daytona API key failed");
            return;
        }
    };
    // An interactive shell in the run's working directory over the
    // driver's Pty facet, on the sandbox brought back to running. The
    // session is the driver's own; it is closed below.
    let session = async {
        let sandbox = sandbox_access::attach_running_run_sandbox(&access, &record, id).await?;
        let pty = sandbox
            .pty()
            .ok_or_else(|| anyhow::anyhow!("Sandbox provider does not support terminals."))?;
        let mut options = PtyOptions::default();
        options.size = PtySize::default();
        options.working_dir = Some(record.runtime.working_directory.clone());
        pty.open(&options)
            .await
            .context("Failed to open sandbox terminal")
    }
    .await;
    let session = match session {
        Ok(session) => session,
        Err(err) => {
            let _ = socket
                .send(terminal_server_text("error", Some(&format!("{err:#}"))))
                .await;
            return;
        }
    };

    if socket
        .send(terminal_server_text("ready", None))
        .await
        .is_err()
    {
        let _ = session.close().await;
        return;
    }

    loop {
        tokio::select! {
            message = socket.recv() => {
                let Some(message) = message else {
                    break;
                };
                match message {
                    Ok(WsMessage::Binary(bytes)) => {
                        if let Err(err) = session.write_input(&bytes).await {
                            let _ = socket
                                .send(terminal_server_text("error", Some(&display_for_log(&err, &SecretRedactor))))
                                .await;
                            break;
                        }
                    }
                    Ok(WsMessage::Text(text)) => {
                        match parse_terminal_control_message(text.as_str()) {
                            Ok(TerminalClientMessage::Resize(size)) => {
                                if let Err(err) = session.resize(size).await {
                                    let _ = socket
                                        .send(terminal_server_text("error", Some(&display_for_log(&err, &SecretRedactor))))
                                        .await;
                                    break;
                                }
                            }
                            Ok(TerminalClientMessage::Close) => {
                                let _ = socket.send(terminal_server_text("closed", None)).await;
                                break;
                            }
                            Err(message) => {
                                let _ = socket.send(terminal_server_text("error", Some(message))).await;
                            }
                        }
                    }
                    Ok(WsMessage::Close(_)) => break,
                    Ok(WsMessage::Ping(_) | WsMessage::Pong(_)) => {}
                    Err(err) => {
                        tracing::debug!(error = ?err, run_id = %id, "run terminal websocket closed with error");
                        break;
                    }
                }
            }
            output = session.read_output() => {
                match output {
                    Ok(Some(bytes)) => {
                        if socket.send(WsMessage::Binary(bytes.into())).await.is_err() {
                            break;
                        }
                    }
                    Ok(None) => {
                        let _ = socket.send(terminal_server_text("closed", None)).await;
                        break;
                    }
                    Err(err) => {
                        let _ = socket
                            .send(terminal_server_text("error", Some(&display_for_log(&err, &SecretRedactor))))
                            .await;
                        break;
                    }
                }
            }
        }
    }
    if let Err(err) = session.close().await {
        tracing::warn!(error = ?display_for_log(&err, &SecretRedactor), run_id = %id, "failed to close run terminal session");
    }
}

fn terminal_error_from_status(status: StatusCode) -> String {
    status
        .canonical_reason()
        .unwrap_or("Terminal unavailable")
        .to_string()
}

async fn generate_preview_url(
    _auth: RequiredUser,
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(request): Json<PreviewUrlRequest>,
) -> Response {
    let id = match parse_run_id_path(&id) {
        Ok(id) => id,
        Err(response) => return response,
    };
    let Ok(port) = u16::try_from(request.port) else {
        return ApiError::bad_request("Port must fit in a u16.").into_response();
    };
    if i32::try_from(request.expires_in_secs.get()).is_err() {
        return ApiError::bad_request("Preview expiry exceeds supported range.").into_response();
    }

    let record = match load_run_sandbox_instance(&state, &id).await {
        Ok(record) => record,
        Err(response) => return response,
    };
    let sandbox = match reconnect_run_sandbox_instance(&state, &id, &record).await {
        Ok(sandbox) => sandbox,
        Err(response) => return response,
    };
    let Some(previews) = sandbox.preview_urls() else {
        return ApiError::new(
            StatusCode::CONFLICT,
            "Sandbox provider does not support preview URLs.",
        )
        .into_response();
    };

    let response = if request.signed {
        match previews
            .signed_preview_url(port, Duration::from_secs(request.expires_in_secs.get()))
            .await
        {
            Ok(preview) => PreviewUrlResponse {
                token: None,
                url:   preview.url,
            },
            Err(err) => {
                return ApiError::new(StatusCode::CONFLICT, err.to_string()).into_response();
            }
        }
    } else {
        match previews.preview_url(port).await {
            Ok(preview) => PreviewUrlResponse {
                token: preview.headers.get(PREVIEW_TOKEN_HEADER).cloned(),
                url:   preview.url,
            },
            Err(err) => {
                return ApiError::new(StatusCode::CONFLICT, err.to_string()).into_response();
            }
        }
    };

    (StatusCode::CREATED, Json(response)).into_response()
}

async fn create_ssh_access(
    _auth: RequiredUser,
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(request): Json<SshAccessRequest>,
) -> Response {
    let id = match parse_run_id_path(&id) {
        Ok(id) => id,
        Err(response) => return response,
    };
    let record = match load_run_sandbox_instance(&state, &id).await {
        Ok(record) => record,
        Err(response) => return response,
    };

    if record.provider == SandboxProviderKind::LOCAL {
        return ApiError::new(
            StatusCode::CONFLICT,
            "Sandbox provider does not support access commands.",
        )
        .into_response();
    }
    let sandbox = match reconnect_run_sandbox_instance(&state, &id, &record).await {
        Ok(sandbox) => sandbox,
        Err(response) => return response,
    };
    // Providers with a leased SSH gateway honor the requested lifetime;
    // providers with a fixed local command return it as is.
    let result = match (sandbox.ssh(), sandbox.shell_command()) {
        (Some(ssh), _) => ssh
            .ssh_access(Some(Duration::from_secs_f64(request.ttl_minutes * 60.0)))
            .await
            .map(|access| Some(access.command))
            .context("Failed to create SSH access"),
        (None, Some(shell)) => shell
            .shell_command()
            .await
            .map(Some)
            .context("Failed to build sandbox shell command"),
        (None, None) => Ok(None),
    };
    match result {
        Ok(Some(command)) => {
            (StatusCode::CREATED, Json(SshAccessResponse { command })).into_response()
        }
        Ok(None) => ApiError::new(
            StatusCode::CONFLICT,
            "Sandbox provider does not support access commands.",
        )
        .into_response(),
        Err(err) => ApiError::new(StatusCode::CONFLICT, format!("{err:#}")).into_response(),
    }
}

async fn create_sandbox_vnc_preview(
    _auth: RequiredUser,
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    let id = match parse_run_id_path(&id) {
        Ok(id) => id,
        Err(response) => return response,
    };
    let record = match load_run_sandbox_instance(&state, &id).await {
        Ok(record) => record,
        Err(response) => return response,
    };
    if record.provider != SandboxProviderKind::DAYTONA {
        return ApiError::new(
            StatusCode::NOT_IMPLEMENTED,
            "Sandbox provider does not support VNC previews.",
        )
        .into_response();
    }
    let sandbox = match reconnect_run_sandbox_instance(&state, &id, &record).await {
        Ok(sandbox) => sandbox,
        Err(response) => return response,
    };
    match build_vnc_preview_response(&record.provider, &sandbox).await {
        Ok(response) => (StatusCode::CREATED, Json(response)).into_response(),
        Err(response) => response,
    }
}

async fn build_vnc_preview_response(
    provider: &SandboxProviderKind,
    sandbox: &impl VncSandbox,
) -> Result<VncPreviewResponse, Response> {
    let url = sandbox
        .vnc_viewer_url()
        .await
        .map_err(|err| ApiError::new(StatusCode::CONFLICT, format!("{err:#}")).into_response())?;
    let url = vnc_viewer_url(&url)
        .map_err(|err| ApiError::new(StatusCode::CONFLICT, format!("{err:#}")).into_response())?;
    Ok(VncPreviewResponse {
        expires_in_secs: NonZeroU64::new(
            u64::try_from(DEFAULT_VNC_TTL_SECS).expect("default VNC TTL should fit in u64"),
        )
        .expect("default VNC TTL should be nonzero"),
        port: NonZeroU64::new(u64::from(DEFAULT_VNC_NO_VNC_PORT))
            .expect("default VNC port should be nonzero"),
        provider: provider.to_string(),
        url,
    })
}

/// Pins the viewer URL to the noVNC page with autoconnect and scaling. The
/// provider already points at the viewer; this makes the query idempotent
/// so a URL that already carries the viewer parameters is not duplicated.
fn vnc_viewer_url(signed_url: &str) -> anyhow::Result<String> {
    // Internal URL manipulation, not logging — `DisplaySafeUrl` is for
    // logging/error boundaries. The signed URL may carry a credential, so
    // the parse-failure message intentionally omits it.
    #[expect(
        clippy::disallowed_types,
        reason = "internal url manipulation; redaction handled by omitting the URL from error messages"
    )]
    let mut url = url::Url::parse(signed_url).context("Failed to parse signed VNC URL")?;
    let preserved: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(key, _)| key != VNC_VIEWER_AUTOCONNECT.0 && key != VNC_VIEWER_RESIZE.0)
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    url.set_path(VNC_VIEWER_PATH);
    url.set_query(None);
    {
        let mut pairs = url.query_pairs_mut();
        for (key, value) in &preserved {
            pairs.append_pair(key, value);
        }
        pairs
            .append_pair(VNC_VIEWER_AUTOCONNECT.0, VNC_VIEWER_AUTOCONNECT.1)
            .append_pair(VNC_VIEWER_RESIZE.0, VNC_VIEWER_RESIZE.1);
    }
    Ok(url.into())
}

async fn list_sandbox_files(
    _auth: RequiredUser,
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(params): Query<SandboxFilesParams>,
) -> Response {
    let id = match parse_run_id_path(&id) {
        Ok(id) => id,
        Err(response) => return response,
    };
    let projection = match state.load_run_projection(&id).await {
        Ok(projection) => projection,
        Err(err) => return err.into_response(),
    };
    let (record, sandbox, _inspection, _gate) =
        match reconnect_run_sandbox_for_inspection(&state, &id).await {
            Ok(result) => result,
            Err(response) => {
                // A terminal run whose sandbox is dead lists from the git
                // fallback's worktree instead (denkhaus/work#1933): the
                // same entries, shapes and depths, the origin's tree.
                let dead = dead_sandbox_for_browser(&response);
                if projection.is_terminal() && dead {
                    if let Some(fallback) =
                        run_files_fallback::resolve(&state, &projection, &id).await
                    {
                        return fallback_listing(&fallback, &params).await;
                    }
                }
                return response;
            }
        };
    // To `depth` (the immediate children by default), sorted by path, with
    // sizes for files only.
    let path = resolve_path(&params.path, &record.runtime.working_directory);
    match sandbox
        .fs()
        .list_dir(&path, params.depth.unwrap_or(1))
        .await
    {
        Ok(mut entries) => {
            entries.sort_by(|left, right| left.path.cmp(&right.path));
            Json(SandboxFileListResponse {
                data: entries.into_iter().map(sandbox_file_entry).collect(),
            })
            .into_response()
        }
        Err(err) => ApiError::new(
            StatusCode::NOT_FOUND,
            display_for_log(&err, &SecretRedactor),
        )
        .into_response(),
    }
}

/// The sandbox-browser door's dead-sandbox class, deliberately narrower
/// than the files door's (`run_files.rs::dead_sandbox_error`, which adds
/// SERVICE_UNAVAILABLE): this door's reconnect
/// (`reconnect_run_sandbox_for_inspection`) runs under no live-resolution
/// budget, so a dead sandbox can only surface as CONFLICT (the provider
/// lost it — the reap's trace) or NOT_FOUND (the run's sandbox record
/// never carried a reachable sandbox). Its provider-access failures are
/// 500s and are never treated as "sandbox gone".
fn dead_sandbox_for_browser(response: &Response) -> bool {
    matches!(
        response.status(),
        StatusCode::CONFLICT | StatusCode::NOT_FOUND
    )
}

/// The git fallback's listing for the browser door: the same directory
/// read over the fallback's worktree, resolved against its root — the
/// run's workspace-relative paths are the worktree's relative paths.
async fn fallback_listing(
    fallback: &run_files_fallback::GitFallback,
    params: &SandboxFilesParams,
) -> Response {
    let path = resolve_path(&params.path, fallback.checkout.working_directory());
    match fallback
        .checkout
        .sandbox()
        .fs()
        .list_dir(&path, params.depth.unwrap_or(1))
        .await
    {
        Ok(mut entries) => {
            entries.sort_by(|left, right| left.path.cmp(&right.path));
            Json(SandboxFileListResponse {
                data: entries.into_iter().map(sandbox_file_entry).collect(),
            })
            .into_response()
        }
        Err(err) => ApiError::new(
            StatusCode::NOT_FOUND,
            display_for_log(&err, &SecretRedactor),
        )
        .into_response(),
    }
}

/// The listing entry as both sources render it.
fn sandbox_file_entry(entry: sandbox_driver::DirEntry) -> SandboxFileEntry {
    SandboxFileEntry {
        is_dir: entry.kind == FileKind::Directory,
        size:   (entry.kind == FileKind::File)
            .then_some(entry.size)
            .flatten()
            .map(u64::cast_signed),
        name:   entry.path,
    }
}

async fn list_sandbox_services(
    _auth: RequiredUser,
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    let id = match parse_run_id_path(&id) {
        Ok(id) => id,
        Err(response) => return response,
    };
    let record = match load_run_sandbox_instance(&state, &id).await {
        Ok(record) => record,
        Err(response) => return response,
    };
    let provider = record.provider.clone();
    let sandbox = match reconnect_run_sandbox_instance(&state, &id, &record).await {
        Ok(sandbox) => sandbox,
        Err(response) => return response,
    };
    let Some(services) = sandbox.services() else {
        return ApiError::new(
            StatusCode::NOT_IMPLEMENTED,
            format!("sandbox provider `{provider}` does not support background services"),
        )
        .into_response();
    };
    let ports = match services.listening_ports().await {
        Ok(ports) => ports,
        Err(err) => {
            return ApiError::new(
                StatusCode::CONFLICT,
                format!("{LIST_SANDBOX_SERVICES_FAILURE_LABEL} failed: {err}"),
            )
            .into_response();
        }
    };
    Json(SandboxServiceListResponse {
        data: services_from_ports(ports, &provider),
    })
    .into_response()
}

/// The driver's listeners grouped by port, previewable ports first.
fn services_from_ports(
    ports: Vec<ListeningPort>,
    provider: &SandboxProviderKind,
) -> Vec<SandboxService> {
    let mut services = BTreeMap::<u16, SandboxService>::new();
    for listener in ports {
        push_service(
            &mut services,
            provider,
            listener.port,
            listener.address,
            listener.process,
        );
    }
    sorted_services(services)
}

fn sorted_services(services: BTreeMap<u16, SandboxService>) -> Vec<SandboxService> {
    let mut services = services.into_values().collect::<Vec<_>>();
    services.sort_by_key(|service| (!service.preview_supported, service.port));
    services
}

fn push_service(
    services: &mut BTreeMap<u16, SandboxService>,
    provider: &SandboxProviderKind,
    port: u16,
    address: String,
    process: Option<String>,
) {
    let service = services.entry(port).or_insert_with(|| SandboxService {
        port,
        addresses: Vec::new(),
        processes: Vec::new(),
        preview_supported: preview_supported(provider, port),
    });
    push_unique(&mut service.addresses, address);
    if let Some(process) = process {
        push_unique(&mut service.processes, process);
    }
}

fn preview_supported(provider: &SandboxProviderKind, port: u16) -> bool {
    *provider == SandboxProviderKind::DAYTONA && (3000..=9999).contains(&port)
}

fn push_unique(values: &mut Vec<String>, value: String) {
    if !values.contains(&value) {
        values.push(value);
    }
}

/// The UI download door: `GET /api/v1/runs/{id}/sandbox/file` — one raw
/// file transfer out of the named run's sandbox for the browser. The
/// door is operator-facing (user principal only) and deliberately
/// UNBOUNDED (work#2039): unlike the tool-read door
/// (`/sandbox/tool-file`), whose read cap exists because an agent reads
/// autonomously, a download here is a human's explicit act, so the whole
/// file transfers however large it is. The transfer lands in a server
/// temp file and the response STREAMS from it (work#2097): the body is
/// a `Body::from_stream` over the staged file, so server RAM stays flat
/// however large the file is; only the temp-disk cost is accepted, not
/// capped. The git fallback arm (`fallback_file`) carries the same
/// policy.
async fn get_sandbox_file(
    _auth: RequiredUser,
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(params): Query<SandboxFileParams>,
) -> Response {
    let id = match parse_run_id_path(&id) {
        Ok(id) => id,
        Err(response) => return response,
    };
    let projection = match state.load_run_projection(&id).await {
        Ok(projection) => projection,
        Err(err) => return err.into_response(),
    };
    let (record, sandbox, _inspection, _gate) =
        match reconnect_run_sandbox_for_inspection(&state, &id).await {
            Ok(result) => result,
            Err(response) => {
                // A terminal run whose sandbox is dead reads through the
                // git fallback's worktree (denkhaus/work#1933): the
                // browser door's content read, like its listing, survives
                // the sandbox.
                let dead = dead_sandbox_for_browser(&response);
                if projection.is_terminal() && dead {
                    if let Some(fallback) =
                        run_files_fallback::resolve(&state, &projection, &id).await
                    {
                        return fallback_file(&fallback, &params).await;
                    }
                }
                return response;
            }
        };
    let temp = match NamedTempFile::new() {
        Ok(temp) => temp,
        Err(err) => {
            return ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, err.to_string())
                .into_response();
        }
    };
    let path = resolve_path(&params.path, &record.runtime.working_directory);
    if let Err(err) = sandbox.fs().download(&path, temp.path()).await {
        return ApiError::new(
            StatusCode::NOT_FOUND,
            display_for_log(&err, &SecretRedactor),
        )
        .into_response();
    }
    streamed_file_response(temp)
}

/// The git fallback's file read for the browser door: the same
/// deliberately unbounded operator download (the work#2039 policy)
/// over the fallback's worktree (denkhaus/work#1933), streamed off the
/// staging temp file like the live arm (work#2097).
async fn fallback_file(
    fallback: &run_files_fallback::GitFallback,
    params: &SandboxFileParams,
) -> Response {
    let temp = match NamedTempFile::new() {
        Ok(temp) => temp,
        Err(err) => {
            return ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, err.to_string())
                .into_response();
        }
    };
    let path = resolve_path(&params.path, fallback.checkout.working_directory());
    if let Err(err) = fallback
        .checkout
        .sandbox()
        .fs()
        .download(&path, temp.path())
        .await
    {
        return ApiError::new(
            StatusCode::NOT_FOUND,
            display_for_log(&err, &SecretRedactor),
        )
        .into_response();
    }
    streamed_file_response(temp)
}

/// Build the download door's response as a STREAM over the staged temp
/// file (work#2097): the sandbox (or git fallback) transfer already
/// landed the bytes in the server temp file, and the response body
/// streams them chunk-by-chunk via `Body::from_stream`/`ReaderStream`
/// instead of `fs::read`-ing the whole file into RAM first — server
/// memory stays flat however large the file is. The unbounded policy
/// (work#2039) is unchanged: this is a transport fix, not a cap.
///
/// The temp file's last handle rides the body: it is deleted exactly
/// when the response body finishes (or is abandoned), mirroring the
/// snapshot export door's staging cleanup.
fn streamed_file_response(temp: NamedTempFile) -> Response {
    let reader = match temp.reopen() {
        Ok(reader) => fs::File::from_std(reader),
        Err(err) => {
            return ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, err.to_string())
                .into_response();
        }
    };
    let length = temp.as_file().metadata().map(|m| m.len()).ok();
    let cleanup = unfold(Some(temp), |temp| async move {
        drop(temp);
        None::<(Result<Bytes, std::io::Error>, Option<NamedTempFile>)>
    });
    let stream = ReaderStream::new(reader).chain(cleanup);
    let mut response = Body::from_stream(stream).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    if let Some(length) = length {
        if let Ok(value) = HeaderValue::from_str(&length.to_string()) {
            response.headers_mut().insert(header::CONTENT_LENGTH, value);
        }
    }
    response
}

/// Record a worker principal's direct tool-file door call (work#1699,
/// option (b)): the door-side session-event audit. Fires only when the
/// calling worker token carries its mint-time session claim — a
/// sessionless token (the run's launch token, the run channel) has no
/// session to key the record to, and a user principal's door call is a
/// user-UI action whose audit stays in the tracing logs. The event is
/// appended BEFORE the door's own work, keyed to the session's own run
/// anchor (a runless supervisor session never claims the run it read),
/// with the accessed run and the requested path in the properties. A
/// store failure refuses the call: the audit precedes the read, so a
/// read that cannot be audited does not happen.
async fn record_tool_door_call(
    state: &Arc<AppState>,
    worker_session: &WorkerMintedSession,
    run_id: &RunId,
    door: SessionToolDoor,
    path: Option<String>,
) -> Result<(), Response> {
    let Some(session_id) = worker_session.0 else {
        return Ok(());
    };
    let anchor = state
        .stores
        .session_events
        .owner(session_id)
        .await
        .map_err(|err| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("resolving the session's run anchor failed: {err:?}"),
            )
            .into_response()
        })?;
    let Some(anchor) = anchor else {
        // A signed token naming no recorded session: nothing to key the
        // audit to. Our mints only name live sessions, so this is drift,
        // not policy — the call itself is unaffected.
        tracing::warn!(
            target: "sandbox_doors",
            session_id = %session_id,
            "worker token named an unrecorded session; door-call audit skipped"
        );
        return Ok(());
    };
    append_run_session_event(
        state,
        anchor,
        session_id,
        SessionEventBody::ToolDoorCall(SessionToolDoorCallProps {
            run_id: *run_id,
            door,
            path,
        }),
        Utc::now(),
    )
    .await
    .map(|_| ())
    .map_err(|err| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("recording the door-call audit event failed: {err:?}"),
        )
        .into_response()
    })
}

/// The tool-listing door (ADR-0046 phase 2, work#1680):
/// `GET /api/v1/runs/{id}/sandbox/tool-files` — the named run's
/// directory entries for `fabro_run_files`. The actor is the run-self
/// read scope (work#1760): the run's own worker, a user, or a worker
/// token carrying the supervisor capability. The read reaches
/// the sandbox through the same inspection reconnect the sandbox tab
/// uses, and sensitive-path entries are dropped from the listing.
///
/// Audit posture (work#1699, operator decision 2026-12-14 — option (b),
/// superseding the (a)-posture doc comments PR #977 landed): a call made
/// THROUGH the supervisor tools carries the tool-call session events
/// (work#1680's audit), and a call made DIRECTLY against this door by a
/// WORKER principal appends the door-side `run.session.tool_door.call`
/// event to the session its token was minted for (the mint-time
/// session-id claim). A user principal's direct call stays a user-UI
/// action whose audit lives in the tracing logs.
async fn list_sandbox_tool_files(
    RequireRunSelfReader(id): RequireRunSelfReader,
    State(state): State<Arc<AppState>>,
    Query(params): Query<SandboxToolFilesParams>,
    worker_session: WorkerMintedSession,
) -> Response {
    if let Err(response) = record_tool_door_call(
        &state,
        &worker_session,
        &id,
        SessionToolDoor::ToolFiles,
        params.path.clone(),
    )
    .await
    {
        return response;
    }
    let (record, sandbox, _inspection, _gate) =
        match reconnect_run_sandbox_for_inspection(&state, &id).await {
            Ok(result) => result,
            Err(response) => return response,
        };
    let path = resolve_path(
        params.path.as_deref().unwrap_or("."),
        &record.runtime.working_directory,
    );
    // The walk clamps to the tool bound: a deeper request answers the
    // shallow tree instead of walking the whole sandbox. The tool side
    // clamps to the same constant; the test below pins the agreement.
    let depth = params.depth.unwrap_or(1).clamp(1, TOOL_LIST_MAX_DEPTH);
    match sandbox.fs().list_dir(&path, depth).await {
        Ok(mut entries) => {
            entries.sort_by(|left, right| left.path.cmp(&right.path));
            entries.retain(|entry| !is_sensitive(&entry.path));
            Json(SandboxFileListResponse {
                data: entries
                    .into_iter()
                    .map(|entry| SandboxFileEntry {
                        is_dir: entry.kind == FileKind::Directory,
                        size:   (entry.kind == FileKind::File)
                            .then_some(entry.size)
                            .flatten()
                            .and_then(|size| i64::try_from(size).ok()),
                        name:   entry.path,
                    })
                    .collect(),
            })
            .into_response()
        }
        Err(err) => ApiError::new(
            StatusCode::NOT_FOUND,
            display_for_log(&err, &SecretRedactor),
        )
        .into_response(),
    }
}

/// The tool-read door (ADR-0046 phase 2, work#1680):
/// `GET /api/v1/runs/{id}/sandbox/tool-file` — one bounded text read
/// from the named run's sandbox for `fabro_run_file`. The actor is the
/// run-self read scope (work#1760): the run's own worker, a user, or a
/// worker token carrying the supervisor capability. The read REFUSES
/// instead of truncating: a sensitive path, a file over the size cap,
/// and non-UTF-8 content each answer the teaching 400. A file over the
/// cap is refused BEFORE the sandbox transfer (work#1697): the size
/// probe runs on the driver's stat facet, so a multi-GB file never
/// crosses the wire for a refusal. The cap stops at this door: the
/// operator download door (`/sandbox/file`) is deliberately unbounded
/// (work#2039) — an explicit human download transfers the whole file.
///
/// Audit posture (work#1699, operator decision 2026-12-14 — option (b),
/// superseding the (a)-posture doc comments PR #977 landed): a call made
/// THROUGH the supervisor tools carries the tool-call session events
/// (work#1680's audit), and a call made DIRECTLY against this door by a
/// WORKER principal appends the door-side `run.session.tool_door.call`
/// event to the session its token was minted for (the mint-time
/// session-id claim). A user principal's direct call stays a user-UI
/// action whose audit lives in the tracing logs.
async fn get_sandbox_tool_file(
    RequireRunSelfReader(id): RequireRunSelfReader,
    State(state): State<Arc<AppState>>,
    Query(params): Query<SandboxFileParams>,
    worker_session: WorkerMintedSession,
) -> Response {
    if let Err(response) = record_tool_door_call(
        &state,
        &worker_session,
        &id,
        SessionToolDoor::ToolFile,
        Some(params.path.clone()),
    )
    .await
    {
        return response;
    }
    let (record, sandbox, _inspection, _gate) =
        match reconnect_run_sandbox_for_inspection(&state, &id).await {
            Ok(result) => result,
            Err(response) => return response,
        };
    let path = resolve_path(&params.path, &record.runtime.working_directory);
    if is_sensitive(&path) {
        return ApiError::bad_request(
            "Refused: the path matches the sensitive-path denylist (.env, keys, .ssh, \
             .aws, .git/config) — the supervisor never reads it.",
        )
        .into_response();
    }
    match read_tool_file_text(sandbox.fs(), &path).await {
        ToolReadOutcome::Content(content) => Json(SandboxToolFileResponse {
            path,
            bytes: i64::try_from(content.len()).unwrap_or(i64::MAX),
            content,
        })
        .into_response(),
        ToolReadOutcome::OverCap { size } => ApiError::bad_request(format!(
            "Refused: the file is {size} bytes, over the {SUPERVISOR_READ_MAX_BYTES}-byte read \
             cap — read it in pieces with fabro_run_files, or page it through a run's own agent."
        ))
        .into_response(),
        ToolReadOutcome::NotFound(detail) => {
            ApiError::new(StatusCode::NOT_FOUND, detail).into_response()
        }
        ToolReadOutcome::NotUtf8 => ApiError::bad_request(
            "Refused: the file is not UTF-8 text — the supervisor tool read is a \
             text-only door.",
        )
        .into_response(),
        ToolReadOutcome::Io(detail) => {
            ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, detail).into_response()
        }
    }
}

/// What the tool-read door's bounded read answers: the file's text, or
/// the refusal that teaches why. The over-cap size is the sandbox-side
/// probe's or the transferred file's, whichever caught it.
#[derive(Debug, PartialEq)]
enum ToolReadOutcome {
    /// The file's UTF-8 text, whole and under the cap.
    Content(String),
    /// The file is over the read cap; `size` is the byte count to teach
    /// back.
    OverCap { size: u64 },
    /// The sandbox has no file at the path, or the transfer failed as a
    /// driver error.
    NotFound(String),
    /// The file's bytes are not UTF-8 text.
    NotUtf8,
    /// A server-side I/O failure on the temp file.
    Io(String),
}

/// Reads one bounded text file through the sandbox's filesystem facet,
/// refusing over-cap reads BEFORE the transfer (work#1697): the stat
/// facet answers the cap question without moving the file, so a
/// multi-GB file is never transferred for a refusal. A probe that
/// cannot answer (a provider error, a vanished path) falls through to
/// the transfer, where the post-transfer check stays as the backstop
/// for a file that grew between the probe and the read — the cap is
/// honored in cost when the probe can answer, and in result always.
async fn read_tool_file_text(files: &dyn Filesystem, path: &str) -> ToolReadOutcome {
    if let Ok(metadata) = files.metadata(path).await {
        if metadata.size > SUPERVISOR_READ_MAX_BYTES as u64 {
            return ToolReadOutcome::OverCap {
                size: metadata.size,
            };
        }
    }
    let temp = match NamedTempFile::new() {
        Ok(temp) => temp,
        Err(err) => return ToolReadOutcome::Io(err.to_string()),
    };
    if let Err(err) = files.download(path, temp.path()).await {
        return ToolReadOutcome::NotFound(display_for_log(&err, &SecretRedactor));
    }
    let bytes = match fs::metadata(temp.path()).await {
        // The backstop: a file that grew past the probe between the
        // probe and the read is still refused here.
        Ok(metadata) if metadata.len() > SUPERVISOR_READ_MAX_BYTES as u64 => {
            return ToolReadOutcome::OverCap {
                size: metadata.len(),
            };
        }
        Ok(_) => match fs::read(temp.path()).await {
            Ok(bytes) => bytes,
            Err(err) => return ToolReadOutcome::Io(err.to_string()),
        },
        Err(err) => return ToolReadOutcome::Io(err.to_string()),
    };
    match String::from_utf8(bytes) {
        Ok(content) => ToolReadOutcome::Content(content),
        Err(_) => ToolReadOutcome::NotUtf8,
    }
}

async fn put_sandbox_file(
    _auth: RequiredUser,
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(params): Query<SandboxFileParams>,
    body: Bytes,
) -> Response {
    let id = match parse_run_id_path(&id) {
        Ok(id) => id,
        Err(response) => return response,
    };
    if let Some(response) = reject_if_archived(state.as_ref(), &id).await {
        return response;
    }
    let (record, sandbox, _inspection, _gate) =
        match reconnect_run_sandbox_for_inspection(&state, &id).await {
            Ok(result) => result,
            Err(response) => return response,
        };
    let temp = match NamedTempFile::new() {
        Ok(temp) => temp,
        Err(err) => {
            return ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, err.to_string())
                .into_response();
        }
    };
    if let Err(err) = fs::write(temp.path(), &body).await {
        return ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response();
    }
    let path = resolve_path(&params.path, &record.runtime.working_directory);
    match sandbox.fs().upload(temp.path(), &path).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            display_for_log(&err, &SecretRedactor),
        )
        .into_response(),
    }
}

/// Downloads one directory of the run's sandbox as an uncompressed tar
/// archive (work#1416): the directory is tarred inside the sandbox over
/// the exec facet (argv only, no shell), the single archive travels the
/// fs download facet, and a best-effort `rm` cleans it up — three round
/// trips instead of one per file, so a recursive `fabro cp` stays usable
/// at source-tree scale. Entries are relative to the requested path.
async fn get_sandbox_archive(
    _auth: RequiredUser,
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(params): Query<SandboxFileParams>,
) -> Response {
    let id = match parse_run_id_path(&id) {
        Ok(id) => id,
        Err(response) => return response,
    };
    let (record, sandbox, _inspection, _gate) =
        match reconnect_run_sandbox_for_inspection(&state, &id).await {
            Ok(result) => result,
            Err(response) => return response,
        };
    let path = resolve_path(&params.path, &record.runtime.working_directory);
    match fetch_sandbox_archive(sandbox.as_ref(), &path).await {
        Ok(bytes) => octet_stream_response(bytes.into()),
        Err(error) => error.into_response(),
    }
}

/// Tars one directory inside the sandbox and transfers the single archive
/// (work#1416): argv-only `tar` over the exec facet — no shell string, no
/// quoting surface — one fs download, and a best-effort `rm` on every
/// exit. Three round trips total instead of one per file, so a recursive
/// `fabro cp` stays usable at source-tree scale. Extracted from the
/// handler so the orchestration is testable against a scripted sandbox.
async fn fetch_sandbox_archive(sandbox: &dyn Sandbox, path: &str) -> Result<Vec<u8>, ApiError> {
    let archive_remote = format!("/tmp/fabro-archive-{}.tar", uuid::Uuid::new_v4().simple());
    // Tar first, transfer second, clean up always: every exit below
    // removes the in-sandbox archive before returning.
    let result = build_sandbox_archive(sandbox, path, &archive_remote).await;
    remove_sandbox_archive(sandbox, &archive_remote).await;
    result
}

/// The tar-and-transfer steps behind [`fetch_sandbox_archive`], before
/// cleanup: entries land in the archive relative to the requested path.
async fn build_sandbox_archive(
    sandbox: &dyn Sandbox,
    path: &str,
    archive_remote: &str,
) -> Result<Vec<u8>, ApiError> {
    let spec = ExecSpec::new("tar")
        .arg("-cf")
        .arg(archive_remote)
        .arg("-C")
        .arg(path)
        .arg(".");
    let outcome = match sandbox.exec().run(&spec).await {
        Ok(outcome) => outcome,
        Err(err) => {
            return Err(ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                display_for_log(&err, &SecretRedactor),
            ));
        }
    };
    if !outcome.success() {
        // A missing tar binary or a bad path names its cause in stderr.
        let stderr = String::from_utf8_lossy(&outcome.stderr).trim().to_string();
        let detail = if stderr.is_empty() {
            format!("Tarring '{path}' inside the sandbox failed.")
        } else {
            format!("Tarring '{path}' inside the sandbox failed: {stderr}")
        };
        return Err(ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, detail));
    }
    let temp = match NamedTempFile::new() {
        Ok(temp) => temp,
        Err(err) => {
            return Err(ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                err.to_string(),
            ));
        }
    };
    if let Err(err) = sandbox.fs().download(archive_remote, temp.path()).await {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            display_for_log(&err, &SecretRedactor),
        ));
    }
    match fs::read(temp.path()).await {
        Ok(bytes) => Ok(bytes),
        Err(err) => Err(ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            err.to_string(),
        )),
    }
}

/// Best-effort removal of the in-sandbox archive: a leftover is logged,
/// never propagated to the caller.
async fn remove_sandbox_archive(sandbox: &dyn Sandbox, archive_remote: &str) {
    let spec = ExecSpec::new("rm").arg("-f").arg(archive_remote);
    match sandbox.exec().run(&spec).await {
        Ok(outcome) if outcome.success() => {}
        Ok(outcome) => tracing::warn!(
            path = %archive_remote,
            stderr = %String::from_utf8_lossy(&outcome.stderr),
            "Removing the sandbox archive failed"
        ),
        Err(err) => tracing::warn!(
            path = %archive_remote,
            error = ?display_for_log(&err, &SecretRedactor),
            "Removing the sandbox archive failed"
        ),
    }
}

/// Reconnects a run's sandbox for a read-only inspection and brings it
/// to running: a terminal run's sandbox is reactivated for the read and
/// stopped again when the returned guard drops — every exit path of the
/// caller, included (fabro-afab; the legacy
/// `reconnect_run_sandbox_for_inspection`).
async fn reconnect_run_sandbox_for_inspection(
    state: &Arc<AppState>,
    run_id: &RunId,
) -> Result<
    (
        RunSandboxInstance,
        Arc<dyn Sandbox>,
        sandbox_access::InspectionSandbox,
        OwnedMutexGuard<()>,
    ),
    Response,
> {
    let record = load_run_sandbox_instance(state, run_id).await?;
    // Hold the run's gate for the whole request window: attach, activate,
    // and the handler's reads serialize against every deferred inspection
    // stop on the same run (fabro-2c17).
    let gate = sandbox_access::run_sandbox_gate(run_id);
    let held = gate.clone().lock_owned().await;
    let sandbox = reconnect_run_sandbox_instance(state, run_id, &record).await?;
    let projection = state.load_run_projection(run_id).await.map_err(|err| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("loading the run's projection failed: {err:?}"),
        )
        .into_response()
    })?;
    let guard = if projection.is_terminal() {
        sandbox_access::InspectionSandbox::terminal(Arc::clone(&sandbox), Some(gate))
    } else {
        sandbox_access::InspectionSandbox::live(Arc::clone(&sandbox))
    };
    Ok((record, sandbox, guard, held))
}

/// Reconnects a run's sandbox and brings it to running.
async fn reconnect_run_sandbox_instance(
    state: &Arc<AppState>,
    run_id: &RunId,
    record: &RunSandboxInstance,
) -> Result<Arc<dyn Sandbox>, Response> {
    let access = load_provider_access(state).await?;
    sandbox_access::attach_running_run_sandbox(&access, record, *run_id)
        .await
        .map_err(|err| ApiError::new(StatusCode::CONFLICT, format!("{err:#}")).into_response())
}

async fn load_provider_access(state: &AppState) -> Result<ProviderAccess, Response> {
    state.provider_access().await.map_err(|err| {
        tracing::error!(error = ?err, "Loading Daytona API key failed");
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "secret store operation failed",
        )
        .into_response()
    })
}

async fn load_run_sandbox_instance(
    state: &Arc<AppState>,
    run_id: &RunId,
) -> Result<fabro_types::RunSandboxInstance, Response> {
    let projection = state
        .load_run_projection(run_id)
        .await
        .map_err(IntoResponse::into_response)?;
    projection
        .sandbox
        .clone()
        .and_then(fabro_types::RunSandbox::into_instance)
        .ok_or_else(|| ApiError::not_found("Run sandbox was not created.").into_response())
}

#[cfg(test)]
mod tests {
    use axum::http::{HeaderMap, HeaderValue};
    use futures_util::FutureExt;
    use pebble_coding_agent::sandbox_driver::test_support::{
        MockSandbox, ScriptedExec, ScriptedSandbox,
    };
    use sandbox_driver::FileMetadata;

    use super::*;

    #[test]
    fn terminal_control_accepts_resize_and_close() {
        assert_eq!(
            parse_terminal_control_message(r#"{"type":"resize","cols":120,"rows":32}"#),
            Ok(TerminalClientMessage::Resize(PtySize {
                cols: 120,
                rows: 32,
            }))
        );
        assert_eq!(
            parse_terminal_control_message(r#"{"type":"close"}"#),
            Ok(TerminalClientMessage::Close)
        );
    }

    #[test]
    fn terminal_control_rejects_malformed_oversized_and_zero_resize() {
        assert!(parse_terminal_control_message("{").is_err());
        assert!(parse_terminal_control_message(r#"{"type":"resize","cols":0,"rows":32}"#).is_err());
        assert!(
            parse_terminal_control_message(&"x".repeat(MAX_TERMINAL_CONTROL_BYTES + 1)).is_err()
        );
    }

    #[test]
    fn origin_validation_allows_absent_and_same_origin() {
        assert!(origin_allowed(&HeaderMap::new()));

        let mut headers = HeaderMap::new();
        headers.insert("host", HeaderValue::from_static("127.0.0.1:4187"));
        headers.insert("origin", HeaderValue::from_static("http://127.0.0.1:4187"));
        assert!(origin_allowed(&headers));
    }

    #[test]
    fn origin_validation_allows_default_https_port_omitted_from_host() {
        // Browsers omit the port from Host when connecting on default scheme ports.
        let mut headers = HeaderMap::new();
        headers.insert("host", HeaderValue::from_static("example.com"));
        headers.insert("origin", HeaderValue::from_static("https://example.com"));
        assert!(origin_allowed(&headers));

        let mut headers = HeaderMap::new();
        headers.insert("host", HeaderValue::from_static("100.53.109.177"));
        headers.insert("origin", HeaderValue::from_static("https://100.53.109.177"));
        assert!(origin_allowed(&headers));
    }

    #[test]
    fn origin_validation_allows_default_http_port_omitted_from_host() {
        let mut headers = HeaderMap::new();
        headers.insert("host", HeaderValue::from_static("example.com"));
        headers.insert("origin", HeaderValue::from_static("http://example.com"));
        assert!(origin_allowed(&headers));
    }

    #[test]
    fn origin_validation_allows_explicit_default_port_in_host() {
        // RFC-legal but uncommon: client includes the default port explicitly.
        let mut headers = HeaderMap::new();
        headers.insert("host", HeaderValue::from_static("example.com:443"));
        headers.insert("origin", HeaderValue::from_static("https://example.com"));
        assert!(origin_allowed(&headers));
    }

    #[test]
    fn origin_validation_rejects_cross_origin_browser_origin() {
        let mut headers = HeaderMap::new();
        headers.insert("host", HeaderValue::from_static("127.0.0.1:4187"));
        headers.insert("origin", HeaderValue::from_static("https://evil.example"));
        assert!(!origin_allowed(&headers));
    }

    #[test]
    fn origin_validation_rejects_scheme_mismatch_on_default_port() {
        // Same hostname but Origin uses http (default port 80) while Host carries the
        // HTTPS default port 443 — different effective ports must not match.
        let mut headers = HeaderMap::new();
        headers.insert("host", HeaderValue::from_static("example.com:443"));
        headers.insert("origin", HeaderValue::from_static("http://example.com"));
        assert!(!origin_allowed(&headers));
    }

    #[test]
    fn listening_ports_group_by_port_and_sort_previewable_first() {
        let mut node = ListeningPort::new(3000, "127.0.0.1:3000");
        node.process = Some("node".to_string());
        let mut node_v6 = ListeningPort::new(3000, "[::]:3000");
        node_v6.process = Some("node".to_string());
        let mut debug = ListeningPort::new(2500, "[::1]:2500");
        debug.process = Some("pid=168".to_string());
        let services = services_from_ports(
            vec![
                debug,
                node,
                node_v6,
                ListeningPort::new(5173, "0.0.0.0:5173"),
            ],
            &SandboxProviderKind::DAYTONA,
        );

        assert_eq!(services, vec![
            SandboxService {
                port:              3000,
                addresses:         vec!["127.0.0.1:3000".to_string(), "[::]:3000".to_string()],
                processes:         vec!["node".to_string()],
                preview_supported: true,
            },
            SandboxService {
                port:              5173,
                addresses:         vec!["0.0.0.0:5173".to_string()],
                processes:         vec![],
                preview_supported: true,
            },
            SandboxService {
                port:              2500,
                addresses:         vec!["[::1]:2500".to_string()],
                processes:         vec!["pid=168".to_string()],
                preview_supported: false,
            },
        ]);
    }

    #[test]
    fn preview_support_is_daytona_only_for_documented_range() {
        assert!(!preview_supported(&SandboxProviderKind::DAYTONA, 2500));
        assert!(preview_supported(&SandboxProviderKind::DAYTONA, 3000));
        assert!(preview_supported(&SandboxProviderKind::DAYTONA, 9999));
        assert!(!preview_supported(&SandboxProviderKind::DAYTONA, 10000));
        assert!(!preview_supported(&SandboxProviderKind::DOCKER, 3000));
    }

    struct FakeVncSandbox {
        error:      Option<&'static str>,
        viewer_url: &'static str,
    }

    impl VncSandbox for FakeVncSandbox {
        fn vnc_viewer_url(&self) -> futures_util::future::BoxFuture<'_, anyhow::Result<String>> {
            async move {
                match self.error {
                    Some(message) => Err(anyhow::anyhow!("{message}")),
                    None => Ok(self.viewer_url.to_string()),
                }
            }
            .boxed()
        }
    }

    #[tokio::test]
    async fn vnc_preview_response_uses_daytona_defaults() {
        let sandbox = FakeVncSandbox {
            error:      None,
            viewer_url: "https://preview.example.test/vnc.html?autoconnect=true&resize=scale",
        };

        let response = build_vnc_preview_response(&SandboxProviderKind::DAYTONA, &sandbox)
            .await
            .unwrap();

        assert_eq!(
            response.url,
            "https://preview.example.test/vnc.html?autoconnect=true&resize=scale"
        );
        assert_eq!(response.provider, "daytona");
        assert_eq!(response.port.get(), u64::from(DEFAULT_VNC_NO_VNC_PORT));
        assert_eq!(
            response.expires_in_secs.get(),
            u64::try_from(DEFAULT_VNC_TTL_SECS).unwrap()
        );
    }

    #[test]
    fn vnc_viewer_url_replaces_path_and_appends_viewer_query() {
        let url = super::vnc_viewer_url("https://6080-preview.example.test/").expect("parse");
        assert_eq!(
            url,
            "https://6080-preview.example.test/vnc.html?autoconnect=true&resize=scale"
        );
    }

    #[test]
    fn vnc_viewer_url_preserves_existing_query_params() {
        // Daytona signed previews can carry tokens or other params; viewer
        // params must be appended without dropping them.
        let url =
            super::vnc_viewer_url("https://6080-preview.example.test/?token=abc").expect("parse");
        assert_eq!(
            url,
            "https://6080-preview.example.test/vnc.html?token=abc&autoconnect=true&resize=scale"
        );
    }

    #[test]
    fn vnc_viewer_url_returns_error_for_unparseable_input() {
        assert!(super::vnc_viewer_url("not a url").is_err());
    }

    #[tokio::test]
    async fn vnc_preview_response_maps_provider_failure_to_conflict() {
        let sandbox = FakeVncSandbox {
            error:      Some("computer use failed"),
            viewer_url: "https://preview.example.test/sandbox/6080",
        };

        let response = build_vnc_preview_response(&SandboxProviderKind::DAYTONA, &sandbox)
            .await
            .unwrap_err();

        assert_eq!(response.status(), StatusCode::CONFLICT);
    }

    #[test]
    fn vnc_viewer_url_does_not_duplicate_viewer_parameters() {
        let url = super::vnc_viewer_url(
            "https://6080-preview.example.test/vnc.html?token=abc&autoconnect=true&resize=scale",
        )
        .expect("parse");
        assert_eq!(
            url,
            "https://6080-preview.example.test/vnc.html?token=abc&autoconnect=true&resize=scale"
        );
    }

    /// Whether an argv element is one of this handler's archive paths.
    fn is_archive_arg(arg: &str) -> bool {
        arg.starts_with("/tmp/fabro-archive-")
            && std::path::Path::new(arg)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("tar"))
    }

    /// Answers `tar` invocations by seeding the archive they name, so the
    /// download facet finds the bytes a real sandbox's tar would have
    /// produced; everything else falls through to the default.
    fn answer_tar_with_archive(driver: &Arc<ScriptedSandbox>, payload: &[u8]) {
        let driver = Arc::clone(driver);
        let payload = payload.to_vec();
        let seeding_driver = Arc::clone(&driver);
        driver.scripted_exec().respond_with(move |spec| {
            if spec.program != "tar" {
                return None;
            }
            let archive = spec
                .args
                .iter()
                .find(|arg| is_archive_arg(arg))
                .cloned()
                .expect("the tar spec names its archive");
            seeding_driver.memory_fs().insert(&archive, payload.clone());
            Some(ScriptedExec::ok(""))
        });
    }

    fn archive_path_of(spec: &sandbox_driver::ExecSpec) -> String {
        spec.args
            .iter()
            .find(|arg| is_archive_arg(arg))
            .cloned()
            .expect("the spec names its archive")
    }

    #[tokio::test]
    async fn sandbox_archive_tars_argv_only_transfers_once_and_cleans_up() {
        let mock = MockSandbox::linux();
        let driver = mock.driver();
        let payload = b"the-tar-bytes".to_vec();
        answer_tar_with_archive(&driver, &payload);

        let bytes = fetch_sandbox_archive(&*mock.handle(), "/home/test/lib")
            .await
            .expect("the archive fetch succeeds");

        // One transfer: the exact bytes the in-sandbox tar produced.
        assert_eq!(bytes, payload);
        // Two sandbox commands, and only two: the tar and the cleanup rm —
        // never one exec per file.
        let recorded = driver.scripted_exec().recorded();
        assert_eq!(recorded.len(), 2, "commands: {recorded:?}");
        assert_eq!(recorded[0].program, "tar");
        assert_eq!(
            recorded[0].args,
            vec![
                "-cf".to_string(),
                archive_path_of(&recorded[0]),
                "-C".to_string(),
                "/home/test/lib".to_string(),
                ".".to_string(),
            ],
            "the tar runs argv-only, no shell string"
        );
        assert_eq!(recorded[1].program, "rm");
        assert_eq!(
            recorded[1].args,
            vec!["-f".to_string(), archive_path_of(&recorded[0])],
            "the rm removes exactly the archive the tar created"
        );
    }

    #[tokio::test]
    async fn sandbox_archive_surfaces_tar_failure_and_still_cleans_up() {
        let mock = MockSandbox::linux();
        let driver = mock.driver();
        driver.scripted_exec().respond_with(|spec| {
            (spec.program == "tar").then(|| ScriptedExec::failed(1, "tar: cannot stat 'nope'"))
        });

        let error = fetch_sandbox_archive(&*mock.handle(), "/home/test/nope")
            .await
            .expect_err("a failed tar is an error");

        let response = error.into_response();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        // The cleanup rm ran even though the tar failed.
        let recorded = driver.scripted_exec().recorded();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[1].program, "rm");
    }

    #[tokio::test]
    async fn sandbox_archive_maps_a_missing_transfer_to_404() {
        let mock = MockSandbox::default();
        let driver = mock.driver();

        // The default exec result answers the tar with success, but no
        // archive is ever seeded, so the download finds nothing.
        let error = fetch_sandbox_archive(&*mock.handle(), "/work/empty")
            .await
            .expect_err("a missing archive download is an error");

        let response = error.into_response();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let recorded = driver.scripted_exec().recorded();
        assert_eq!(recorded.len(), 2, "the cleanup rm still runs");
        assert_eq!(recorded[1].program, "rm");
    }

    /// A filesystem double for the tool-read door (work#1697): it counts
    /// every transfer so a test can pin that a refusal happened BEFORE
    /// the file moved, and its stat answer is scriptable so the probe
    /// can tell the truth or understate it.
    struct ProbingFs {
        /// What `metadata` answers for the file's size.
        size:        u64,
        /// Whether `metadata` fails, as a provider whose stat facet
        /// cannot answer.
        probe_fails: bool,
        /// The file's content, transferred on `download`; `None` means
        /// no file exists.
        content:     Option<Vec<u8>>,
        downloads:   std::sync::atomic::AtomicUsize,
    }

    impl ProbingFs {
        fn with_file(size: u64, content: &[u8]) -> Self {
            Self {
                size,
                probe_fails: false,
                content: Some(content.to_vec()),
                downloads: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        /// No file behind the path: the stat probe fails and the
        /// transfer answers not-found.
        fn absent() -> Self {
            Self {
                size:        0,
                probe_fails: true,
                content:     None,
                downloads:   std::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn downloads(&self) -> usize {
            self.downloads.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    fn probe_not_found(path: &str) -> sandbox_driver::Error {
        sandbox_driver::Error::NotFound {
            resource: sandbox_driver::ResourceKind::File,
            id:       path.to_owned(),
        }
    }

    #[async_trait::async_trait]
    impl Filesystem for ProbingFs {
        async fn read(&self, path: &str) -> sandbox_driver::Result<Vec<u8>> {
            self.content.clone().ok_or_else(|| probe_not_found(path))
        }

        async fn write(&self, _path: &str, _content: &[u8]) -> sandbox_driver::Result<()> {
            Ok(())
        }

        async fn delete(&self, _path: &str, _recursive: bool) -> sandbox_driver::Result<()> {
            Ok(())
        }

        async fn exists(&self, _path: &str) -> sandbox_driver::Result<bool> {
            Ok(self.content.is_some())
        }

        async fn metadata(&self, path: &str) -> sandbox_driver::Result<FileMetadata> {
            if self.probe_fails {
                return Err(probe_not_found(path));
            }
            Ok(FileMetadata::new(FileKind::File, self.size))
        }

        async fn list_dir(
            &self,
            _path: &str,
            _depth: usize,
        ) -> sandbox_driver::Result<Vec<sandbox_driver::DirEntry>> {
            Ok(Vec::new())
        }

        async fn create_dir(&self, _path: &str) -> sandbox_driver::Result<()> {
            Ok(())
        }

        async fn rename(&self, _from: &str, _to: &str) -> sandbox_driver::Result<()> {
            Ok(())
        }

        async fn download(
            &self,
            remote: &str,
            local: &std::path::Path,
        ) -> sandbox_driver::Result<()> {
            self.downloads
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let content = self
                .content
                .as_ref()
                .ok_or_else(|| probe_not_found(remote))?;
            tokio::fs::write(local, content).await.map_err(|error| {
                sandbox_driver::Error::io(format!("writing {}", local.display()), error)
            })?;
            Ok(())
        }
    }

    /// An over-cap file answers the refusal BEFORE the transfer
    /// (work#1697): the probe's size is the teacher and the file never
    /// moves — the transfer count stays at zero.
    #[tokio::test]
    async fn over_cap_file_is_refused_before_the_transfer() {
        let over = (SUPERVISOR_READ_MAX_BYTES + 1) as u64;
        let oversized = vec![b'a'; SUPERVISOR_READ_MAX_BYTES + 1];
        let files = ProbingFs::with_file(over, &oversized);

        let outcome = read_tool_file_text(&files, "/workspace/big.txt").await;

        assert!(
            matches!(outcome, ToolReadOutcome::OverCap { size } if size == over),
            "the probed size teaches the refusal: {outcome:?}"
        );
        assert_eq!(
            files.downloads(),
            0,
            "the over-cap file is never transferred to the server"
        );
    }

    /// An under-cap file is transferred once and read whole.
    #[tokio::test]
    async fn under_cap_file_transfers_and_reads_whole() {
        let files = ProbingFs::with_file(5, b"hello");

        let outcome = read_tool_file_text(&files, "/workspace/note.txt").await;

        assert_eq!(
            outcome,
            ToolReadOutcome::Content("hello".to_owned()),
            "the small file reads whole: {outcome:?}"
        );
        assert_eq!(files.downloads(), 1);
    }

    /// A file that grew past the probe between the probe and the read is
    /// still refused: the post-transfer check stays as the backstop, so
    /// the cap holds in result even when the probe understated.
    #[tokio::test]
    async fn a_file_that_grew_past_the_probe_is_still_refused() {
        let oversized = vec![b'a'; SUPERVISOR_READ_MAX_BYTES + 1];
        let files = ProbingFs::with_file(5, &oversized);

        let outcome = read_tool_file_text(&files, "/workspace/growing.txt").await;

        assert!(
            matches!(outcome, ToolReadOutcome::OverCap { size } if size == (SUPERVISOR_READ_MAX_BYTES + 1) as u64),
            "the backstop refuses the transferred oversize: {outcome:?}"
        );
        assert_eq!(files.downloads(), 1);
    }

    /// A probe that cannot answer does not dead-end the door: the read
    /// falls through to the transfer, which answers the missing file.
    #[tokio::test]
    async fn a_probe_that_fails_falls_through_to_the_transfer() {
        let files = ProbingFs::absent();

        let outcome = read_tool_file_text(&files, "/workspace/vanished.txt").await;

        assert!(
            matches!(outcome, ToolReadOutcome::NotFound(_)),
            "the missing file answers not-found: {outcome:?}"
        );
        assert_eq!(
            files.downloads(),
            1,
            "the probe failure falls through instead of refusing blind"
        );
    }

    /// Non-UTF-8 content is refused after the transfer, as before.
    #[tokio::test]
    async fn non_utf8_content_is_refused() {
        let content = [0xff, 0xfe, 0x00, 0x01];
        let files = ProbingFs::with_file(content.len() as u64, &content);

        let outcome = read_tool_file_text(&files, "/workspace/blob.bin").await;

        assert!(
            matches!(outcome, ToolReadOutcome::NotUtf8),
            "the text-only door refuses binary content: {outcome:?}"
        );
        assert_eq!(files.downloads(), 1);
    }
}

#[cfg(test)]
mod retrieve_sandbox_tests {
    use std::collections::BTreeMap;

    use axum::Router;
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use fabro_types::{RunId, WorkflowPath, WorkflowVersion};
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use crate::test_support::{build_test_router, test_app_state, test_register_workflow_version};

    const MINIMAL_DOT: &str = r#"digraph Test {
    graph [goal="Test"]
    start [shape=Mdiamond]
    exit  [shape=Msquare]
    start -> exit
}"#;

    fn req_get(uri: &str) -> Request<Body> {
        Request::builder()
            .method("GET")
            .uri(uri)
            .body(Body::empty())
            .expect("sandbox details GET request should build")
    }

    async fn body_json(response: axum::response::Response) -> Value {
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("response body should fit in memory");
        serde_json::from_slice(&bytes).expect("response body should be valid JSON")
    }

    /// Create a run through the API. A run that has not started has a
    /// planned sandbox and nothing else.
    async fn create_run(app: &Router) -> RunId {
        let entrypoint = WorkflowPath::new("workflow.fabro").expect("entrypoint should parse");
        let files = BTreeMap::from([(entrypoint.clone(), MINIMAL_DOT.to_string())]);
        let version = WorkflowVersion::new(entrypoint, files, BTreeMap::new())
            .expect("workflow version should build");
        let workflow_version_id = test_register_workflow_version(app, &version, None).await;
        let intent = json!({
            "workflow_version_id": workflow_version_id,
            "target": { "kind": "none" },
            "args": {}
        });
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/runs")
                    .header("content-type", "application/json")
                    .body(Body::from(intent.to_string()))
                    .expect("run creation request should build"),
            )
            .await
            .expect("run creation should route");
        assert_eq!(response.status(), StatusCode::CREATED);
        let body = body_json(response).await;
        body["id"]
            .as_str()
            .expect("run creation response should carry the run id")
            .parse()
            .expect("run id should parse")
    }

    async fn assert_sandbox_not_created_response(response: axum::response::Response) {
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = body_json(response).await;
        assert!(
            body["errors"][0]["detail"]
                .as_str()
                .unwrap_or_default()
                .contains("Run sandbox was not created."),
            "unexpected body: {body}"
        );
    }

    #[tokio::test]
    async fn missing_run_returns_404() {
        let app = build_test_router(test_app_state());
        let absent = RunId::new();
        let response = app
            .oneshot(req_get(&format!("/api/v1/runs/{absent}/sandbox")))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = body_json(response).await;
        assert!(
            body["errors"][0]["detail"]
                .as_str()
                .unwrap_or_default()
                .contains("Run not found"),
            "unexpected body: {body}"
        );
    }

    #[tokio::test]
    async fn planned_sandbox_returns_404_from_details_endpoint() {
        let app = build_test_router(test_app_state());
        let run_id = create_run(&app).await;
        let response = app
            .oneshot(req_get(&format!("/api/v1/runs/{run_id}/sandbox")))
            .await
            .unwrap();
        assert_sandbox_not_created_response(response).await;
    }

    #[tokio::test]
    async fn planned_sandbox_rejects_live_operations() {
        let app = build_test_router(test_app_state());
        let run_id = create_run(&app).await;

        for uri in [
            format!("/api/v1/runs/{run_id}/sandbox/services"),
            format!("/api/v1/runs/{run_id}/sandbox/files?path=/workspace"),
            format!("/api/v1/runs/{run_id}/sandbox/file?path=/workspace/README.md"),
        ] {
            let response = app.clone().oneshot(req_get(&uri)).await.unwrap();
            assert_sandbox_not_created_response(response).await;
        }
    }

    /// The supervisor tool doors route through the same inspection
    /// reconnect as the UI doors (work#1680): a run without a sandbox
    /// answers the same not-created shape, not a routing miss.
    #[tokio::test]
    async fn planned_sandbox_rejects_supervisor_tool_doors() {
        let app = build_test_router(test_app_state());
        let run_id = create_run(&app).await;

        for uri in [
            format!("/api/v1/runs/{run_id}/sandbox/tool-files?path=/workspace"),
            format!("/api/v1/runs/{run_id}/sandbox/tool-file?path=/workspace/README.md"),
        ] {
            let response = app.clone().oneshot(req_get(&uri)).await.unwrap();
            assert_sandbox_not_created_response(response).await;
        }
    }

    /// The listing bound agrees with the tool's client-side clamp
    /// (work#1680): one bound per artifact, pinned equal so they cannot
    /// drift apart silently.
    #[test]
    fn tool_list_depth_bound_matches_the_tool_clamp() {
        use super::TOOL_LIST_MAX_DEPTH;
        assert_eq!(
            TOOL_LIST_MAX_DEPTH,
            usize::try_from(fabro_tool::RUN_FILES_MAX_DEPTH).expect("the tool bound fits usize")
        );
    }

    /// work#2097 pin: the download door's response is a STREAMING body
    /// over the staged temp file (shared by the live sandbox arm and
    /// the git fallback arm), not a fully-buffered `Vec<u8>`. The pin
    /// proves stream-ness two ways: the body's size hint carries no
    /// exact bound (a buffered `Bytes` body would), and the staged temp
    /// file is still on disk at response-build time (nothing read it
    /// into memory yet). The streamed bytes must hash identical to the
    /// staged file's content, and the staging file is deleted once the
    /// body is consumed.
    #[tokio::test]
    async fn download_door_streams_the_staged_file_instead_of_buffering() {
        use axum::body::HttpBody as _;
        use sha2::{Digest as _, Sha256};
        use tempfile::NamedTempFile;
        use tokio::fs;

        use super::streamed_file_response;

        let content: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        let temp = NamedTempFile::new().expect("staging temp file");
        fs::write(temp.path(), &content)
            .await
            .expect("stage the file content");
        let staged_path = temp.path().to_path_buf();
        let expected_hash = Sha256::digest(&content);

        let response = streamed_file_response(temp);
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()["content-type"],
            "application/octet-stream"
        );
        assert_eq!(response.headers()["content-length"], "100000");

        let body = response.into_body();
        assert!(
            body.size_hint().exact().is_none(),
            "the body must be a stream without an exact size hint, not a \
             fully-buffered Bytes body"
        );
        assert!(
            staged_path.exists(),
            "the staged file must still be on disk at response-build time"
        );

        let bytes = axum::body::to_bytes(body, usize::MAX)
            .await
            .expect("collect the streamed body");
        assert_eq!(bytes.as_ref(), content.as_slice());
        assert_eq!(Sha256::digest(bytes.as_ref()), expected_hash);
        assert!(
            !staged_path.exists(),
            "the staging file is deleted once the body is consumed"
        );
    }
}
