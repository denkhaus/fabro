//! The work-item run tools (ADR-0032): claim, read, file, close, release.
//!
//! Engine-mediated by construction: the tools call the server, the server
//! owns the claim mutex and the tracker provider. Agents never hold a forge
//! credential (ADR-0019). The planner claims with `fabro_work_next`
//! (the atomic grant), reads and files items with `fabro_work_show` /
//! `fabro_work_create`, and releases a misrouted or stale claim with
//! `fabro_work_release`; `fabro_work_close` lands an item's closure.

use std::fmt::Write as _;
use std::sync::Arc;

use fabro_api::types::{WorkClaim, WorkItem, WorkItemCommentList, WorkItemRadiusResponse};
use fabro_types::WorkItemComment;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::common::{FabroToolBackend, ToolError, ToolResult};

/// `fabro_work_next`: atomically grant the next free item of a lane to a
/// run. The server picks the highest-priority unclaimed item and grants it
/// exclusively (one live claim per item and per run).
#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabroWorkNextParams {
    /// The project id; omit it to use THIS run's project (its target
    /// repository binding resolves server-side).
    pub project:  Option<String>,
    /// The lane to claim for, e.g. `loop`.
    pub lane:     String,
    /// Claim exactly this item (the goal-named fast path) instead of the
    /// highest-priority free item. Refused when the item is not free.
    #[serde(rename = "itemKey")]
    pub item_key: Option<String>,
    /// The run that claims: a run id. Optional; defaults to THIS run.
    pub run:      Option<String>,
}

/// `fabro_work_show`: read one work item by its provider-stable key.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabroWorkShowParams {
    /// The project id; omit it to use THIS run's project.
    pub project:  Option<String>,
    /// The provider-stable item key, e.g. `denkhaus/work#123`.
    #[serde(rename = "itemKey")]
    pub item_key: String,
}

/// `fabro_work_radius` (ADR-0038 read door, ADR-0039 stage D): the work item
/// beside its open closure radius — what a merge verdict hinges on.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabroWorkRadiusParams {
    /// The project id; omit it to use THIS run's project.
    pub project:  Option<String>,
    /// The provider-stable item key, e.g. `denkhaus/work#123`.
    #[serde(rename = "itemKey")]
    pub item_key: String,
}

/// `fabro_work_comments` (ADR-0039 stage D part 2): a work item's
/// comments, oldest first — the ANSWER CHANNEL a parked run's fork
/// travels back on. Reading is open to every worker of the project;
/// writing stays the human's surface.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabroWorkCommentsParams {
    /// The project id; omit it to use THIS run's project.
    pub project:  Option<String>,
    /// The provider-stable item key, e.g. `denkhaus/work#123`.
    #[serde(rename = "itemKey")]
    pub item_key: String,
}

/// A validated work-item read: a resolved project and a non-blank
/// provider-stable item key. The radius and comment reads share it —
/// one door shape, one validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedWorkItemRead {
    pub project:  String,
    pub item_key: String,
}

impl TryFrom<FabroWorkRadiusParams> for ValidatedWorkItemRead {
    type Error = ToolError;

    fn try_from(params: FabroWorkRadiusParams) -> Result<Self, Self::Error> {
        validate_work_item_read(params.project.as_deref(), &params.item_key)
    }
}

impl TryFrom<FabroWorkCommentsParams> for ValidatedWorkItemRead {
    type Error = ToolError;

    fn try_from(params: FabroWorkCommentsParams) -> Result<Self, Self::Error> {
        validate_work_item_read(params.project.as_deref(), &params.item_key)
    }
}

fn validate_work_item_read(
    project: Option<&str>,
    item_key: &str,
) -> Result<ValidatedWorkItemRead, ToolError> {
    Ok(ValidatedWorkItemRead {
        project:  resolve_project(project)?,
        item_key: non_blank(item_key, "itemKey")?,
    })
}

/// `fabro_work_list`: the project's open work items, optionally
/// lane-filtered — the read-only candidate/dedupe surface that replaces
/// the file tracker's `seeds list`/`seeds ready` reads (ADR-0032).
#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabroWorkListParams {
    /// The project id; omit it to use THIS run's project.
    pub project: Option<String>,
    /// Only items carrying the project's label for this lane. Optional.
    pub lane:    Option<String>,
    /// Plain-keyword text search over title and body, INCLUDING closed
    /// items — the duplicate check before filing. Without it the call
    /// lists OPEN items only, sorted by priority, then recency; with it
    /// the tracker ranks by relevance.
    pub query:   Option<String>,
    /// How many items to return at most (default 50, at most 100 — the
    /// API cap).
    pub limit:   Option<usize>,
}

/// The work list page size's default and ceiling; a larger request is
/// clamped.
pub(crate) const DEFAULT_WORK_LIST_LIMIT: usize = 50;
pub(crate) const MAX_WORK_LIST_LIMIT: usize = 100;

/// A validated list request: non-blank project, a trimmed lane or none,
/// a trimmed search query or none, and the limit clamped to the API's
/// 1..=100 window.
#[derive(Debug, PartialEq, Eq)]
pub struct ValidatedWorkList {
    pub project: String,
    pub lane:    Option<String>,
    pub query:   Option<String>,
    pub limit:   usize,
}

impl TryFrom<FabroWorkListParams> for ValidatedWorkList {
    type Error = ToolError;

    fn try_from(params: FabroWorkListParams) -> Result<Self, Self::Error> {
        let FabroWorkListParams {
            project,
            lane,
            query,
            limit,
        } = params;
        let project = resolve_project(project.as_deref())?;
        let lane = match lane.as_deref() {
            Some(value) => {
                let trimmed = value.trim();
                if trimmed.is_empty() {
                    return Err(ToolError::message(
                        "lane must not be blank; omit it to list every lane",
                    ));
                }
                Some(trimmed.to_string())
            }
            None => None,
        };
        let query = match query.as_deref() {
            Some(value) => {
                let trimmed = value.trim();
                if trimmed.is_empty() {
                    return Err(ToolError::message(
                        "query must not be blank; omit it to list open items",
                    ));
                }
                Some(trimmed.to_string())
            }
            None => None,
        };
        let limit = limit
            .unwrap_or(DEFAULT_WORK_LIST_LIMIT)
            .clamp(1, MAX_WORK_LIST_LIMIT);
        Ok(Self {
            project,
            lane,
            query,
            limit,
        })
    }
}

/// One observation record by its append-only identity (ADR-0038): the
/// run and the record's per-run seq. Filing carries these refs so the
/// server writes the link rows in the same request (ADR-0044: filing
/// IS linking).
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct FabroObservationRef {
    /// The run that recorded the observation.
    #[serde(rename = "runId")]
    pub run_id: String,
    /// The record's per-run seq — its identity beside the run id.
    pub seq:    u64,
}

/// `fabro_work_create`: file a work item in the project's tracker.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabroWorkCreateParams {
    /// The project id; omit it to use THIS run's project.
    pub project:      Option<String>,
    /// Short English title (repo rule).
    pub title:        String,
    /// The spec body.
    pub body:         String,
    /// Additional labels beyond the project label.
    #[serde(default)]
    pub labels:       Vec<String>,
    /// Observation records this item files from (ADR-0044: filing IS
    /// linking — the server writes the work-item links in the same
    /// request). Every painpoint you file MUST carry its ref here.
    #[serde(default)]
    pub observations: Vec<FabroObservationRef>,
}

/// `fabro_work_update`: edit a work item's title and/or body in place
/// (spec corrections must reach every later reader — fabro-4c81 under
/// ADR-0032; a corrected citation lives in the tracker, never only in a
/// run's brief).
#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabroWorkUpdateParams {
    /// The project id; omit it to use THIS run's project.
    pub project:  Option<String>,
    /// The provider-stable item key.
    #[serde(rename = "itemKey")]
    pub item_key: String,
    /// The new title; omit to leave it unchanged.
    pub title:    Option<String>,
    /// The new body, wholesale (re-emit the FULL corrected body); omit to
    /// leave it unchanged.
    pub body:     Option<String>,
}

/// `fabro_work_close`: close a work item with a reason comment.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabroWorkCloseParams {
    /// The project id; omit it to use THIS run's project.
    pub project:  Option<String>,
    /// The provider-stable item key.
    #[serde(rename = "itemKey")]
    pub item_key: String,
    /// Why the item closes; lands as a tracker comment.
    pub reason:   String,
}

/// `fabro_work_release`: release a claim back to the queue.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabroWorkReleaseParams {
    /// The claim id `fabro_work_next` returned.
    pub claim:  String,
    /// Why the claim is released (misroute, stale basis, planner skip).
    pub reason: String,
}

/// A validated next-claim request: the run selector is trimmed or absent
/// (the session's own run), project and lane are non-blank.
#[derive(Debug)]
pub struct ValidatedWorkNext {
    pub project:  String,
    pub lane:     String,
    pub item_key: Option<String>,
    pub run:      Option<String>,
}

impl TryFrom<FabroWorkNextParams> for ValidatedWorkNext {
    type Error = ToolError;

    fn try_from(params: FabroWorkNextParams) -> Result<Self, Self::Error> {
        let project = resolve_project(params.project.as_deref())?;
        let lane = non_blank(&params.lane, "lane")?;
        let item_key = match params.item_key.as_deref() {
            Some(value) => Some(non_blank(value, "itemKey")?),
            None => None,
        };
        let run = match params.run.as_deref() {
            Some(value) => Some(non_blank(value, "run")?),
            None => None,
        };
        Ok(Self {
            project,
            lane,
            item_key,
            run,
        })
    }
}

fn non_blank(value: &str, field: &str) -> Result<String, ToolError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(ToolError::message(format!("{field} must not be blank")));
    }
    Ok(trimmed.to_string())
}

/// An omitted project is `self`: the server resolves it to the project
/// bound to THIS run's target repository (project-agnostic workflows,
/// ADR-0032 phase 3). A present-but-blank project is a caller error.
fn resolve_project(project: Option<&str>) -> Result<String, ToolError> {
    match project {
        None | Some("self") => Ok("self".to_string()),
        Some(value) => non_blank(value, "project"),
    }
}

/// The grant outcome as the tool reports it. `granted` carries the claim
/// and the item; `already_held` carries the run's live claim; `empty`
/// means the lane has no free item.
#[derive(Debug, Serialize)]
pub struct WorkNextResult {
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claim:   Option<WorkClaim>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item:    Option<WorkItem>,
}

/// Resolve the target run (or the session's own when absent) and claim.
pub async fn work_next(
    backend: Arc<dyn FabroToolBackend>,
    params: ValidatedWorkNext,
) -> ToolResult<WorkNextResult> {
    let run_id = backend
        .resolve_optional_own_run(params.run.as_deref())
        .await
        .map_err(|err| ToolError::from_anyhow(&err))?;
    let response = backend
        .work_next(
            &params.project,
            &run_id,
            &params.lane,
            params.item_key.as_deref(),
        )
        .await
        .map_err(|err| ToolError::from_anyhow(&err))?;
    Ok(WorkNextResult {
        outcome: response.outcome.to_string(),
        claim:   response.claim,
        item:    response.item,
    })
}

pub async fn work_show(
    backend: Arc<dyn FabroToolBackend>,
    params: FabroWorkShowParams,
) -> ToolResult<WorkItem> {
    let project = resolve_project(params.project.as_deref())?;
    let item_key = non_blank(&params.item_key, "itemKey")?;
    backend
        .work_show(&project, &item_key)
        .await
        .map_err(|err| ToolError::from_anyhow(&err))
}

/// Read a work item's closure radius (ADR-0038 read door): the open
/// work items linked to the observations of the work item's runs. The SAME
/// computation the close gate enforces — one implementation, two
/// readers.
pub async fn work_radius(
    backend: Arc<dyn FabroToolBackend>,
    params: ValidatedWorkItemRead,
) -> ToolResult<WorkItemRadiusResponse> {
    backend
        .work_item_radius(&params.project, &params.item_key)
        .await
        .map_err(|err| ToolError::from_anyhow(&err))
}

/// Read a work item's comments, oldest first (ADR-0039 stage D part
/// 2): the answer channel a parked run's fork travels back on.
pub async fn work_comments(
    backend: Arc<dyn FabroToolBackend>,
    params: ValidatedWorkItemRead,
) -> ToolResult<WorkItemCommentList> {
    let comments = backend
        .work_item_comments(&params.project, &params.item_key)
        .await
        .map_err(|err| ToolError::from_anyhow(&err))?;
    Ok(WorkItemCommentList { comments })
}

/// The open items of a project: the server-side lane filter and limit,
/// then the provider's list. An omitted lane lists every lane.
pub async fn work_list(
    backend: Arc<dyn FabroToolBackend>,
    params: ValidatedWorkList,
) -> ToolResult<Vec<WorkItem>> {
    let ValidatedWorkList {
        project,
        lane,
        query,
        limit,
    } = params;
    backend
        .work_list(&project, lane.as_deref(), limit, query.as_deref())
        .await
        .map_err(|err| ToolError::from_anyhow(&err))
}

pub async fn work_create(
    backend: Arc<dyn FabroToolBackend>,
    params: FabroWorkCreateParams,
) -> ToolResult<WorkItem> {
    let project = resolve_project(params.project.as_deref())?;
    let title = non_blank(&params.title, "title")?;
    let body = non_blank(&params.body, "body")?;
    // The observation refs validate before the tracker call: a malformed
    // run id must fail the TOOL call, not the create's link half.
    let mut observations = Vec::with_capacity(params.observations.len());
    for reference in &params.observations {
        let run_id = reference
            .run_id
            .parse::<fabro_types::RunId>()
            .map_err(|err| {
                ToolError::message(format!(
                    "invalid runId '{}' in observations: {err}",
                    reference.run_id
                ))
            })?;
        observations.push(fabro_types::ObservationRef {
            run_id,
            seq: reference.seq,
        });
    }
    backend
        .work_create(&project, &title, &body, params.labels, observations)
        .await
        .map_err(|err| ToolError::from_anyhow(&err))
}

pub async fn work_close(
    backend: Arc<dyn FabroToolBackend>,
    params: FabroWorkCloseParams,
) -> ToolResult<WorkItem> {
    let project = resolve_project(params.project.as_deref())?;
    let item_key = non_blank(&params.item_key, "itemKey")?;
    let reason = non_blank(&params.reason, "reason")?;
    backend
        .work_close(&project, &item_key, &reason)
        .await
        .map_err(|err| ToolError::from_anyhow(&err))
}

pub async fn work_update(
    backend: Arc<dyn FabroToolBackend>,
    params: FabroWorkUpdateParams,
) -> ToolResult<WorkItem> {
    let project = resolve_project(params.project.as_deref())?;
    let item_key = non_blank(&params.item_key, "itemKey")?;
    let title = match params.title.as_deref() {
        Some(value) => Some(non_blank(value, "title")?),
        None => None,
    };
    let body = match params.body.as_deref() {
        Some(value) => Some(non_blank(value, "body")?),
        None => None,
    };
    if title.is_none() && body.is_none() {
        return Err(ToolError::message(
            "work item update needs a title or a body; omit the call to change nothing",
        ));
    }
    backend
        .work_update(&project, &item_key, title.as_deref(), body.as_deref())
        .await
        .map_err(|err| ToolError::from_anyhow(&err))
}

pub async fn work_release(
    backend: Arc<dyn FabroToolBackend>,
    params: FabroWorkReleaseParams,
) -> ToolResult<WorkClaim> {
    let claim = non_blank(&params.claim, "claim")?;
    let reason = non_blank(&params.reason, "reason")?;
    backend
        .work_release(&claim, &reason)
        .await
        .map_err(|err| ToolError::from_anyhow(&err))
}

pub fn work_next_text(result: &WorkNextResult) -> String {
    match result.outcome.as_str() {
        "granted" => {
            let item = result
                .item
                .as_ref()
                .map(|item| item.item_key.clone())
                .or_else(|| result.claim.as_ref().map(|claim| claim.item_key.clone()))
                .unwrap_or_else(|| "-".to_string());
            let claim = result
                .claim
                .as_ref()
                .map_or_else(|| "-", |claim| claim.run_id.as_str());
            format!("claimed {item} for run {claim}")
        }
        "already_held" => match &result.claim {
            Some(claim) => format!(
                "run {} already holds {} (claim {})",
                claim.run_id, claim.item_key, claim.claim_id
            ),
            None => "this run already holds an item".to_string(),
        },
        "empty" => "no free work item in this lane".to_string(),
        "blocked" => match &result.claim {
            Some(claim) => format!(
                "lane backpressure: claim {} on {} still awaits its merge",
                claim.claim_id, claim.item_key
            ),
            None => "lane backpressure: an open run PR blocks this lane".to_string(),
        },
        other => format!("work claim outcome: {other}"),
    }
}

pub fn work_show_text(result: &WorkItem) -> String {
    format!("{} — {} [{}]", result.item_key, result.title, result.state)
}

/// The radius rendering: the work item, the size of its open radius,
/// then one line per blocking work item — the listing a verdict leans
/// on. Residual pointers print in BOTH arms (work#1667): a text reader
/// must never lose them behind the blockers.
pub fn work_radius_text(result: &WorkItemRadiusResponse) -> String {
    if result.radius.is_empty() {
        // Soft residuals still show (work#1434): an empty BLOCKING
        // radius is the gate's truth, the painpoint- and deferred-born
        // pointers stay visible so the follow-ups are not lost in the
        // silence.
        let mut listed = format!(
            "{} radius: empty — nothing blocks its closure",
            result.item.item_key
        );
        for residual in &result.residual {
            let _ = write!(
                listed,
                "\n{} — {} [{}] prio {} (painpoint/deferred-born residual, does not block)",
                residual.item_key, residual.title, residual.state, residual.priority
            );
        }
        return listed;
    }
    let mut listed = format!(
        "{} radius: {} open work item(s):",
        result.item.item_key,
        result.radius.len()
    );
    for work_item in &result.radius {
        let _ = write!(
            listed,
            "\n{} — {} [{}] prio {}",
            work_item.item_key, work_item.title, work_item.state, work_item.priority
        );
    }
    // Mixed case (work#1667): blockers and residuals coexist — the
    // residual pointers print here too, in the close's
    // did-not-block line shape, so a text reader never loses them
    // behind the blockers.
    for residual in &result.residual {
        let _ = write!(
            listed,
            "\nresidual pointer (painpoint/deferred-born, did not block): {} ({})",
            residual.item_key, residual.title
        );
    }
    listed
}

/// The answer-channel rendering: count and work item, then each comment as
/// `author (when)` with its fact head — bodies are free prose, so the
/// full text rides the JSON payload.
pub fn work_comments_text(item_key: &str, comments: &[WorkItemComment]) -> String {
    if comments.is_empty() {
        return format!("no comments on {item_key} yet — the answer channel is empty");
    }
    let mut listed = format!("{} comment(s) on {item_key}, oldest first:", comments.len());
    for (index, comment) in comments.iter().enumerate() {
        let when = comment
            .created_at
            .map_or_else(|| "unknown time".to_string(), |at| at.to_rfc3339());
        let head = super::common::first_line_capped(&comment.body, 120);
        let _ = write!(
            listed,
            "\n[{}] {} ({when}): {head}",
            index + 1,
            comment.author
        );
    }
    listed
}

/// The list rendering: count plus one line per item — the shape a
/// planner or dedupe pass scans mechanically.
pub fn work_list_text(items: &[WorkItem], query: Option<&str>) -> String {
    let (empty, head) = match query {
        Some(query) => (
            format!("no work-item matches for '{query}'"),
            format!(
                "{} work-item match(es) for '{query}' (open and closed):",
                items.len()
            ),
        ),
        None => (
            "no open work items".to_string(),
            format!("{} open work item(s):", items.len()),
        ),
    };
    if items.is_empty() {
        return empty;
    }
    let mut listed = head;
    for work_item in items {
        let _ = write!(
            listed,
            "\n{} — {} [{}] prio {}",
            work_item.item_key, work_item.title, work_item.state, work_item.priority
        );
    }
    listed
}

pub fn work_create_text(result: &WorkItem) -> String {
    format!("filed {} — {}", result.item_key, result.title)
}

pub fn work_close_text(result: &WorkItem) -> String {
    format!("closed {} — {}", result.item_key, result.title)
}

pub fn work_update_text(result: &WorkItem) -> String {
    format!("updated {} — {}", result.item_key, result.title)
}

pub fn work_release_text(result: &WorkClaim) -> String {
    format!(
        "released claim {} on {} ({}): {}",
        result.claim_id,
        result.item_key,
        result.state,
        result.release_reason.as_deref().unwrap_or("-")
    )
}

#[cfg(test)]
mod tests {
    use fabro_api::types::WorkClaimState;

    use super::*;

    fn next_params(project: &str, lane: &str, run: Option<&str>) -> FabroWorkNextParams {
        FabroWorkNextParams {
            project:  Some(project.to_string()),
            lane:     lane.to_string(),
            item_key: None,
            run:      run.map(str::to_string),
        }
    }

    #[test]
    fn a_next_request_validates_and_trims() {
        let validated = ValidatedWorkNext::try_from(next_params(" fabro ", "loop", Some(" 01M ")))
            .expect("a normal request validates");
        assert_eq!(validated.project, "fabro");
        assert_eq!(validated.lane, "loop");
        assert_eq!(validated.run.as_deref(), Some("01M"));
    }

    #[test]
    fn omitting_the_run_targets_the_own_run() {
        let validated = ValidatedWorkNext::try_from(next_params("fabro", "loop", None))
            .expect("a normal request validates");
        assert_eq!(validated.run, None);
    }

    #[test]
    fn an_omitted_or_literal_project_becomes_the_self_sentinel() {
        let omitted = ValidatedWorkNext::try_from(FabroWorkNextParams {
            project:  None,
            lane:     "loop".to_string(),
            item_key: None,
            run:      None,
        })
        .expect("an omitted project validates as `self`");
        assert_eq!(omitted.project, "self");

        let literal = ValidatedWorkNext::try_from(FabroWorkNextParams {
            project:  Some("self".to_string()),
            lane:     "loop".to_string(),
            item_key: None,
            run:      None,
        })
        .expect("the literal `self` project validates");
        assert_eq!(literal.project, "self");
    }

    #[test]
    fn a_named_item_key_survives_validation() {
        let validated = ValidatedWorkNext::try_from(FabroWorkNextParams {
            project:  Some("fabro".to_string()),
            lane:     "loop".to_string(),
            item_key: Some(" denkhaus/work#7 ".to_string()),
            run:      None,
        })
        .expect("a named item validates");
        assert_eq!(validated.item_key.as_deref(), Some("denkhaus/work#7"));
    }

    #[test]
    fn blank_fields_are_rejected_with_teaching_messages() {
        let error = ValidatedWorkNext::try_from(next_params("  ", "loop", None))
            .expect_err("a blank project must fail");
        assert!(error.to_string().contains("project"));
        let error = ValidatedWorkNext::try_from(next_params("fabro", "  ", None))
            .expect_err("a blank lane must fail");
        assert!(error.to_string().contains("lane"));
        let error = ValidatedWorkNext::try_from(next_params("fabro", "loop", Some("   ")))
            .expect_err("a blank run selector must fail");
        assert!(error.to_string().contains("run"));
    }

    #[test]
    fn a_list_request_validates_clamps_and_trims() {
        let validated = ValidatedWorkList::try_from(FabroWorkListParams {
            project: Some(" fabro ".to_string()),
            lane:    Some(" loop ".to_string()),
            query:   Some(" watcher ".to_string()),
            limit:   Some(500),
        })
        .expect("a normal list request validates");
        assert_eq!(validated.project, "fabro");
        assert_eq!(validated.lane.as_deref(), Some("loop"));
        assert_eq!(validated.query.as_deref(), Some("watcher"));
        assert_eq!(validated.limit, 100);

        let defaulted = ValidatedWorkList::try_from(FabroWorkListParams {
            project: Some("fabro".to_string()),
            lane:    None,
            query:   None,
            limit:   None,
        })
        .expect("an omitted lane, query and limit are valid");
        assert_eq!(defaulted.lane, None);
        assert_eq!(defaulted.query, None);
        assert_eq!(defaulted.limit, 50);

        let zero = ValidatedWorkList::try_from(FabroWorkListParams {
            project: Some("fabro".to_string()),
            lane:    None,
            query:   None,
            limit:   Some(0),
        })
        .expect("a zero limit clamps instead of failing");
        assert_eq!(zero.limit, 1);
    }

    #[test]
    fn a_list_request_rejects_blank_inputs_with_teaching_messages() {
        let error = ValidatedWorkList::try_from(FabroWorkListParams {
            project: Some("  ".to_string()),
            lane:    None,
            query:   None,
            limit:   None,
        })
        .expect_err("a blank project must fail");
        assert!(error.to_string().contains("project"));
        let error = ValidatedWorkList::try_from(FabroWorkListParams {
            project: Some("fabro".to_string()),
            lane:    Some("  ".to_string()),
            query:   None,
            limit:   None,
        })
        .expect_err("a blank lane must fail");
        assert!(error.to_string().contains("lane"));
        let error = ValidatedWorkList::try_from(FabroWorkListParams {
            project: Some("fabro".to_string()),
            lane:    None,
            query:   Some("   ".to_string()),
            limit:   None,
        })
        .expect_err("a blank query must fail");
        assert!(error.to_string().contains("query"));
    }

    #[test]
    fn the_text_renderers_name_the_essentials() {
        let granted = WorkNextResult {
            outcome: "granted".to_string(),
            claim:   Some(WorkClaim {
                claim_id:       uuid::Uuid::nil(),
                granted_at:     chrono::Utc::now(),
                item_key:       "denkhaus/work#1".to_string(),
                lane:           "loop".to_string(),
                pr_url:         None,
                project_id:     "fabro".to_string(),
                release_reason: None,
                released_at:    None,
                run_id:         "01M".to_string(),
                state:          WorkClaimState::Granted,
                updated_at:     chrono::Utc::now(),
            }),
            item:    None,
        };
        let text = work_next_text(&granted);
        assert!(text.contains("denkhaus/work#1"));
        assert!(text.contains("granted".to_string().as_str()) || text.contains("claimed"));

        let empty = WorkNextResult {
            outcome: "empty".to_string(),
            claim:   None,
            item:    None,
        };
        assert!(work_next_text(&empty).contains("no free work item"));
    }

    #[test]
    fn the_list_renderer_reports_count_and_items() {
        let item = WorkItem {
            item_key:   "denkhaus/work#1".to_string(),
            title:      "Dry-run: verify the GitHub tracker adapter".to_string(),
            body:       String::new(),
            state:      "open".to_string(),
            labels:     vec!["project:fabro-dryrun".to_string()],
            priority:   2,
            url:        "https://github.com/denkhaus/work/issues/1".to_string(),
            updated_at: None,
            created_at: None,
            closed_at:  None,
            locked:     None,
        };
        let listed = work_list_text(std::slice::from_ref(&item), None);
        assert!(listed.starts_with("1 open work item(s):"));
        assert!(listed.contains("denkhaus/work#1"));
        assert!(listed.contains("prio 2"));
        assert_eq!(work_list_text(&[], None), "no open work items");
        let searched = work_list_text(&[item], Some("dry-run"));
        assert!(searched.starts_with("1 work-item match(es) for 'dry-run' (open and closed):"));
        assert!(searched.contains("[open]"));
        assert_eq!(
            work_list_text(&[], Some("never-matches")),
            "no work-item matches for 'never-matches'"
        );
    }

    fn work_item(key: &str, title: &str, state: &str) -> WorkItem {
        WorkItem {
            item_key:   key.to_string(),
            title:      title.to_string(),
            body:       String::new(),
            state:      state.to_string(),
            labels:     vec!["project:fabro".to_string()],
            priority:   2,
            url:        format!("https://github.com/denkhaus/work/issues/{key}"),
            updated_at: None,
            created_at: None,
            closed_at:  None,
            locked:     None,
        }
    }

    /// Both read doors validate the same shape: a resolved project and
    /// a non-blank provider-stable item key (door symmetry: the CLI
    /// facade takes the same two arguments).
    #[test]
    fn the_radius_and_comment_reads_share_their_item_key_validation() {
        let radius = ValidatedWorkItemRead::try_from(FabroWorkRadiusParams {
            project:  Some(" fabro ".to_string()),
            item_key: " denkhaus/work#7 ".to_string(),
        })
        .expect("a normal radius read validates");
        assert_eq!(radius.project, "fabro");
        assert_eq!(radius.item_key, "denkhaus/work#7");

        let comments = ValidatedWorkItemRead::try_from(FabroWorkCommentsParams {
            project:  None,
            item_key: "   ".to_string(),
        })
        .expect_err("a blank item key must fail");
        assert!(
            comments.to_string().contains("itemKey must not be blank"),
            "the refusal names the parameter: {comments}"
        );
    }

    #[test]
    fn the_radius_renderer_reports_the_item_and_its_open_items() {
        let listed = work_radius_text(&WorkItemRadiusResponse {
            item:     work_item("denkhaus/work#7", "Adjudicate", "open"),
            radius:   vec![work_item("denkhaus/work#9", "Watchdog tuning", "open")],
            residual: Vec::new(),
        });
        assert_eq!(
            listed.lines().next(),
            Some("denkhaus/work#7 radius: 1 open work item(s):"),
            "the head names the work item and the radius size: {listed}"
        );
        assert!(
            listed.contains("denkhaus/work#9 — Watchdog tuning [open] prio 2"),
            "one line per blocking work item: {listed}"
        );

        let empty = work_radius_text(&WorkItemRadiusResponse {
            item:     work_item("denkhaus/work#7", "Adjudicate", "open"),
            radius:   Vec::new(),
            residual: Vec::new(),
        });
        assert!(
            empty.contains("nothing blocks its closure"),
            "the empty radius blocks nothing: {empty}"
        );

        // Soft residuals (work#1434): an empty BLOCKING radius with a
        // painpoint-born residual still names the pointer.
        let soft = work_radius_text(&WorkItemRadiusResponse {
            item:     work_item("denkhaus/work#7", "Adjudicate", "open"),
            radius:   Vec::new(),
            residual: vec![work_item("denkhaus/work#9", "Watchdog tuning", "open")],
        });
        assert!(
            soft.contains("nothing blocks its closure"),
            "a soft residual never blocks: {soft}"
        );
        assert!(
            soft.contains(
                "denkhaus/work#9 — Watchdog tuning [open] prio 2 (painpoint/deferred-born \
                           residual, does not block)"
            ),
            "the residual pointer stays visible: {soft}"
        );

        // Mixed case (work#1667): a blocking radius WITH residuals
        // prints both — the residual pointer rides behind the
        // blockers in the close's did-not-block line shape.
        let mixed = work_radius_text(&WorkItemRadiusResponse {
            item:     work_item("denkhaus/work#7", "Adjudicate", "open"),
            radius:   vec![work_item("denkhaus/work#9", "Watchdog tuning", "open")],
            residual: vec![work_item("denkhaus/work#11", "Loop docs", "open")],
        });
        assert!(
            mixed.contains("denkhaus/work#7 radius: 1 open work item(s):"),
            "the head still names the work item and the radius size: {mixed}"
        );
        assert!(
            mixed.contains("denkhaus/work#9 — Watchdog tuning [open] prio 2"),
            "the blocking work item still leads: {mixed}"
        );
        assert!(
            mixed.contains(
                "residual pointer (painpoint/deferred-born, did not block): \
                           denkhaus/work#11 (Loop docs)"
            ),
            "the residual pointer prints alongside the blockers: {mixed}"
        );
        let lines: Vec<&str> = mixed.lines().collect();
        let blocker_line = lines
            .iter()
            .position(|line| line.contains("denkhaus/work#9"))
            .expect("the blocker line exists");
        let residual_line = lines
            .iter()
            .position(|line| line.contains("denkhaus/work#11"))
            .expect("the residual line exists");
        assert!(
            residual_line > blocker_line,
            "the residual pointer reads after the blockers: {mixed}"
        );
    }

    #[test]
    fn the_comments_renderer_reads_the_answer_channel_oldest_first() {
        let comments = vec![
            WorkItemComment {
                author:     "adjudicator-bot".to_string(),
                body:       "parked-fork: residual file — unfinished or exempt?".to_string(),
                created_at: None,
                url:        None,
            },
            WorkItemComment {
                author:     "denkhaus".to_string(),
                body:       "exempt — the residual ships as-is".to_string(),
                created_at: None,
                url:        None,
            },
        ];
        let listed = work_comments_text("denkhaus/work#7", &comments);
        assert_eq!(
            listed.lines().next(),
            Some("2 comment(s) on denkhaus/work#7, oldest first:"),
            "the head names count and item: {listed}"
        );
        let lines: Vec<&str> = listed.lines().collect();
        assert!(
            lines[1].contains("[1] adjudicator-bot"),
            "the parked question reads first: {listed}"
        );
        assert!(
            lines[2].contains("[2] denkhaus") && lines[2].contains("exempt"),
            "the operator's answer reads after it: {listed}"
        );

        assert_eq!(
            work_comments_text("denkhaus/work#7", &[]),
            "no comments on denkhaus/work#7 yet — the answer channel is empty"
        );
    }
}
