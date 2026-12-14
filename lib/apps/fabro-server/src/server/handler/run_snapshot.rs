//! `GET /runs/{id}/snapshot` — the read door over a terminal run's snapshot
//! repository: a `git bundle` of all refs (the checkpoints chain plus the run
//! branch), so a salvage never needs an ssh detour onto the host that owns the
//! repository.
//!
//! The bundle is materialized and its exit status checked BEFORE the response
//! headers go out (work#1430): a `git bundle create` failure answers 500 with
//! a curated message instead of a truncated 200. The complete bundle's
//! SHA256 and byte count then ride the response as integrity proof headers,
//! so a transfer cut mid-flight fails the consumer's verification loudly
//! instead of passing as a good export.
//!
//! Every internal failure leaves an ERROR log row naming the run and the
//! bundling stage (work#1946): the transport reports a mid-stream death to
//! the CLIENT (an h2 reset, "stream error received: ... internal error") but
//! hyper simply DROPS the response body when the peer goes away, so a body
//! abandoned mid-transfer left no server-side trail at all — the quiet-cause
//! class the item was filed on. The body stream therefore carries a drop
//! guard that logs when the body ends before the complete bundle was handed
//! over, and every pre-header internal failure logs at ERROR before its 500.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use fabro_types::RunId;
use futures_util::stream::{Stream, StreamExt, unfold};
use sha2::{Digest, Sha256};
use tokio::fs;
use tokio::fs::File;
use tokio::io::AsyncReadExt as _;
use tokio::process::Command as TokioCommand;
use tokio_util::io::ReaderStream;
use tracing::error;

use super::super::AppState;
use crate::error::ApiError;
use crate::principal_middleware::RequireRunScoped;
use crate::server::run_publish::snapshots_dir;

/// Refuse a pathological snapshot repository up front instead of streaming an
/// unbounded bundle. The on-disk size of the bare repository bounds the bundle
/// tightly: a bundle is a repack of the same objects.
const SNAPSHOT_REPOSITORY_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// The integrity proof headers (work#1430): the SHA256 and exact byte count
/// the server computed over the COMPLETE bundle before streaming. A consumer
/// that receives fewer bytes, or bytes that hash differently, knows the
/// transfer was truncated mid-stream and must not trust the bundle.
const BUNDLE_SHA256_HEADER: header::HeaderName = header::HeaderName::from_static("x-bundle-sha256");
const BUNDLE_BYTES_HEADER: header::HeaderName = header::HeaderName::from_static("x-bundle-bytes");

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new().route("/runs/{id}/snapshot", get(get_run_snapshot))
}

async fn get_run_snapshot(
    RequireRunScoped(id): RequireRunScoped,
    State(state): State<Arc<AppState>>,
) -> Response {
    if let Err(err) = state.load_run_projection(&id).await {
        return err.into_response();
    }

    let repositories = match snapshot_repositories(&snapshots_dir(&state, &id)).await {
        Ok(repositories) => repositories,
        Err(error) => {
            error!(
                run_id = %id,
                stage = "repository-discovery",
                error = ?error,
                "run snapshot export failed while discovering the snapshot repository"
            );
            return ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to read the run snapshots directory; see the server log for the \
                 error chain.",
            )
            .into_response();
        }
    };
    if repositories.len() > 1 {
        return ApiError::new(
            StatusCode::CONFLICT,
            "Run has multiple snapshot repositories; snapshot export supports single-workspace \
             runs.",
        )
        .into_response();
    }
    let Some(repository) = repositories.first().cloned() else {
        return ApiError::not_found("Run snapshot not available.").into_response();
    };

    match repository_size_bytes(&repository).await {
        Ok(size) if size > SNAPSHOT_REPOSITORY_MAX_BYTES => {
            return ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!(
                    "Run snapshot repository is {size} bytes, over the \
                     {SNAPSHOT_REPOSITORY_MAX_BYTES} byte export cap."
                ),
            )
            .into_response();
        }
        Ok(_) => {}
        Err(error) => {
            error!(
                run_id = %id,
                stage = "size-measure",
                error = ?error,
                "run snapshot export failed while measuring the snapshot repository"
            );
            return ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to measure the run snapshot repository; see the server log for the \
                 error chain.",
            )
            .into_response();
        }
    }

    // Materialize the bundle into a staging file first: the response only
    // starts once `git bundle create` has succeeded, so a git failure answers
    // 500 with a curated message rather than a truncated 200.
    let staging = match tempfile::Builder::new()
        .prefix("fabro-snapshot-")
        .suffix(".bundle")
        .tempfile()
    {
        Ok(staging) => staging,
        Err(error) => {
            error!(
                run_id = %id,
                stage = "staging-create",
                error = ?error,
                "run snapshot export failed to create the bundle staging file"
            );
            return ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to create the bundle staging file; see the server log for the \
                 error chain.",
            )
            .into_response();
        }
    };

    // git writes through a duplicated handle onto the staging file; the
    // original handle's offset shares that position, so every later read
    // reopens the path instead.
    let bundle_output = match staging.as_file().try_clone() {
        Ok(handle) => handle,
        Err(error) => {
            error!(
                run_id = %id,
                stage = "staging-prepare",
                error = ?error,
                "run snapshot export failed to prepare the bundle staging file"
            );
            return ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to prepare the bundle staging file; see the server log for the \
                 error chain.",
            )
            .into_response();
        }
    };

    let mut command = TokioCommand::new("git");
    command
        .arg("--git-dir")
        .arg(&repository)
        .args(["bundle", "create", "-", "--all"])
        .stdin(Stdio::null())
        .stdout(Stdio::from(bundle_output))
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            error!(
                run_id = %id,
                stage = "bundle-create",
                error = ?error,
                "run snapshot export failed to start git bundle create"
            );
            return ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to start git bundle; see the server log for the error chain.",
            )
            .into_response();
        }
    };
    // Drain stderr to keep the pipe from blocking git; the raw output itself
    // is discarded — it is prohibited material in both the log and the
    // response body (work#2236, the logging strategy's prohibited fields).
    let mut stderr_sink = Vec::new();
    if let Some(mut stderr) = child.stderr.take() {
        let _ = stderr.read_to_end(&mut stderr_sink).await;
    }
    match child.wait().await {
        Ok(status) if status.success() => {}
        Ok(status) => {
            // The 500 body is curated (work#2236): no raw git stderr rides the
            // public response. The log row keeps the exit code only (raw git
            // output stays out of tracing — the logging strategy's
            // prohibited-fields table).
            error!(
                run_id = %id,
                stage = "bundle-create",
                exit_code = status.code(),
                "run snapshot export failed: git bundle create exited non-zero"
            );
            return ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "git bundle create failed; see the server log for the exit status.",
            )
            .into_response();
        }
        Err(error) => {
            error!(
                run_id = %id,
                stage = "bundle-create",
                error = ?error,
                "run snapshot export failed to reap git bundle create"
            );
            return ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "git bundle create could not be reaped; see the server log for the \
                 error chain.",
            )
            .into_response();
        }
    }

    // Hash and size the COMPLETE bundle in one pass: these become the
    // integrity proof the consumer verifies its received bytes against.
    let (bundle_sha256, bundle_bytes) = match hash_staged_bundle(&staging).await {
        Ok(proof) => proof,
        Err(error) => {
            error!(
                run_id = %id,
                stage = "hash",
                error = ?error,
                "run snapshot export failed to hash the staged bundle"
            );
            return ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to hash the staged bundle; see the server log for the error chain.",
            )
            .into_response();
        }
    };

    let reader = match staging.reopen() {
        Ok(reader) => File::from_std(reader),
        Err(error) => {
            error!(
                run_id = %id,
                stage = "reopen",
                error = ?error,
                "run snapshot export failed to reopen the staged bundle"
            );
            return ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to reopen the staged bundle; see the server log for the \
                 error chain.",
            )
            .into_response();
        }
    };

    // A mid-body failure cannot change the already-sent response: log loudly
    // with the run and the partial size, and let the framing (content-length)
    // plus the integrity headers catch it on the consumer side. HTTP trailers
    // are not available on this transport; the header hash covers the case.
    let sent = Arc::new(AtomicU64::new(0));
    let body_sent = Arc::clone(&sent);
    let stream = ReaderStream::new(reader).map(move |chunk| match chunk {
        Ok(bytes) => {
            sent.fetch_add(bytes.len() as u64, Ordering::Relaxed);
            Ok(bytes)
        }
        Err(err) => {
            error!(
                run_id = %id,
                stage = "body-stream",
                sent = sent.load(Ordering::Relaxed),
                error = ?err,
                "snapshot bundle body failed mid-stream; the client must refuse it \
                 against x-bundle-sha256/x-bundle-bytes"
            );
            Err(err)
        }
    });
    // The staged bundle's last handle rides the body: the staging file is
    // deleted exactly when the response body is finished (or abandoned).
    let staging_cleanup = unfold(Some(staging), |staging| async move {
        drop(staging);
        None::<(
            Result<Bytes, std::io::Error>,
            Option<tempfile::NamedTempFile>,
        )>
    });

    // The quiet-cause guard (work#1946): when the peer resets the stream
    // mid-transfer — the h2 "stream error received: ... internal error" the
    // client sees — hyper DROPS the body without polling it again, so the
    // failure otherwise leaves no server-side row. The guard logs an ERROR
    // row the moment the body ends, for any reason, before the complete
    // bundle was handed over; a body that delivered everything stays quiet.
    let body = BodyTrail {
        inner:    Box::pin(stream.chain(staging_cleanup)),
        run_id:   id,
        sent:     body_sent,
        expected: bundle_bytes,
    };

    let mut response = Body::from_stream(body).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    response.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&format!(
            "attachment; filename=\"fabro-snapshot-{id}.bundle\""
        ))
        .expect("run IDs produce valid attachment filenames"),
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response
        .headers_mut()
        .insert(header::CONTENT_LENGTH, HeaderValue::from(bundle_bytes));
    response
        .headers_mut()
        .insert(BUNDLE_BYTES_HEADER, HeaderValue::from(bundle_bytes));
    response.headers_mut().insert(
        BUNDLE_SHA256_HEADER,
        HeaderValue::from_str(&bundle_sha256).expect("hex sha256 is a valid header value"),
    );
    response
}

/// The server-side trail for a response body that dies mid-stream
/// (work#1946). The transport tells the CLIENT (the peer's h2 reset reads
/// as "stream error received: unexpected internal error encountered") but
/// hyper simply drops the body when the peer goes away — the read side of
/// the stream never errors, so without this guard the failure left no
/// server log row at all. The guard fires on drop: if fewer bytes than the
/// hashed bundle's complete size were handed over, an ERROR row names the
/// run, the body-stream stage, and how far the transfer got.
struct BodyTrail<S> {
    inner:    std::pin::Pin<Box<S>>,
    run_id:   RunId,
    sent:     Arc<AtomicU64>,
    expected: u64,
}

impl<S> Stream for BodyTrail<S>
where
    S: Stream<Item = Result<Bytes, std::io::Error>>,
{
    type Item = S::Item;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(cx)
    }
}

impl<S> Drop for BodyTrail<S> {
    fn drop(&mut self) {
        let sent = self.sent.load(Ordering::Relaxed);
        if sent < self.expected {
            error!(
                run_id = %self.run_id,
                stage = "body-stream",
                sent,
                expected = self.expected,
                "run snapshot bundle body ended before the complete bundle was sent"
            );
        }
    }
}

/// SHA256 (hex) and byte count of the staged bundle, read in bounded chunks:
/// the bundle never sits whole in memory.
async fn hash_staged_bundle(staging: &tempfile::NamedTempFile) -> std::io::Result<(String, u64)> {
    let reader = staging.reopen()?;
    let mut reader = File::from_std(reader);
    let mut digest = Sha256::new();
    let mut total = 0_u64;
    let mut buffer = vec![0_u8; 256 * 1024];
    loop {
        let read = reader.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
        total += read as u64;
    }
    Ok((hex::encode(digest.finalize()), total))
}

/// The `*.git` bare snapshot repositories under a run's snapshots directory,
/// in deterministic order. An unreadable directory is a server error, not a
/// missing snapshot: the run exists but its store cannot be inspected. The
/// error text travels back to the caller, which owns the run-scoped ERROR
/// log row (work#1946) and the 500 response.
async fn snapshot_repositories(dir: &Path) -> Result<BTreeSet<PathBuf>, String> {
    let mut entries = match fs::read_dir(dir).await {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(BTreeSet::new());
        }
        Err(err) => return Err(err.to_string()),
    };
    let mut repositories = BTreeSet::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        if path.extension().is_some_and(|extension| extension == "git") && path.is_dir() {
            repositories.insert(path);
        }
    }
    Ok(repositories)
}

/// The on-disk size of the repository, files summed recursively (an explicit
/// stack: a recursive async fn would need boxing for no gain). The error text
/// travels back to the caller, which owns the run-scoped ERROR log row
/// (work#1946) and the 500 response.
async fn repository_size_bytes(dir: &Path) -> Result<u64, String> {
    let mut total = 0;
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let mut entries = fs::read_dir(&dir).await.map_err(|err| err.to_string())?;
        while let Ok(Some(entry)) = entries.next_entry().await {
            let metadata = entry.metadata().await.map_err(|err| err.to_string())?;
            if metadata.is_dir() {
                pending.push(entry.path());
            } else {
                total += metadata.len();
            }
        }
    }
    Ok(total)
}
