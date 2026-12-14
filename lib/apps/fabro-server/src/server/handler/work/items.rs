//! The work-item doors (arch gate 108, denkhaus/work#1937): item CRUD,
//! close, lane, the operator lock, and the view refresh.

use std::collections::HashMap;
use std::str::FromStr as _;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum_extra::extract::Query as ExtraQuery;
use chrono::Utc;
use fabro_api::types::{
    WorkItem as ApiWorkItem, WorkItemBlockRequest, WorkItemCloseRequest, WorkItemCloseResponse,
    WorkItemCreateRequest, WorkItemEdge as ApiWorkItemEdge, WorkItemEdgeListResponse,
    WorkItemLaneRequest, WorkItemListResponse, WorkItemLockRequest, WorkItemPriorityRequest,
    WorkItemRefreshRequest, WorkItemRefreshResponse, WorkItemRelaneRequest, WorkItemRunsList,
    WorkItemUpdateRequest,
};
use fabro_store::platform_records::{PlatformRecord, WorkLandedRecord};
use fabro_types::{RunId, SortDirection};
use fabro_work::{
    AddEdgeOutcome, MaterializedTracker, TrackerProvider, WorkClaim, WorkItem, WorkItemDraft,
    WorkItemFilter, WorkItemSort, WorkItemStateFilter, WorkProject,
};

use super::claims::best_effort_clear_claim;
use super::radius::closure_radius;
use super::{
    api_item, not_found, refuse_worker, require_claim_held_by_run, resolve_caller_project,
    resolve_project, store_error, tracker_failed, tracker_for,
};
use crate::error::ApiError;
use crate::principal_middleware::{RequestAuth, RequiredRunManagementActor};
use crate::server::{AppState, run_records};

/// The stable code of the mandatory-filing-label refusal (work#2026,
/// operator decision 2026-12-07): a create through ANY door that lacks
/// one `prio:p0`-`prio:p4` label and one `type:<t>` label answers 422
/// with this code, and the detail names the missing families.
const FILING_MISSING_MANDATORY_LABELS_CODE: &str = "filing_missing_mandatory_labels";

/// The type-label vocabulary the mandate accepts (work#2026).
const MANDATORY_TYPE_VALUES: [&str; 4] = ["task", "bug", "feature", "epic"];

/// True when the label is one of `prio:p0`-`prio:p4` — exactly one
/// digit 0-4 after the family prefix, so `prio:p12` or `prio:px` does
/// not satisfy the mandate.
fn is_priority_label(label: &str) -> bool {
    match label.strip_prefix("prio:p") {
        Some(rest) => matches!(rest, "0" | "1" | "2" | "3" | "4"),
        None => false,
    }
}

/// True when the label is one of `type:task|bug|feature|epic`.
fn is_type_label(label: &str) -> bool {
    match label.strip_prefix("type:") {
        Some(rest) => MANDATORY_TYPE_VALUES.contains(&rest),
        None => false,
    }
}

/// The mandatory filing labels (work#2026): EVERY work-item create —
/// CLI, engine tool, any future door — carries one priority and one
/// type label among its labels. The check runs on the ASSEMBLED set
/// (project label + caller labels) before any tracker write, and the
/// 422 refusal names the missing families so a client fixes the labels
/// in one round.
fn validate_mandatory_filing_labels(labels: &[String]) -> Result<(), ApiError> {
    let mut missing: Vec<&'static str> = Vec::new();
    if !labels.iter().any(|label| is_priority_label(label)) {
        missing.push("prio");
    }
    if !labels.iter().any(|label| is_type_label(label)) {
        missing.push("type");
    }
    if missing.is_empty() {
        return Ok(());
    }
    Err(ApiError::with_code(
        StatusCode::UNPROCESSABLE_ENTITY,
        format!(
            "filing refused: a work-item create must carry one `prio:p0`-`prio:p4` priority \
             label and one `type:task|bug|feature|epic` type label (work#2026) — missing: {}",
            missing.join(", ")
        ),
        FILING_MISSING_MANDATORY_LABELS_CODE,
    ))
}

pub(in crate::server::handler) async fn list_work_items(
    auth: RequiredRunManagementActor,
    RequestAuth(auth_slot): RequestAuth,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
    ExtraQuery(params): ExtraQuery<WorkItemQuery>,
) -> Result<Response, ApiError> {
    // Workers list their own project's items only — foreign reads are
    // refused, not just foreign writes (denkhaus/work#991, ADR-0019).
    let caller = resolve_caller_project(&state, &auth, &auth_slot, &project_id).await?;
    let project = caller.project();
    let tracker = tracker_for(&state, project).await?;
    // Which states the listing enumerates (work#1476): the default stays
    // OPEN — every pre-#1476 caller's answer, unchanged; `all` is the
    // census read (the friction-score swap). Unknown values are refused
    // loudly, never silently narrowed.
    let state_filter = match params.state.as_deref() {
        None | Some("open") => WorkItemStateFilter::Open,
        Some("closed") => WorkItemStateFilter::Closed,
        Some("all") => WorkItemStateFilter::All,
        Some(other) => {
            return Err(ApiError::bad_request(format!(
                "unknown state '{other}' (open | closed | all)"
            )));
        }
    };
    // The priority filter is an enum, not a free string (work#1669):
    // the value rides the `prio:<priority>` tracker label, so a
    // comma-bearing free-form value would inject labels into the forge
    // query. Refuse everything outside the canonical p0-p3 names — the
    // spec's enum and this gate are the same list.
    if let Some(priority) = params.priority.as_deref() {
        if !matches!(priority, "p0" | "p1" | "p2" | "p3") {
            return Err(ApiError::bad_request(format!(
                "unknown priority '{priority}' (p0 | p1 | p2 | p3)"
            )));
        }
    }
    // The cursor (work#1476) names the page to serve: the previous
    // response's `nextCursor` verbatim, the first page when absent. The
    // token is the 1-based page number — the same walk the tracker
    // provider serves, opaque to the client. It overrides an explicit
    // `page` so a walker can never double-read a page boundary.
    let page = match params.cursor.as_deref().map(str::trim) {
        None | Some("") => params.page.unwrap_or(1).max(1),
        Some(cursor) => match cursor.parse::<u32>() {
            Ok(n) if n >= 1 => n,
            _ => {
                return Err(ApiError::bad_request(
                    "invalid cursor — pass the previous response's nextCursor verbatim, \
                     or omit it for the first page",
                ));
            }
        },
    };
    let page_size = params.limit.unwrap_or(50).clamp(1, 100) as usize;
    // The sort (denkhaus/work#1853): the runs list's `sort` + `direction`
    // pair, plus the `-` prefix as the short form of `direction=desc`
    // (it wins over an explicit `asc`). The column names the filter the
    // materialized view sorts by — over the WHOLE project, before the
    // page is cut — so the door reads ONE page, whatever the sort. An
    // unknown column or direction is refused with the teaching list.
    let (sort, prefix_descending) = match params.sort.as_deref().map(str::trim) {
        None | Some("") => (None, false),
        Some(value) => match value.strip_prefix('-') {
            Some(column) => (Some(parse_sort_column(column)?), true),
            None => (Some(parse_sort_column(value)?), false),
        },
    };
    let direction = match params.direction.as_deref().map(str::trim) {
        None | Some("") => SortDirection::default(),
        Some(value) => match SortDirection::from_str(value) {
            Ok(direction) => direction,
            Err(_) => {
                return Err(ApiError::bad_request(format!(
                    "unknown direction '{}' (asc | desc)",
                    params.direction.as_deref().unwrap_or_default()
                )));
            }
        },
    };
    // The door's default direction is ASCENDING — the pre-#1853 meaning
    // of a bare `updated` or `priority` (oldest / lowest first); the
    // shared type defaults to `Desc` for the runs list.
    let direction = if prefix_descending {
        SortDirection::Desc
    } else if params.direction.as_deref().is_none_or(str::is_empty) {
        SortDirection::Asc
    } else {
        direction
    };
    // The pager's truthful total (denkhaus/work#1296): the tracker's
    // counting read names the number of items the filter matches,
    // independent of paging — the page-window estimate is gone. The
    // materialized view also names the age of the project's view.
    let page = usize::try_from(page).unwrap_or(1);
    let listing = tracker
        .list_with_total(project, WorkItemFilter {
            lane: params.lane,
            limit: page_size,
            query: params.query,
            label: params.label,
            priority: params.priority,
            page,
            state: state_filter,
            sort,
            direction,
        })
        .await
        .map_err(tracker_failed)?;
    // The dependency-edge filters (work#1682): `blocked` keeps only
    // items with an open blocker, `ready` only open items with none —
    // the claimable view. The filter is store-side (the forge cannot
    // see edges), so it applies AFTER the tracker page: the cursor
    // keeps walking full RAW pages (a short served page is not the last
    // one), and `total` answers null while the filter is active — the
    // compound filter has no counting read, and the tracker's total
    // would count items the filter drops.
    let edge_filter = match (params.blocked, params.ready) {
        (Some(true), Some(true)) => {
            return Err(ApiError::bad_request(
                "blocked and ready are mutually exclusive — pick one view",
            ));
        }
        (Some(true), _) => Some(true),
        (_, Some(true)) => Some(false),
        // `blocked=false` / `ready=false` are the unfiltered listing —
        // the flag is opt-in, never a negation.
        _ => None,
    };
    let total = listing.total;
    let raw_len = listing.items.len();
    let items = listing.items;
    let items = if let Some(want_blocked) = edge_filter {
        let edges = state
            .work_store()
            .edges(&project.project_id)
            .await
            .map_err(store_error)?;
        let mut blocker_open: HashMap<String, bool> = HashMap::new();
        let mut blocked_set: std::collections::HashSet<String> = std::collections::HashSet::new();
        for edge in &edges {
            let open = if let Some(open) = blocker_open.get(&edge.blocking_key) {
                *open
            } else {
                let open = tracker
                    .get(project, &edge.blocking_key)
                    .await
                    .ok()
                    .flatten()
                    .is_some_and(|item| item.state == "open");
                blocker_open.insert(edge.blocking_key.clone(), open);
                open
            };
            if open {
                blocked_set.insert(edge.blocked_key.clone());
            }
        }
        items
            .into_iter()
            .filter(|item| blocked_set.contains(&item.item_key) == want_blocked)
            .filter(|item| want_blocked || item.state == "open")
            .collect::<Vec<_>>()
    } else {
        items
    };
    // The served-item read path (work#1488): ONE overlay of the
    // operator-lock badge — the store read happens once for the page.
    let served = served_items(&state, project, items).await?;
    // The next-page cursor (work#1476), the full-page heuristic — on the
    // RAW page length, before the edge filter drops items: with
    // `blocked`/`ready` active a short served page is NOT proof of the
    // last page, so the cursor keeps walking until a short raw page. A
    // page that filled its page size MAY have more (the caller walks
    // until a short page or a null cursor — the `gh --paginate`
    // posture); a short raw page is the last one, whatever the total
    // said.
    let next_cursor = if raw_len == page_size {
        Some(page.saturating_add(1).to_string())
    } else {
        None
    };
    let response = WorkItemListResponse {
        data: served,
        total: if edge_filter.is_some() {
            // No counting read exists for the compound filter — the
            // tracker's total counts items the filter drops. Null is
            // the honest answer (the no-counting-read precedent).
            None
        } else {
            total.map(|total| total.min(i64::MAX.unsigned_abs()).cast_signed())
        },
        next_cursor,
        // The freshness line: the oldest row of the project's view, or
        // null when the provider serves none.
        view_fetched_at: listing.view_fetched_at,
    };
    Ok(Json(response).into_response())
}

/// One sort column of the `sort` query parameter, or the refusal naming
/// every column the list sorts by.
fn parse_sort_column(value: &str) -> Result<WorkItemSort, ApiError> {
    WorkItemSort::from_str(value).map_err(|_| {
        ApiError::bad_request(format!(
            "unknown sort '{value}' ({})",
            WorkItemSort::teaching_list()
        ))
    })
}

#[derive(Debug, Default, serde::Deserialize)]
pub(in crate::server::handler) struct WorkItemQuery {
    lane:      Option<String>,
    limit:     Option<u32>,
    query:     Option<String>,
    /// Raw tracker label name, filtered beside the project/lane labels
    /// (denkhaus/work#1001).
    label:     Option<String>,
    /// Priority name (canonical values `p0`-`p3`), served as the
    /// `prio:<priority>` label beside the project/lane labels
    /// (denkhaus/work#1665).
    priority:  Option<String>,
    /// 1-based results page; `limit` is the page size (denkhaus/work#1001).
    page:      Option<u32>,
    /// Server-side sort column (denkhaus/work#1853): `filed`, `updated`,
    /// `priority`, `title`, `state` or `key`; a `-` prefix inverts.
    /// The tracker filter carries it — the materialized view sorts
    /// before paging. Unknown values are refused with the column list.
    sort:      Option<String>,
    /// Which way `sort` runs (the runs list's `direction`): `asc` or
    /// `desc`. Unset means `asc` here; a `-` prefix wins over it.
    direction: Option<String>,
    /// Which states the listing enumerates: `open` (the default),
    /// `closed`, or `all` — the census read (work#1476).
    state:     Option<String>,
    /// The previous response's opaque next-page token (work#1476);
    /// absent or empty starts at the first page. Overrides `page`.
    cursor:    Option<String>,
    /// Only items with at least one open blocker (work#1682); mutually
    /// exclusive with `ready`.
    blocked:   Option<bool>,
    /// Only open items with no open blocker (work#1682) — the claimable
    /// view; mutually exclusive with `blocked`.
    ready:     Option<bool>,
}

/// One work item by key, including closed items (denkhaus/work#1235):
/// the list's text `query` searches title and body, so a key-addressed
/// fetch needs its own door — the web work view's detail read. The key
/// rides a QUERY parameter: it is opaque (`owner/repo#n`), and a slash
/// inside a path parameter is not routable (the path form 400'd on the
/// encoded slash in the first live proof, 2026-11-10).
#[derive(Debug, serde::Deserialize)]
pub(in crate::server::handler) struct WorkItemGetQuery {
    /// camelCase on the wire (the spec's `itemKey`) — the first
    /// multi-word query param on this surface.
    #[serde(rename = "itemKey")]
    item_key: String,
}

pub(in crate::server::handler) async fn get_work_item(
    auth: RequiredRunManagementActor,
    RequestAuth(auth_slot): RequestAuth,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
    ExtraQuery(query): ExtraQuery<WorkItemGetQuery>,
) -> Result<Response, ApiError> {
    let caller = resolve_caller_project(&state, &auth, &auth_slot, &project_id).await?;
    let project = caller.project();
    let tracker = tracker_for(&state, project).await?;
    let item = tracker
        .get(project, &query.item_key)
        .await
        .map_err(tracker_failed)?
        .ok_or_else(|| ApiError::not_found(format!("work item `{}` not found", query.item_key)))?;
    Ok(Json(served_item(&state, project, item).await?).into_response())
}

/// The linked-runs read (denkhaus/work#1536): the runs that claimed the
/// item over the WHOLE claim history — released and superseded claims
/// included; the claim ledger is the item → runs edge, the same walk
/// the closure radius starts with (ADR-0038) — as canonical run
/// summaries, NEWEST FIRST by each run's creation time. A run whose
/// durable summary row is gone is skipped with a warn, never an error:
/// the summary row is the projection this door serves, and a missing
/// row must not wedge the read (the radius's degrade philosophy).
/// Same authorization and item-existence gate as the detail read.
pub(in crate::server::handler) async fn get_work_item_runs(
    auth: RequiredRunManagementActor,
    RequestAuth(auth_slot): RequestAuth,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
    ExtraQuery(query): ExtraQuery<WorkItemGetQuery>,
) -> Result<Response, ApiError> {
    let caller = resolve_caller_project(&state, &auth, &auth_slot, &project_id).await?;
    let project = caller.project();
    let tracker = tracker_for(&state, project).await?;
    tracker
        .get(project, &query.item_key)
        .await
        .map_err(tracker_failed)?
        .ok_or_else(|| ApiError::not_found(format!("work item `{}` not found", query.item_key)))?;
    let linked = state
        .work_store()
        .runs_for_item(&project.project_id, &query.item_key)
        .await
        .map_err(store_error)?;
    let now = Utc::now();
    let mut summaries = Vec::with_capacity(linked.len());
    for run_id in linked {
        match state.stores.run_summaries.get(&run_id, now).await {
            Ok(Some(summary)) => summaries.push(summary),
            Ok(None) => {
                tracing::warn!(
                    run_id = %run_id,
                    "linked run has no summary row; the runs read skips it"
                );
            }
            Err(error) => {
                tracing::warn!(
                    run_id = %run_id,
                    error = ?error,
                    "linked run summary read failed; the runs read skips it"
                );
            }
        }
    }
    // Newest first: the newest run's badge leads the detail panel. The
    // creation time is the ULID's embedded instant, so two runs claimed
    // in the same millisecond tie — the run id is the deterministic
    // tie-break (a newer ULID sorts higher).
    summaries.sort_by(|left, right| {
        right
            .timestamps
            .created_at
            .cmp(&left.timestamps.created_at)
            .then_with(|| right.id.cmp(&left.id))
    });
    let runs = state.decorate_run_summaries(summaries).await;
    Ok(Json(WorkItemRunsList { runs }).into_response())
}

/// The declared lanes of a project, sorted, for an unknown-lane refusal
/// (the create door's `lane` and the lane-move door share the text).
fn declared_lanes(project: &WorkProject) -> String {
    if project.lane_labels.is_empty() {
        return "none declared".to_string();
    }
    let mut lanes: Vec<&str> = project.lane_labels.keys().map(String::as_str).collect();
    lanes.sort_unstable();
    lanes.join(", ")
}

pub(in crate::server::handler) async fn create_work_item(
    auth: RequiredRunManagementActor,
    RequestAuth(auth_slot): RequestAuth,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
    Json(request): Json<WorkItemCreateRequest>,
) -> Result<Response, ApiError> {
    if request.title.trim().is_empty() {
        return Err(ApiError::bad_request("title must not be empty"));
    }
    if request.body.trim().is_empty() {
        return Err(ApiError::bad_request("body must not be empty"));
    }
    // The observation refs arrive as the canonical type (with_replacement)
    // — no parsing, only the u64→seq identity (ADR-0044: filing IS
    // linking; the links land beside the tracker create below).
    let observations = request.observations;
    let caller = resolve_caller_project(&state, &auth, &auth_slot, &project_id).await?;
    let project = caller.project();
    let tracker = tracker_for(&state, project).await?;
    let mut labels = vec![project.project_label.clone()];
    // The lane choice (denkhaus/work#2154): a present `lane` is a NAME
    // the project declares, resolved to its label server-side — the
    // posture of the lane-move door. An unknown lane is refused, naming
    // the declared lanes, so a typo never files into a lane no gear
    // serves. An absent `lane` adds nothing: the item lands in NO lane
    // (the human-triage backlog) unless the caller's raw labels carry
    // one. One lane per item: a raw lane: family entry contradicting
    // the parameter is refused (the identical label dedups below).
    if let Some(lane) = request.lane.as_deref() {
        let Some(lane_label) = project.lane_labels.get(lane.trim()).cloned() else {
            return Err(ApiError::bad_request(format!(
                "work project {} declares no lane {lane:?} (declared lanes: {})",
                project.project_id,
                declared_lanes(project)
            )));
        };
        if let Some(raw) = request
            .labels
            .iter()
            .find(|label| label.starts_with("lane:") && **label != lane_label)
        {
            return Err(ApiError::bad_request(format!(
                "conflicting lane labels: labels entry '{raw}' contradicts lane '{lane}' \
                 (drop the raw label or align it)"
            )));
        }
        labels.push(lane_label);
    }
    labels.extend(request.labels);
    labels.sort();
    labels.dedup();
    // The mandatory filing labels (work#2026): the assembled set must
    // carry both families — refused before any tracker write.
    validate_mandatory_filing_labels(&labels)?;
    let item = tracker
        .create(project, WorkItemDraft {
            title: request.title,
            body: request.body,
            labels,
        })
        .await
        .map_err(tracker_failed)?;
    // The bench-roundtrip registry (denkhaus/work#2023): an item a
    // bench-originated run files lands in the sweep's worklist, so the
    // work reconciler closes it when the run ends — pass or fail, an
    // aborted probe's roundtrip item is no longer production debris.
    // Production (unlabeled) runs never file a row; the registry write
    // is local SQLite and best-effort (a failed write logs, the create
    // itself stands — the probe's own close still owns the green path).
    if let super::WorkCaller::RunWorker { run_id, .. } = &caller {
        record_bench_filing(&state, &project.project_id, &item.item_key, run_id).await;
    }
    // The link half (ADR-0044): the create door is the worker's only
    // link write — the rows land beside the tracker create, idempotently
    // (an already-linked pair stays one link; dedupe at the link). A
    // link failure fails the REQUEST (the item exists; the caller
    // retries with the same refs and the dedupe keeps the chain whole)
    // — never a silently unlinked filing, the break this door exists to
    // close. Each landed link is a write door of the triage read model
    // (work#1385): the referenced record's derived state re-derives
    // once and materializes beside the record.
    // The decision half (denkhaus/work#2204): the create door writes the
    // filing run's triage decision server-side BESIDE the link —
    // `decision: filed`, the filing run as `by_run`, the clock, and a
    // durable reason naming the item. Parity with the manage door's
    // link_existing block: a filed record's audit trail names who
    // decided, when and why, one path, no second write door to fail. A
    // user-surface filing records no writer run (`by_run` null — the
    // same block, an operator's hand).
    let filed_by_run = match &caller {
        super::WorkCaller::RunWorker { run_id, .. } => Some(*run_id),
        super::WorkCaller::User { .. } => None,
    };
    let filed_reason = format!("filed as {}", item.item_key);
    for reference in observations {
        state
            .work_store()
            .link_observation(
                &project.project_id,
                &item.item_key,
                &reference.run_id,
                reference.seq,
            )
            .await
            .map_err(|err| {
                tracing::error!(
                    error = ?err,
                    item_key = %item.item_key,
                    run_id = %reference.run_id,
                    seq = reference.seq,
                    "observation link write failed at create"
                );
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!(
                        "The work item was created ({}), but linking its observation failed — \
                         retry the same create; the link dedupe keeps the chain whole.",
                        item.item_key
                    ),
                )
            })?;
        // The decision row rides the link (the ADR-0044 order the manage
        // door writes): the upsert is latest-wins and the link beats the
        // decision in the derivation, so the retry after a failed write
        // stays idempotent. A failure fails the REQUEST exactly like the
        // link half — never a silently decisionless filing.
        state
            .work_store()
            .decide_observation(
                &reference.run_id,
                reference.seq,
                super::super::observation_triage::FILED_DECISION,
                &filed_reason,
                filed_by_run.as_ref(),
            )
            .await
            .map_err(|err| {
                tracing::error!(
                    error = ?err,
                    item_key = %item.item_key,
                    run_id = %reference.run_id,
                    seq = reference.seq,
                    "filed decision write failed at create"
                );
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!(
                        "The work item was created ({}), but recording its filed decision \
                         failed — retry the same create; the link dedupe and the decision \
                         upsert keep the chain whole.",
                        item.item_key
                    ),
                )
            })?;
        super::super::observation_triage::rederive_and_materialize(
            &state,
            &reference.run_id,
            reference.seq,
        )
        .await;
    }
    Ok((StatusCode::CREATED, Json(api_item(item))).into_response())
}

/// Record a worker-filed item in the bench-roundtrip registry when its
/// run is bench-originated (denkhaus/work#2023): the run's `bench=<id>`
/// label at create is the origin signal (work#1538). A projection read
/// failure records CONSERVATIVELY — the reconciler's sweep re-verifies
/// the label before it closes anything, so a wrongly recorded
/// production item is never closed, while a missed bench item would be
/// exactly the debris this registry exists to sweep.
async fn record_bench_filing(
    state: &Arc<AppState>,
    project_id: &str,
    item_key: &str,
    run_id: &RunId,
) {
    let bench_origin = match state.load_run_projection(run_id).await {
        Ok(projection) => projection
            .spec
            .labels
            .contains_key(fabro_types::BENCH_ORIGIN_LABEL_KEY),
        Err(_) => true,
    };
    if !bench_origin {
        return;
    }
    if let Err(error) = state
        .work_store()
        .record_run_filed_item(project_id, item_key, run_id)
        .await
    {
        tracing::error!(
            error = ?error,
            project_id,
            item_key,
            run_id = %run_id,
            "bench roundtrip registry write failed; the sweep misses this filing"
        );
    }
}

pub(in crate::server::handler) async fn close_work_item(
    auth: RequiredRunManagementActor,
    RequestAuth(auth_slot): RequestAuth,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
    Json(request): Json<WorkItemCloseRequest>,
) -> Result<Response, ApiError> {
    // A close without evidence is no close — refuse at the boundary for
    // every client (retro finding 2026-10-26), before any store or
    // tracker call.
    if request.reason.trim().is_empty() {
        return Err(ApiError::bad_request(
            "close reason must not be empty — a close carries its evidence",
        ));
    }
    let caller = resolve_caller_project(&state, &auth, &auth_slot, &project_id).await?;
    let project = caller.project();
    // Worker closes (ADR-0039 stage E): a run closes an item only when
    // its workflow declares the `work_item_close` grant (ADR-0052), and
    // only for an item whose claim's run carries `closable: enabled`.
    // The own-claim arm is retired — a run never closes its own item
    // (decision 1); the closing pass is the closer (decision 6). The
    // authorized close LANDS the claim
    // (merge-complete) instead of releasing it.
    let worker_close_claim =
        worker_close_authority(&state, &auth, project, &request.item_key).await?;
    // The closure-radius gate (ADR-0038), blocking half only (work#1434):
    // a claimed item whose BLOCKING radius is open — open work items
    // linked through non-painpoint observations of its runs — is
    // refused; `force` overrides, and the response lists what the
    // override rode over. Painpoint-born links are soft residuals: they
    // ride the response as the residual-pointer note, never the gate.
    // The gate covers BOTH delivery forms (agent run tools and user
    // CLI): it lives in the verb, not in a caller.
    let radius = closure_radius(&state, project, &request.item_key).await?;
    let forced = request.force.unwrap_or(false);
    if !radius.blocking.is_empty() && !forced {
        let listing = radius
            .blocking
            .iter()
            .map(|item| format!("{} ({})", item.item_key, item.title))
            .collect::<Vec<_>>()
            .join("; ");
        tracing::warn!(
            item_key = %request.item_key,
            open_radius = radius.blocking.len(),
            "close refused: the closure radius is open (ADR-0038)"
        );
        return Err(ApiError::with_code(
            StatusCode::CONFLICT,
            format!(
                "item {} has an open closure radius — {} open item(s) are linked to the \
                 observations of its runs: {listing}. Close them first, or retry the close \
                 with force: true to override with this reason",
                request.item_key,
                radius.blocking.len()
            ),
            "close_radius_open",
        ));
    }
    if !radius.blocking.is_empty() && forced {
        // The override is the HUMAN surface (rust-security F1, sprint-70
        // gate): the tool client pins force=false for agents, and the
        // verb refuses the worker principal itself — a run posting
        // {"force": true} directly never bypasses the guardrail the gate
        // exists to make accountable.
        refuse_worker(&auth, "force a close over an open closure radius")?;
    }
    // The close carries the operator/agent verdict, never a prose
    // verdict (work#1776, rolling back work#1552): whether work was
    // done is NOT inferred from the body's prose format — no heading
    // or checkbox read gates this door. The item must exist (404
    // before any tracker or store write); its body is never parsed.
    let tracker = tracker_for(&state, project).await?;
    tracker
        .get(project, &request.item_key)
        .await
        .map_err(tracker_failed)?
        .ok_or_else(|| not_found("work item", &request.item_key))?;
    tracker
        .close(project, &request.item_key, &request.reason)
        .await
        .map_err(tracker_failed)?;
    if let Some(claim) = worker_close_claim {
        // The worker close is merge-complete (stage E): the claim
        // LANDS — the supervisor's land path, moved into the door when
        // its merge arms retired. A failed land fails the close loudly;
        // the tracker item is closed, the claim heals through the
        // reconciler's land retry.
        let landed = state
            .work_store()
            .land(&claim.claim_id, claim.pr_url.as_deref())
            .await
            .map_err(store_error)?;
        best_effort_clear_claim(&state, project, &landed).await;
        if let Err(error) = run_records::append(
            &state,
            claim.run_id,
            PlatformRecord::WorkLanded(WorkLandedRecord {
                claim_id:   landed.claim_id.clone(),
                project_id: landed.project_id.clone(),
                item_key:   landed.item_key.clone(),
            }),
        )
        .await
        {
            tracing::warn!(
                claim_id = %landed.claim_id,
                run_id = %claim.run_id,
                error = ?error,
                "work item close: land record append failed"
            );
        }
    } else {
        // A closed item releases any live claim (DB first, projection
        // second).
        if let Some(claim) = state
            .work_store()
            .active_claim_for_item(&project.project_id, &request.item_key)
            .await
            .map_err(store_error)?
        {
            state
                .work_store()
                .release(&claim.claim_id, "item closed")
                .await
                .map_err(store_error)?;
            best_effort_clear_claim(&state, project, &claim).await;
        }
    }
    let item = tracker
        .get(project, &request.item_key)
        .await
        .map_err(tracker_failed)?
        .ok_or_else(|| not_found("work item", &request.item_key))?;
    if !radius.blocking.is_empty() {
        tracing::warn!(
            item_key = %request.item_key,
            overridden = radius.blocking.len(),
            "close forced over an open closure radius (ADR-0038); the response lists the items"
        );
    }
    // The residual-pointer note (work#1434): the close rode over soft
    // painpoint- and deferred-born links — name them so the landing is
    // visible, the same evidence discipline the forced override carries.
    if !radius.residual.is_empty() {
        tracing::info!(
            item_key = %request.item_key,
            residual = radius.residual.len(),
            "close passed over soft painpoint/deferred-born radius links (work#1434); the \
             response lists the residual pointers"
        );
    }
    Ok(Json(WorkItemCloseResponse {
        item:              api_item(item),
        overridden_radius: if forced { radius.blocking } else { Vec::new() },
        residual_radius:   radius.residual,
    })
    .into_response())
}

pub(in crate::server::handler) async fn update_work_item(
    auth: RequiredRunManagementActor,
    RequestAuth(auth_slot): RequestAuth,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
    Json(request): Json<WorkItemUpdateRequest>,
) -> Result<Response, ApiError> {
    if request.title.as_deref().map_or("", str::trim).is_empty()
        && request.body.as_deref().map_or("", str::trim).is_empty()
    {
        return Err(ApiError::bad_request(
            "work item update needs a title or a body",
        ));
    }
    let caller = resolve_caller_project(&state, &auth, &auth_slot, &project_id).await?;
    let project = caller.project();
    // Workers edit only items they hold a live claim on — spec
    // corrections happen while the run works the item
    // (denkhaus/work#991).
    require_claim_held_by_run(&state, &caller, &request.item_key).await?;
    let tracker = tracker_for(&state, project).await?;
    let title = request
        .title
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let body = request
        .body
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let item = tracker
        .update(project, &request.item_key, title, body)
        .await
        .map_err(tracker_failed)?;
    Ok(Json(api_item(item)).into_response())
}

/// The general lane move is a USER operation (denkhaus/work#1065): the
/// tranche model's session move. A worker principal is refused before
/// any store or tracker call, so the run tools never carry general lane
/// assignment. The ONE narrow exception lives in [`relane_work_item`]
/// below: since the operator decision of 2026-12-12 (denkhaus/work#2154)
/// a run may move an unambiguously misrouted item — but only to the
/// fixed no-lane + ops placement, never to a lane of its choosing.
pub(in crate::server::handler) async fn lane_work_item(
    auth: RequiredRunManagementActor,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
    Json(request): Json<WorkItemLaneRequest>,
) -> Result<Response, ApiError> {
    if let fabro_types::Principal::Worker { run_id } = &auth.0 {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            format!("lane assignment is a user operation — run {run_id} may not move lanes"),
        ));
    }
    let project = resolve_project(&state, &auth.0, &project_id).await?;
    // Same validation posture as `--lane` on create (the CLI's
    // `lane_label`, and the create door's `lane` parameter): an unknown
    // lane is refused, naming the declared lanes, so a typo never
    // silently unlans the item.
    if let Some(lane) = request.lane.as_deref() {
        if !project.lane_labels.contains_key(lane) {
            return Err(ApiError::bad_request(format!(
                "work project {} declares no lane {lane:?} (declared lanes: {})",
                project.project_id,
                declared_lanes(&project)
            )));
        }
    }
    let tracker = tracker_for(&state, &project).await?;
    let item = tracker
        .set_lane(&project, &request.item_key, request.lane.as_deref())
        .await
        .map_err(tracker_failed)?;
    Ok(Json(api_item(item)).into_response())
}

/// The priority move is a USER operation (denkhaus/work#1414), the
/// lane-move posture: a worker principal is refused before any store
/// or tracker call, so the run tools never carry priority assignment.
/// The 0-4 range is the same validation the create door's `priority`
/// parameter enforces — a priority change after creation no longer
/// requires raw tracker-label surgery that bypasses it.
pub(in crate::server::handler) async fn priority_work_item(
    auth: RequiredRunManagementActor,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
    Json(request): Json<WorkItemPriorityRequest>,
) -> Result<Response, ApiError> {
    if let fabro_types::Principal::Worker { run_id } = &auth.0 {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            format!(
                "priority assignment is a user operation — run {run_id} may not move priorities"
            ),
        ));
    }
    let project = resolve_project(&state, &auth.0, &project_id).await?;
    // The 0-4 range the create door enforces: refuse outside it before
    // the tracker is touched, so the `prio:pN` label family stays
    // well-formed (a `prio:p12` would rank nowhere in the queues).
    if !(0..=4).contains(&request.priority) {
        return Err(ApiError::bad_request(format!(
            "priority must be 0-4 (0 is the highest), got {}",
            request.priority
        )));
    }
    let tracker = tracker_for(&state, &project).await?;
    let priority = u8::try_from(request.priority)
        .expect("the range gate above refused every priority outside 0-4");
    let item = tracker
        .set_priority(&project, &request.item_key, priority)
        .await
        .map_err(tracker_failed)?;
    Ok(Json(api_item(item)).into_response())
}

/// The run re-lane door (denkhaus/work#2154, operator decision
/// 2026-12-12 — the narrow exception to the lane-move posture of
/// denkhaus/work#1065): a run may move an UNAMBIGUOUSLY misrouted item,
/// but the placement is fixed — every lane label comes off and the
/// free-form `ops` topic label goes on, the same route an out-of-repo
/// or deploy-conditioned follow-on files with (PR #955). The request
/// names no lane, so the door cannot become a general lane-move
/// capability: the general surface stays the user's `lane_work_item`.
///
/// What the door enforces, and what it cannot:
/// - LOCK WINS: an operator-locked item answers 409 (`item_locked`) before any
///   tracker write.
/// - TARGET VALIDITY: the placement is the door's constant, not a parameter — a
///   lane typo or an arbitrary lane move is impossible.
/// - AUDIT: the mandatory `evidence` sentence lands as the provenance-marked
///   comment on the item (the write door's marking, denkhaus/work#1753), naming
///   the item, the old lane, the new placement and the evidence.
/// - AMBIGUITY is prompt-side: the door cannot judge whether the item's own
///   text establishes the misroute — that judgment rule lives in the calling
///   workflow's planner prompt; a judgment-call item stays release-only
///   (`fabro_work_release`).
pub(in crate::server::handler) async fn relane_work_item(
    auth: RequiredRunManagementActor,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
    Json(request): Json<WorkItemRelaneRequest>,
) -> Result<Response, ApiError> {
    let item_key = request.item_key.trim();
    if item_key.is_empty() {
        return Err(ApiError::bad_request(
            "itemKey must not be blank; name the misrouted item",
        ));
    }
    let evidence = request.evidence.trim();
    if evidence.is_empty() {
        return Err(ApiError::bad_request(
            "evidence must not be blank: the audit comment needs the sentence that \
             establishes the misroute",
        ));
    }
    let project = resolve_project(&state, &auth.0, &project_id).await?;
    // LOCK WINS: the operator lock is checked before any tracker read
    // or write — a locked item is the operator's disposition, never a
    // run's (the lock door's posture, denkhaus/work#1420).
    if state
        .work_store()
        .locked_items(&project.project_id)
        .await
        .map_err(store_error)?
        .iter()
        .any(|locked| locked == item_key)
    {
        return Err(ApiError::with_code(
            StatusCode::CONFLICT,
            format!(
                "item {item_key} carries an operator lock — a run never re-lanes a locked \
                 item; the lock always wins"
            ),
            "item_locked",
        ));
    }
    let tracker = tracker_for(&state, &project).await?;
    let item = tracker
        .get(&project, item_key)
        .await
        .map_err(tracker_failed)?
        .ok_or_else(|| not_found("work item", item_key))?;
    // The old lane, for the audit comment: every declared lane label
    // the item currently carries (an item carries at most one, but the
    // sentence names what it saw).
    let old_lanes: Vec<&str> = project
        .lane_labels
        .iter()
        .filter(|(_, label)| item.labels.contains(label))
        .map(|(lane, _)| lane.as_str())
        .collect();
    let old_lane_text = if old_lanes.is_empty() {
        "none".to_string()
    } else {
        old_lanes.join(", ")
    };
    // The move: lane labels off (`set_lane(None)`), then the ops topic
    // label on when the item does not carry it yet.
    let mut moved = tracker
        .set_lane(&project, item_key, None)
        .await
        .map_err(tracker_failed)?;
    if !moved
        .labels
        .iter()
        .any(|label| label == fabro_work::OPS_TOPIC_LABEL)
    {
        moved = tracker
            .add_labels(&project, item_key, &[
                fabro_work::OPS_TOPIC_LABEL.to_string()
            ])
            .await
            .map_err(tracker_failed)?;
    }
    // The audit trace: the item's comment channel carries the move —
    // who (the provenance block names the run), what (item, old lane,
    // new placement), why (the caller's evidence sentence).
    let audit = format!(
        "Re-laned to the operator queue: lane(s) {old_lane_text} -> no lane + `{}` label. \
         Evidence: {evidence}",
        fabro_work::OPS_TOPIC_LABEL
    );
    tracker
        .comment(
            &project,
            item_key,
            &super::radius::provenance_marked_body(&audit, &auth.0),
        )
        .await
        .map_err(tracker_failed)?;
    tracing::info!(
        project = %project.project_id,
        item_key = %item_key,
        old_lane = %old_lane_text,
        "run re-lane: item moved to the operator queue (work#2154)"
    );
    Ok(Json(api_item(moved)).into_response())
}

/// The operator lock door (denkhaus/work#1420): `lock` places the lock,
/// `unlock` lifts it. USER operations (the lane-move posture): the lock
/// is the human surface — a worker principal is refused before any store
/// or tracker call, so the run tools never carry it. The lock rides the
/// store's lock table (never a tracker label), so it survives tracker
/// round-trips; the lane stays untouched by both verbs. The lock's
/// enforcement lives in the claim path: the pool filter (the
/// stale-basis-skip layer) and the grant door's refusal.
pub(in crate::server::handler) async fn lock_work_item(
    auth: RequiredRunManagementActor,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
    Json(request): Json<WorkItemLockRequest>,
) -> Result<Response, ApiError> {
    if let fabro_types::Principal::Worker { run_id } = &auth.0 {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            format!("the item lock is a user operation — run {run_id} may not lock items"),
        ));
    }
    let project = resolve_project(&state, &auth.0, &project_id).await?;
    let tracker = tracker_for(&state, &project).await?;
    // The lock names a real item: an unknown key is a 404, not a lock
    // row pointing into the void (the close door's item gate).
    let item = tracker
        .get(&project, &request.item_key)
        .await
        .map_err(tracker_failed)?
        .ok_or_else(|| not_found("work item", &request.item_key))?;
    // Refused while the item carries a live claim (the message names
    // it): the lock is for items no run owns. Idempotent for an
    // already-locked item.
    state
        .work_store()
        .lock_item(&project.project_id, &request.item_key)
        .await
        .map_err(store_error)?;
    tracing::info!(
        project = %project.project_id,
        item_key = %request.item_key,
        "operator lock placed"
    );
    Ok(Json(stamp_lock(api_item(item), true)).into_response())
}

/// The lock door's lift (denkhaus/work#1420): the item becomes grantable
/// again; the lane is untouched. Unlocking an unlocked item succeeds —
/// the response just reports the item unlocked.
pub(in crate::server::handler) async fn unlock_work_item(
    auth: RequiredRunManagementActor,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
    Json(request): Json<WorkItemLockRequest>,
) -> Result<Response, ApiError> {
    if let fabro_types::Principal::Worker { run_id } = &auth.0 {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            format!("the item lock is a user operation — run {run_id} may not unlock items"),
        ));
    }
    let project = resolve_project(&state, &auth.0, &project_id).await?;
    let tracker = tracker_for(&state, &project).await?;
    let item = tracker
        .get(&project, &request.item_key)
        .await
        .map_err(tracker_failed)?
        .ok_or_else(|| not_found("work item", &request.item_key))?;
    let removed = state
        .work_store()
        .unlock_item(&project.project_id, &request.item_key)
        .await
        .map_err(store_error)?;
    tracing::info!(
        project = %project.project_id,
        item_key = %request.item_key,
        removed,
        "operator lock lifted"
    );
    Ok(Json(stamp_lock(api_item(item), false)).into_response())
}

/// The refresh door of the read-view materialization (ADR-0050):
/// force-load from the forge and re-materialize — one item when the
/// body names one, the project's whole universe otherwise. The explicit
/// door for foreign edits made directly at the forge; ordinary reads
/// stay write-invalidated only. User-only: the door spends forge quota,
/// and a run never needs it (its own writes already moved the view).
pub(in crate::server::handler) async fn refresh_work_item_view(
    auth: RequiredRunManagementActor,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
    Json(request): Json<WorkItemRefreshRequest>,
) -> Result<Response, ApiError> {
    if let fabro_types::Principal::Worker { run_id } = &auth.0 {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            format!("the view refresh is a user operation — run {run_id} may not refresh it"),
        ));
    }
    let project = resolve_project(&state, &auth.0, &project_id).await?;
    let item_key = request.item_key.as_deref().map(str::trim);
    if item_key == Some("") {
        return Err(ApiError::bad_request(
            "itemKey must not be blank; omit it to refresh the whole project",
        ));
    }
    let tracker = state
        .materialized_work_tracker(&project)
        .await
        .map_err(|error| {
            tracing::warn!(
                error = ?error,
                project_id = %project.project_id,
                "tracker provider is not available"
            );
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "tracker provider is not available",
            )
        })?;
    let report = match item_key {
        Some(item_key) => tracker.refresh_item(&project, item_key).await,
        None => tracker.refresh_project(&project).await,
    }
    .map_err(tracker_failed)?;
    tracing::info!(
        project = %project.project_id,
        item_key = item_key,
        refreshed = report.refreshed,
        changed = report.changed,
        complete = report.complete,
        "work-item view refreshed"
    );
    // The trailer backfill (work#1682, operator decision 3 of
    // 2026-12-07): the refresh is the one moment the forge truth and
    // the edge table reconcile. The refreshed items' bodies are parsed
    // for exact Blocked-By: trailer lines — today's canonical form —
    // and every named key becomes a native edge, idempotently (a
    // duplicate is a no-op). A trailer naming an unknown key or closing
    // a cycle is logged and skipped: it never fails the refresh, and it
    // never splits the brain — the edge table stays the operating
    // truth.
    let refreshed_items = if let Some(one) = item_key {
        match tracker.get(&project, one).await {
            Ok(Some(item)) => vec![item],
            Ok(None) => Vec::new(),
            Err(error) => {
                tracing::warn!(
                    project = %project.project_id,
                    item_key = one,
                    error = ?error,
                    "backfill skipped: the refreshed item could not be read back"
                );
                Vec::new()
            }
        }
    } else {
        // Page the whole refreshed view (one fixed size, bounded
        // walk) — the backfill reads what the walk re-materialized.
        let mut items = Vec::new();
        let page_size = 100usize;
        for page in 1..=500usize {
            let batch = tracker
                .list(&project, WorkItemFilter {
                    lane: None,
                    limit: page_size,
                    query: None,
                    label: None,
                    priority: None,
                    page,
                    state: WorkItemStateFilter::All,
                    sort: None,
                    direction: SortDirection::default(),
                })
                .await;
            match batch {
                Ok(batch) => {
                    let len = batch.len();
                    items.extend(batch);
                    if len < page_size {
                        break;
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        project = %project.project_id,
                        error = ?error,
                        "backfill stopped early: the refreshed listing failed"
                    );
                    break;
                }
            }
        }
        items
    };
    backfill_blocked_by_trailers(&state, &project, tracker.as_ref(), &refreshed_items).await;
    Ok(Json(WorkItemRefreshResponse {
        refreshed: i64::try_from(report.refreshed).unwrap_or(i64::MAX),
        changed:   i64::try_from(report.changed).unwrap_or(i64::MAX),
        complete:  report.complete,
    })
    .into_response())
}

pub(in crate::server::handler) async fn block_work_item(
    auth: RequiredRunManagementActor,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
    Json(request): Json<WorkItemBlockRequest>,
) -> Result<Response, ApiError> {
    if let fabro_types::Principal::Worker { run_id } = &auth.0 {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            format!("dependency edges are a user operation — run {run_id} may not block items"),
        ));
    }
    let project = resolve_project(&state, &auth.0, &project_id).await?;
    let tracker = tracker_for(&state, &project).await?;
    // The edge keys must name this project's tracker repo: a foreign
    // key would resolve against this repo by bare number — the v1
    // boundary, refused loudly (work#1682, ADR-0058).
    for key in [&request.item_key, &request.blocked_by] {
        if !key_names_tracker_repo(key, &project.tracker_repo) {
            return Err(ApiError::bad_request(format!(
                "item key {key} does not name this project's tracker repo {}; \
                 cross-repo edges land with the stage-2 foreign-key resolver (ADR-0058)",
                project.tracker_repo
            )));
        }
    }
    // Both endpoints name real items: an unknown key is a 404, not an
    // edge row pointing into the void (the close door's item gate).
    for key in [&request.item_key, &request.blocked_by] {
        tracker
            .get(&project, key)
            .await
            .map_err(tracker_failed)?
            .ok_or_else(|| not_found("work item", key))?;
    }
    let outcome = state
        .work_store()
        .add_edge(&project.project_id, &request.item_key, &request.blocked_by)
        .await
        .map_err(|error| {
            let message = error.to_string();
            match error {
                fabro_work::Error::WorkItemEdgeSelfLoop { .. }
                | fabro_work::Error::WorkItemEdgeCycle { .. } => {
                    ApiError::with_code(StatusCode::CONFLICT, message, "work_edge_cycle")
                }
                other => store_error(other),
            }
        })?;
    tracing::info!(
        project = %project.project_id,
        blocked = %request.item_key,
        blocking = %request.blocked_by,
        added = matches!(outcome, AddEdgeOutcome::Added),
        "dependency edge placed"
    );
    let item = tracker
        .get(&project, &request.item_key)
        .await
        .map_err(tracker_failed)?
        .ok_or_else(|| not_found("work item", &request.item_key))?;
    Ok(Json(served_item(&state, &project, item).await?).into_response())
}

/// The dependency-edge door's lift (denkhaus/work#1682): the blocked
/// item becomes grantable again — its OTHER edges, if any, still
/// apply. Removing an absent edge succeeds; the response just reports
pub(in crate::server::handler) async fn unblock_work_item(
    auth: RequiredRunManagementActor,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
    Json(request): Json<WorkItemBlockRequest>,
) -> Result<Response, ApiError> {
    if let fabro_types::Principal::Worker { run_id } = &auth.0 {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            format!("dependency edges are a user operation — run {run_id} may not unblock items"),
        ));
    }
    let project = resolve_project(&state, &auth.0, &project_id).await?;
    let tracker = tracker_for(&state, &project).await?;
    // The same repo boundary as the block door (work#1682, ADR-0058).
    for key in [&request.item_key, &request.blocked_by] {
        if !key_names_tracker_repo(key, &project.tracker_repo) {
            return Err(ApiError::bad_request(format!(
                "item key {key} does not name this project's tracker repo {}; \
                 cross-repo edges land with the stage-2 foreign-key resolver (ADR-0058)",
                project.tracker_repo
            )));
        }
    }
    let item = tracker
        .get(&project, &request.item_key)
        .await
        .map_err(tracker_failed)?
        .ok_or_else(|| not_found("work item", &request.item_key))?;
    let removed = state
        .work_store()
        .remove_edge(&project.project_id, &request.item_key, &request.blocked_by)
        .await
        .map_err(store_error)?;
    tracing::info!(
        project = %project.project_id,
        blocked = %request.item_key,
        blocking = %request.blocked_by,
        removed,
        "dependency edge lifted"
    );
    Ok(Json(served_item(&state, &project, item).await?).into_response())
}

/// The dependency-edge read (denkhaus/work#1682): every edge of the
/// project, ordered by blocked key then blocking key. Workers read
/// their own project's edges only — the foreign-read refusal the item
pub(in crate::server::handler) async fn list_work_item_edges(
    auth: RequiredRunManagementActor,
    RequestAuth(auth_slot): RequestAuth,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
) -> Result<Response, ApiError> {
    let caller = resolve_caller_project(&state, &auth, &auth_slot, &project_id).await?;
    let project = caller.project();
    let edges = state
        .work_store()
        .edges(&project.project_id)
        .await
        .map_err(store_error)?;
    let data = edges
        .into_iter()
        .map(|edge| ApiWorkItemEdge {
            item_key:   edge.blocked_key,
            blocked_by: edge.blocking_key,
            created_at: edge.created_at,
        })
        .collect::<Vec<_>>();
    Ok(Json(WorkItemEdgeListResponse { data }).into_response())
}

/// The open blockers of one item (denkhaus/work#1682): the blocking
/// items of its dependency edges that are still OPEN — the enforcement
/// set the claim pool, the grant door and the close door all consult.
/// The same resolve-and-filter walk the closure radius runs (ADR-0038);
/// a blocker the tracker cannot serve is skipped with a warn, never an
/// The trailer backfill (work#1682, decision 3): for every refreshed
/// item, parse its body's Blocked-By: trailer lines and place one
/// native edge per named key, idempotently. A key naming no real item
/// is skipped (the block door's 404 discipline — no edge rows pointing
/// into the void); the store's own refusals (self edge, cycle) are
/// logged and skipped too — a bad trailer is surfaced, never a refresh
/// failure. Closed blockers are still recorded: the edge is inert
/// while the blocker stays closed, and the dependency remains visible.
async fn backfill_blocked_by_trailers(
    state: &Arc<AppState>,
    project: &WorkProject,
    tracker: &MaterializedTracker,
    items: &[WorkItem],
) {
    if items.is_empty() {
        return;
    }
    let store = state.work_store();
    let mut placed = 0usize;
    for item in items {
        for blocker in parse_blocked_by_trailers(&item.body) {
            if blocker == item.item_key {
                tracing::warn!(
                    project = %project.project_id,
                    item_key = %item.item_key,
                    "backfill skipped a self edge"
                );
                continue;
            }
            let known = match tracker.get(project, &blocker).await {
                Ok(known) => known,
                Err(error) => {
                    tracing::warn!(
                        project = %project.project_id,
                        blocked = %item.item_key,
                        blocking = %blocker,
                        error = ?error,
                        "backfill skipped an unreadable trailer key"
                    );
                    continue;
                }
            };
            if known.is_none() {
                tracing::warn!(
                    project = %project.project_id,
                    blocked = %item.item_key,
                    blocking = %blocker,
                    "backfill skipped a trailer key naming no real item"
                );
                continue;
            }
            match store
                .add_edge(&project.project_id, &item.item_key, &blocker)
                .await
            {
                Ok(AddEdgeOutcome::Added) => {
                    placed += 1;
                    tracing::info!(
                        project = %project.project_id,
                        blocked = %item.item_key,
                        blocking = %blocker,
                        "backfilled a Blocked-By trailer into a native edge"
                    );
                }
                Ok(AddEdgeOutcome::Duplicate) => {}
                Err(error) => {
                    tracing::warn!(
                        project = %project.project_id,
                        blocked = %item.item_key,
                        blocking = %blocker,
                        error = ?error,
                        "backfill skipped an unplaceable edge (cycle)"
                    );
                }
            }
        }
    }
    if placed > 0 {
        tracing::info!(
            project = %project.project_id,
            edges = placed,
            "Blocked-By trailer backfill complete"
        );
    }
}

/// The exact Blocked-By: trailer form (work#1682): a whole line that
/// starts with the trailer name, one or more comma-separated item keys
fn parse_blocked_by_trailers(body: &str) -> Vec<String> {
    body.lines()
        .filter_map(|line| line.trim().strip_prefix("Blocked-By:"))
        .flat_map(|rest| rest.split(','))
        .map(|key| key.trim().to_string())
        .filter(|key| !key.is_empty())
        .collect()
}

/// The edge keys must name THIS project's tracker repo (work#1682 v1
/// boundary): a key naming another repo would resolve against this
/// repo by bare number — silently enforcing against the wrong item.
/// Same-instance cross-repo edges land with the stage-2 foreign-key
/// resolver (ADR-0058); until then a foreign key is refused loudly.
fn key_names_tracker_repo(key: &str, tracker_repo: &str) -> bool {
    match key.rsplit_once('#') {
        Some((owner_repo, number)) => {
            owner_repo == tracker_repo
                && !number.is_empty()
                && number.chars().all(|c| c.is_ascii_digit())
        }
        None => false,
    }
}

/// Stamps the operator-lock badge (denkhaus/work#1420) onto a served
/// item: the lock lives in the store, not the tracker, so the
/// tracker-shaped item cannot carry it. The read doors stamp through
/// [`served_items`]; this direct form is for the WRITE doors that just
/// placed or lifted the lock and answer their own mutation truthfully
/// without re-reading the store.
fn stamp_lock(item: ApiWorkItem, locked: bool) -> ApiWorkItem {
    ApiWorkItem {
        locked: Some(locked),
        ..item
    }
}

/// Stamps the dependency-edge overlay (work#1682) onto a served item,
/// both directions: `blocked_by` (the item's blockers) and `blocks`
/// (the items it blocks). Like the lock badge, the edges live in the
/// store, not the tracker. The write doors that just moved an edge
/// stamp from the store's post-write truth (through [`served_item`]).
fn stamp_edges(item: ApiWorkItem, blocked_by: Vec<String>, blocks: Vec<String>) -> ApiWorkItem {
    ApiWorkItem {
        blocked_by,
        blocks,
        ..item
    }
}

/// The served-item read path (denkhaus/work#1420, work#1488): ONE
/// overlay of the operator-lock badge onto a page of tracker-shaped
/// items. The lock lives in the store beside the claims, so the lock
/// set is read once here and every item is stamped from it — the list
/// door holds no overlay of its own, and a door served through this
/// path cannot forget the badge: an unlocked item answers
/// `locked: false`, never silence.
async fn served_items(
    state: &AppState,
    project: &WorkProject,
    items: Vec<WorkItem>,
) -> Result<Vec<ApiWorkItem>, ApiError> {
    let locked_items: std::collections::HashSet<String> = state
        .work_store()
        .locked_items(&project.project_id)
        .await
        .map_err(store_error)?
        .into_iter()
        .collect();
    let edges = state
        .work_store()
        .edges(&project.project_id)
        .await
        .map_err(store_error)?;
    // The stale-served notice (denkhaus/work#1589, ADR-0050 decision 4):
    // `MaterializedItem.fetched_at` crossing the API. The read doors
    // serve through the materializing tracker, so the view row of every
    // served item exists and names when its content was last fetched —
    // a cold read's row was just written (the age is now), a warm read
    // carries the honest row age. Items the view never saw (a provider
    // without a view) answer null — no claim.
    let view_keys: Vec<(String, String)> = items
        .iter()
        .map(|item| (project.project_id.clone(), item.item_key.clone()))
        .collect();
    let views = state
        .stores
        .work_item_views
        .get_many(&view_keys)
        .await
        .map_err(store_error)?;
    Ok(items
        .into_iter()
        .map(|item| {
            let locked = locked_items.contains(&item.item_key);
            let blocked_by = edges
                .iter()
                .filter(|edge| edge.blocked_key == item.item_key)
                .map(|edge| edge.blocking_key.clone())
                .collect::<Vec<_>>();
            let blocks = edges
                .iter()
                .filter(|edge| edge.blocking_key == item.item_key)
                .map(|edge| edge.blocked_key.clone())
                .collect::<Vec<_>>();
            let fetched_at = views
                .get(&(project.project_id.clone(), item.item_key.clone()))
                .map(|row| row.fetched_at);
            stamp_age(
                stamp_edges(stamp_lock(api_item(item), locked), blocked_by, blocks),
                fetched_at,
            )
        })
        .collect())
}

/// Stamps the age line (denkhaus/work#1589) onto a served item: the
/// view row's fetch time, or `None` when no row backs the answer — the
/// door then makes no freshness claim.
fn stamp_age(item: ApiWorkItem, fetched_at: Option<chrono::DateTime<chrono::Utc>>) -> ApiWorkItem {
    ApiWorkItem { fetched_at, ..item }
}

/// The single-item form of [`served_items`]: the same one-overlay read
/// path for the single-item doors, so a key-addressed fetch answers the
/// badge exactly as the listing does.
async fn served_item(
    state: &AppState,
    project: &WorkProject,
    item: WorkItem,
) -> Result<ApiWorkItem, ApiError> {
    let mut served = served_items(state, project, vec![item]).await?;
    Ok(served.pop().expect("one served item per input item"))
}

pub(in crate::server::handler) async fn retrieve_work_item(
    auth: RequiredRunManagementActor,
    RequestAuth(auth_slot): RequestAuth,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
    ExtraQuery(params): ExtraQuery<WorkItemKeyQuery>,
) -> Result<Response, ApiError> {
    let item_key = params
        .item_key
        .ok_or_else(|| ApiError::bad_request("itemKey is required"))?;
    // Workers read their own project's items only (denkhaus/work#991).
    let caller = resolve_caller_project(&state, &auth, &auth_slot, &project_id).await?;
    let project = caller.project();
    let tracker = tracker_for(&state, project).await?;
    let item = tracker
        .get(project, &item_key)
        .await
        .map_err(tracker_failed)?
        .ok_or_else(|| not_found("work item", &item_key))?;
    Ok(Json(served_item(&state, project, item).await?).into_response())
}

#[derive(Debug, Default, serde::Deserialize)]
pub(in crate::server::handler) struct WorkItemKeyQuery {
    #[serde(rename = "itemKey")]
    item_key: Option<String>,
}

/// Whether the latest `merge=verified` verdict on a run was written by a
/// CLOSE-AUTHORIZED workflow (denkhaus/work#1968): the provenance check
/// of the verified arm below. The verdict record names its writer
/// (`by_run`); the writer's workflow must declare `work_item_close` —
/// the adjudicator's declaration, never its name. A record no run
/// wrote, or one a workflow without the grant wrote, vouches for
/// nothing. A writer whose projection cannot be read is logged and
/// refuses the same way: the door fails closed on provenance.
async fn verified_by_close_authorized_writer(
    state: &Arc<AppState>,
    claim_run: &RunId,
) -> Result<bool, ApiError> {
    let record = state
        .stores
        .run_summaries
        .platform_records()
        .latest_verdict_record_of_run(fabro_types::OrchestrationField::Merge, claim_run)
        .await
        .map_err(|error| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("reading the merge verdict record failed: {error}"),
            )
        })?;
    let Some(record) = record else {
        return Ok(false);
    };
    if record.verdict != fabro_types::OrchestrationVerdict::Verified {
        return Ok(false);
    }
    let Some(writer) = record.by_run else {
        // No run wrote it (a server-side or operator write): nobody
        // vouched.
        return Ok(false);
    };
    match super::super::orchestration::grants_for_writer(state, &writer).await {
        Ok(grants) => Ok(grants.work_item_close),
        Err(_unresolvable_writer) => {
            tracing::warn!(
                claim_run_id = %claim_run,
                writer_run_id = %writer,
                "close refused: the verified verdict's writer run does not resolve"
            );
            Ok(false)
        }
    }
}

/// Resolve the worker-close authority (ADR-0039 stage E, decision 6 as
/// amended by denkhaus/work#1968). `Ok(None)` is the user path
/// (unchanged). A worker's workflow must declare the `work_item_close`
/// grant (ADR-0052) AND the item's claim must belong to a run that
/// settled under one of two arms — the returned claim is the one the
/// close will LAND:
///
/// - merge-complete: the claim run's `closable` verdict is `enabled` (the
///   merger integrated and smoked the pull request);
/// - adjudicator-verified: the claim run's latest `merge` verdict is
///   `verified`, written by a run of a workflow that declares `work_item_close`
///   — the adjudicator verified the run's park against the tree (the demand
///   already satisfied, the basis stale). The provenance is the VERDICT
///   RECORD's; a note on the run, the lap's own journal included, is never the
///   marker.
///
/// Every other worker shape refuses, teaching the rule it broke.
async fn worker_close_authority(
    state: &Arc<AppState>,
    auth: &RequiredRunManagementActor,
    project: &WorkProject,
    item_key: &str,
) -> Result<Option<WorkClaim>, ApiError> {
    let fabro_types::Principal::Worker { run_id } = &auth.0 else {
        return Ok(None);
    };
    if !super::super::orchestration::grants_for_writer(state, run_id)
        .await?
        .work_item_close
    {
        return Err(ApiError::with_code(
            StatusCode::FORBIDDEN,
            "only a run whose workflow declares `work_item_close = true` under `[run.grants]` \
             closes work items — a run never closes its own item; the closing pass closes it \
             once another run enabled closable or verified the park (ADR-0039 decisions 1 \
             and 6, ADR-0052)",
            "close_not_adjudicator",
        ));
    }
    let claim = state
        .work_store()
        .active_claim_for_item(&project.project_id, item_key)
        .await
        .map_err(store_error)?
        .ok_or_else(|| {
            ApiError::with_code(
                StatusCode::FORBIDDEN,
                format!("item {item_key} has no live claim — there is nothing to land"),
                "close_no_live_claim",
            )
        })?;
    // The verdict the close rides on: the CLAIM RUN's closable verdict,
    // not the caller's. One read of the field's fold.
    let verdict = state
        .stores
        .run_summaries
        .platform_records()
        .latest_verdict_of_run(fabro_types::OrchestrationField::Closable, &claim.run_id)
        .await
        .map_err(|error| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("reading the closable verdicts failed: {error}"),
            )
        })?;
    match verdict {
        Some(fabro_types::OrchestrationVerdict::Enabled) => Ok(Some(claim)),
        _ if verified_by_close_authorized_writer(state, &claim.run_id).await? => {
            // The second arm (denkhaus/work#1968): adjudicator-verified.
            tracing::info!(
                claim_run_id = %claim.run_id,
                item_key = %item_key,
                "work item close authorized by an adjudicator-verified merge verdict"
            );
            Ok(Some(claim))
        }
        verdict => Err(ApiError::with_code(
            StatusCode::FORBIDDEN,
            format!(
                "item {item_key} waits for `closable: enabled` on its run, or for a \
                 `merge: verified` verdict a work_item_close workflow wrote — the close is \
                 merge-complete or adjudicator-verified, and the claim run's latest closable \
                 verdict is {} (ADR-0039 decision 6)",
                verdict.map_or_else(
                    || "none (never adjudicated)".to_string(),
                    |verdict| verdict.to_string()
                )
            ),
            "close_not_closable",
        )),
    }
}

#[cfg(test)]
mod view_materialization_tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use async_trait::async_trait;
    use axum::response::IntoResponse as _;
    use axum_extra::extract::Query as ExtraQuery;
    use fabro_static::EnvVars;
    use fabro_types::Principal;

    use super::super::rate_limited_detail;
    use super::{WorkItemGetQuery, get_work_item, refresh_work_item_view};
    use crate::principal_middleware::{AuthContextSlot, RequestAuth, RequiredRunManagementActor};
    use crate::server::AppState;
    use crate::test_support::TestAppStateBuilder;

    /// An empty auth slot for direct handler calls whose caller is a user.
    fn plain_auth_slot() -> RequestAuth {
        RequestAuth(AuthContextSlot::initial())
    }

    /// The scripted forge for the seam tests: one item, a read-failure
    /// switch, a quota switch, and a mutable title — the moves the pins
    /// need.
    struct SwitchForge {
        item:             Mutex<fabro_work::WorkItem>,
        fail_reads:       AtomicBool,
        /// The quota script (denkhaus/work#1556): reads fail as the
        /// port's typed `RateLimited` class with an announced window.
        rate_limit_reads: AtomicBool,
    }

    impl SwitchForge {
        fn new() -> Self {
            Self {
                item:             Mutex::new(fabro_work::WorkItem {
                    item_key:   "denkhaus/work#1".to_string(),
                    title:      "Item as the forge serves it".to_string(),
                    body:       "the spec body".to_string(),
                    state:      "open".to_string(),
                    labels:     vec!["project:fabro".to_string()],
                    priority:   2,
                    url:        "https://github.com/denkhaus/work/issues/1".to_string(),
                    updated_at: None,
                    created_at: None,
                    closed_at:  None,
                }),
                fail_reads:       AtomicBool::new(false),
                rate_limit_reads: AtomicBool::new(false),
            }
        }

        fn fail_reads(&self) {
            self.fail_reads.store(true, Ordering::SeqCst);
        }

        fn rate_limit_reads(&self) {
            self.rate_limit_reads.store(true, Ordering::SeqCst);
        }

        /// The read failure the switches script: the typed quota class
        /// first, the plain prose failure otherwise.
        fn read_failure(&self) -> anyhow::Error {
            if self.rate_limit_reads.load(Ordering::SeqCst) {
                return anyhow::Error::new(fabro_work::TrackerError::RateLimited {
                    window: Some(Duration::from_secs(45)),
                });
            }
            anyhow::anyhow!("forge unavailable")
        }

        fn edit_title(&self, title: &str) {
            self.item.lock().expect("forge item lock").title = title.to_string();
        }
    }

    #[async_trait]
    impl fabro_work::TrackerProvider for SwitchForge {
        async fn list(
            &self,
            _project: &fabro_work::WorkProject,
            filter: fabro_work::WorkItemFilter,
        ) -> anyhow::Result<Vec<fabro_work::WorkItem>> {
            if self.fail_reads.load(Ordering::SeqCst)
                || self.rate_limit_reads.load(Ordering::SeqCst)
            {
                return Err(self.read_failure());
            }
            let item = self.item.lock().expect("forge item lock").clone();
            let state_ok = match filter.state {
                fabro_work::WorkItemStateFilter::Closed => item.state == "closed",
                fabro_work::WorkItemStateFilter::All => true,
                fabro_work::WorkItemStateFilter::Open => item.state == "open",
            };
            Ok(if state_ok { vec![item] } else { Vec::new() })
        }

        async fn get(
            &self,
            _project: &fabro_work::WorkProject,
            item_key: &str,
        ) -> anyhow::Result<Option<fabro_work::WorkItem>> {
            if self.fail_reads.load(Ordering::SeqCst)
                || self.rate_limit_reads.load(Ordering::SeqCst)
            {
                return Err(self.read_failure());
            }
            let item = self.item.lock().expect("forge item lock").clone();
            Ok((item.item_key == item_key).then_some(item))
        }

        async fn create(
            &self,
            _project: &fabro_work::WorkProject,
            _draft: fabro_work::WorkItemDraft,
        ) -> anyhow::Result<fabro_work::WorkItem> {
            anyhow::bail!("the switch forge creates nothing")
        }

        async fn update(
            &self,
            _project: &fabro_work::WorkProject,
            item_key: &str,
            title: Option<&str>,
            body: Option<&str>,
        ) -> anyhow::Result<fabro_work::WorkItem> {
            let mut item = self.item.lock().expect("forge item lock");
            anyhow::ensure!(item.item_key == item_key, "work item {item_key} not found");
            if let Some(title) = title {
                item.title = title.to_string();
            }
            if let Some(body) = body {
                item.body = body.to_string();
            }
            Ok(item.clone())
        }

        async fn close(
            &self,
            _project: &fabro_work::WorkProject,
            _item_key: &str,
            _reason: &str,
        ) -> anyhow::Result<()> {
            self.item.lock().expect("forge item lock").state = "closed".to_string();
            Ok(())
        }

        async fn comment(
            &self,
            _project: &fabro_work::WorkProject,
            _item_key: &str,
            _body: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn project_claim(
            &self,
            _project: &fabro_work::WorkProject,
            _item_key: &str,
            _run_id: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn clear_claim(
            &self,
            _project: &fabro_work::WorkProject,
            _item_key: &str,
            _run_id: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn project() -> fabro_work::WorkProject {
        fabro_work::WorkProject {
            project_id:               "fabro".to_string(),
            display_name:             "Fabro".to_string(),
            tracker_provider:         "github".to_string(),
            tracker_repo:             "denkhaus/work".to_string(),
            target_repo:              None,
            project_label:            "project:fabro".to_string(),
            lane_labels:              [("loop".to_string(), "lane:loop".to_string())]
                .into_iter()
                .collect(),
            claim_label_prefix:       fabro_work::DEFAULT_CLAIM_LABEL_PREFIX.to_owned(),
            claim_comment_enabled:    false,
            backpressure_open_pr_cap: 0,
        }
    }

    fn user_auth() -> RequiredRunManagementActor {
        RequiredRunManagementActor(Principal::User(fabro_types::UserPrincipal {
            identity:    fabro_types::IdpIdentity::new("https://issuer.test", "user-1")
                .expect("issuer and subject are non-empty"),
            login:       "tester".to_string(),
            auth_method: fabro_types::AuthMethod::DevToken,
            avatar_url:  None,
        }))
    }

    async fn state_with_forge(forge: Arc<SwitchForge>) -> Arc<AppState> {
        let state = TestAppStateBuilder::new()
            .env_lookup(|_| None)
            .vault_entries([(EnvVars::OPENAI_API_KEY, "test-openai-api-key")])
            .work_tracker_through_view(forge as Arc<dyn fabro_work::TrackerProvider>)
            .build();
        state.work_store().upsert_project(&project()).await.unwrap();
        state
    }

    async fn show_item(state: &Arc<AppState>) -> serde_json::Value {
        let response = get_work_item(
            user_auth(),
            plain_auth_slot(),
            axum::extract::State(Arc::clone(state)),
            axum::extract::Path("fabro".to_string()),
            ExtraQuery(WorkItemGetQuery {
                item_key: "denkhaus/work#1".to_string(),
            }),
        )
        .await
        .expect("the work show door answers");
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    /// THE EVIDENCE-CAPTURE PIN (ADR-0050, work#1557): the read door
    /// that died on 2026-11-21 — `work show` against a quota-exhausted
    /// forge — serves from the materialized view once warm. The forge
    /// sits under the adapter exactly as production seats it; the door
    /// is unchanged.
    #[tokio::test]
    async fn the_work_show_door_serves_from_the_view_when_the_forge_dies() {
        let forge = Arc::new(SwitchForge::new());
        let state = state_with_forge(Arc::clone(&forge)).await;

        let warm = show_item(&state).await;
        assert_eq!(warm["title"], "Item as the forge serves it");

        // The quota window closes; every forge read now fails.
        forge.fail_reads();

        let degraded = show_item(&state).await;
        assert_eq!(
            degraded["title"], "Item as the forge serves it",
            "a warm view never fails hard while the forge is down"
        );
    }

    /// THE STALE-AGE NOTICE PIN (denkhaus/work#1589, fold 1): the
    /// single-item GET names the age of the content it served —
    /// `fetchedAt` from the materialized view row, the field the fold
    /// found missing (`MaterializedItem.fetched_at` never crossed the
    /// API). A warm read carries the row's honest age; a cold read's
    /// row was just written, so the age is now.
    #[tokio::test]
    async fn the_work_show_door_names_the_age_of_the_view_row_it_served() {
        let forge = Arc::new(SwitchForge::new());
        let state = state_with_forge(Arc::clone(&forge)).await;

        let cold = show_item(&state).await;
        let fetched_at = cold["fetchedAt"]
            .as_str()
            .expect("the cold read names the row's fetch time");
        let parsed: chrono::DateTime<chrono::Utc> = fetched_at
            .parse()
            .expect("fetchedAt is an ISO 8601 timestamp");
        let age = chrono::Utc::now() - parsed;
        assert!(
            age.num_seconds().unsigned_abs() <= 60,
            "a cold read's row was just fetched: {age}"
        );

        // A warm read serves the SAME row (write-invalidation only), so
        // the named age is the row's, not the request's.
        let warm = show_item(&state).await;
        assert_eq!(
            warm["fetchedAt"], fetched_at,
            "a warm read names the row's unchanged fetch time"
        );
    }

    /// The park-posture carrier (denkhaus/work#1556): the door's
    /// rate-limited detail is parseable by the EXISTING run-park fold —
    /// `fabro_llm::gateway::reset_window` reads a Reopens window out of
    /// it, and a window over the fold's park threshold means a gear lap
    /// whose stage records this failure parks
    /// (`Blocked { QuotaRateLimit }`, work preserved) instead of
    /// failing. The no-window answer announces nothing parkable.
    #[test]
    fn the_rate_limited_detail_carries_the_prose_the_run_park_fold_parses() {
        let long = rate_limited_detail(Some(Duration::from_hours(1)));
        let parsed = fabro_llm::gateway::reset_window(&long, std::time::SystemTime::now());
        assert!(
            matches!(
                parsed,
                Some(fabro_llm::gateway::RateLimitWindow::Reopens(wait))
                    if wait > fabro_llm::LONG_RATE_LIMIT_WINDOW
            ),
            "a window over the fold's threshold parks the lap: {parsed:?} from {long}"
        );

        let short = rate_limited_detail(Some(Duration::from_secs(45)));
        let parsed = fabro_llm::gateway::reset_window(&short, std::time::SystemTime::now());
        assert!(
            matches!(
                parsed,
                Some(fabro_llm::gateway::RateLimitWindow::Reopens(wait))
                    if wait <= fabro_llm::LONG_RATE_LIMIT_WINDOW
            ),
            "a short window stays on the fold's retry side: {parsed:?} from {short}"
        );

        let unannounced = rate_limited_detail(None);
        assert_eq!(
            fabro_llm::gateway::reset_window(&unannounced, std::time::SystemTime::now()),
            None,
            "no announced window, no park prose"
        );
    }

    /// THE QUOTA-PARK POSTURE PIN (denkhaus/work#1556): a quota-class
    /// tracker failure through a work door answers a STRUCTURED,
    /// machine-readable rate-limited error — an error CODE with the
    /// announced window in its meta, never prose. The detail carries
    /// the reset prose the existing run-park fold parses
    /// (`fabro_llm::gateway::reset_window`), so a gear lap whose stage
    /// dies on this door parks with preserved work
    /// (`Blocked { QuotaRateLimit }`) instead of hard-failing.
    #[tokio::test]
    async fn a_quota_class_tracker_failure_answers_the_structured_rate_limited_code() {
        let forge = Arc::new(SwitchForge::new());
        let state = state_with_forge(Arc::clone(&forge)).await;

        // The quota window closes BEFORE anything is cached: a cold
        // view has nothing to serve, so the failure reaches the door.
        forge.rate_limit_reads();

        let error = get_work_item(
            user_auth(),
            plain_auth_slot(),
            axum::extract::State(Arc::clone(&state)),
            axum::extract::Path("fabro".to_string()),
            ExtraQuery(WorkItemGetQuery {
                item_key: "denkhaus/work#1".to_string(),
            }),
        )
        .await
        .expect_err("the quota-class failure answers as an error");
        let response = error.into_response();
        assert_eq!(response.status(), axum::http::StatusCode::TOO_MANY_REQUESTS);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            body["errors"][0]["code"], "tracker_rate_limited",
            "the door answers a machine-readable code, not prose: {body}"
        );
        assert_eq!(
            body["errors"][0]["meta"]["window_seconds"], 45,
            "the announced window rides the wire for precise waits: {body}"
        );
        let detail = body["errors"][0]["detail"].as_str().unwrap_or_default();
        assert!(
            detail.contains("will reset at"),
            "the detail carries the reset prose the run-park fold parses: {detail}"
        );
    }

    /// The refresh door (ADR-0050): a foreign edit made directly at the
    /// forge stays invisible to reads until the explicit refresh runs;
    /// the user-only door picks it up, a worker is refused.
    #[tokio::test]
    async fn the_refresh_door_picks_up_foreign_edits() {
        let forge = Arc::new(SwitchForge::new());
        let state = state_with_forge(Arc::clone(&forge)).await;

        let stale = show_item(&state).await;
        assert_eq!(stale["title"], "Item as the forge serves it");

        forge.edit_title("Foreignly edited at the forge");
        let still_stale = show_item(&state).await;
        assert_eq!(
            still_stale["title"], "Item as the forge serves it",
            "write-invalidation only: the foreign edit is invisible"
        );

        let response = refresh_work_item_view(
            user_auth(),
            axum::extract::State(Arc::clone(&state)),
            axum::extract::Path("fabro".to_string()),
            axum::Json(fabro_api::types::WorkItemRefreshRequest {
                item_key: Some("denkhaus/work#1".to_string()),
            }),
        )
        .await
        .expect("the refresh door answers");
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let report: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(report["refreshed"], 1);
        assert_eq!(report["changed"], 1);

        let refreshed = show_item(&state).await;
        assert_eq!(
            refreshed["title"], "Foreignly edited at the forge",
            "after the refresh the door serves the foreign edit"
        );

        // The door is user-only: a worker principal is refused.
        let run_id = fabro_types::RunId::new();
        let refused = refresh_work_item_view(
            RequiredRunManagementActor(Principal::Worker { run_id }),
            axum::extract::State(Arc::clone(&state)),
            axum::extract::Path("fabro".to_string()),
            axum::Json(fabro_api::types::WorkItemRefreshRequest { item_key: None }),
        )
        .await
        .expect_err("a worker may not refresh the view");
        assert_eq!(refused.status(), axum::http::StatusCode::FORBIDDEN);
    }

    /// The write-through pin at the door level: a close through the
    /// seam materializes the closed state, and the next read serves it
    /// without the forge.
    #[tokio::test]
    async fn a_close_through_the_seam_serves_closed_from_the_view() {
        let forge = Arc::new(SwitchForge::new());
        let state = state_with_forge(Arc::clone(&forge)).await;
        let _ = show_item(&state).await;

        let tracker = state.work_tracker_for_project(&project()).await.unwrap();
        tracker
            .close(&project(), "denkhaus/work#1", "landed with evidence")
            .await
            .unwrap();

        forge.fail_reads();
        let served = show_item(&state).await;
        assert_eq!(
            served["state"], "closed",
            "the closed state serves from the view while the forge is down"
        );
    }
}
