//! The orchestration doors (ADR-0039 stage D, denkhaus/work#1107): the
//! verdict write door, the adjudication queue read, and the run
//! observations read — the three surfaces the adjudicator's fast path
//! and agent pass share with their CLI twins (`fabro run mark`,
//! `fabro run queue`, `fabro observation list`).
//!
//! The write door is FOREIGN by design: the caller's own run (from the
//! worker principal) is the WRITER, the path's run is the TARGET — a run
//! writes verdicts about OTHER runs. Which fields a run may write is the
//! declaration of its workflow definition (`[run.grants]`, ADR-0052): the
//! door refuses every write the workflow did not declare. That each field
//! has exactly one declaring workflow per project (ADR-0039 decision 6)
//! is the project's check, not the engine's.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use axum_extra::extract::Query as ExtraQuery;
use chrono::Utc;
use fabro_api::types::{
    GlobalObservation, GlobalObservationList, ObservationManageRequest,
    ObservationManageRequestAction, ObservationManageResponse, ObservationWorkItemLink,
    PaginationMeta, RunMergeResponse, RunObservation, RunObservationList,
    RunOrchestrationMarkRequest, RunOrchestrationMarkResponse, RunQueueEntry,
    RunQueueEntryAcceptance, RunQueueEntryVerdict, RunQueueList, RunResolveResponse,
};
use fabro_store::platform_records::{
    ObservationRecordedRecord, ObservationState, PlatformRecord, PlatformRecordKind,
    PullRequestMergedRecord, RunOrchestrationRecord, StoredPlatformRecord,
};
use fabro_types::settings::run::{MergeStrategy, RunGrantsSettings};
use fabro_types::{
    FailureReason, OrchestrationField, OrchestrationVerdict, Principal, PullRequestLink,
    PullRequestState, RunId, SuccessReason,
};
use futures_util::future::join_all;
use tracing::info;

use super::super::{AppState, run_records};
use super::observation_triage;
use super::observation_triage::{
    LinkedItemResolution, LinkedItemResolver, LinkedItemState, RESOLVE_CONCURRENCY,
};
use crate::error::ApiError;
use crate::principal_middleware::RequiredRunManagementActor;

/// How many runs one queue read returns at most. The queue is the
/// adjudicator's worklist, not an archive walk: a gear that needs more
/// than this per pass has a backlog problem a bigger page will not fix.
const QUEUE_PAGE_LIMIT: u32 = 200;

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/runs/queue", get(list_queue))
        .route("/runs/{id}/orchestration", post(mark_orchestration))
        .route("/runs/{id}/merge", post(merge_run))
        .route("/runs/{id}/resolve", post(resolve_parked_run))
        .route(
            "/runs/{id}/resolution",
            post(super::super::resolution_push::push_run_resolution),
        )
        .route("/runs/{id}/observations", get(list_observations))
        .route("/observations", get(list_global_observations))
        .route("/observations/manage", post(manage_observation))
}

#[derive(Debug, Default, serde::Deserialize)]
struct ObservationFeedQuery {
    category: Option<String>,
    triage:   Option<String>,
    run:      Option<String>,
    q:        Option<String>,
    sort:     Option<String>,
    limit:    Option<u32>,
    page:     Option<u32>,
}

/// The global observations feed: every run's observation records in one
/// server-paged listing, newest first by default. Matching rides the
/// MATERIALIZED triage state (work#1385): the write doors keep the
/// side table current, so the triage filter — page and exact total
/// alike — is SQL (the same shape the category filter rides). The
/// read-time archive rule (work#1372, Option B) rides the same filter
/// and the served states: a run with `lifecycle.archived_at` set has
/// EVERY record derive the terminal `archived` state — the untriaged
/// filter never matches an archived run's records, so the triager
/// sweep and its convergence metric skip dead runs. The bench-origin
/// rule (denkhaus/work#1538) is SQL too: a run labeled
/// `bench=<id>` contributes NO records to the feed — page, total and
/// every filter — so bench specimen runs never reach the triager's
/// worklist and file nothing into the production tracker; the
/// per-run observations door keeps serving them. The
/// RETURNED page re-resolves LIVE: links, item states and the
/// decision rows re-derive per row through the memoized resolver, a
/// filtered page drops rows whose live-derived state no longer matches,
/// and the link colors (denkhaus/work#1298) ride those live states. A
/// filtered total counts the materialized membership — a tracker-side
/// change outside the write doors stays counted until a write touches
/// the record again (the corner the API description names).
async fn list_global_observations(
    _auth: RequiredRunManagementActor,
    State(state): State<Arc<AppState>>,
    ExtraQuery(params): ExtraQuery<ObservationFeedQuery>,
) -> Result<Response, ApiError> {
    let page = params.page.unwrap_or(1).max(1) as usize;
    let page_size = params.limit.unwrap_or(25).clamp(1, 100) as usize;
    let newest_first = !matches!(params.sort.as_deref(), Some("recorded"));
    let run_id = match params.run.as_deref() {
        Some(raw) => Some(
            raw.parse::<RunId>()
                .map_err(|err| ApiError::bad_request(format!("invalid run id '{raw}': {err}")))?,
        ),
        None => None,
    };
    let category = match params.category.as_deref() {
        None => None,
        Some("painpoint") => Some(fabro_types::ObservationCategory::Painpoint),
        Some("note") => Some(fabro_types::ObservationCategory::Note),
        Some("deferred") => Some(fabro_types::ObservationCategory::Deferred),
        Some(other) => {
            return Err(ApiError::bad_request(format!(
                "unknown category '{other}' (painpoint | note | deferred)"
            )));
        }
    };
    let triage_filter = match params.triage.as_deref() {
        None => None,
        Some("none") => Some(ObservationState::None),
        Some("untriaged") => Some(ObservationState::Untriaged),
        Some("filed") => Some(ObservationState::Filed),
        Some("in_progress") => Some(ObservationState::InProgress),
        Some("closed") => Some(ObservationState::Closed),
        Some("reviewed") => Some(ObservationState::Reviewed),
        Some("filing_blocked") => Some(ObservationState::FilingBlocked),
        Some("archived") => Some(ObservationState::Archived),
        Some(other) => {
            return Err(ApiError::bad_request(format!(
                "unknown state '{other}' (none | untriaged | filed | in_progress | closed \
                 | reviewed | filing_blocked | archived)"
            )));
        }
    };

    let store = state.stores.run_summaries.platform_records();
    let offset = (page - 1) * page_size;
    // Page and COUNT share one WHERE: kind, run, text, the category
    // serde fragment AND the materialized triage state — the pager's
    // exact total is SQL semantics (work#1296, work#1385).
    let category_sql = category.map(|category| category.to_string());
    let read_failed = |error| {
        tracing::error!(error = ?error, "global observations read failed");
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Reading the observations feed failed.",
        )
    };
    let (entries, total) = store
        .read_kind_global(
            PlatformRecordKind::ObservationRecorded,
            newest_first,
            page_size,
            offset,
            run_id.as_ref(),
            params.q.as_deref(),
            category_sql.as_deref(),
            triage_filter,
        )
        .await
        .map_err(read_failed)?;
    // The read-time archive rule (work#1372, Option B): the operator
    // archive IS a review decision, so every record of an archived run
    // derives the TERMINAL `archived` state here — a derivation, never a
    // migration. One subset read for the page's DISTINCT runs; a failed
    // read degrades to "none archived" (the SQL filter's overlay already
    // kept the filtered pages and totals honest — only the served state
    // falls back to the live derivation), and the loss is logged.
    let page_runs: Vec<RunId> = {
        let mut runs: Vec<RunId> = entries.iter().map(|(run, _)| *run).collect();
        runs.sort();
        runs.dedup();
        runs
    };
    let archived_runs = match state
        .stores
        .run_summaries
        .archived_runs_among(&page_runs)
        .await
    {
        Ok(archived) => archived,
        Err(error) => {
            tracing::warn!(
                error = ?error,
                runs = page_runs.len(),
                "feed archive overlay read failed; serving the page with live-derived states"
            );
            std::collections::HashSet::new()
        }
    };
    // The page resolver (work#1362/#1363): the tracker half resolves
    // once per DISTINCT item for the whole page, the store halves once
    // per run — the only live resolution a request pays is its own
    // page's.
    let mut resolver = LinkedItemResolver::new(&state);
    let mut links_by_run: HashMap<RunId, Vec<fabro_work::ObservationLink>> = HashMap::new();
    let mut decisions_by_run: HashMap<RunId, HashMap<u64, fabro_work::ObservationDecision>> =
        HashMap::new();
    let mut stages_by_run: HashMap<RunId, HashMap<u64, String>> = HashMap::new();
    let mut observations = Vec::with_capacity(entries.len());
    for (entry_run, stored) in &entries {
        let PlatformRecord::ObservationRecorded(record) = &stored.record else {
            continue;
        };
        let stage = stage_of_seq(&state, &mut stages_by_run, entry_run, stored.seq)
            .await
            .cloned();
        let (links, states) = triage_links_of_seq(
            &state,
            &mut resolver,
            &mut links_by_run,
            entry_run,
            stored.seq,
        )
        .await;
        let decision = decision_of_seq(&state, &mut decisions_by_run, entry_run, stored.seq).await;
        let decision_clock = decision.map(|decision| {
            (
                decision.decision.as_str(),
                decision.decided_at.timestamp_millis(),
            )
        });
        // The archive outranks the links and the decision (work#1372):
        // filings and links written BEFORE the archive stay visible —
        // the wire row still carries them below — while the state reads
        // terminal.
        let triage = if archived_runs.contains(entry_run) {
            ObservationState::Archived
        } else {
            observation_triage::derive_triage(
                record.category,
                &states,
                decision_clock,
                chrono::Utc::now().timestamp_millis(),
            )
        };
        // The live overlay: a materialized-matching row whose LIVE
        // derivation has drifted (an item closed in the tracker since
        // the last write) falls out of the filtered page. An unfiltered
        // page keeps every row — its states are live by definition. The
        // total stays the materialized count — the corner is named, not
        // hidden.
        if triage_filter.is_some_and(|wanted| triage != wanted) {
            continue;
        }
        observations.push(wire_global_observation(
            entry_run, stored, record, triage, stage, links, decision,
        ));
    }
    Ok(Json(GlobalObservationList {
        observations,
        total: total.min(i64::MAX.unsigned_abs()).cast_signed(),
    })
    .into_response())
}

/// One stored observation record as the global feed serves it: the
/// record's body beside its derived triage state, its resolved links
/// and its decision row (the triage block, work#2031).
fn wire_global_observation(
    entry_run: &RunId,
    stored: &StoredPlatformRecord,
    record: &ObservationRecordedRecord,
    triage: ObservationState,
    stage: Option<String>,
    links: Vec<ObservationWorkItemLink>,
    decision: Option<&fabro_work::ObservationDecision>,
) -> GlobalObservation {
    GlobalObservation {
        run_id: entry_run.to_string(),
        workflow_name: None,
        seq: stored.seq.cast_signed(),
        category: record.category,
        text: record.text.clone(),
        recorded_at: chrono::DateTime::from_timestamp_millis(stored.recorded_at.cast_signed()),
        stage,
        state: observation_triage::wire_state(triage),
        linked_work_items: links,
        triage: observation_triage::wire_triage_decision(decision),
    }
}

/// The positioned attribution for the feed (denkhaus/work#1328): which
/// stage a record folded onto, read from the run's projection once per
/// run per request — the same fold the per-run observations view joins
/// on (`StageProjection.observations`). A projection read that fails
/// or misses degrades to an empty map: the row keeps serving, its stage
/// column renders un-attributed (the link-degradation precedent).
async fn stage_of_seq<'a>(
    state: &AppState,
    stages_by_run: &'a mut HashMap<RunId, HashMap<u64, String>>,
    run_id: &RunId,
    seq: u64,
) -> Option<&'a String> {
    if !stages_by_run.contains_key(run_id) {
        let fold = match run_records::projection(state, *run_id).await {
            Ok(Some(projection)) => projection
                .iter_stages()
                .flat_map(|(stage_id, stage)| {
                    stage
                        .observations
                        .iter()
                        .map(|observation| (observation.seq, stage_id.to_string()))
                })
                .collect(),
            Ok(None) => HashMap::new(),
            Err(error) => {
                tracing::warn!(
                    run_id = %run_id,
                    error = ?error,
                    "observation stage attribution read failed; the stage column degrades to \
                     un-attributed"
                );
                HashMap::new()
            }
        };
        stages_by_run.insert(*run_id, fold);
    }
    stages_by_run.get(run_id)?.get(&seq)
}

/// A run's link rows, cached per run for the length of one feed request
/// (work#1296): a run with many records walks its ledger read a single
/// time. A store failure degrades to empty — the feed keeps serving.
async fn run_link_rows<'a>(
    state: &AppState,
    links_by_run: &'a mut HashMap<RunId, Vec<fabro_work::ObservationLink>>,
    run_id: &RunId,
) -> &'a [fabro_work::ObservationLink] {
    if !links_by_run.contains_key(run_id) {
        let links = state
            .work_store()
            .linked_items_for_run(run_id)
            .await
            .unwrap_or_default();
        links_by_run.insert(*run_id, links);
    }
    &links_by_run[run_id]
}

/// One record's resolved links: the link rows of `seq` (store half,
/// cheap) beside the tracker resolution (the expensive half), memoized
/// once per DISTINCT item for the whole request through the resolver and
/// joined concurrently — never one round trip per link row
/// (work#1362/#1363). A record without link rows resolves nothing. The
/// wire links ride beside the states the derivation reads, so the live
/// overlay derives from exactly what the wire shows.
async fn triage_links_of_seq(
    state: &AppState,
    resolver: &mut LinkedItemResolver<'_>,
    links_by_run: &mut HashMap<RunId, Vec<fabro_work::ObservationLink>>,
    run_id: &RunId,
    seq: u64,
) -> (Vec<ObservationWorkItemLink>, Vec<Option<LinkedItemState>>) {
    let run_links = run_link_rows(state, links_by_run, run_id).await;
    let seq_links: Vec<&fabro_work::ObservationLink> =
        run_links.iter().filter(|link| link.seq == seq).collect();
    if seq_links.is_empty() {
        return (Vec::new(), Vec::new());
    }
    // The not-yet-memoized distinct items of this record, resolved in
    // bounded concurrent joins (the RESOLVE_CONCURRENCY bound,
    // work#1379); the resolver's map dedupes across the whole request.
    // Chunked joins keep the result order aligned with `pending` for
    // the zip below.
    let mut pending: Vec<(String, String)> = Vec::new();
    for link in &seq_links {
        let key = (link.project_id.clone(), link.item_key.clone());
        if !resolver.resolved.contains_key(&key) && !pending.contains(&key) {
            pending.push(key);
        }
    }
    let mut resolutions = Vec::with_capacity(pending.len());
    for chunk in pending.chunks(RESOLVE_CONCURRENCY) {
        let part = join_all(chunk.iter().map(|(project_id, item_key)| {
            observation_triage::resolve_linked_item(state, project_id, item_key)
        }))
        .await;
        resolutions.extend(part);
    }
    for (key, resolved) in pending.into_iter().zip(resolutions) {
        resolver.resolved.insert(key, resolved);
    }
    let mut states = Vec::with_capacity(seq_links.len());
    let links = seq_links
        .into_iter()
        .map(|link| {
            let resolution = resolver
                .resolved
                .get(&(link.project_id.clone(), link.item_key.clone()));
            states.push(resolution.and_then(LinkedItemResolution::state));
            let (item_state, item_url, item_state_stale) = match resolution {
                Some(LinkedItemResolution::Resolved(item)) => (
                    Some(LinkedItemState::into_wire(item.state)),
                    Some(item.url.clone()),
                    false,
                ),
                // The read failed — the null state is a degradation the
                // wire must name (denkhaus/work#1364).
                Some(LinkedItemResolution::Stale) => (None, None, true),
                // The tracker answered (not-found), or the record
                // resolved nothing: honest nulls, no staleness.
                _ => (None, None, false),
            };
            ObservationWorkItemLink {
                item_key: link.item_key.clone(),
                linked_at: Some(link.linked_at),
                item_state,
                item_state_stale,
                item_url,
            }
        })
        .collect();
    (links, states)
}

/// One record's decision row (ADR-0044), the full row the wire's triage
/// block rides (work#2031: decision, reason, clock, writer — the
/// derivation reads the decision beside its `decided_at` clock for the
/// park TTL), from the run's cached decision rows — one store read per
/// run for the whole request.
async fn decision_of_seq<'a>(
    state: &AppState,
    decisions_by_run: &'a mut HashMap<RunId, HashMap<u64, fabro_work::ObservationDecision>>,
    run_id: &RunId,
    seq: u64,
) -> Option<&'a fabro_work::ObservationDecision> {
    if !decisions_by_run.contains_key(run_id) {
        let decisions = state
            .work_store()
            .decisions_for_run(run_id)
            .await
            .unwrap_or_default();
        let map = decisions
            .into_iter()
            .map(|decision| (decision.seq, decision))
            .collect();
        decisions_by_run.insert(*run_id, map);
    }
    decisions_by_run.get(run_id)?.get(&seq)
}

/// The triager's decision door (ADR-0044): records one triage decision
/// on one observation record, keyed to its append-only (run, seq)
/// identity. `no_filing` is the first action — the triager judged the
/// friction needs no work item, and the feed derives `reviewed` for the
/// record; a later filing overrides (link rows beat the decision row).
/// `filing_blocked` (work#1585) parks a record whose filing write
/// FAILED (rate limited, 4xx): the decision row lands alone — never a
/// link — and the record derives `filing_blocked` until the park TTL
/// passes, when the derivation re-reads it `untriaged`. Upsert: the
/// latest decision on a record wins. Authorization mirrors
/// the verdict door's chain: user principals write unconditionally, a
/// workflow run only when its workflow declares the `observation_triage`
/// grant (ADR-0052 — the door's twin surfaces are the agent tool
/// `fabro_observation_manage` and the CLI `fabro observation manage`).
async fn manage_observation(
    RequiredRunManagementActor(principal): RequiredRunManagementActor,
    State(state): State<Arc<AppState>>,
    Json(request): Json<ObservationManageRequest>,
) -> Result<Response, ApiError> {
    let run_id: RunId = request.run_id.parse().map_err(|err| {
        ApiError::bad_request(format!("invalid runId '{}': {err}", request.run_id))
    })?;
    let seq = u64::try_from(request.seq).map_err(|_| {
        ApiError::bad_request(format!(
            "seq must be a record's non-negative per-run seq, not {}",
            request.seq
        ))
    })?;
    let reason = request.reason.trim();
    if reason.is_empty() {
        return Err(ApiError::bad_request(
            "the decision reason must not be blank — a decision without a rationale teaches \
             nothing",
        ));
    }
    let decision = request.action.to_string();
    // `link_existing` carries the item half beside the decision: the
    // project scopes the link row, the item key names the already-filed
    // item (dedupe at the link, ADR-0038 decision 5 — never a second
    // item for a finding an item already carries).
    let link_target = match request.action {
        ObservationManageRequestAction::LinkExisting => {
            let project_id = request
                .project_id
                .clone()
                .filter(|id| !id.trim().is_empty());
            let item_key = request
                .item_key
                .clone()
                .filter(|key| !key.trim().is_empty());
            match (project_id, item_key) {
                (Some(project_id), Some(item_key)) => Some((project_id, item_key)),
                _ => {
                    return Err(ApiError::bad_request(
                        "link_existing needs the item half beside the observation half — pass \
                         projectId and itemKey",
                    ));
                }
            }
        }
        // The decision-only actions: neither writes a link. `filing_blocked`
        // (work#1585) parks a record whose filing write FAILED — the
        // decision row lands alone and the derivation owns the park TTL.
        ObservationManageRequestAction::NoFiling
        | ObservationManageRequestAction::FilingBlocked => None,
    };
    let by_run = match principal {
        Principal::User(_) => None,
        Principal::Worker { run_id: writer } => {
            if !grants_for_writer(&state, &writer).await?.observation_triage {
                return Err(ApiError::with_code(
                    StatusCode::FORBIDDEN,
                    "Only users and workflow runs whose workflow declares \
                     `observation_triage = true` under `[run.grants]` write triage decisions \
                     (ADR-0044, ADR-0052)."
                        .to_string(),
                    "triage_manage_not_allowed",
                ));
            }
            Some(writer)
        }
        _ => {
            return Err(ApiError::with_code(
                StatusCode::FORBIDDEN,
                "Only users and workflow runs whose workflow declares `observation_triage = true` under \
                 `[run.grants]` write triage decisions (ADR-0052)."
                    .to_string(),
                "triage_manage_not_allowed",
            ));
        }
    };
    // The target record must exist: the decision keys on the record's
    // append-only identity — a decision for a nonexistent seq is packet
    // drift, not a triage.
    let exists = state
        .stores
        .run_summaries
        .platform_records()
        .read_kind(&run_id, PlatformRecordKind::ObservationRecorded)
        .await
        .map_err(|err| {
            tracing::error!(error = ?err, run_id = %run_id, "observation record read failed");
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Reading the observation record failed.",
            )
        })?
        .iter()
        .any(|stored| stored.seq == seq);
    if !exists {
        return Err(ApiError::with_code(
            StatusCode::NOT_FOUND,
            format!(
                "No observation record {seq} on run {run_id} — the door keys on the record's \
                 append-only identity."
            ),
            "observation_not_found",
        ));
    }
    // The link arm: an existing item takes the finding (dedupe at the
    // link — idempotent, an already-linked pair stays one row; the
    // reason rides the decision row as the durable rationale).
    if let Some((project_id, item_key)) = link_target {
        let project = state
            .work_store()
            .project(&project_id)
            .await
            .map_err(|err| {
                tracing::error!(error = ?err, project_id = %project_id, "work project read failed");
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Reading the work project failed.",
                )
            })?
            .ok_or_else(|| {
                ApiError::with_code(
                    StatusCode::NOT_FOUND,
                    format!("work project '{project_id}' not found"),
                    "work_project_not_found",
                )
            })?;
        let outcome = state
            .work_store()
            .link_observation(&project.project_id, &item_key, &run_id, seq)
            .await
            .map_err(|err| {
                tracing::error!(error = ?err, run_id = %run_id, seq, "triage link write failed");
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Recording the triage link failed.",
                )
            })?;
        // The decision row rides the link (ADR-0044 decision 2: the
        // link is written BESIDE the decision — the rationale stays
        // durable, the upsert keeps latest-wins). The derivation
        // ignores it wherever the link exists (link rows beat the
        // decision row).
        let stored_decision = state
            .work_store()
            .decide_observation(&run_id, seq, &decision, reason, by_run.as_ref())
            .await
            .map_err(|err| {
                tracing::error!(error = ?err, run_id = %run_id, seq, "triage decision write failed");
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Recording the triage decision failed.",
                )
            })?;
        // The write door's materialization (work#1385): both halves of
        // this write landed, so the record's derived state is
        // re-derived once and stored beside the record.
        super::observation_triage::rederive_and_materialize(&state, &run_id, seq).await;
        let outcome_note = match outcome {
            fabro_work::LinkOutcome::Linked => "linked",
            // work#2121: the echo is decisive, not an error-ish aside —
            // the prompt quotes this marker verbatim as the terminal
            // success signal, so the re-deciding loop dies at the read.
            fabro_work::LinkOutcome::AlreadyLinked => {
                "already_linked — idempotent success: the record is already \
                 disposed, never re-issue this link"
            }
        };
        info!(
            run_id = %run_id,
            seq,
            item_key = %item_key,
            by_run = ?by_run,
            outcome = outcome_note,
            "observation triage link recorded"
        );
        return Ok(Json(ObservationManageResponse {
            run_id:     stored_decision.run_id.to_string(),
            seq:        stored_decision.seq.cast_signed(),
            action:     stored_decision.decision,
            reason:     format!("{} ({outcome_note})", stored_decision.reason),
            decided_at: stored_decision.decided_at,
            by_run:     stored_decision.by_run.map(|run| run.to_string()),
            item_key:   Some(item_key),
        })
        .into_response());
    }
    let stored_decision = state
        .work_store()
        .decide_observation(&run_id, seq, &decision, reason, by_run.as_ref())
        .await
        .map_err(|err| {
            tracing::error!(error = ?err, run_id = %run_id, seq, "triage decision write failed");
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Recording the triage decision failed.",
            )
        })?;
    // The write door's materialization (work#1385): the decision write
    // can flip a linkless record between untriaged and reviewed.
    super::observation_triage::rederive_and_materialize(&state, &run_id, seq).await;
    info!(
        run_id = %run_id,
        seq,
        decision,
        by_run = ?stored_decision.by_run,
        "observation triage decision recorded"
    );
    Ok(Json(ObservationManageResponse {
        run_id:     stored_decision.run_id.to_string(),
        seq:        stored_decision.seq.cast_signed(),
        action:     stored_decision.decision,
        reason:     stored_decision.reason,
        decided_at: stored_decision.decided_at,
        by_run:     stored_decision.by_run.map(|run| run.to_string()),
        item_key:   None,
    })
    .into_response())
}

#[derive(Debug, serde::Deserialize)]
struct QueueQuery {
    field:    Option<OrchestrationField>,
    workflow: Option<String>,
    /// Settled-verdict filter (stage E): flips the anti-join — the queue
    /// lists exactly the runs whose latest verdict on the field IS this
    /// value. The closing pass reads `closable = enabled`.
    verdict:  Option<OrchestrationVerdict>,
    /// The other-field requirement (work#1126): `<field>=<verdict>`
    /// restricts the anti-join to runs whose latest verdict on the
    /// NAMED OTHER field IS this verdict — the merger's worklist is
    /// `field=closable` + `requires=merge=enabled`.
    requires: Option<String>,
}

/// Parse the `requires` pair (`<field>=<verdict>`) with teaching
/// refusals: exactly one `=`, both halves known enums, the OTHER field
/// (never the queue's own), and never beside a `verdict` filter (the
/// requirement belongs to the unsettled anti-join only).
fn parse_queue_requirement(
    raw: &str,
    field: OrchestrationField,
    verdict_filter_present: bool,
) -> Result<Option<(OrchestrationField, OrchestrationVerdict)>, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let raw = trimmed;
    if verdict_filter_present {
        return Err(ApiError::with_code(
            StatusCode::BAD_REQUEST,
            "`requires` belongs to the unsettled anti-join — it cannot combine with `verdict` \
             (the settled read flips the join; the requirement has no meaning there)",
            "queue_requires_conflict",
        ));
    }
    let Some((raw_field, raw_verdict)) = raw.split_once('=') else {
        return Err(ApiError::with_code(
            StatusCode::BAD_REQUEST,
            format!(
                "`{raw}` is not a field=verdict pair — the requirement reads, for example, \
                 merge=enabled"
            ),
            "queue_requires_malformed",
        ));
    };
    let other_field: OrchestrationField = serde_json::from_value(serde_json::Value::String(
        raw_field.to_string(),
    ))
    .map_err(|_| {
        ApiError::with_code(
            StatusCode::BAD_REQUEST,
            format!(
                "`{raw_field}` is not an orchestration field — the fields are merge and closable"
            ),
            "queue_requires_unknown_field",
        )
    })?;
    if other_field == field {
        return Err(ApiError::with_code(
            StatusCode::BAD_REQUEST,
            format!(
                "the requirement must name the OTHER field — `{raw_field}` is the queue's own \
                 field (a run settled on it has already left the anti-join)"
            ),
            "queue_requires_same_field",
        ));
    }
    let verdict: OrchestrationVerdict = serde_json::from_value(serde_json::Value::String(
        raw_verdict.to_string(),
    ))
    .map_err(|_| {
        ApiError::with_code(
            StatusCode::BAD_REQUEST,
            format!(
                "`{raw_verdict}` is not a verdict — the requirement accepts enabled or \
                         refused (pending is absence, parked re-enters the queue by itself)"
            ),
            "queue_requires_unknown_verdict",
        )
    })?;
    if !matches!(
        verdict,
        OrchestrationVerdict::Enabled | OrchestrationVerdict::Refused
    ) {
        return Err(ApiError::with_code(
            StatusCode::BAD_REQUEST,
            format!(
                "`{raw_verdict}` is not a settled verdict — the requirement accepts enabled or \
                 refused (pending is absence, parked re-enters the queue by itself)"
            ),
            "queue_requires_not_settled",
        ));
    }
    Ok(Some((other_field, verdict)))
}

/// The adjudication queue: terminal runs whose latest verdict on the
/// field is not settled (pending or parked), optionally narrowed to one
/// workflow's runs — the adjudicator's worklist filter. Each entry is
/// decorated with the work item of the run's latest claim (released
/// claims included): the claim ledger is the run → work-item edge
/// (ADR-0039 stage D part 2).
async fn list_queue(
    _auth: RequiredRunManagementActor,
    State(state): State<Arc<AppState>>,
    Query(query): Query<QueueQuery>,
) -> Response {
    let field = query.field.unwrap_or(OrchestrationField::Merge);
    let requirement = match &query.requires {
        Some(raw) => match parse_queue_requirement(raw, field, query.verdict.is_some()) {
            Ok(requirement) => requirement,
            Err(error) => return error.into_response(),
        },
        None => None,
    };
    // The +1 probe: `has_more` must be honest — a worklist bigger than
    // one page must never read as complete (the fast path would sweep
    // only the first page and route "Queue empty" beside a full
    // backlog).
    //
    // The verdict maps are read BEFORE the queue build: the merge
    // field's plain sweep read computes its pool re-admission set
    // (denkhaus/work#2115) from the same maps the entry decoration
    // reuses below — one read pair serves both.
    let (merge_verdicts, closable_verdicts) =
        match super::super::acceptance::verdict_maps(&state).await {
            Ok(maps) => maps,
            Err(err) => {
                return ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, err.to_string())
                    .into_response();
            }
        };
    // The pool re-admission arm (denkhaus/work#2115): the merge queue
    // admits pool runs (`no_claim_open_item`) that carry an open pull
    // request — the PR anchors the chain post-exit. Only the plain
    // anti-join read (no settled-verdict filter, no other-field
    // requirement): the merger's worklist and the closing pass keep
    // their own joins untouched.
    let pool_readmission_ids =
        if field == OrchestrationField::Merge && query.verdict.is_none() && requirement.is_none() {
            match super::super::acceptance::pool_readmission(
                &state,
                query.workflow.as_deref(),
                (&merge_verdicts, &closable_verdicts),
            )
            .await
            {
                Ok(ids) => ids,
                Err(err) => {
                    return ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, err.to_string())
                        .into_response();
                }
            }
        } else {
            Vec::new()
        };
    let fetched = match query.verdict {
        // The settled-verdict read (stage E): the closing pass's
        // worklist — exactly the runs settled on the named verdict.
        Some(verdict) => {
            state
                .stores
                .run_summaries
                .verdict_queue(
                    field,
                    verdict,
                    query.workflow.as_deref(),
                    QUEUE_PAGE_LIMIT + 1,
                    Utc::now(),
                )
                .await
        }
        None => {
            state
                .stores
                .run_summaries
                .adjudication_queue(
                    field,
                    requirement,
                    query.workflow.as_deref(),
                    QUEUE_PAGE_LIMIT + 1,
                    Utc::now(),
                    &pool_readmission_ids,
                )
                .await
        }
    };
    let fetched = match fetched {
        Ok(runs) => runs,
        Err(err) => {
            return ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, err.to_string())
                .into_response();
        }
    };
    let has_more = usize::try_from(QUEUE_PAGE_LIMIT).is_ok_and(|limit| fetched.len() > limit);
    let runs = if has_more {
        let limit = usize::try_from(QUEUE_PAGE_LIMIT).expect("a page limit that fits a usize");
        fetched[..limit].to_vec()
    } else {
        fetched
    };

    // The verdict map names the parked runs: the queue holds pending and
    // parked entries, and only the parked ones re-entered by escalation.
    // (The maps themselves were read before the queue build — the pool
    // re-admission walk and the entry decoration share the one pair.)
    let verdicts = match field {
        OrchestrationField::Merge => &merge_verdicts,
        OrchestrationField::Closable => &closable_verdicts,
    };
    let run_ids = runs.iter().map(|run| run.id).collect::<Vec<_>>();
    // The decoration carries the claim's item AND project (work#1113):
    // queue consumers read scoped doors (the closure radius) with the
    // claim's own project, never a hardcoded one.
    let claim_by_run = match state.stores.work.latest_claims_of_runs(&run_ids).await {
        Ok(claims) => claims
            .into_iter()
            .map(|claim| (claim.run_id, claim))
            .collect::<HashMap<RunId, fabro_work::WorkClaim>>(),
        Err(err) => {
            return ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, err.to_string())
                .into_response();
        }
    };

    let data = state.decorate_run_summaries(runs).await;
    let mut entries = Vec::with_capacity(data.len());
    for run in data {
        let verdict = match verdicts.get(&run.id) {
            Some(OrchestrationVerdict::Parked) => RunQueueEntryVerdict::Parked,
            Some(OrchestrationVerdict::Enabled) => RunQueueEntryVerdict::Enabled,
            Some(OrchestrationVerdict::Refused) => RunQueueEntryVerdict::Refused,
            Some(OrchestrationVerdict::Verified) => RunQueueEntryVerdict::Verified,
            _ => RunQueueEntryVerdict::Pending,
        };
        let (work_item, project, acceptance) = match claim_by_run.get(&run.id) {
            Some(claim) => {
                // The claimed entry carries the item's acceptance fold
                // (denkhaus/work#1555): re-derived per read, never
                // stored.
                let fold = match super::super::acceptance::item_fold(
                    &state,
                    &claim.project_id,
                    &claim.item_key,
                    (&merge_verdicts, &closable_verdicts),
                )
                .await
                {
                    Ok(fold) => Some(wire_acceptance(fold)),
                    Err(err) => {
                        return ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, err.to_string())
                            .into_response();
                    }
                };
                (
                    Some(claim.item_key.clone()),
                    Some(claim.project_id.clone()),
                    fold,
                )
            }
            None => (None, None, None),
        };
        entries.push(RunQueueEntry {
            work_item,
            project,
            run,
            verdict,
            acceptance,
        });
    }
    Json(RunQueueList {
        data: entries,
        meta: PaginationMeta {
            has_more,
            // The full count is not computed (the +1 probe carries the
            // paging truth; `total` stays absent rather than reporting
            // the page length as the worklist size).
            total: None,
        },
    })
    .into_response()
}

/// The wire acceptance state for a derived one (denkhaus/work#1555):
/// the API type stays the generated enum — no parallel DTO, the same
/// posture as the observation feed's `wire_state`.
fn wire_acceptance(state: fabro_work::AcceptanceState) -> RunQueueEntryAcceptance {
    match state {
        fabro_work::AcceptanceState::NoClaimOpenItem => RunQueueEntryAcceptance::NoClaimOpenItem,
        fabro_work::AcceptanceState::NoClaimClosedItem => {
            RunQueueEntryAcceptance::NoClaimClosedItem
        }
        fabro_work::AcceptanceState::WaitingForMergeVerdict => {
            RunQueueEntryAcceptance::WaitingForMergeVerdict
        }
        fabro_work::AcceptanceState::MergeRefused => RunQueueEntryAcceptance::MergeRefused,
        fabro_work::AcceptanceState::WaitingForClosable => {
            RunQueueEntryAcceptance::WaitingForClosable
        }
        fabro_work::AcceptanceState::VerifiedAwaitingClose => {
            RunQueueEntryAcceptance::VerifiedAwaitingClose
        }
        fabro_work::AcceptanceState::ClosableLanded => RunQueueEntryAcceptance::ClosableLanded,
        fabro_work::AcceptanceState::ClosedUnlanded => RunQueueEntryAcceptance::ClosedUnlanded,
        fabro_work::AcceptanceState::LandedClosed => RunQueueEntryAcceptance::LandedClosed,
    }
}

/// The verdict write door. Authorization is the worker token's chain:
/// the token names the WRITER run, the writer's workflow definition
/// declares the fields its runs may write (`[run.grants]`, ADR-0052).
/// The target run is the path.
async fn mark_orchestration(
    RequiredRunManagementActor(principal): RequiredRunManagementActor,
    State(state): State<Arc<AppState>>,
    Path(target): Path<RunId>,
    Json(request): Json<RunOrchestrationMarkRequest>,
) -> Result<Response, ApiError> {
    let Principal::Worker { run_id: writer } = principal else {
        return Err(ApiError::with_code(
            StatusCode::FORBIDDEN,
            "Only workflow runs write orchestration verdicts. Users read verdicts through the \
             run view.",
            "orchestration_not_allowed",
        ));
    };
    if writer == target {
        return Err(ApiError::with_code(
            StatusCode::FORBIDDEN,
            "A run cannot mark itself — verdicts are written about OTHER runs (ADR-0039 \
             decision 1: a run never judges itself).",
            "orchestration_self_mark",
        ));
    }
    let grants = grants_for_writer(&state, &writer).await?;
    if grants.verdict_fields.is_empty() {
        return Err(ApiError::with_code(
            StatusCode::FORBIDDEN,
            "This run's workflow declares no `verdict_fields` under `[run.grants]` — it writes \
             no verdicts (ADR-0052)."
                .to_string(),
            "orchestration_not_allowed",
        ));
    }
    if !grants.allows_verdict(request.field) {
        return Err(ApiError::with_code(
            StatusCode::FORBIDDEN,
            format!(
                "This run's workflow declares `verdict_fields = {:?}` under `[run.grants]`, \
                 not `{}`.",
                grants.verdict_fields, request.field
            ),
            "orchestration_field_not_owned",
        ));
    }
    if request.verdict == OrchestrationVerdict::Verified
        && request.field != OrchestrationField::Merge
    {
        // The verified park (denkhaus/work#1968) is a MERGE verdict:
        // it says nothing merges because the adjudicator verified the
        // demand already satisfied. On `closable` it would read as a
        // vouch with no claim to vouch for.
        return Err(ApiError::with_code(
            StatusCode::BAD_REQUEST,
            "`verified` is a merge-field verdict — it settles a run whose demand the \
             adjudicator verified already satisfied; `closable` takes enabled, refused, or \
             parked"
                .to_string(),
            "orchestration_verified_not_closable",
        ));
    }

    // The target must exist; `require_projection` settles the projector
    // so the response reflects the verdict this call writes.
    run_records::require_projection(&state, target).await?;

    let record = PlatformRecord::RunOrchestration(RunOrchestrationRecord {
        field:   request.field,
        verdict: request.verdict,
        by_run:  Some(writer),
    });
    let stored = run_records::append(&state, target, record)
        .await
        .map_err(|err| {
            tracing::error!(
                error = ?err,
                target_run_id = %target,
                "orchestration verdict append failed"
            );
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Recording the orchestration verdict failed.",
            )
        })?;
    info!(
        target_run_id = %target,
        writer_run_id = %writer,
        field = %request.field,
        verdict = %request.verdict,
        seq = stored.seq,
        "orchestration verdict recorded"
    );
    Ok(Json(RunOrchestrationMarkResponse {
        run_id:  target.to_string(),
        field:   request.field,
        verdict: request.verdict,
        by_run:  writer.to_string(),
    })
    .into_response())
}

/// The grants the writer run's workflow declared (ADR-0052): read off
/// the writer's stored run spec, where the workflow definition's
/// `[run.grants]` block landed at admission. Every door that acts on
/// behalf of a run checks these — the verdict write door, the merge
/// door, the resolve push door, the triage manage door, and the
/// work-item close door. An unreadable writer is an internal error, not
/// a silent refusal: the token named a run the store cannot see.
pub(in crate::server) async fn grants_for_writer(
    state: &AppState,
    writer: &RunId,
) -> Result<RunGrantsSettings, ApiError> {
    state
        .stores
        .run_summaries
        .load_petri_projection(writer)
        .await
        .map_err(|err| {
            tracing::error!(error = ?err, writer_run_id = %writer, "writer run projection read failed");
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Reading the writer run's projection failed.",
            )
        })?
        .map(|projection| projection.spec.settings.run.grants.clone())
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::FORBIDDEN,
                "The writer run named by the worker token does not exist.",
            )
        })
}

/// The merger's merge door (ADR-0039 stage E): merge the TARGET run's
/// pull request server-side — the technical integration act, the
/// supervisor's merge machinery moved into a door. The authorization
/// chain mirrors the verdict door: the worker token names the WRITER,
/// and the writer's workflow must declare `merge = true` under
/// `[run.grants]` (ADR-0052) — the engine knows no workflow by name,
/// so the declaration is the allowlist, never a slug table. The TARGET
/// must carry a pull request whose latest `merge` verdict is `enabled`
/// — the adjudicator's content verdict; the merger never judges
/// content. This door writes NO verdict (one door, one write): the
/// merger marks `closable` through the verdict door after the merge
/// (and its smoke) settles.
async fn merge_run(
    RequiredRunManagementActor(principal): RequiredRunManagementActor,
    State(state): State<Arc<AppState>>,
    Path(target): Path<RunId>,
) -> Result<Response, ApiError> {
    let Principal::Worker { run_id: writer } = principal else {
        return Err(ApiError::with_code(
            StatusCode::FORBIDDEN,
            "Only workflow runs merge pull requests. Users merge through GitHub.",
            "merge_not_allowed",
        ));
    };
    if writer == target {
        return Err(ApiError::with_code(
            StatusCode::FORBIDDEN,
            "A run cannot merge itself — a run integrates OTHER runs (ADR-0039 decision 1).",
            "merge_self",
        ));
    }
    if !grants_for_writer(&state, &writer).await?.merge {
        return Err(ApiError::with_code(
            StatusCode::FORBIDDEN,
            "Only workflow runs whose workflow declares `merge = true` under `[run.grants]` \
             merge pull requests (ADR-0052)."
                .to_string(),
            "merge_not_allowed",
        ));
    }
    // The target must exist and settle its projection — the PR and the
    // verdict fold read off it.
    let projection = run_records::require_projection(&state, target).await?;
    let Some(record) = projection.pull_request.clone() else {
        return Err(ApiError::with_code(
            StatusCode::CONFLICT,
            "The run carries no pull request — there is nothing to merge. The adjudicator's \
             pass one refuses PR-less runs; the merger never sees one.",
            "merge_no_pull_request",
        ));
    };
    if state
        .stores
        .run_summaries
        .platform_records()
        .latest_verdict_of_run(OrchestrationField::Merge, &target)
        .await
        .map_err(|err| {
            tracing::error!(error = ?err, target_run_id = %target, "merge verdict read failed");
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Reading the run's merge verdict failed.",
            )
        })?
        != Some(OrchestrationVerdict::Enabled)
    {
        return Err(ApiError::with_code(
            StatusCode::FORBIDDEN,
            "The adjudicator has not enabled this run's merge — the merger integrates only \
             merge-enabled runs (ADR-0039 decision 6: the content verdict precedes the \
             technical merge).",
            "merge_not_enabled",
        ));
    }
    // The merge itself: server-side GitHub credentials (the supervisor's
    // machinery — squash, the line's merge shape).
    let creds = super::pull_requests::load_server_github_credentials(&state).await?;
    let github = super::pull_requests::server_github_context(&state, &creds)?;

    // Idempotence (work#1127, the grilled explicit state read): a
    // re-drive of an already-merged pull request answers 200
    // immediately — a crash between the merge and the closable mark
    // must not strand a merged run as a phantom conflict packet. The
    // probe FAILS OPEN: on a read error the merge call itself stays
    // the authority (GitHub answers 405/409 for an already-merged PR
    // only when the state read could not prove it).
    let already_merged_detail =
        match fabro_github::get_pull_request(&github, &record.owner, &record.repo, record.number)
            .await
        {
            Ok(detail) => Some(detail),
            Err(error) => {
                tracing::warn!(
                    error = ?error,
                    target_run_id = %target,
                    pr_number = record.number,
                    "merge door: the idempotence state read failed — proceeding to the merge call"
                );
                None
            }
        };
    if already_merged_detail
        .as_ref()
        .is_some_and(|detail| detail.merged)
    {
        info!(
            target_run_id = %target,
            writer_run_id = %writer,
            pr_number = record.number,
            "run pull request already merged (merger door, idempotent re-drive)"
        );
        record_pull_request_merged(
            &state,
            target,
            &record,
            already_merged_detail.and_then(|detail| detail.merge_commit_sha),
        )
        .await;
        return Ok(Json(RunMergeResponse {
            run_id:       target.to_string(),
            merged:       true,
            pull_request: record.html_url(),
        })
        .into_response());
    }

    let merge = fabro_github::merge_pull_request(
        &github,
        &record.owner,
        &record.repo,
        record.number,
        MergeStrategy::Squash,
    )
    .await;
    match merge {
        Ok(merge_commit_sha) => {
            info!(
                target_run_id = %target,
                writer_run_id = %writer,
                pr_number = record.number,
                "run pull request merged (merger door, squash)"
            );
            record_pull_request_merged(&state, target, &record, merge_commit_sha).await;
            Ok(Json(RunMergeResponse {
                run_id:       target.to_string(),
                merged:       true,
                pull_request: record.html_url(),
            })
            .into_response())
        }
        Err(fabro_github::PullRequestApiError::Conflict { status, body, .. }) => {
            // The typed conflict signal (fabro #1117): the fast path
            // parks the run for the agent pass on exactly this code.
            Err(ApiError::with_code(
                StatusCode::CONFLICT,
                format!("The pull request cannot merge (status {status}): {body}"),
                "merge_conflict",
            ))
        }
        Err(error) => {
            tracing::error!(
                error = ?error,
                target_run_id = %target,
                pr_number = record.number,
                "run pull request merge failed"
            );
            Err(ApiError::with_code(
                StatusCode::BAD_GATEWAY,
                format!("The GitHub merge call failed: {error}"),
                "merge_failed",
            ))
        }
    }
}

/// The run-resolve door (denkhaus/work#2081, following work#2072):
/// settle ANOTHER run's resumable park — a `blocked(parked)`,
/// `blocked(soft_stop)`, or `blocked(quota_rate_limit)` run whose worker
/// has concluded (work#2072 evicted its managed-map entry, so no engine
/// process exists) — to the terminal verdict the target's own recorded
/// conclusion names, without spawning a worker. This is the
/// resume-equivalent verdict (a resumed concluded park terminates with
/// nothing pending, observed live 2026-12-09), delegated to the workflow
/// whose sweep can prove the park settled.
///
/// The authorization chain mirrors the merge door arm by arm: the
/// caller's worker token names the WRITER, a run never resolves itself,
/// and the writer's workflow must declare the `run_resolve` grant
/// (ADR-0052) — the engine knows no workflow by name. The door's own
/// guards: only resumable parks resolve (an already-terminal target
/// answers 200 with `park_settled: false`, the idempotent re-drive a retry
/// needs; every other live shape is a typed 409), no engine process may
/// hold the target, and a park with no recorded conclusion never
/// resolves — the door settles the verdict the run recorded, it never
/// invents one. The sweep-side guard (only parks whose work item CLOSED
/// resolve; open-item parks stay untouched, ADR-0057 semantics) lives
/// with the declaring workflow's scripts.
async fn resolve_parked_run(
    RequiredRunManagementActor(principal): RequiredRunManagementActor,
    State(state): State<Arc<AppState>>,
    Path(target): Path<RunId>,
) -> Result<Response, ApiError> {
    let Principal::Worker { run_id: writer } = principal else {
        return Err(ApiError::with_code(
            StatusCode::FORBIDDEN,
            "Only workflow runs resolve parked runs. Users disposition parks through the run \
             doors.",
            "resolve_not_allowed",
        ));
    };
    if writer == target {
        return Err(ApiError::with_code(
            StatusCode::FORBIDDEN,
            "A run cannot resolve itself — it resolves OTHER runs' parks (denkhaus/work#2081; \
             the self-judgment refusal of the verdict and merge doors).",
            "resolve_self",
        ));
    }
    if !grants_for_writer(&state, &writer).await?.run_resolve {
        return Err(ApiError::with_code(
            StatusCode::FORBIDDEN,
            "Only workflow runs whose workflow declares `run_resolve = true` under \
             `[run.grants]` resolve parked runs (ADR-0052)."
                .to_string(),
            "resolve_not_allowed",
        ));
    }
    // The target must exist and settle its projection — the park shape
    // and the recorded conclusion read off it.
    let projection = run_records::require_projection(&state, target).await?;
    let status = projection.status;
    // Idempotence: a target that is already terminal answers 200 without
    // writing — a retry after a resolved park (or a sweep re-drive of a
    // run that concluded on its own) must never see a failure.
    if status.is_terminal() {
        return Ok(Json(RunResolveResponse {
            run_id:          target.to_string(),
            park_settled:    false,
            terminal_status: status.to_string(),
            by_run:          writer.to_string(),
        })
        .into_response());
    }
    if !status.is_resumable_park() {
        return Err(ApiError::with_code(
            StatusCode::CONFLICT,
            format!(
                "Run {target} is {status} — the resolve door settles only resumable parks \
                 (blocked(parked), blocked(soft_stop), blocked(quota_rate_limit)): runs whose \
                 worker concluded and whose park waits for a disposition. Live and \
                 decision-request runs are never this door's to write."
            ),
            "resolve_not_a_park",
        ));
    }
    // A park holds no engine process (work#2072 evicts the concluded
    // entry at worker exit): a managed-map entry means someone else is
    // driving the run — refuse rather than race them.
    {
        let runs = state.runs.lock().expect("runs lock poisoned");
        if runs.contains_key(&target) {
            return Err(ApiError::with_code(
                StatusCode::CONFLICT,
                format!(
                    "An engine process is still running for run {target} — a managed entry \
                     exists; the resolve door serves only workerless parks."
                ),
                "resolve_engine_running",
            ));
        }
    }
    // The verdict the door settles is the one the target RECORDED: a
    // green conclusion resolves to succeeded, a failed conclusion to the
    // recorded failure's reason. A park with no recorded conclusion (or
    // one the matrix cannot carry, e.g. a terminated classification on a
    // park — fabro-2c4a's category error) never resolves.
    let Some(conclusion) = projection.conclusion.clone() else {
        return Err(ApiError::with_code(
            StatusCode::CONFLICT,
            format!(
                "Run {target} carries no recorded conclusion — the resolve door settles the \
                 verdict the run recorded, never invents one; disposition this park through \
                 the retry or operator doors."
            ),
            "resolve_no_recorded_verdict",
        ));
    };
    let record = if conclusion.status.is_successful() {
        let mut record = run_records::succeeded(SuccessReason::Completed);
        record.source = Some("run_resolve".to_string());
        record.reason = Some(format!(
            "resolved by run {writer} through the run-resolve door (denkhaus/work#2081): the \
             park's recorded green conclusion"
        ));
        record
    } else if let Some(failure) = conclusion.failure.as_ref().filter(|failure| {
        conclusion.status.is_failure() && failure.reason != FailureReason::Terminated
    }) {
        let mut record = run_records::failed(failure.reason, failure.detail.message.clone());
        record.source = Some("run_resolve".to_string());
        record.reason = Some(format!(
            "resolved by run {writer} through the run-resolve door (denkhaus/work#2081): the \
             park's recorded failure"
        ));
        record
    } else {
        return Err(ApiError::with_code(
            StatusCode::CONFLICT,
            format!(
                "Run {target}'s recorded conclusion ({}) names no terminal verdict the door \
                 can settle — the park resolves through a disposition, never an invented one.",
                conclusion.status
            ),
            "resolve_no_recorded_verdict",
        ));
    };
    let settled = record.status.unwrap_or(status);
    run_records::lifecycle(&state, target, record)
        .await
        .map_err(|err| {
            tracing::error!(
                error = ?err,
                target_run_id = %target,
                writer_run_id = %writer,
                "run-resolve door: recording the settlement failed"
            );
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Recording the run's resolution failed.",
            )
        })?;
    info!(
        target_run_id = %target,
        writer_run_id = %writer,
        settled_status = %settled,
        "resumable park resolved to its recorded terminal verdict (run-resolve door)"
    );
    Ok(Json(RunResolveResponse {
        run_id:          target.to_string(),
        park_settled:    true,
        terminal_status: settled.to_string(),
        by_run:          writer.to_string(),
    })
    .into_response())
}

/// Record the merge outcome on the run's stored pull request link
/// (denkhaus/work#1173): a `pull_request.merged` platform record the
/// projection folds onto `pull_request.state`, so the run list — and the
/// board's PR chip — carries the outcome. The merge commit's SHA rides
/// the record when the writer saw it (denkhaus/work#1933): the
/// files-fallback door resolves a deleted branch through the merge
/// commit's second parent. Idempotent: a link already settled `merged`
/// is not re-recorded. A record failure is logged, never a failed
/// response: the merge is a fact on GitHub either way, and the
/// merged-wait's observation is the second writer that recovers the
/// state.
async fn record_pull_request_merged(
    state: &AppState,
    target: RunId,
    record: &PullRequestLink,
    merge_commit_sha: Option<String>,
) {
    if record.state == Some(PullRequestState::Merged) {
        return;
    }
    let record_body =
        PlatformRecord::PullRequestMerged(PullRequestMergedRecord { merge_commit_sha });
    if let Err(err) = run_records::append(state, target, record_body).await {
        tracing::error!(
            error = ?err,
            target_run_id = %target,
            pr_number = record.number,
            "recording the merged pull request state failed"
        );
    }
}

/// A run's observation records in `seq` order: the facts its stages
/// recorded, with the category that routes adjudication (a painpoint
/// forces the agent pass). Each record carries its stage attribution
/// (the projection's positioned fold — `StageProjection.observations`)
/// and its linked work items (the ADR-0038 link join), the two columns
/// the run detail view's observations table renders (denkhaus/work#1098).
async fn list_observations(
    _auth: RequiredRunManagementActor,
    State(state): State<Arc<AppState>>,
    Path(run_id): Path<RunId>,
) -> Result<Response, ApiError> {
    let projection = run_records::require_projection(&state, run_id).await?;
    let records = state
        .stores
        .run_summaries
        .platform_records()
        .read_kind(&run_id, PlatformRecordKind::ObservationRecorded)
        .await
        .map_err(|err| {
            tracing::error!(error = ?err, run_id = %run_id, "run observations read failed");
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Reading the run's observations failed.",
            )
        })?;
    // The positioned attribution: which stage each record folded onto.
    // A record the fold did not place (a positionless server-origin
    // record, e.g. the run-end hook's own friction notes) keeps no
    // stage and renders un-attributed.
    let stage_of_seq: HashMap<u64, String> = projection
        .iter_stages()
        .flat_map(|(stage_id, stage)| {
            stage
                .observations
                .iter()
                .map(|observation| (observation.seq, stage_id.to_string()))
        })
        .collect();
    // The link join (ADR-0038): the work items filed from or backfilled
    // onto each record. A store failure degrades to an empty column —
    // the observations themselves still list (the radius precedent).
    let mut links_of_seq: HashMap<u64, Vec<ObservationWorkItemLink>> = HashMap::new();
    let mut pairs_of_seq: HashMap<u64, Vec<(String, String)>> = HashMap::new();
    match state.work_store().linked_items_for_run(&run_id).await {
        Ok(links) => {
            for link in links {
                let pair = (link.project_id.clone(), link.item_key.clone());
                pairs_of_seq.entry(link.seq).or_default().push(pair);
                links_of_seq
                    .entry(link.seq)
                    .or_default()
                    .push(ObservationWorkItemLink {
                        item_key:         link.item_key,
                        linked_at:        Some(link.linked_at),
                        item_state:       None,
                        item_state_stale: false,
                        item_url:         None,
                    });
            }
        }
        Err(err) => {
            tracing::warn!(
                run_id = %run_id,
                error = ?err,
                "observation link read failed; the linked-item column degrades to empty"
            );
        }
    }
    // The linked items' live states and tracker URLs, resolved once per
    // distinct (project, item) through the per-request resolver
    // (work#1362): closed, open with a live claim (a run is working
    // it), or open. A FAILED read keeps nulls but marks them stale
    // (denkhaus/work#1364); a not-found keeps honest nulls. The same
    // resolutions feed the state derivation beside the wire links, so
    // the served `state` derives from exactly what the wire shows.
    let mut resolver = LinkedItemResolver::new(&state);
    let mut states_of_seq: HashMap<u64, Vec<Option<observation_triage::LinkedItemState>>> =
        HashMap::new();
    for (seq, pairs) in &pairs_of_seq {
        let Some(links) = links_of_seq.get_mut(seq) else {
            continue;
        };
        for (link, (project_id, item_key)) in links.iter_mut().zip(pairs) {
            match resolver.resolve(project_id, item_key).await {
                LinkedItemResolution::Resolved(item) => {
                    states_of_seq
                        .entry(*seq)
                        .or_default()
                        .push(Some(item.state));
                    link.item_state = Some(LinkedItemState::into_wire(item.state));
                    link.item_url = Some(item.url);
                    link.item_state_stale = false;
                }
                LinkedItemResolution::Stale => {
                    states_of_seq.entry(*seq).or_default().push(None);
                    link.item_state = None;
                    link.item_url = None;
                    link.item_state_stale = true;
                }
                LinkedItemResolution::NotFound => {
                    states_of_seq.entry(*seq).or_default().push(None);
                    link.item_state = None;
                    link.item_url = None;
                    link.item_state_stale = false;
                }
            }
        }
    }
    // The decision join (ADR-0044's read side, work#2031): each
    // record's triage decision row — the block the wire carries beside
    // the derived state. A store failure degrades to no decisions at
    // all (the link-degradation precedent): the observations still
    // list, the blocks read all-null, the loss is logged.
    let decisions_of_seq: HashMap<u64, fabro_work::ObservationDecision> =
        match state.work_store().decisions_for_run(&run_id).await {
            Ok(decisions) => decisions
                .into_iter()
                .map(|decision| (decision.seq, decision))
                .collect(),
            Err(err) => {
                tracing::warn!(
                    run_id = %run_id,
                    error = ?err,
                    "observation decision read failed; the triage blocks degrade to nulls"
                );
                HashMap::new()
            }
        };

    let now_ms = chrono::Utc::now().timestamp_millis();
    let observations = records
        .iter()
        .filter_map(|stored| match &stored.record {
            PlatformRecord::ObservationRecorded(record) => {
                let states = states_of_seq.get(&stored.seq).cloned().unwrap_or_default();
                let derived = observation_triage::derive_triage(
                    record.category,
                    &states,
                    decisions_of_seq.get(&stored.seq).map(|decision| {
                        (
                            decision.decision.as_str(),
                            decision.decided_at.timestamp_millis(),
                        )
                    }),
                    now_ms,
                );
                // The read-time archive rule (work#1372): the run's own
                // archive IS the review decision — every record of an
                // archived run reads terminal `archived` here too, the
                // same overlay the global feed applies.
                let triage = if projection.archived_at.is_some() {
                    ObservationState::Archived
                } else {
                    derived
                };
                Some(wire_observation(
                    stored.seq,
                    stored.recorded_at,
                    record,
                    stage_of_seq.get(&stored.seq).cloned(),
                    links_of_seq.get(&stored.seq).cloned().unwrap_or_default(),
                    triage,
                    decisions_of_seq.get(&stored.seq),
                ))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    Ok(Json(RunObservationList { observations }).into_response())
}

/// One stored observation record as the API serves it. The category is
/// the canonical `fabro_types::ObservationCategory` (reused through
/// `with_replacement` — no parallel DTO, no bridge). The `state` is the
/// server's read-time derivation (work#2031 decision 4: the run tab
/// renders it instead of re-deriving client-side); `triage` is the
/// record's decision row as stored (all-null without one).
fn wire_observation(
    seq: u64,
    recorded_at_ms: u64,
    record: &ObservationRecordedRecord,
    stage: Option<String>,
    linked_work_items: Vec<ObservationWorkItemLink>,
    triage: ObservationState,
    decision: Option<&fabro_work::ObservationDecision>,
) -> RunObservation {
    RunObservation {
        seq: seq.cast_signed(),
        category: record.category,
        text: record.text.clone(),
        execution: i64::try_from(record.execution).ok(),
        firing: i64::try_from(record.firing).ok(),
        stage,
        linked_work_items,
        recorded_at: chrono::DateTime::from_timestamp_millis(recorded_at_ms.cast_signed()),
        state: observation_triage::wire_state(triage),
        triage: observation_triage::wire_triage_decision(decision),
    }
}
