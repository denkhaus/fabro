//! HTTP-level integration tests for `GET /api/v1/runs/{id}/snapshot` — the
//! read door over a terminal run's snapshot repository.

#![expect(
    clippy::disallowed_methods,
    reason = "integration tests stage git fixtures with sync std::process and std::fs"
)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use fabro_config::Storage;
use fabro_types::RunId;
use futures_util::StreamExt as _;
use sha2::{Digest, Sha256};
use tempfile::tempdir;
use tower::ServiceExt;
use tracing::field::{Field, Visit};
use tracing::{Event as TracingEvent, Subscriber, subscriber};
use tracing_subscriber::layer::Context as SubscriberContext;
use tracing_subscriber::prelude::*;
use tracing_subscriber::{Layer, Registry};

use crate::helpers::{
    MINIMAL_DOT, TestAppSettings, api, minimal_intent_json_with_dry_run, response_json,
    response_status, test_app_state_with_options, test_settings,
};

fn temp_storage_settings() -> (tempfile::TempDir, TestAppSettings, PathBuf) {
    let temp = tempdir().expect("tempdir should create");
    let mut settings = test_settings();
    let storage_dir = temp.path().join("storage");
    settings.server_settings.server.storage.root = storage_dir.to_string_lossy().into_owned();
    (temp, settings, storage_dir)
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

async fn create_run(app: &axum::Router, workspace: &Path) -> String {
    let intent = minimal_intent_json_with_dry_run(app, MINIMAL_DOT, workspace).await;
    let request = Request::builder()
        .method("POST")
        .uri(api("/runs"))
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::to_vec(&intent).expect("intent fixture should serialize"),
        ))
        .expect("create run request should build");
    let response = app.clone().oneshot(request).await.unwrap();
    let body = response_json(response, StatusCode::CREATED, "POST /api/v1/runs").await;
    body["id"]
        .as_str()
        .expect("run creation returns an id")
        .to_owned()
}

/// Plant a bare snapshot repository with one commit under the run's scratch,
/// returning `(run scratch root, head sha)`. The commit rides a branch named
/// after the workspace's run branch so the fetch proves refs travel whole.
fn plant_snapshot_repository(
    storage_dir: &Path,
    run_id: &str,
    name: &str,
) -> (PathBuf, String, tempfile::TempDir) {
    let source = tempdir().expect("source tempdir creates");
    let source_path = source.path().to_path_buf();
    git(&source_path, &["init", "-q", "-b", "fabro/run/test"]);
    git(&source_path, &["config", "user.email", "test@fabro.sh"]);
    git(&source_path, &["config", "user.name", "Snapshot Test"]);
    std::fs::write(source_path.join("checkpoint.txt"), "salvaged work\n")
        .expect("fixture file writes");
    git(&source_path, &["add", "."]);
    git(&source_path, &["commit", "-q", "-m", "checkpoint work"]);
    let head = git(&source_path, &["rev-parse", "HEAD"]);

    let run_id: RunId = run_id.parse().expect("run id parses");
    let snapshots = Storage::new(storage_dir)
        .run_scratch(&run_id)
        .root()
        .join("petri")
        .join("snapshots");
    std::fs::create_dir_all(&snapshots).expect("snapshots directory creates");
    let bare = snapshots.join(name);
    let output = Command::new("git")
        .args(["clone", "-q", "--bare"])
        .arg(&source_path)
        .arg(&bare)
        .output()
        .expect("git clone runs");
    assert!(
        output.status.success(),
        "git clone --bare failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // A local `clone --bare` hardlinks the source's LOOSE objects — on
    // this git there is no pack at all, so the broken-store test's pack
    // deletion would remove nothing and the bundle would still stream.
    // Repacking makes the pack the objects' only home deterministically,
    // whatever the source's object layout is.
    git(&bare, &["repack", "-a", "-d", "-q"]);
    (snapshots, head, source)
}

fn snapshot_url(run_id: &str) -> String {
    api(&format!("/runs/{run_id}/snapshot"))
}

async fn get_snapshot(app: &axum::Router, run_id: &str) -> axum::http::Response<Body> {
    let request = Request::builder()
        .method("GET")
        .uri(snapshot_url(run_id))
        .body(Body::empty())
        .expect("snapshot request should build");
    app.clone().oneshot(request).await.unwrap()
}

#[tokio::test]
async fn invalid_run_id_returns_400() {
    let app = fabro_server::test_support::build_test_router(crate::helpers::test_app_state());
    let response = get_snapshot(&app, "not-a-ulid").await;
    response_status(
        response,
        StatusCode::BAD_REQUEST,
        "GET /api/v1/runs/not-a-ulid/snapshot",
    )
    .await;
}

#[tokio::test]
async fn unknown_run_returns_404() {
    let app = fabro_server::test_support::build_test_router(crate::helpers::test_app_state());
    let response = get_snapshot(&app, "01ARZ3NDEKTSV4RRFFQ69G5FAV").await;
    response_status(
        response,
        StatusCode::NOT_FOUND,
        "GET /api/v1/runs/01ARZ3NDEKTSV4RRFFQ69G5FAV/snapshot",
    )
    .await;
}

#[tokio::test]
async fn run_without_a_snapshot_repository_returns_404() {
    let workspace = tempdir().unwrap();
    let (_temp, settings, _storage_dir) = temp_storage_settings();
    let app =
        fabro_server::test_support::build_test_router(test_app_state_with_options(settings, 5));
    let run_id = create_run(&app, workspace.path()).await;

    let response = get_snapshot(&app, &run_id).await;
    let body = response_json(
        response,
        StatusCode::NOT_FOUND,
        format!("GET /api/v1/runs/{run_id}/snapshot"),
    )
    .await;
    assert!(
        body["errors"][0]["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("Run snapshot not available"),
        "expected the no-snapshot 404, got {body}"
    );
}

#[tokio::test]
async fn snapshot_streams_a_bundle_the_salvage_fetch_recovers() {
    let workspace = tempdir().unwrap();
    let (temp, settings, storage_dir) = temp_storage_settings();
    let app =
        fabro_server::test_support::build_test_router(test_app_state_with_options(settings, 5));
    let run_id = create_run(&app, workspace.path()).await;
    let (_snapshots, head, _source) =
        plant_snapshot_repository(&storage_dir, &run_id, "invocation-0-scope-0.git");

    let response = get_snapshot(&app, &run_id).await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "GET /api/v1/runs/{run_id}/snapshot"
    );
    let headers = response.headers().clone();
    assert_eq!(
        headers
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("application/octet-stream")
    );
    let body = to_bytes(response.into_body(), 64 * 1024 * 1024)
        .await
        .expect("bundle body reads");

    // The integrity proof (work#1430): the headers carry the COMPLETE
    // bundle's size and hash, and they describe exactly the received bytes —
    // a truncated transfer can never pass the consumer's verification.
    let received_bytes = body.len().to_string();
    assert_eq!(
        headers
            .get("x-bundle-bytes")
            .and_then(|value| value.to_str().ok()),
        Some(received_bytes.as_str()),
        "x-bundle-bytes names the whole bundle"
    );
    assert_eq!(
        headers
            .get("x-bundle-sha256")
            .and_then(|value| value.to_str().ok()),
        Some(format!("{:x}", Sha256::digest(&body)).as_str()),
        "x-bundle-sha256 hashes the whole bundle"
    );
    assert_eq!(
        headers
            .get("content-length")
            .and_then(|value| value.to_str().ok()),
        Some(received_bytes.as_str()),
        "the framing carries the whole bundle too"
    );

    // The salvage flow: write the bundle, fetch every ref out of it.
    let bundle = temp.path().join("salvage.bundle");
    std::fs::write(&bundle, &body).expect("bundle writes");
    let fetch_root = tempdir().expect("fetch tempdir creates");
    let fetch_repo = fetch_root.path().join("repo");
    std::fs::create_dir_all(&fetch_repo).expect("fetch repo dir creates");
    git(&fetch_repo, &["init", "-q"]);
    git(&fetch_repo, &[
        "fetch",
        "-q",
        bundle.to_string_lossy().as_ref(),
        "refs/*:refs/remotes/run/*",
    ]);
    let recovered = git(&fetch_repo, &[
        "rev-parse",
        "refs/remotes/run/heads/fabro/run/test",
    ]);
    assert_eq!(recovered, head, "the salvaged commit round-trips");
}

/// Work#1430's close condition: when `git bundle create` fails mid-write (the
/// store cannot deliver its objects), the door answers a named 500 — never a
/// 200 with a truncated bundle that looks like a good export. Work#2236 adds
/// the curation half: the 500 body is a curated message — no raw git stderr
/// (or any raw error interpolation) rides the public response.
#[tokio::test]
async fn a_failed_bundle_creation_answers_500_instead_of_a_truncated_200() {
    let workspace = tempdir().unwrap();
    let (_temp, settings, storage_dir) = temp_storage_settings();
    let app =
        fabro_server::test_support::build_test_router(test_app_state_with_options(settings, 5));
    let run_id = create_run(&app, workspace.path()).await;
    let (snapshots, _head, _source) =
        plant_snapshot_repository(&storage_dir, &run_id, "invocation-0-scope-0.git");

    // Break the store: with the pack gone, every ref points at objects git
    // cannot read, so the bundle creation aborts mid-write.
    let pack = snapshots
        .join("invocation-0-scope-0.git")
        .join("objects")
        .join("pack");
    for entry in std::fs::read_dir(&pack).expect("the pack directory lists") {
        let path = entry.expect("a pack entry reads").path();
        if path.is_file() {
            std::fs::remove_file(&path).expect("the pack file removes");
        }
    }

    let response = get_snapshot(&app, &run_id).await;
    assert_eq!(
        response.status(),
        StatusCode::INTERNAL_SERVER_ERROR,
        "GET /api/v1/runs/{run_id}/snapshot must refuse, not stream a partial bundle"
    );
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    assert!(
        content_type.starts_with("application/json"),
        "the failure is an error response, not a truncated octet-stream: {content_type}"
    );
    let body = response_json(
        response,
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("GET /api/v1/runs/{run_id}/snapshot"),
    )
    .await;
    assert!(
        body["errors"][0]["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("git bundle"),
        "the refusal names the bundle failure: {body}"
    );
    // Work#2236: the body is curated — git's raw stderr (here "fatal: ..."
    // object-reading errors naming paths and hashes) must NOT ride the
    // response; the diagnosis path is the server log, not the body.
    let detail = body["errors"][0]["detail"].as_str().unwrap_or_default();
    assert!(
        !detail.contains("fatal") && !detail.contains("error:"),
        "the 500 body carries no raw git stderr (work#2236): {body}"
    );
    assert!(
        detail.contains("server log"),
        "the curated body points at the diagnosis path (work#2236): {body}"
    );
}

#[tokio::test]
async fn multiple_snapshot_repositories_are_refused_with_a_named_conflict() {
    let workspace = tempdir().unwrap();
    let (_temp, settings, storage_dir) = temp_storage_settings();
    let app =
        fabro_server::test_support::build_test_router(test_app_state_with_options(settings, 5));
    let run_id = create_run(&app, workspace.path()).await;
    plant_snapshot_repository(&storage_dir, &run_id, "invocation-0-scope-0.git");
    plant_snapshot_repository(&storage_dir, &run_id, "invocation-1-scope-0.git");

    let response = get_snapshot(&app, &run_id).await;
    let body = response_json(
        response,
        StatusCode::CONFLICT,
        format!("GET /api/v1/runs/{run_id}/snapshot"),
    )
    .await;
    assert!(
        body["errors"][0]["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("multiple snapshot repositories"),
        "expected the multi-scope conflict, got {body}"
    );
}

// ---- work#1946: the quiet-cause trail -------------------------------------

/// A deterministic pseudo-random stream git cannot deflate away: the packed
/// bundle stays in the hundreds of KB, far past one body-stream chunk, so
/// the mid-stream abandonment test's first read can never cover the whole
/// bundle.
fn incompressible_payload() -> Vec<u8> {
    let size = 256 * 1024;
    let mut payload = Vec::with_capacity(size);
    let mut state = 0x2A5F_1E3B_u64;
    while payload.len() < size {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        payload.extend_from_slice(&state.to_le_bytes());
    }
    payload
}

/// Plants the double-lap shape of work#1946's run: one snapshot repository
/// whose branch carries TWO checkpoint generations — lap 1's work, then
/// lap 2's re-implementation on top of it — with an incompressible payload
/// keeping the exported bundle large. Returns
/// `(snapshots dir, lap-1 sha, head sha)`.
fn plant_double_lap_snapshot_repository(
    storage_dir: &Path,
    run_id: &str,
) -> (PathBuf, String, String) {
    let source = tempdir().expect("source tempdir creates");
    let source_path = source.path().to_path_buf();
    git(&source_path, &["init", "-q", "-b", "fabro/run/test"]);
    git(&source_path, &["config", "user.email", "test@fabro.sh"]);
    git(&source_path, &["config", "user.name", "Snapshot Test"]);
    // Lap 1: the first implementation, checkpoint-published.
    std::fs::write(source_path.join("work.txt"), "lap 1 implementation\n")
        .expect("fixture file writes");
    std::fs::write(source_path.join("payload.bin"), incompressible_payload())
        .expect("fixture payload writes");
    git(&source_path, &["add", "."]);
    git(&source_path, &["commit", "-q", "-m", "lap 1 checkpoint"]);
    let lap1 = git(&source_path, &["rev-parse", "HEAD"]);
    // Lap 2: the re-implementation after lap 1's empty-checkpoint incident.
    std::fs::write(source_path.join("work.txt"), "lap 2 re-implementation\n")
        .expect("fixture file writes");
    git(&source_path, &["add", "."]);
    git(&source_path, &["commit", "-q", "-m", "lap 2 checkpoint"]);
    let head = git(&source_path, &["rev-parse", "HEAD"]);

    let run_id: RunId = run_id.parse().expect("run id parses");
    let snapshots = Storage::new(storage_dir)
        .run_scratch(&run_id)
        .root()
        .join("petri")
        .join("snapshots");
    std::fs::create_dir_all(&snapshots).expect("snapshots directory creates");
    let bare = snapshots.join("invocation-0-scope-0.git");
    let output = Command::new("git")
        .args(["clone", "-q", "--bare"])
        .arg(&source_path)
        .arg(&bare)
        .output()
        .expect("git clone runs");
    assert!(
        output.status.success(),
        "git clone --bare failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // One pack is the objects' only home, whatever the source's layout.
    git(&bare, &["repack", "-a", "-d", "-q"]);
    (snapshots, lap1, head)
}

#[derive(Clone, Debug)]
struct CapturedTracingEvent {
    fields: Vec<(String, String)>,
}

#[derive(Default)]
struct CaptureVisitor {
    fields: Vec<(String, String)>,
}

impl Visit for CaptureVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.fields
            .push((field.name().to_string(), format!("{value:?}")));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.fields
            .push((field.name().to_string(), value.to_string()));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.fields
            .push((field.name().to_string(), value.to_string()));
    }
}

/// Captures the snapshot handler's tracing events (any level) while the
/// guard lives — the assertion seam for the work#1946 ERROR-row pins,
/// mirroring the unit-test side's `capture_server_logs_matching` but scoped
/// to this door's module target.
fn capture_snapshot_handler_logs() -> (
    tracing::subscriber::DefaultGuard,
    Arc<Mutex<Vec<CapturedTracingEvent>>>,
) {
    struct SnapshotCaptureLayer {
        events: Arc<Mutex<Vec<CapturedTracingEvent>>>,
    }

    impl<S: Subscriber> Layer<S> for SnapshotCaptureLayer {
        fn on_event(&self, event: &TracingEvent<'_>, _ctx: SubscriberContext<'_, S>) {
            if event.metadata().target() != "fabro_server::server::handler::run_snapshot" {
                return;
            }
            let mut visitor = CaptureVisitor::default();
            event.record(&mut visitor);
            self.events
                .lock()
                .expect("captured log events lock poisoned")
                .push(CapturedTracingEvent {
                    fields: visitor.fields,
                });
        }
    }

    let events = Arc::new(Mutex::new(Vec::new()));
    let subscriber = Registry::default().with(SnapshotCaptureLayer {
        events: Arc::clone(&events),
    });
    let guard = subscriber::set_default(subscriber);
    (guard, events)
}

fn captured_field<'a>(event: &'a CapturedTracingEvent, name: &str) -> Option<&'a str> {
    event
        .fields
        .iter()
        .find_map(|(field_name, value)| (field_name == name).then_some(value.as_str()))
}

/// The quiet-cause class of work#1946: the peer resets the stream
/// mid-transfer (the production client saw "stream error received:
/// unexpected internal error encountered") and hyper DROPS the body without
/// polling it again — no read error ever fires, so the only server-side
/// trail is the drop guard's ERROR row. Abandoning the body partway must
/// leave exactly that row, naming the run and the body-stream stage.
#[tokio::test]
async fn a_mid_stream_abandonment_leaves_an_error_row_naming_the_run() {
    let workspace = tempdir().unwrap();
    let (_temp, settings, storage_dir) = temp_storage_settings();
    let app =
        fabro_server::test_support::build_test_router(test_app_state_with_options(settings, 5));
    let run_id = create_run(&app, workspace.path()).await;
    let (_snapshots, _lap1, _head) = plant_double_lap_snapshot_repository(&storage_dir, &run_id);

    let (guard, events) = capture_snapshot_handler_logs();
    let response = get_snapshot(&app, &run_id).await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "GET /api/v1/runs/{run_id}/snapshot"
    );
    let expected = response
        .headers()
        .get("x-bundle-bytes")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .expect("the proof header names the whole bundle");

    // Read one chunk, then abandon the body — the transport shape of the
    // production failure: the peer goes away mid-transfer.
    let mut data = response.into_body().into_data_stream();
    let first = data
        .next()
        .await
        .expect("the bundle body starts")
        .expect("the first chunk reads");
    assert!(!first.is_empty(), "the first chunk carries bytes");
    drop(data);
    drop(guard);

    let events = events.lock().expect("captured log events lock poisoned");
    assert_eq!(
        events.len(),
        1,
        "exactly one ERROR row for the abandoned body: {events:?}"
    );
    let event = &events[0];
    assert_eq!(
        captured_field(event, "run_id").unwrap_or_default(),
        run_id,
        "the row names the run: {event:?}"
    );
    assert_eq!(
        captured_field(event, "stage").unwrap_or_default(),
        "body-stream",
        "the row names the bundling stage: {event:?}"
    );
    let sent = captured_field(event, "sent")
        .unwrap_or_default()
        .parse::<u64>()
        .expect("the row names how far the transfer got");
    assert!(
        sent > 0 && sent < expected,
        "the row names the partial size {sent} of {expected}: {event:?}"
    );
    assert_eq!(
        captured_field(event, "expected").unwrap_or_default(),
        expected.to_string(),
        "the row names the complete bundle size: {event:?}"
    );
}

/// The export succeeds for work#1946's run shape — a double implementer lap
/// (lap 1's checkpoint, lap 2's re-implementation on top) on a terminal run:
/// the whole checkpoint chain travels in the bundle, the proof headers
/// describe the received bytes exactly, and the quiet path leaves NO error
/// row (a complete export is not log noise).
#[tokio::test]
async fn the_double_lap_shape_exports_the_whole_checkpoint_chain() {
    let workspace = tempdir().unwrap();
    let (temp, settings, storage_dir) = temp_storage_settings();
    let app =
        fabro_server::test_support::build_test_router(test_app_state_with_options(settings, 5));
    let run_id = create_run(&app, workspace.path()).await;
    let (_snapshots, lap1, head) = plant_double_lap_snapshot_repository(&storage_dir, &run_id);

    let (guard, events) = capture_snapshot_handler_logs();
    let response = get_snapshot(&app, &run_id).await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "GET /api/v1/runs/{run_id}/snapshot"
    );
    let headers = response.headers().clone();
    let body = to_bytes(response.into_body(), 64 * 1024 * 1024)
        .await
        .expect("bundle body reads");
    drop(guard);

    assert_eq!(
        headers
            .get("x-bundle-bytes")
            .and_then(|value| value.to_str().ok()),
        Some(body.len().to_string().as_str()),
        "x-bundle-bytes names the whole bundle"
    );
    assert_eq!(
        headers
            .get("x-bundle-sha256")
            .and_then(|value| value.to_str().ok()),
        Some(format!("{:x}", Sha256::digest(&body)).as_str()),
        "x-bundle-sha256 hashes the whole bundle"
    );

    // The salvage flow recovers BOTH laps: the run branch tip and lap 1's
    // checkpoint beneath it.
    let bundle = temp.path().join("salvage.bundle");
    std::fs::write(&bundle, &body).expect("bundle writes");
    let fetch_root = tempdir().expect("fetch tempdir creates");
    let fetch_repo = fetch_root.path().join("repo");
    std::fs::create_dir_all(&fetch_repo).expect("fetch repo dir creates");
    git(&fetch_repo, &["init", "-q"]);
    git(&fetch_repo, &[
        "fetch",
        "-q",
        bundle.to_string_lossy().as_ref(),
        "refs/*:refs/remotes/run/*",
    ]);
    let recovered = git(&fetch_repo, &[
        "rev-parse",
        "refs/remotes/run/heads/fabro/run/test",
    ]);
    assert_eq!(recovered, head, "the lap-2 tip round-trips");
    let branch = "refs/remotes/run/heads/fabro/run/test";
    git(&fetch_repo, &["merge-base", "--is-ancestor", &lap1, branch]);

    let events = events.lock().expect("captured log events lock poisoned");
    assert!(
        events.is_empty(),
        "a complete export leaves no error row: {events:?}"
    );
}
