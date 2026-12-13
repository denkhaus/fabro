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
/// run. The server picks the highest-priority unclaimed item (skipping
/// items blocked by an open Blocked-By edge, work#1682) and grants it
/// exclusively (one live claim per item and per run).
#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabroWorkNextParams {
    /// The project id; omit it to use THIS run's project (its target
    /// repository binding resolves server-side).
    pub project:  Option<String>,
    /// The lane to claim for, e.g. `loop`.
    pub lane:     String,
    /// Claim exactly this item (the goal-named fast path) instead of the
    /// highest-priority free item. Refused when the item is not free or
    /// is blocked by an open Blocked-By edge (work#1682).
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
/// writing is the human's surface (tracker/UI) or the supervisor write
/// door's `fabro_work_comment_create` twin (denkhaus/work#1753).
#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabroWorkCommentsParams {
    /// The project id; omit it to use THIS run's project.
    pub project:  Option<String>,
    /// The provider-stable item key, e.g. `denkhaus/work#123`.
    #[serde(rename = "itemKey")]
    pub item_key: String,
}

/// `fabro_work_comment_create` (denkhaus/work#1753, ADR-0056): write one
/// comment on a work item through the server-side tracker-provider write
/// door — the supervisor's answer-channel voice. The server appends the
/// mandatory machine-readable provenance block (a trailing `via fabro`
/// line naming the acting principal) to the body before the comment
/// reaches the tracker, so humans and gears read the author behind the
/// forge account: the body you pass is prose, the marking is the door's.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabroWorkCommentCreateParams {
    /// The project id; omit it to use THIS run's project.
    pub project:  Option<String>,
    /// The provider-stable item key, e.g. `denkhaus/work#123`.
    #[serde(rename = "itemKey")]
    pub item_key: String,
    /// The comment body (the prose) — non-blank; a blank value is
    /// refused. The provenance block is appended server-side.
    pub body:     String,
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

/// A validated comment write: a resolved project, a non-blank item key,
/// and a non-blank body — the read validation plus the prose.
#[derive(Debug, PartialEq, Eq, serde::Serialize)]
pub struct ValidatedWorkCommentCreate {
    pub project:  String,
    pub item_key: String,
    pub body:     String,
}

impl TryFrom<FabroWorkCommentCreateParams> for ValidatedWorkCommentCreate {
    type Error = ToolError;

    fn try_from(params: FabroWorkCommentCreateParams) -> Result<Self, Self::Error> {
        Ok(Self {
            project:  resolve_project(params.project.as_deref())?,
            item_key: non_blank(&params.item_key, "itemKey")?,
            body:     non_blank(&params.body, "body")?,
        })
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

/// The top of the priority window the mandatory filing labels accept
/// (work#2026): `prio:p0` (highest) through `prio:p{WORK_ITEM_PRIORITY_MAX}`
/// (lowest). The tool refuses a priority outside the window; the server
/// refuses a filing whose labels lack a prio label entirely.
pub(crate) const WORK_ITEM_PRIORITY_MAX: u8 = 4;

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

/// The work-item type vocabulary (work#2026): one of these four values
/// is mandatory on every filing and files the `type:<t>` label. The
/// serde names ARE the label values — kebab-case, which for these
/// single words is the lowercase form.
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, PartialEq, Eq, strum::Display)]
#[serde(rename_all = "kebab-case")]
#[strum(serialize_all = "kebab-case")]
pub enum FabroWorkItemType {
    Task,
    Bug,
    Feature,
    Epic,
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
    /// The item's priority, 0 (highest) to 4 (lowest) — files the
    /// `prio:pN` label. Required on every filing (work#2026): the
    /// server refuses a create without both this and `type`.
    #[schemars(range(min = 0, max = WORK_ITEM_PRIORITY_MAX))]
    pub priority:     u8,
    /// The item type: task, bug, feature or epic — files the
    /// `type:<t>` label. Required on every filing (work#2026): the
    /// server refuses a create without both this and `priority`.
    #[serde(rename = "type")]
    pub item_type:    FabroWorkItemType,
    /// Additional labels beyond the project label and the derived
    /// prio:/type: labels.
    #[serde(default)]
    pub labels:       Vec<String>,
    /// The lane to file into: the lane NAME as the project declares it
    /// (e.g. `develop`). The server resolves it to the lane label and
    /// refuses an unknown lane, naming the declared ones. Omit it to
    /// file an item into NO lane — the human-triage backlog, which no
    /// agent lane claims. File without a lane when the fix surface is
    /// outside this repository or the work waits on a deploy or a live
    /// observation: no lane's run can land it, and a laned item costs
    /// that lane's run one claim-and-release lap per encounter.
    pub lane:         Option<String>,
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

/// `fabro_work_relane` (denkhaus/work#2154, operator decision
/// 2026-12-12): move an unambiguously misrouted work item to the
/// operator's queue — the placement is fixed server-side (no lane,
/// the `ops` topic label on); the evidence sentence is mandatory and
/// lands as the audit comment.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabroWorkRelaneParams {
    /// The project id; omit it to use THIS run's project.
    pub project:  Option<String>,
    /// The provider-stable item key, e.g. `denkhaus/work#123`.
    #[serde(rename = "itemKey")]
    pub item_key: String,
    /// The evidence sentence that establishes the misroute — must be
    /// unambiguous from the item's own text or the repo's declared
    /// facts; it lands as the item's audit comment verbatim.
    pub evidence: String,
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
/// means the lane has no free item; `blocked` (lane backpressure,
/// denkhaus/work#2123) means the lane is DRAINED behind a pending merge:
/// the pool fell through every free item (one pending merge never blocks
/// a free item's grant) and found none, so the answer carries the
/// blocking claim and its PR merge state when the platform observed one
/// (denkhaus/work#2082) — the declared park route: park this lap, the
/// merge verdict re-opens the lane.
#[derive(Debug, Serialize)]
pub struct WorkNextResult {
    pub outcome:  String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claim:    Option<WorkClaim>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item:     Option<WorkItem>,
    /// The blocking claim's PR merge state — present only on the
    /// backpressure-blocked outcome (the drained lane): `merged` means
    /// the PR is recorded merged and the serving stack lags the repo's
    /// land arm; `open` means the merge verdict is genuinely pending.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_state: Option<fabro_types::PullRequestState>,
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
        outcome:  response.outcome.to_string(),
        claim:    response.claim,
        item:     response.item,
        pr_state: response.pr_state,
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

/// Write one comment on a work item through the supervisor write door
/// (denkhaus/work#1753): the server appends the mandatory provenance
/// block naming the acting principal, so the answer-channel voice is
/// attributable even though the forge account is the server's.
pub async fn work_comment_create(
    backend: Arc<dyn FabroToolBackend>,
    params: ValidatedWorkCommentCreate,
) -> ToolResult<ValidatedWorkCommentCreate> {
    backend
        .work_item_comment_create(&params.project, &params.item_key, &params.body)
        .await
        .map_err(|err| ToolError::from_anyhow(&err))?;
    Ok(params)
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

/// One label family (prio:/type:) may carry exactly one value: a raw
/// `labels` entry naming a DIFFERENT value of a family the required
/// parameters already set is refused, the identical value passes (it
/// dedups server-side). The same rule the CLI's create door enforces —
/// silent disagreement would file two labels of one family.
fn reject_conflicting_family(
    raw_labels: &[String],
    family: &str,
    derived: &str,
) -> Result<(), ToolError> {
    let prefix = format!("{family}:");
    for label in raw_labels {
        if label.starts_with(&prefix) && label != derived {
            return Err(ToolError::message(format!(
                "conflicting {family} labels: labels entry '{label}' contradicts '{derived}' \
                 (drop the raw label or align it)"
            )));
        }
    }
    Ok(())
}

pub async fn work_create(
    backend: Arc<dyn FabroToolBackend>,
    params: FabroWorkCreateParams,
) -> ToolResult<WorkItem> {
    let project = resolve_project(params.project.as_deref())?;
    let title = non_blank(&params.title, "title")?;
    let body = non_blank(&params.body, "body")?;
    // The mandatory filing labels (work#2026): the required priority and
    // type parameters DERIVE the prio:/type: labels — the caller never
    // hand-spells them. A priority outside the window cannot produce a
    // label the server accepts, so it is refused here, teaching the bound.
    if params.priority > WORK_ITEM_PRIORITY_MAX {
        return Err(ToolError::message(format!(
            "priority must be 0-{WORK_ITEM_PRIORITY_MAX} (files the prio:pN label), got {}",
            params.priority
        )));
    }
    let priority_label = format!("prio:p{}", params.priority);
    let type_label = format!("type:{}", params.item_type);
    reject_conflicting_family(&params.labels, "prio", &priority_label)?;
    reject_conflicting_family(&params.labels, "type", &type_label)?;
    // A present lane is non-blank (a blank value is a caller error) and
    // must not contradict a raw lane: family entry in `labels` — the
    // server refuses that pair; refuse it here, naming the rule.
    let lane = match params.lane.as_deref() {
        Some(value) => Some(non_blank(value, "lane")?),
        None => None,
    };
    let mut labels = params.labels;
    labels.push(priority_label);
    labels.push(type_label);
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
        .work_create(
            &project,
            &title,
            &body,
            labels,
            lane.as_deref(),
            observations,
        )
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

/// `fabro_work_relane` (denkhaus/work#2154): the boundary the tool
/// enforces is the blank-value gate only — item key and evidence must
/// be non-blank. The lock refusal, the fixed placement and the audit
/// comment are the SERVER door's enforcement; the ambiguity judgment
/// is the workflow prompt's.
pub async fn work_relane(
    backend: Arc<dyn FabroToolBackend>,
    params: FabroWorkRelaneParams,
) -> ToolResult<WorkItem> {
    let project = resolve_project(params.project.as_deref())?;
    let item_key = non_blank(&params.item_key, "itemKey")?;
    let evidence = non_blank(&params.evidence, "evidence")?;
    backend
        .work_relane(&project, &item_key, &evidence)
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
            Some(claim) => {
                // The declared park route (denkhaus/work#2123): a blocked
                // outcome means the lane is DRAINED behind the pending
                // merge — the pool fell through every free item first, so
                // a retry cannot open the lane. The merge verdict does.
                // Park this lap; the deploy-lag signal
                // (denkhaus/work#2082) rides the same answer when the
                // platform observed the blocking PR merged.
                let mut text = format!(
                    "lane backpressure: claim {} on {} (run {}) still awaits its merge — \
                     the lane is drained behind it: park this lap and wait for the merge \
                     verdict, a retry cannot open the lane",
                    claim.claim_id, claim.item_key, claim.run_id
                );
                if result.pr_state == Some(fabro_types::PullRequestState::Merged) {
                    text.push_str(
                        " — but its PR is recorded MERGED: the serving stack lags the \
                         repo's land arm; route or park, do not spin claim laps",
                    );
                }
                text
            }
            None => "lane backpressure: the lane is drained behind an open run PR; park \
                     this lap and wait for the merge verdict"
                .to_string(),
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
        for residual in &result.residual_radius {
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
    for residual in &result.residual_radius {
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

/// The write's one-line rendering: the item, the fact head of the body,
/// and the provenance note — the tool's contract is that the landed
/// comment carries the server-stamped block.
pub fn work_comment_create_text(result: &ValidatedWorkCommentCreate) -> String {
    let head = super::common::first_line_capped(&result.body, 120);
    format!(
        "commented on {} (provenance-marked by the door): {head}",
        result.item_key
    )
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

/// The re-lane rendering: the moved item and its new labels — the ops
/// label's presence is the caller's visible confirmation of the fixed
/// placement.
pub fn work_relane_text(result: &WorkItem) -> String {
    format!(
        "re-laned {} — {} [{}] to the operator queue (labels: {})",
        result.item_key,
        result.title,
        result.state,
        result.labels.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use fabro_api::types::{ApiQuestion, SubmitAnswerRequest, WorkClaimState};

    use super::*;

    /// The create-capturing backend: `work_create` records the labels
    /// the tool derived and the lane it named, `work_relane` records
    /// the re-lane mapping; every other door bails — the tests below
    /// drive only those two mappings.
    struct CreateCaptureBackend {
        calls:        Mutex<Vec<CapturedCreate>>,
        relane_calls: Mutex<Vec<CapturedRelane>>,
    }

    /// One recorded create: the project, the labels the tool derived,
    /// and the lane it named.
    struct CapturedCreate {
        project: String,
        labels:  Vec<String>,
        lane:    Option<String>,
    }

    /// One recorded re-lane: the resolved project, the item key and
    /// the evidence exactly as the door will receive them.
    struct CapturedRelane {
        project:  String,
        item_key: String,
        evidence: String,
    }

    impl CreateCaptureBackend {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                calls:        Mutex::new(Vec::new()),
                relane_calls: Mutex::new(Vec::new()),
            })
        }
    }

    fn bails<T>(what: &str) -> anyhow::Result<T> {
        Err(anyhow::anyhow!(
            "bailing backend: {what} must not be called"
        ))
    }

    #[async_trait::async_trait]
    impl FabroToolBackend for CreateCaptureBackend {
        async fn work_create(
            &self,
            project: &str,
            _title: &str,
            _body: &str,
            labels: Vec<String>,
            lane: Option<&str>,
            _observations: Vec<fabro_types::ObservationRef>,
        ) -> anyhow::Result<WorkItem> {
            self.calls
                .lock()
                .expect("create calls lock")
                .push(CapturedCreate {
                    project: project.to_string(),
                    labels,
                    lane: lane.map(str::to_string),
                });
            Ok(WorkItem {
                item_key:   "denkhaus/work#9".to_string(),
                title:      "Captured".to_string(),
                body:       String::new(),
                state:      "open".to_string(),
                labels:     Vec::new(),
                priority:   2,
                url:        "https://example.invalid/denkhaus/work/issues/9".to_string(),
                updated_at: None,
                created_at: None,
                closed_at:  None,
                locked:     None,
                fetched_at: None,
                blocked_by: Vec::new(),
                blocks:     Vec::new(),
            })
        }

        async fn work_relane(
            &self,
            project: &str,
            item_key: &str,
            evidence: &str,
        ) -> anyhow::Result<WorkItem> {
            self.relane_calls
                .lock()
                .expect("relane calls lock")
                .push(CapturedRelane {
                    project:  project.to_string(),
                    item_key: item_key.to_string(),
                    evidence: evidence.to_string(),
                });
            Ok(WorkItem {
                item_key:   item_key.to_string(),
                title:      "Misrouted".to_string(),
                body:       String::new(),
                state:      "open".to_string(),
                labels:     vec![fabro_work::OPS_TOPIC_LABEL.to_string()],
                priority:   2,
                url:        "https://example.invalid/denkhaus/work/issues/9".to_string(),
                updated_at: None,
                created_at: None,
                closed_at:  None,
                locked:     None,
                fetched_at: None,
                blocked_by: Vec::new(),
                blocks:     Vec::new(),
            })
        }

        async fn create_run_from_intent(
            &self,
            _intent: fabro_types::RunIntent,
        ) -> anyhow::Result<fabro_types::RunId> {
            bails("create_run_from_intent")
        }

        async fn resolve_run(&self, selector: &str) -> anyhow::Result<fabro_types::Run> {
            bails(selector)
        }

        async fn retrieve_run(
            &self,
            run_id: &fabro_types::RunId,
        ) -> anyhow::Result<fabro_types::Run> {
            bails(&run_id.to_string())
        }

        async fn start_run(
            &self,
            run_id: &fabro_types::RunId,
            _resume: bool,
        ) -> anyhow::Result<fabro_types::Run> {
            bails(&run_id.to_string())
        }

        async fn approve_run(
            &self,
            run_id: &fabro_types::RunId,
        ) -> anyhow::Result<fabro_types::Run> {
            bails(&run_id.to_string())
        }

        async fn deny_run(
            &self,
            run_id: &fabro_types::RunId,
            _reason: Option<String>,
        ) -> anyhow::Result<fabro_types::Run> {
            bails(&run_id.to_string())
        }

        async fn cancel_run(
            &self,
            run_id: &fabro_types::RunId,
        ) -> anyhow::Result<fabro_types::Run> {
            bails(&run_id.to_string())
        }

        async fn interrupt_run(&self, run_id: &fabro_types::RunId) -> anyhow::Result<()> {
            bails(&run_id.to_string())
        }

        async fn steer_run(
            &self,
            run_id: &fabro_types::RunId,
            _text: String,
            _interrupt: bool,
        ) -> anyhow::Result<()> {
            bails(&run_id.to_string())
        }

        async fn archive_run(
            &self,
            run_id: &fabro_types::RunId,
        ) -> anyhow::Result<fabro_types::Run> {
            bails(&run_id.to_string())
        }

        async fn unarchive_run(
            &self,
            run_id: &fabro_types::RunId,
        ) -> anyhow::Result<fabro_types::Run> {
            bails(&run_id.to_string())
        }

        async fn list_store_runs(
            &self,
            _filter: fabro_client::StoreRunFilter,
        ) -> anyhow::Result<Vec<fabro_types::Run>> {
            bails("list_store_runs")
        }

        async fn link_run_parent(
            &self,
            child: &fabro_types::RunId,
            parent: &fabro_types::RunId,
        ) -> anyhow::Result<fabro_types::Run> {
            bails(&format!("{child}-{parent}"))
        }

        async fn unlink_run_parent(
            &self,
            child: &fabro_types::RunId,
        ) -> anyhow::Result<fabro_types::Run> {
            bails(&child.to_string())
        }

        async fn get_run_state(
            &self,
            run_id: &fabro_types::RunId,
        ) -> anyhow::Result<fabro_types::RunProjection> {
            bails(&run_id.to_string())
        }

        async fn list_run_stream(
            &self,
            run_id: &fabro_types::RunId,
            _after: u64,
            _limit: Option<usize>,
        ) -> anyhow::Result<Vec<fabro_types::RunStreamItem>> {
            bails(&run_id.to_string())
        }

        async fn list_run_questions(
            &self,
            run_id: &fabro_types::RunId,
        ) -> anyhow::Result<Vec<ApiQuestion>> {
            bails(&run_id.to_string())
        }

        async fn submit_run_answer(
            &self,
            run_id: &fabro_types::RunId,
            _question_id: &str,
            _body: SubmitAnswerRequest,
        ) -> anyhow::Result<()> {
            bails(&run_id.to_string())
        }
    }

    fn create_params(
        priority: u8,
        item_type: FabroWorkItemType,
        labels: Vec<String>,
    ) -> FabroWorkCreateParams {
        FabroWorkCreateParams {
            project: Some("fabro".to_string()),
            title: "a title".to_string(),
            body: "the spec".to_string(),
            priority,
            item_type,
            labels,
            lane: None,
            observations: Vec::new(),
        }
    }

    /// The mandatory filing labels (work#2026): the required priority
    /// and type parameters DERIVE the prio:/type: labels into the array
    /// the backend sends — the caller's extra labels ride beside them.
    #[tokio::test]
    async fn the_create_derives_the_mandatory_labels_into_the_labels_array() {
        let backend = CreateCaptureBackend::new();
        work_create(
            Arc::clone(&backend) as Arc<dyn FabroToolBackend>,
            create_params(2, FabroWorkItemType::Bug, vec!["lane:loop".to_string()]),
        )
        .await
        .expect("a normal create maps");
        let calls = backend.calls.lock().expect("create calls lock");
        let captured = calls.last().expect("one create call");
        assert_eq!(captured.project, "fabro");
        let labels = &captured.labels;
        for expected in ["lane:loop", "prio:p2", "type:bug"] {
            assert!(
                labels.iter().any(|label| label == expected),
                "the derived label {expected} rides the array: {labels:?}"
            );
        }
    }

    /// The lane choice (denkhaus/work#2154): a present `lane` travels to
    /// the backend as the lane NAME — the server resolves it to the lane
    /// label and refuses an unknown one — while the raw labels pass
    /// through untouched (no lane label is derived client-side).
    #[tokio::test]
    async fn an_explicit_lane_travels_to_the_backend_as_the_lane_name() {
        let backend = CreateCaptureBackend::new();
        let mut params = create_params(1, FabroWorkItemType::Task, vec!["deferred".to_string()]);
        params.lane = Some("develop".to_string());
        work_create(Arc::clone(&backend) as Arc<dyn FabroToolBackend>, params)
            .await
            .expect("a laned create maps");
        let calls = backend.calls.lock().expect("create calls lock");
        let captured = calls.last().expect("one create call");
        assert_eq!(captured.lane.as_deref(), Some("develop"));
        let labels = &captured.labels;
        assert!(
            labels.iter().all(|label| !label.starts_with("lane:")),
            "the lane label is the server's to derive, never the tool's: {labels:?}"
        );
    }

    /// The default is unchanged (denkhaus/work#2154): a create without
    /// `lane` carries NO lane to the backend — the item lands in no lane
    /// unless the caller's raw labels name one, exactly as before.
    #[tokio::test]
    async fn an_omitted_lane_carries_no_lane_to_the_backend() {
        let backend = CreateCaptureBackend::new();
        work_create(
            Arc::clone(&backend) as Arc<dyn FabroToolBackend>,
            create_params(1, FabroWorkItemType::Task, Vec::new()),
        )
        .await
        .expect("an unlaned create maps");
        let calls = backend.calls.lock().expect("create calls lock");
        let captured = calls.last().expect("one create call");
        assert_eq!(
            captured.lane.as_deref(),
            None,
            "no lane is chosen by default"
        );
    }

    /// A blank lane is a caller error, refused before the backend — the
    /// same posture as a blank lane on the claim door.
    #[tokio::test]
    async fn a_blank_lane_is_refused_before_the_backend() {
        let backend = CreateCaptureBackend::new();
        let mut params = create_params(1, FabroWorkItemType::Task, Vec::new());
        params.lane = Some("  ".to_string());
        let error = work_create(Arc::clone(&backend) as Arc<dyn FabroToolBackend>, params)
            .await
            .expect_err("a blank lane is refused");
        assert!(error.to_string().contains("lane"), "{error}");
        assert!(
            backend.calls.lock().expect("create calls lock").is_empty(),
            "the refused create never reached the backend"
        );
    }

    /// `lane` is OPTIONAL on the wire: the minimal params still parse
    /// without it.
    #[test]
    fn the_lane_param_is_optional() {
        let parsed: FabroWorkCreateParams = serde_json::from_value(serde_json::json!({
            "title": "a title",
            "body": "the spec",
            "priority": 1,
            "type": "task"
        }))
        .expect("the minimal params parse without a lane");
        assert_eq!(parsed.lane, None);
    }

    /// Every type variant maps onto its label value (the vocabulary is
    /// the serde kebab-case name).
    #[tokio::test]
    async fn every_type_variant_maps_to_its_label_value() {
        let vocabulary = [
            (FabroWorkItemType::Task, "type:task"),
            (FabroWorkItemType::Bug, "type:bug"),
            (FabroWorkItemType::Feature, "type:feature"),
            (FabroWorkItemType::Epic, "type:epic"),
        ];
        for (item_type, expected) in vocabulary {
            let backend = CreateCaptureBackend::new();
            work_create(
                Arc::clone(&backend) as Arc<dyn FabroToolBackend>,
                create_params(0, item_type, Vec::new()),
            )
            .await
            .expect("each variant maps");
            let calls = backend.calls.lock().expect("create calls lock");
            let labels = &calls.last().expect("one create call").labels;
            assert!(
                labels.iter().any(|label| label == expected),
                "{item_type} files {expected}: {labels:?}"
            );
        }
    }

    /// A priority outside 0-4 is refused locally with the bound named —
    /// never a server round-trip over a label the server must refuse.
    #[tokio::test]
    async fn an_out_of_window_priority_is_refused_teaching_the_bound() {
        let backend = CreateCaptureBackend::new();
        let error = work_create(
            Arc::clone(&backend) as Arc<dyn FabroToolBackend>,
            create_params(5, FabroWorkItemType::Task, Vec::new()),
        )
        .await
        .expect_err("priority 5 is refused");
        let message = error.to_string();
        assert!(message.contains("0-4"), "{message}");
        assert!(message.contains("prio"), "{message}");
        assert!(
            backend.calls.lock().expect("create calls lock").is_empty(),
            "the refused create never reached the backend"
        );
    }

    /// A raw `labels` entry contradicting the required parameters is
    /// refused, naming both values — silent disagreement would file two
    /// labels of one family (the CLI's identical rule).
    #[tokio::test]
    async fn a_contradicting_family_label_is_refused_naming_both_values() {
        let backend = CreateCaptureBackend::new();
        let error = work_create(
            Arc::clone(&backend) as Arc<dyn FabroToolBackend>,
            create_params(2, FabroWorkItemType::Bug, vec![
                "prio:p1".to_string(),
                "type:bug".to_string(),
            ]),
        )
        .await
        .expect_err("a contradicting prio label is refused");
        let message = error.to_string();
        assert!(message.contains("prio:p1"), "{message}");
        assert!(message.contains("prio:p2"), "{message}");

        let error = work_create(
            Arc::clone(&backend) as Arc<dyn FabroToolBackend>,
            create_params(2, FabroWorkItemType::Bug, vec!["type:task".to_string()]),
        )
        .await
        .expect_err("a contradicting type label is refused");
        let message = error.to_string();
        assert!(message.contains("type:task"), "{message}");
        assert!(message.contains("type:bug"), "{message}");
    }

    /// The wire shape of the tool's parameters: `type` is the arg name
    /// (the CLI flag's name), `priority` and `type` are REQUIRED, and
    /// the type vocabulary is enforced at deserialization.
    #[test]
    fn the_params_deserialize_type_and_require_both_families() {
        let parsed: FabroWorkCreateParams = serde_json::from_value(serde_json::json!({
            "title": "a title",
            "body": "the spec",
            "priority": 1,
            "type": "feature"
        }))
        .expect("the minimal params parse");
        assert_eq!(parsed.priority, 1);
        assert_eq!(parsed.item_type, FabroWorkItemType::Feature);

        let error = serde_json::from_value::<FabroWorkCreateParams>(serde_json::json!({
            "title": "a title",
            "body": "the spec",
            "type": "bug"
        }))
        .expect_err("a create without priority does not parse");
        assert!(
            error.to_string().contains("priority"),
            "the refusal names the missing parameter: {error}"
        );

        let error = serde_json::from_value::<FabroWorkCreateParams>(serde_json::json!({
            "title": "a title",
            "body": "the spec",
            "priority": 1
        }))
        .expect_err("a create without type does not parse");
        assert!(
            error.to_string().contains("type"),
            "the refusal names the missing parameter: {error}"
        );

        let error = serde_json::from_value::<FabroWorkCreateParams>(serde_json::json!({
            "title": "a title",
            "body": "the spec",
            "priority": 1,
            "type": "story"
        }))
        .expect_err("an out-of-vocabulary type does not parse");
        assert!(
            error.to_string().contains("task, bug, feature or epic")
                || error.to_string().to_lowercase().contains("unknown variant"),
            "the refusal names the vocabulary: {error}"
        );
    }

    /// The generated tool schema carries the mandate: `priority` and
    /// `type` are required members, the priority window is annotated,
    /// and the type enum is the four-value vocabulary.
    #[test]
    fn the_tool_schema_states_the_mandate() {
        let definition = crate::tool_definitions()
            .iter()
            .find(|definition| definition.name == super::super::FABRO_WORK_CREATE_TOOL_NAME)
            .expect("the create tool is in the shared catalog");
        let schema = &definition.parameters;
        let required = schema["required"].as_array().expect("the required list");
        for member in ["title", "body", "priority", "type"] {
            assert!(
                required.iter().any(|value| value == member),
                "{member} is required: {required:?}"
            );
        }
        assert_eq!(
            schema["properties"]["priority"]["maximum"],
            serde_json::json!(WORK_ITEM_PRIORITY_MAX),
            "the priority window rides the schema"
        );
        // The type vocabulary rides the schema — the property is a $ref
        // to the named definition, the enum lives there.
        let type_ref = schema["properties"]["type"]["$ref"]
            .as_str()
            .and_then(|ref_uri| ref_uri.strip_prefix("#/$defs/"))
            .expect("the type property references its definition");
        assert_eq!(
            schema["$defs"][type_ref]["enum"],
            serde_json::json!(["task", "bug", "feature", "epic"]),
            "the type vocabulary rides the schema"
        );
        let prose = definition.description.replace('`', "");
        assert!(
            prose.contains("are required on EVERY filing"),
            "the description states the mandate: {prose}"
        );
        assert!(
            prose.contains("the server refuses a create without both"),
            "the description states what the server does beyond it: {prose}"
        );
        assert!(
            prose.contains("the refusal names the missing families"),
            "the description states the refusal's shape: {prose}"
        );
    }

    fn next_params(project: &str, lane: &str, run: Option<&str>) -> FabroWorkNextParams {
        FabroWorkNextParams {
            project:  Some(project.to_string()),
            lane:     lane.to_string(),
            item_key: None,
            run:      run.map(str::to_string),
        }
    }

    // ── fabro_work_relane (denkhaus/work#2154) ─────────────────────────
    // The tool's own enforcement is the blank-value gate and the
    // mapping; lock, placement and audit live in the server door.

    fn relane_params(item_key: &str, evidence: &str) -> FabroWorkRelaneParams {
        FabroWorkRelaneParams {
            project:  Some(" fabro ".to_string()),
            item_key: item_key.to_string(),
            evidence: evidence.to_string(),
        }
    }

    /// A valid request resolves `self`/names the project and travels
    /// trimmed: the door receives exactly the sentence that becomes the
    /// audit comment.
    #[tokio::test]
    async fn a_relane_request_trims_and_travels_to_the_backend() {
        let backend = CreateCaptureBackend::new();
        let result = work_relane(
            Arc::clone(&backend) as Arc<dyn FabroToolBackend>,
            relane_params(
                " denkhaus/work#2033 ",
                " fix is in fabro-tofu, outside this repo ",
            ),
        )
        .await
        .expect("a normal relane maps");
        assert_eq!(result.item_key, "denkhaus/work#2033");
        let calls = backend.relane_calls.lock().expect("relane calls lock");
        let captured = calls.last().expect("one relane call");
        assert_eq!(captured.project, "fabro");
        assert_eq!(captured.item_key, "denkhaus/work#2033");
        assert_eq!(captured.evidence, "fix is in fabro-tofu, outside this repo");
    }

    /// The blank-value gate: a blank itemKey or a blank evidence is
    /// refused BEFORE the backend — the audit comment cannot exist
    /// without its evidence sentence.
    #[tokio::test]
    async fn a_blank_relane_value_is_refused_before_the_backend() {
        for params in [
            relane_params("   ", "evidence"),
            relane_params("denkhaus/work#2033", ""),
            relane_params("denkhaus/work#2033", "  \n "),
        ] {
            let backend = CreateCaptureBackend::new();
            let error = work_relane(Arc::clone(&backend) as Arc<dyn FabroToolBackend>, params)
                .await
                .expect_err("a blank relane value is refused");
            assert!(error.to_string().contains("must not be blank"), "{error}");
            assert!(
                backend
                    .relane_calls
                    .lock()
                    .expect("relane calls lock")
                    .is_empty(),
                "the refused relane never reached the backend"
            );
        }
    }

    /// The wire shape: `itemKey` and `evidence` are both REQUIRED — the
    /// params do not parse without them.
    #[test]
    fn the_relane_params_require_item_key_and_evidence() {
        let parsed: FabroWorkRelaneParams = serde_json::from_value(serde_json::json!({
            "itemKey": "denkhaus/work#2033",
            "evidence": "fix is in another repository"
        }))
        .expect("the minimal params parse");
        assert_eq!(parsed.project, None);

        let error = serde_json::from_value::<FabroWorkRelaneParams>(serde_json::json!({
            "itemKey": "denkhaus/work#2033"
        }))
        .expect_err("a relane without evidence does not parse");
        assert!(
            error.to_string().contains("evidence"),
            "the refusal names the missing parameter: {error}"
        );
    }

    /// The exact-description contract: the catalog description states
    /// the fixed placement, the lock, the audit trace and the honest
    /// ambiguity boundary — what the door enforces and what stays
    /// prompt-side.
    #[test]
    fn the_relane_description_states_its_boundary() {
        let definition = crate::tool_definitions()
            .iter()
            .find(|definition| definition.name == super::super::FABRO_WORK_RELANE_TOOL_NAME)
            .expect("the relane tool is in the shared catalog");
        let prose = definition.description.replace('`', "");
        for fragment in [
            "the placement is FIXED",
            fabro_work::OPS_TOPIC_LABEL,
            "the call names no lane",
            "the lock always wins",
            "The door cannot judge ambiguity",
            "stays release-only",
            "lands an audit comment",
            "the operator's door",
        ] {
            assert!(
                prose.contains(fragment),
                "the description states the boundary — missing {fragment:?}: {prose}"
            );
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
            outcome:  "granted".to_string(),
            claim:    Some(WorkClaim {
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
            item:     None,
            pr_state: None,
        };
        let text = work_next_text(&granted);
        assert!(text.contains("denkhaus/work#1"));
        assert!(text.contains("granted".to_string().as_str()) || text.contains("claimed"));

        let empty = WorkNextResult {
            outcome:  "empty".to_string(),
            claim:    None,
            item:     None,
            pr_state: None,
        };
        assert!(work_next_text(&empty).contains("no free work item"));
    }

    /// The backpressure block names the blocking claim's RUN and, when the
    /// platform observed the blocking PR merged, says so (denkhaus/work#2082)
    /// — the deploy-lag signal that lets a planner route instead of spinning
    /// claim laps.
    #[test]
    fn a_backpressure_block_names_the_run_and_the_merged_pr_state() {
        let blocked = |pr_state| WorkNextResult {
            outcome: "blocked".to_string(),
            claim: Some(WorkClaim {
                claim_id:       uuid::Uuid::nil(),
                granted_at:     chrono::Utc::now(),
                item_key:       "denkhaus/work#2022".to_string(),
                lane:           "develop".to_string(),
                pr_url:         Some("https://github.com/denkhaus/fabro/pull/898".to_string()),
                project_id:     "fabro".to_string(),
                release_reason: None,
                released_at:    None,
                run_id:         "01M9DFC2KT8PQ30MH5XM387MS5".to_string(),
                state:          WorkClaimState::AwaitingMerge,
                updated_at:     chrono::Utc::now(),
            }),
            item: None,
            pr_state,
        };

        let merged = work_next_text(&blocked(Some(fabro_types::PullRequestState::Merged)));
        assert!(
            merged.contains("01M9DFC2KT8PQ30MH5XM387MS5"),
            "the blocked text names the blocking claim's run: {merged}"
        );
        assert!(
            merged.contains("recorded MERGED"),
            "a merged blocking PR is named as merged: {merged}"
        );

        // The unobserved and open states never claim a merge.
        let unobserved = work_next_text(&blocked(None));
        assert!(unobserved.contains("(run 01M9DFC2KT8PQ30MH5XM387MS5)"));
        assert!(!unobserved.contains("MERGED"));
        let open = work_next_text(&blocked(Some(fabro_types::PullRequestState::Open)));
        assert!(!open.contains("MERGED"));
    }

    /// The declared park route (denkhaus/work#2123): a blocked outcome
    /// means the lane is DRAINED behind the pending merge — the text
    /// says so and tells the caller to park this lap, because a retry
    /// cannot open the lane.
    #[test]
    fn a_backpressure_block_declares_the_drained_lane_park_route() {
        let blocked = WorkNextResult {
            outcome:  "blocked".to_string(),
            claim:    Some(WorkClaim {
                claim_id:       uuid::Uuid::nil(),
                granted_at:     chrono::Utc::now(),
                item_key:       "denkhaus/work#2091".to_string(),
                lane:           "develop".to_string(),
                pr_url:         Some("https://github.com/denkhaus/fabro/pull/925".to_string()),
                project_id:     "fabro".to_string(),
                release_reason: None,
                released_at:    None,
                run_id:         "01M9GPBZ5X124W83KVA9CW9NYN".to_string(),
                state:          WorkClaimState::AwaitingMerge,
                updated_at:     chrono::Utc::now(),
            }),
            item:     None,
            pr_state: Some(fabro_types::PullRequestState::Open),
        };
        let text = work_next_text(&blocked);
        assert!(
            text.contains("the lane is drained behind it"),
            "the blocked text names the drained lane: {text}"
        );
        assert!(
            text.contains("park this lap"),
            "the blocked text declares the park route: {text}"
        );
        assert!(
            text.contains("a retry cannot open the lane"),
            "the blocked text forbids retry laps: {text}"
        );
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
            fetched_at: None,
            blocked_by: Vec::new(),
            blocks:     Vec::new(),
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
            fetched_at: None,
            blocked_by: Vec::new(),
            blocks:     Vec::new(),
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
            item:            work_item("denkhaus/work#7", "Adjudicate", "open"),
            radius:          vec![work_item("denkhaus/work#9", "Watchdog tuning", "open")],
            residual_radius: Vec::new(),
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
            item:            work_item("denkhaus/work#7", "Adjudicate", "open"),
            radius:          Vec::new(),
            residual_radius: Vec::new(),
        });
        assert!(
            empty.contains("nothing blocks its closure"),
            "the empty radius blocks nothing: {empty}"
        );

        // Soft residuals (work#1434): an empty BLOCKING radius with a
        // painpoint-born residual still names the pointer.
        let soft = work_radius_text(&WorkItemRadiusResponse {
            item:            work_item("denkhaus/work#7", "Adjudicate", "open"),
            radius:          Vec::new(),
            residual_radius: vec![work_item("denkhaus/work#9", "Watchdog tuning", "open")],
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
            item:            work_item("denkhaus/work#7", "Adjudicate", "open"),
            radius:          vec![work_item("denkhaus/work#9", "Watchdog tuning", "open")],
            residual_radius: vec![work_item("denkhaus/work#11", "Loop docs", "open")],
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

    /// The comment write validates the read shape plus the prose
    /// (denkhaus/work#1753): a resolved project, a non-blank item key,
    /// and a non-blank body — each refusal names its parameter.
    #[test]
    fn a_comment_write_validates_project_item_key_and_body() {
        let validated = ValidatedWorkCommentCreate::try_from(FabroWorkCommentCreateParams {
            project:  Some(" fabro ".to_string()),
            item_key: " denkhaus/work#7 ".to_string(),
            body:     "exempt — the residual ships as-is".to_string(),
        })
        .expect("a normal comment write validates");
        assert_eq!(validated.project, "fabro");
        assert_eq!(validated.item_key, "denkhaus/work#7");
        assert_eq!(validated.body, "exempt — the residual ships as-is");

        let error = ValidatedWorkCommentCreate::try_from(FabroWorkCommentCreateParams {
            project:  Some("fabro".to_string()),
            item_key: "   ".to_string(),
            body:     "an answer".to_string(),
        })
        .expect_err("a blank item key must fail");
        assert!(
            error.to_string().contains("itemKey must not be blank"),
            "the refusal names the parameter: {error}"
        );

        let error = ValidatedWorkCommentCreate::try_from(FabroWorkCommentCreateParams {
            project:  Some("fabro".to_string()),
            item_key: "denkhaus/work#7".to_string(),
            body:     "   ".to_string(),
        })
        .expect_err("a blank body must fail");
        assert!(
            error.to_string().contains("body must not be blank"),
            "the refusal names the parameter: {error}"
        );
    }

    /// The write's rendering names the item and the provenance contract
    /// — the tool's summary must never claim an unmarked body.
    #[test]
    fn the_comment_write_renderer_names_the_provenance_marking() {
        let text = work_comment_create_text(&ValidatedWorkCommentCreate {
            project:  "fabro".to_string(),
            item_key: "denkhaus/work#7".to_string(),
            body:     "exempt — the residual ships as-is".to_string(),
        });
        assert_eq!(
            text,
            "commented on denkhaus/work#7 (provenance-marked by the door): \
             exempt — the residual ships as-is"
        );
    }
}
