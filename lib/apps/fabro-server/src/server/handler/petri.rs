//! The Petri run store over HTTP: the endpoints a run's worker uses to reach
//! the run's Petri records (`fabro_petri::HttpRunStore` is the client). Every
//! endpoint is worker-scoped, and the server answers from the handles
//! `crate::petri_runs::PetriRuns` holds, so the lease and the `(log, seq)`
//! rule are the store's own.
//!
//! Each store error answers with a machine-readable `code`:
//! `petri_run_exists` and `petri_run_leased` (with the holder under
//! `meta.owner`) on `open`, `petri_run_not_found` wherever the run is
//! missing, `petri_stale_owner` and `petri_record_conflict` (with the
//! position under `meta.log` and `meta.seq`) on a write, `petri_read_only`
//! should a reader ever be asked to write, `petri_blob_not_found` on a blob
//! read, and `petri_store_failed` for the backend itself, whose cause goes to
//! the server log and not to the worker.

use std::sync::Arc;

use axum::extract::DefaultBodyLimit;
use axum::routing::{get, post};
use fabro_api::types::{
    PetriAccess, PetriAppendRequest, PetriOpenRequest, PetriOpenResponse, PetriPlatformRecord,
    PetriPlatformRecordAppendRequest, PetriPlatformRecordList, PetriRecord, PetriRecordList,
    PetriReleaseRequest, WriteBlobResponse,
};
use fabro_petri::petri::{Access, Digest, LogId, OwnerId, Record, StoreError};
use fabro_petri::projection::finished_run_status;
use fabro_petri::run_store::{log_id_text, parse_log_id};
use fabro_store::{
    MAX_OBSERVATION_TEXT_CHARS, PlatformRecord, PlatformRecordKind, StagePosition,
    StoredPlatformRecord,
};
use fabro_types::BlobHash;
use serde_json::{Map, Value, json};

use super::super::{
    ApiError, AppState, Bytes, CrossRunWorkerRead, IntoResponse, Json, Query,
    RequireRunGrantedReader, RequireWorkerRunScoped, RequireWorkerRunSegment, Response, Router,
    RunId, State, StatusCode, octet_stream_response, run_records, settle_managed_run_at_finish,
    settle_managed_run_at_terminal_record,
};
use crate::run_files_security::SUPERVISOR_READ_MAX_BYTES;

/// The largest batch of records one append may carry. Petri batches an
/// execution's records per step, and a step's output can be large.
const RECORD_BATCH_BODY_LIMIT: usize = 256 * 1024 * 1024;

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/runs/{id}/petri/open", post(open_run))
        .route("/runs/{id}/petri/release", post(release_run))
        .route(
            "/runs/{id}/petri/logs/{log}/records",
            get(list_records)
                .post(append_records)
                .layer(DefaultBodyLimit::max(RECORD_BATCH_BODY_LIMIT)),
        )
        .route(
            "/runs/{id}/petri/blobs",
            post(write_blob).layer(DefaultBodyLimit::disable()),
        )
        .route("/runs/{id}/petri/blobs/{blobHash}", get(read_blob))
        .route(
            "/runs/{id}/petri/platform-records",
            get(list_platform_records).post(append_platform_record),
        )
}

#[derive(serde::Deserialize)]
struct OwnerQuery {
    owner: String,
}

#[derive(serde::Deserialize)]
struct KindQuery {
    kind: Option<String>,
}

async fn open_run(
    RequireWorkerRunScoped(id): RequireWorkerRunScoped,
    State(state): State<Arc<AppState>>,
    Json(request): Json<PetriOpenRequest>,
) -> Response {
    let access = match (request.access, request.owner) {
        (PetriAccess::Create, Some(owner)) => Access::Create {
            owner: OwnerId::new(owner),
        },
        (PetriAccess::Write, Some(owner)) => Access::Write {
            owner: OwnerId::new(owner),
        },
        (PetriAccess::Read, _) => Access::Read,
        (PetriAccess::Create | PetriAccess::Write, None) => {
            return ApiError::bad_request("`owner` is required to open a Petri run for writing.")
                .into_response();
        }
    };
    match state.petri_runs.open(id, access).await {
        Ok(handle) => Json(PetriOpenResponse {
            locator: handle.locator(),
        })
        .into_response(),
        Err(err) => store_error_response(id, &err),
    }
}

async fn release_run(
    RequireWorkerRunScoped(id): RequireWorkerRunScoped,
    State(state): State<Arc<AppState>>,
    Json(request): Json<PetriReleaseRequest>,
) -> Response {
    state.petri_runs.release(id, &OwnerId::new(request.owner));
    StatusCode::NO_CONTENT.into_response()
}

async fn list_records(
    RequireWorkerRunSegment(id, log): RequireWorkerRunSegment,
    State(state): State<Arc<AppState>>,
) -> Response {
    let Some(log) = parse_log_id(&log) else {
        return unknown_log(&log);
    };
    let reader = match state.petri_runs.reader(id).await {
        Ok(reader) => reader,
        Err(err) => return store_error_response(id, &err),
    };
    let records = match reader.read(&log).await {
        Ok(records) => records,
        Err(err) => return store_error_response(id, &err),
    };
    match records
        .into_iter()
        .map(wire_record)
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(records) => Json(PetriRecordList { records }).into_response(),
        Err(err) => err.into_response(),
    }
}

async fn append_records(
    RequireWorkerRunSegment(id, log): RequireWorkerRunSegment,
    State(state): State<Arc<AppState>>,
    Json(request): Json<PetriAppendRequest>,
) -> Response {
    let Some(log) = parse_log_id(&log) else {
        return unknown_log(&log);
    };
    let records = match request
        .records
        .into_iter()
        .map(stored_record)
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(records) => records,
        Err(err) => return err.into_response(),
    };
    let writer = match state
        .petri_runs
        .writer(id, &OwnerId::new(request.owner))
        .await
    {
        Ok(writer) => writer,
        Err(err) => return store_error_response(id, &err),
    };
    // The view ends the run at Petri's own finish, the moment the record
    // is stored and a pass folds it: the managed run settles first, so a
    // delete that lands while the worker still tears down is not refused.
    if log == LogId::Coordinator {
        if let Some(status) = records.iter().find_map(finished_run_status) {
            settle_managed_run_at_finish(&state, id, status);
        }
    }
    match writer.append(&log, &records).await {
        Ok(()) => {
            // The records are durable; the projection trails them from here.
            state.petri_projector.signal(id);
            StatusCode::NO_CONTENT.into_response()
        }
        Err(err) => store_error_response(id, &err),
    }
}

async fn write_blob(
    RequireWorkerRunScoped(id): RequireWorkerRunScoped,
    State(state): State<Arc<AppState>>,
    Query(query): Query<OwnerQuery>,
    body: Bytes,
) -> Response {
    let writer = match state
        .petri_runs
        .writer(id, &OwnerId::new(query.owner))
        .await
    {
        Ok(writer) => writer,
        Err(err) => return store_error_response(id, &err),
    };
    let digest = match writer.put_blob(&body).await {
        Ok(digest) => digest,
        Err(err) => return store_error_response(id, &err),
    };
    match digest.to_hex().parse::<BlobHash>() {
        Ok(hash) => Json(WriteBlobResponse { hash }).into_response(),
        Err(err) => ApiError::with_code(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("The stored blob's digest is not a blob hash: {err}"),
            "petri_store_failed",
        )
        .into_response(),
    }
}

async fn read_blob(
    RequireWorkerRunSegment(id, blob_hash): RequireWorkerRunSegment,
    State(state): State<Arc<AppState>>,
) -> Response {
    let digest = match blob_hash
        .parse::<BlobHash>()
        .map(|hash| hash.to_string().parse::<Digest>())
    {
        Ok(Ok(digest)) => digest,
        Ok(Err(err)) => return ApiError::bad_request(err.to_string()).into_response(),
        Err(err) => return ApiError::bad_request(err.to_string()).into_response(),
    };
    let reader = match state.petri_runs.reader(id).await {
        Ok(reader) => reader,
        Err(err) => return store_error_response(id, &err),
    };
    match reader.get_blob(digest).await {
        Ok(Some(bytes)) => octet_stream_response(Bytes::from(bytes)),
        Ok(None) => ApiError::with_code(
            StatusCode::NOT_FOUND,
            "The run holds no blob with this digest.",
            "petri_blob_not_found",
        )
        .into_response(),
        Err(err) => store_error_response(id, &err),
    }
}

/// The record kinds the cross-run supervisor reads (ADR-0046): the two
/// `fabro_run_diffs` inventories — each checkpoint's diff and the
/// run-level diff. Every other kind stays the run's own worker's.
const SUPERVISOR_RECORD_KINDS: &[PlatformRecordKind] =
    &[PlatformRecordKind::Checkpoint, PlatformRecordKind::RunDiff];

/// The run's platform records, of one kind when the query names it. The
/// run's own worker reads as before. A cross-run worker token — a
/// supervisor (work#1711) or a run whose workflow declares
/// `run_content_read` (denkhaus/work#2326) — names one of
/// [`SUPERVISOR_RECORD_KINDS`] and gets an answer within the cross-run
/// read bound; the append below stays the run's own worker's.
async fn list_platform_records(
    RequireRunGrantedReader(id): RequireRunGrantedReader,
    cross_run_worker: Option<CrossRunWorkerRead>,
    State(state): State<Arc<AppState>>,
    Query(query): Query<KindQuery>,
) -> Response {
    let kind = match query.kind.as_deref().map(str::parse::<PlatformRecordKind>) {
        Some(Ok(kind)) => Some(kind),
        Some(Err(_)) => {
            let kind = query.kind.as_deref().unwrap_or_default();
            return ApiError::bad_request(format!("`{kind}` is not a platform record kind."))
                .into_response();
        }
        None => None,
    };
    if cross_run_worker.is_some()
        && !kind.is_some_and(|kind| SUPERVISOR_RECORD_KINDS.contains(&kind))
    {
        return cross_run_record_kind_refusal(query.kind.as_deref()).into_response();
    }
    let store = state.stores.run_summaries.platform_records();
    let records = match kind {
        Some(kind) => store.read_kind(&id, kind).await,
        None => store.read(&id).await,
    };
    let records = match records {
        Ok(records) => records,
        Err(err) => return platform_store_error_response(id, &err),
    };
    let records = match records
        .into_iter()
        .map(|stored| wire_platform_record(&stored))
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(records) => records,
        Err(err) => return err.into_response(),
    };
    let list = PetriPlatformRecordList { records };
    if cross_run_worker.is_some() {
        // The records door has no paging form, so an oversized inventory
        // is refused with its cause rather than cut or returned whole.
        let bytes = serde_json::to_vec(&list).unwrap_or_default();
        if bytes.len() > SUPERVISOR_READ_MAX_BYTES {
            return ApiError::with_code(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!(
                    "Refused: the {} record list of run {id} is {} bytes, over the \
                     {}-byte cross-run read cap.",
                    query.kind.as_deref().unwrap_or_default(),
                    bytes.len(),
                    SUPERVISOR_READ_MAX_BYTES
                ),
                "supervisor_read_cap",
            )
            .into_response();
        }
        return (
            StatusCode::OK,
            [("content-type", "application/json")],
            Bytes::from(bytes),
        )
            .into_response();
    }
    Json(list).into_response()
}

/// The cross-run refusal outside the diff record kinds: names what a
/// cross-run token may read, so the caller tells the restriction from
/// run state. The two classes the guards admit — the supervisor
/// capability (ADR-0046) and the caller run's declared `run_content_read`
/// (denkhaus/work#2326) — read the same two kinds.
fn cross_run_record_kind_refusal(kind: Option<&str>) -> ApiError {
    ApiError::forbidden_with_code(
        format!(
            "Access denied: a cross-run token reads only the checkpoint and run.diff records \
             of another run (the fabro_run_diffs inventory); kind {} is the run's own \
             worker's to read.",
            kind.unwrap_or("<the whole record list>")
        ),
        "worker_record_kind_restricted",
    )
}

/// Store one platform record for the run and wake its projector.
async fn append_platform_record(
    RequireWorkerRunScoped(id): RequireWorkerRunScoped,
    State(state): State<Arc<AppState>>,
    Json(request): Json<PetriPlatformRecordAppendRequest>,
) -> Response {
    // The worker derives the terminal record from the engine's verdict
    // and knows nothing of the fold; the fold may have parked the finish
    // it reports (denkhaus/work#2012). The record's status follows the
    // stored projection before it settles the run and is stored.
    let mut record: PlatformRecord = match serde_json::from_value(Value::Object(request.record)) {
        Ok(record) => record,
        Err(err) => {
            return ApiError::bad_request(format!("Invalid platform record: {err}"))
                .into_response();
        }
    };
    if let PlatformRecord::RunLifecycle(lifecycle) = &mut record {
        if lifecycle.transition.is_terminal() {
            if let Some(verdict) = lifecycle.status {
                let (_, followed) = run_records::terminal_record_following_projection(
                    &state,
                    id,
                    verdict,
                    lifecycle.clone(),
                )
                .await;
                *lifecycle = followed;
            }
        }
    }
    // The observation text cap holds at the RAW append boundary, not
    // only in the agent tool (rust-security F2): a worker posting an
    // observation.recorded record directly cannot smuggle transcript
    // sizes into the stream and the stage projection.
    if let PlatformRecord::ObservationRecorded(observation) = &record {
        let char_count = observation.text.trim().chars().count();
        if char_count > MAX_OBSERVATION_TEXT_CHARS {
            return ApiError::bad_request(format!(
                "observation text exceeds the {MAX_OBSERVATION_TEXT_CHARS}-character limit: \
                 {char_count} characters"
            ))
            .into_response();
        }
    }
    let position = match (request.execution, request.firing) {
        (Some(execution), Some(firing)) => Some(StagePosition { execution, firing }),
        _ => None,
    };
    // A terminal lifecycle record ends the run in the view as Petri's
    // finish does, for a worker that ended the run without one: the
    // managed run settles before the record is stored.
    settle_managed_run_at_terminal_record(&state, id, &record);
    let summaries = &state.stores.run_summaries;
    match summaries
        .platform_records()
        .append(&id, &record, position)
        .await
    {
        Ok(stored) => {
            summaries.notify_platform_record(id);
            // The run-end hook's enqueue rides the successful terminal
            // The run-end filing hook is stripped (ADR-0039: the
            // adjudicator owns filing); the terminal append path is
            // bare again.
            // The append door's materialization (work#1385): the store
            // appended the record's initial `untriaged` row
            // transactionally; the re-derivation corrects the rare
            // pre-linked sequence (a user link written before the
            // record existed) and is otherwise a no-op re-read.
            if matches!(record, PlatformRecord::ObservationRecorded(_)) {
                super::observation_triage::rederive_and_materialize(&state, &id, stored.seq).await;
            }
            match wire_platform_record(&stored) {
                Ok(record) => Json(record).into_response(),
                Err(err) => err.into_response(),
            }
        }
        Err(err) => platform_store_error_response(id, &err),
    }
}

/// A stored platform record as the wire carries it.
fn wire_platform_record(stored: &StoredPlatformRecord) -> Result<PetriPlatformRecord, ApiError> {
    let record = serde_json::to_value(&stored.record).map_err(|err| {
        ApiError::with_code(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!(
                "The stored platform record at seq {} does not encode: {err}",
                stored.seq
            ),
            "petri_store_failed",
        )
    })?;
    let Value::Object(record) = record else {
        return Err(ApiError::with_code(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!(
                "The stored platform record at seq {} is not a JSON object.",
                stored.seq
            ),
            "petri_store_failed",
        ));
    };
    Ok(PetriPlatformRecord {
        seq: stored.seq,
        recorded_at: stored.recorded_at,
        record,
        execution: stored.position.map(|position| position.execution),
        firing: stored.position.map(|position| position.firing),
    })
}

fn platform_store_error_response(run_id: RunId, err: &fabro_store::Error) -> Response {
    tracing::error!(
        run_id = %run_id,
        error = ?err,
        "platform record store failed"
    );
    ApiError::with_code(
        StatusCode::INTERNAL_SERVER_ERROR,
        "The platform record store failed; see the server log.",
        "petri_store_failed",
    )
    .into_response()
}

fn unknown_log(log: &str) -> Response {
    ApiError::bad_request(format!(
        "`{log}` is not a Petri log: expected `coordinator`, `resources` or `execution <n>`."
    ))
    .into_response()
}

/// A wire record into the record the store keeps: its JSON, with `seq` and
/// `recorded_at` lifted from it, which must agree with the ones sent
/// beside it.
fn stored_record(wire: PetriRecord) -> Result<Record, ApiError> {
    let record = Record::from_value(Value::Object(wire.record))
        .map_err(|err| ApiError::bad_request(format!("Invalid Petri record: {err}")))?;
    if record.seq != wire.seq || record.recorded_at != wire.recorded_at {
        return Err(ApiError::bad_request(format!(
            "Invalid Petri record: it carries seq {} and recorded_at {}, but was sent as seq {} \
             and recorded_at {}.",
            record.seq, record.recorded_at, wire.seq, wire.recorded_at
        )));
    }
    Ok(record)
}

/// A stored record as the wire carries it. A stored record is always a JSON
/// object; one that is not is the backend's fault.
fn wire_record(record: Record) -> Result<PetriRecord, ApiError> {
    match record.record {
        Value::Object(map) => Ok(PetriRecord {
            seq:         record.seq,
            recorded_at: record.recorded_at,
            record:      map,
        }),
        _ => Err(ApiError::with_code(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!(
                "The stored record at seq {} is not a JSON object.",
                record.seq
            ),
            "petri_store_failed",
        )),
    }
}

/// The store's answer as the worker's client maps it back: a status, a
/// code, and the members the code documents under `meta`.
fn store_error_response(run_id: RunId, err: &StoreError) -> Response {
    let error = match err {
        StoreError::Exists { .. } => {
            ApiError::with_code(StatusCode::CONFLICT, err.to_string(), "petri_run_exists")
        }
        StoreError::NotFound { .. } => ApiError::with_code(
            StatusCode::NOT_FOUND,
            err.to_string(),
            "petri_run_not_found",
        ),
        StoreError::Leased { owner, .. } => ApiError::with_code_and_meta(
            StatusCode::CONFLICT,
            err.to_string(),
            "petri_run_leased",
            members([("owner", json!(owner.as_str()))]),
        ),
        StoreError::StaleOwner => {
            ApiError::with_code(StatusCode::CONFLICT, err.to_string(), "petri_stale_owner")
        }
        StoreError::ReadOnly => {
            ApiError::with_code(StatusCode::CONFLICT, err.to_string(), "petri_read_only")
        }
        StoreError::Conflict { log, seq } => ApiError::with_code_and_meta(
            StatusCode::CONFLICT,
            err.to_string(),
            "petri_record_conflict",
            members([("log", json!(log_id_text(log))), ("seq", json!(seq))]),
        ),
        StoreError::Backend { .. } => {
            tracing::error!(
                run_id = %run_id,
                error = ?err,
                "Petri run store failed"
            );
            ApiError::with_code(
                StatusCode::INTERNAL_SERVER_ERROR,
                "The Petri run store failed; see the server log.",
                "petri_store_failed",
            )
        }
    };
    error.into_response()
}

fn members<const N: usize>(members: [(&str, Value); N]) -> Map<String, Value> {
    members
        .into_iter()
        .map(|(name, value)| (name.to_string(), value))
        .collect()
}
