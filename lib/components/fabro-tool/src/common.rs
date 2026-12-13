use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, Utc};
use fabro_api::types;
use fabro_client::StoreRunFilter;
use fabro_store::platform_records::StagePosition;
use fabro_types::{
    OrchestrationField, OrchestrationVerdict, PairId, PairMessageRecord, PairMessageRequest,
    PairRecord, PairTranscriptResponse, Run, RunId, RunPairStatusResponse, StageId,
    WorkItemComment,
};
use fabro_util::exit::{self, ExitClass};
use futures::future::join_all;
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;

use crate::pr_push_resolution::PrPushResolutionResult;
use crate::run_mark::RunMarkOutcome;
use crate::run_merge::RunMergeResult;
use crate::run_push_resolution::RunPushResolutionResult;

#[derive(Debug)]
pub struct ToolError {
    message: String,
}

impl ToolError {
    pub fn message(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    pub fn from_anyhow(err: &anyhow::Error) -> Self {
        Self::message(format_tool_error(err))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ToolError {}

pub type ToolResult<T> = Result<T, ToolError>;

#[async_trait]
pub trait FabroToolBackend: Send + Sync {
    async fn create_workflow_version(
        &self,
        _source: crate::ValidatedWorkflowVersionCreate,
    ) -> anyhow::Result<fabro_types::WorkflowVersionId> {
        Err(workflow_version_tool_unavailable_error())
    }

    /// Read every text file under `directory` (workspace-relative) of
    /// `run_id`'s sandbox, keyed relative to the directory's parent — the
    /// `files_from` half of workflow-version registration (fabro-4b29).
    /// Only surfaces bound to a run's sandbox serve it; the default
    /// refuses with a teaching error.
    async fn read_run_sandbox_files(
        &self,
        _run_id: &RunId,
        _directory: &str,
    ) -> anyhow::Result<std::collections::BTreeMap<String, String>> {
        Err(run_sandbox_files_unavailable_error())
    }

    async fn create_run_from_intent(&self, intent: fabro_types::RunIntent)
    -> anyhow::Result<RunId>;

    async fn resolve_run(&self, selector: &str) -> anyhow::Result<Run>;
    async fn retrieve_run(&self, run_id: &RunId) -> anyhow::Result<Run>;
    /// Set a run's title (`fabro_run_set_title`, fabro-9711/ADR-0030).
    /// `run` selects the run (a prefix or workflow name); `None` means
    /// the session's own run. A scoped backend refuses a run outside its
    /// scope.
    async fn set_run_title(&self, _run: Option<&str>, _title: &str) -> anyhow::Result<Run> {
        Err(run_title_tool_unavailable_error())
    }
    /// Mark one orchestration field of a FOREIGN run
    /// (`fabro_run_mark`, ADR-0039 stage D): the adjudicator writes
    /// `merge`, the merger writes `closable`. The server's workflow
    /// allowlist is the authorization — the caller's own run is the
    /// writer, the named run is the target.
    async fn mark_run_orchestration(
        &self,
        _run: &str,
        _field: OrchestrationField,
        _verdict: OrchestrationVerdict,
    ) -> anyhow::Result<RunMarkOutcome> {
        Err(run_mark_tool_unavailable_error())
    }
    /// `fabro_run_queue` (ADR-0039 stage D part 2): the adjudication
    /// queue — terminal runs whose latest verdict on `field` is not
    /// settled, optionally narrowed to one workflow, each decorated with
    /// the work item and project of its latest claim. The pass-one
    /// worklist read, the tool twin of `fabro run queue`. A settled
    /// `verdict` (stage E) flips the join — the closing pass reads
    /// `closable = enabled`. The optional `requires` pair (work#1126)
    /// restricts the anti-join to runs whose latest verdict on the
    /// OTHER field IS the named one — the merger's worklist.
    async fn run_queue_settled(
        &self,
        _field: OrchestrationField,
        _workflow: Option<&str>,
        _verdict: Option<OrchestrationVerdict>,
        _requires: Option<(OrchestrationField, OrchestrationVerdict)>,
    ) -> anyhow::Result<Vec<types::RunQueueEntry>> {
        Err(read_tool_unavailable_error(FABRO_RUN_QUEUE_TOOL_NAME))
    }
    /// `fabro_run_merge` (ADR-0039 stage E): the technical integration
    /// act — merge the target run's pull request server-side. The door
    /// refuses non-merger workflows and runs without an enabled merge
    /// verdict; a conflict surfaces as the merge_conflict error.
    async fn merge_run(&self, _run_id: &fabro_types::RunId) -> anyhow::Result<RunMergeResult> {
        Err(write_tool_unavailable_error(FABRO_RUN_MERGE_TOOL_NAME))
    }
    /// `fabro_run_push_resolution` (ADR-0047): the merger resolve door —
    /// land a resolution commit on the TARGET run's own branch
    /// server-side. The door refuses non-merger workflows, refuses any
    /// ref but `fabro/run/<target>`, and refuses force pushes; the
    /// audit record lands in the target run's stream per push.
    async fn push_run_resolution(
        &self,
        _run_id: &fabro_types::RunId,
        _commit: &str,
    ) -> anyhow::Result<RunPushResolutionResult> {
        Err(write_tool_unavailable_error(
            FABRO_RUN_PUSH_RESOLUTION_TOOL_NAME,
        ))
    }
    /// `fabro_pr_push_resolution` (denkhaus/work#1869): the session pull
    /// request resolve door — land a resolution commit on a label-admitted
    /// pull request's head branch server-side. The door refuses closed or
    /// merged pull requests, pull requests without the `merge:enabled`
    /// label, and a head branch equal to the base or under `fabro/run/`;
    /// the audit record lands in the calling run's stream per push.
    async fn push_pull_request_resolution(
        &self,
        _pull_request: &str,
        _repo: &str,
        _commit: &str,
    ) -> anyhow::Result<PrPushResolutionResult> {
        Err(write_tool_unavailable_error(
            FABRO_PR_PUSH_RESOLUTION_TOOL_NAME,
        ))
    }
    /// `fabro_run_pull_request_create` (denkhaus/work#1753, ADR-0056):
    /// durably request a pull request for a COMPLETED run — the fire
    /// half of the tool twin of `fabro pr create`. The target is foreign
    /// by design (the supervisor opens pull requests for OTHER runs),
    /// so no run-scope guard applies: the door's own actor check
    /// (`RequireRunScoped`, which accepts the supervisor worker token
    /// for any run) is the gate. Re-calling while a creation is pending
    /// returns the pending creation unchanged.
    async fn run_pull_request_request(
        &self,
        _run_id: &RunId,
        _force: bool,
        _model: Option<&str>,
    ) -> anyhow::Result<fabro_types::PullRequestCreation> {
        Err(write_tool_unavailable_error(
            FABRO_RUN_PULL_REQUEST_CREATE_TOOL_NAME,
        ))
    }
    /// `fabro_run_pull_request_create` (denkhaus/work#1753): the poll
    /// half — read the run's latest pull request creation record (the
    /// Location-header poll target the 202 door names).
    async fn run_pull_request_creation(
        &self,
        _run_id: &RunId,
    ) -> anyhow::Result<fabro_types::PullRequestCreation> {
        Err(write_tool_unavailable_error(
            FABRO_RUN_PULL_REQUEST_CREATE_TOOL_NAME,
        ))
    }
    /// `fabro_observation_list` (ADR-0039 stage D part 2): a run's
    /// observation records in `seq` order — the facts behind a packet's
    /// summary. A FOREIGN run by design (the adjudicator verifies other
    /// runs), so the run-scope guard a scoped session carries still
    /// refuses anything but its own run.
    async fn list_run_observations(
        &self,
        _run: &RunId,
    ) -> anyhow::Result<Vec<types::RunObservation>> {
        Err(read_tool_unavailable_error(
            FABRO_OBSERVATION_LIST_TOOL_NAME,
        ))
    }
    /// `fabro_run_diffs` (ADR-0051): the run's diff inventory — one entry
    /// per stage checkpoint's diff record (node, position, summary, patch
    /// blob reference) plus the run-level `run.diff` entry. Read-only and
    /// keyed to the calling run: the dispatcher passes the session's own
    /// run id, the same worker-identity pattern as `fabro_blob`, and a
    /// run-scoped session refuses anything else.
    async fn list_run_diffs(&self, _run_id: &RunId) -> anyhow::Result<Vec<crate::RunDiffEntry>> {
        Err(read_tool_unavailable_error(FABRO_RUN_DIFFS_TOOL_NAME))
    }
    /// `fabro_run_files` (work#1680): a NAMED run's sandbox directory
    /// listing — the supervisor's server-mediated read door. The run is
    /// always an explicit selector (a runless session has no ambient
    /// anchor); the server applies the sensitive-path denylist.
    async fn list_run_files(
        &self,
        _run_id: &RunId,
        _path: &str,
        _depth: u32,
    ) -> anyhow::Result<Vec<crate::RunFileEntry>> {
        Err(read_tool_unavailable_error(FABRO_RUN_FILES_TOOL_NAME))
    }
    /// `fabro_run_file` (work#1680): one bounded text read from a NAMED
    /// run's sandbox — the read refuses instead of truncating when the
    /// file exceeds the size cap or is not UTF-8.
    async fn read_run_file(
        &self,
        _run_id: &RunId,
        _path: &str,
    ) -> anyhow::Result<crate::RunFileContent> {
        Err(read_tool_unavailable_error(FABRO_RUN_FILE_TOOL_NAME))
    }
    /// `fabro_work_radius` (ADR-0038 read door): a work item's closure
    /// radius — the open items linked to the item's runs, what a merge
    /// verdict hinges on.
    async fn work_item_radius(
        &self,
        _project: &str,
        _item_key: &str,
    ) -> anyhow::Result<types::WorkItemRadiusResponse> {
        Err(read_tool_unavailable_error(FABRO_WORK_RADIUS_TOOL_NAME))
    }
    /// `fabro_work_comments` (ADR-0039 stage D part 2): a work item's
    /// comments, oldest first — the ANSWER CHANNEL a parked run's fork
    /// travels back on.
    async fn work_item_comments(
        &self,
        _project: &str,
        _item_key: &str,
    ) -> anyhow::Result<Vec<WorkItemComment>> {
        Err(read_tool_unavailable_error(FABRO_WORK_COMMENTS_TOOL_NAME))
    }

    /// `fabro_work_comment_create` (denkhaus/work#1753, ADR-0056): write
    /// one comment on a work item through the server-side
    /// tracker-provider write door — the supervisor's answer-channel
    /// voice. The server appends the mandatory machine-readable
    /// provenance block naming the acting principal before the comment
    /// reaches the tracker; the body this call passes is prose, the
    /// marking is the door's.
    async fn work_item_comment_create(
        &self,
        _project: &str,
        _item_key: &str,
        _body: &str,
    ) -> anyhow::Result<()> {
        Err(work_tool_unavailable_error(
            FABRO_WORK_COMMENT_CREATE_TOOL_NAME,
        ))
    }

    /// The run a work tool acts for: the resolved selector, or the
    /// session's own run when none is given. A surface without an own-run
    /// context requires an explicit run.
    async fn resolve_optional_own_run(&self, _run: Option<&str>) -> anyhow::Result<RunId> {
        match _run {
            Some(selector) => Ok(self.resolve_run(selector).await?.id),
            None => Err(anyhow::anyhow!(
                "run is required when this surface has no own run; pass the run id"
            )),
        }
    }

    /// `fabro_work_next` (ADR-0032): the atomic next-item grant. An
    /// `item_key` claims exactly that item (the goal-named fast path)
    /// instead of the highest-priority free one.
    async fn work_next(
        &self,
        _project: &str,
        _run_id: &RunId,
        _lane: &str,
        _item_key: Option<&str>,
    ) -> anyhow::Result<types::WorkClaimNextResponse> {
        Err(work_tool_unavailable_error(FABRO_WORK_NEXT_TOOL_NAME))
    }

    /// `fabro_work_update`: edit an item's title and/or body in place.
    async fn work_update(
        &self,
        _project: &str,
        _item_key: &str,
        _title: Option<&str>,
        _body: Option<&str>,
    ) -> anyhow::Result<types::WorkItem> {
        Err(work_tool_unavailable_error(FABRO_WORK_UPDATE_TOOL_NAME))
    }

    async fn work_show(&self, _project: &str, _item_key: &str) -> anyhow::Result<types::WorkItem> {
        Err(work_tool_unavailable_error(FABRO_WORK_SHOW_TOOL_NAME))
    }

    /// `fabro_work_list`: the project's open items (optional lane and
    /// limit), or — with `query` — a title+body text search including
    /// closed items: the read-only candidate/dedupe surface.
    async fn work_list(
        &self,
        _project: &str,
        _lane: Option<&str>,
        _limit: usize,
        _query: Option<&str>,
    ) -> anyhow::Result<Vec<types::WorkItem>> {
        Err(work_tool_unavailable_error(FABRO_WORK_LIST_TOOL_NAME))
    }

    async fn work_create(
        &self,
        _project: &str,
        _title: &str,
        _body: &str,
        _labels: Vec<String>,
        _lane: Option<&str>,
        _observations: Vec<fabro_types::ObservationRef>,
    ) -> anyhow::Result<types::WorkItem> {
        Err(work_tool_unavailable_error(FABRO_WORK_CREATE_TOOL_NAME))
    }

    /// `fabro_observation_manage` (ADR-0044): the triager's decision
    /// door — record one triage decision on one observation record,
    /// keyed to its (run, seq) identity. `no_filing` and
    /// `link_existing` are the two actions.
    async fn observation_manage(
        &self,
        _run_id: &RunId,
        _seq: u64,
        _action: &str,
        _reason: &str,
        _project: Option<&str>,
        _item_key: Option<&str>,
    ) -> anyhow::Result<types::ObservationManageResponse> {
        Err(work_tool_unavailable_error(
            FABRO_OBSERVATION_MANAGE_TOOL_NAME,
        ))
    }

    /// `fabro_observation_feed` (ADR-0044): the global observations
    /// feed with the derived triage state — the triager's worklist
    /// read, door-symmetric with `fabro observation feed`.
    #[allow(
        clippy::too_many_arguments,
        reason = "the feed filters compose server-side; one backend call carries them all"
    )]
    async fn observation_feed(
        &self,
        _category: Option<&str>,
        _triage: Option<&str>,
        _run_id: Option<&str>,
        _query: Option<&str>,
        _sort: Option<&str>,
        _limit: u32,
        _page: u32,
    ) -> anyhow::Result<types::GlobalObservationList> {
        Err(work_tool_unavailable_error(
            FABRO_OBSERVATION_FEED_TOOL_NAME,
        ))
    }

    async fn work_close(
        &self,
        _project: &str,
        _item_key: &str,
        _reason: &str,
    ) -> anyhow::Result<types::WorkItem> {
        Err(work_tool_unavailable_error(FABRO_WORK_CLOSE_TOOL_NAME))
    }

    /// `fabro_work_release`: end this run's claim on a work item.
    async fn work_release(
        &self,
        _claim_id: &str,
        _reason: &str,
    ) -> anyhow::Result<types::WorkClaim> {
        Err(work_tool_unavailable_error(FABRO_WORK_RELEASE_TOOL_NAME))
    }

    /// `fabro_work_relane` (denkhaus/work#2154): the run re-lane door —
    /// the fixed no-lane + ops placement, lock-refused, audit-commented
    /// server-side.
    async fn work_relane(
        &self,
        _project: &str,
        _item_key: &str,
        _evidence: &str,
    ) -> anyhow::Result<types::WorkItem> {
        Err(work_tool_unavailable_error(FABRO_WORK_RELANE_TOOL_NAME))
    }

    /// `fabro_observation_record` (ADR-0038): append one
    /// `observation.recorded` platform record for the run, tied to the
    /// stage `position` names, and return the record's `seq` (the
    /// entry's identity). Only a stage-session backend serves it.
    async fn record_observation(
        &self,
        _run_id: &RunId,
        _position: StagePosition,
        _category: fabro_types::ObservationCategory,
        _text: &str,
    ) -> anyhow::Result<u64> {
        Err(observation_tool_unavailable_error())
    }

    async fn start_run(&self, run_id: &RunId, resume: bool) -> anyhow::Result<Run>;
    async fn approve_run(&self, run_id: &RunId) -> anyhow::Result<Run>;
    async fn deny_run(&self, run_id: &RunId, reason: Option<String>) -> anyhow::Result<Run>;
    async fn cancel_run(&self, run_id: &RunId) -> anyhow::Result<Run>;
    async fn interrupt_run(&self, run_id: &RunId) -> anyhow::Result<()>;
    async fn steer_run(&self, run_id: &RunId, text: String, interrupt: bool) -> anyhow::Result<()>;
    async fn archive_run(&self, run_id: &RunId) -> anyhow::Result<Run>;
    async fn unarchive_run(&self, run_id: &RunId) -> anyhow::Result<Run>;
    /// The run-store listing with server-side filters (denkhaus/work#227):
    /// the filter rides the request, so the server answers with the
    /// caller's slice — one parent, in flight only, one repository, one
    /// recorded pull request outcome — instead of the whole inventory.
    async fn list_store_runs(&self, filter: StoreRunFilter) -> anyhow::Result<Vec<Run>>;
    async fn link_run_parent(&self, child_id: &RunId, parent_id: &RunId) -> anyhow::Result<Run>;
    async fn unlink_run_parent(&self, child_id: &RunId) -> anyhow::Result<Run>;
    async fn get_run_state(&self, run_id: &RunId) -> anyhow::Result<fabro_types::RunProjection>;
    /// The run's stream past `after` (the last `stream_seq` seen; `0` from
    /// the start), at most `limit` items when a limit is given.
    /// Block until `run_id` is terminal or its pull request merged
    /// (`fabro_run_wait`, fabro-571e/fabro-96c6): one server-side long
    /// poll, up to the ceiling the API allows. The default answers
    /// unavailable, so partial backends keep compiling.
    async fn wait_run(
        &self,
        _run_id: &RunId,
        _until: crate::RunWaitUntil,
        _timeout_ms: u64,
    ) -> anyhow::Result<types::RunWaitResult> {
        Err(ToolError::message(format!("{FABRO_RUN_WAIT_TOOL_NAME} is not available")).into())
    }

    async fn list_run_stream(
        &self,
        run_id: &RunId,
        after: u64,
        limit: Option<usize>,
    ) -> anyhow::Result<Vec<fabro_types::RunStreamItem>>;
    async fn list_run_questions(&self, run_id: &RunId) -> anyhow::Result<Vec<types::ApiQuestion>>;
    async fn submit_run_answer(
        &self,
        run_id: &RunId,
        question_id: &str,
        body: types::SubmitAnswerRequest,
    ) -> anyhow::Result<()>;

    async fn get_run_pair_status(&self, _run_id: &RunId) -> anyhow::Result<RunPairStatusResponse> {
        Err(pair_tool_unavailable_error())
    }

    async fn start_run_pair(
        &self,
        _run_id: &RunId,
        _stage_id: StageId,
    ) -> anyhow::Result<PairRecord> {
        Err(pair_tool_unavailable_error())
    }

    async fn get_run_pair(&self, _run_id: &RunId, _pair_id: &PairId) -> anyhow::Result<PairRecord> {
        Err(pair_tool_unavailable_error())
    }

    async fn end_run_pair(&self, _run_id: &RunId, _pair_id: &PairId) -> anyhow::Result<PairRecord> {
        Err(pair_tool_unavailable_error())
    }

    async fn send_run_pair_message(
        &self,
        _run_id: &RunId,
        _pair_id: &PairId,
        _request: PairMessageRequest,
    ) -> anyhow::Result<PairMessageRecord> {
        Err(pair_tool_unavailable_error())
    }

    async fn get_run_pair_transcript(
        &self,
        _run_id: &RunId,
        _pair_id: &PairId,
        _since_seq: Option<u32>,
        _limit: Option<u32>,
    ) -> anyhow::Result<PairTranscriptResponse> {
        Err(pair_tool_unavailable_error())
    }

    /// Open an Ask-Fabro session on the target run and return its id.
    async fn create_ask_session(&self, _run_id: &RunId, _title: &str) -> anyhow::Result<String> {
        Err(ask_tool_unavailable_error())
    }

    /// Read one of the run's blobs back: the bytes a demoted value left
    /// in the run's blob table, or `None` when the run has none such.
    async fn read_run_blob(
        &self,
        _run_id: &RunId,
        _hash: &fabro_types::BlobHash,
    ) -> anyhow::Result<Option<Vec<u8>>> {
        Err(ToolError::message(format!("{FABRO_BLOB_TOOL_NAME} is not available")).into())
    }

    /// `fabro_session_search` (ADR-0046 phase 2, work#1679): search
    /// across every Ask Fabro session by run anchor, title, or recorded
    /// message text — the supervisor finds "the conversation someone had
    /// about run X". No run scope by design: the index spans sessions of
    /// all runs, and the door's supervisor-scope auth is the gate.
    async fn search_sessions(
        &self,
        _query: &str,
        _limit: u32,
        _offset: u32,
    ) -> anyhow::Result<fabro_store::SessionSummaryPage> {
        Err(session_tool_unavailable_error(
            FABRO_SESSION_SEARCH_TOOL_NAME,
        ))
    }

    /// `fabro_session_read` (ADR-0046 phase 2, work#1679): one session's
    /// transcript, folded and compacted server-side under a token budget
    /// — user and assistant messages whole, tool-call noise as counts.
    async fn read_session_transcript(
        &self,
        _session_id: &str,
        _max_tokens: u64,
    ) -> anyhow::Result<fabro_types::SessionTranscript> {
        Err(session_tool_unavailable_error(FABRO_SESSION_READ_TOOL_NAME))
    }

    /// Submit one question to an Ask-Fabro session and return the turn's
    /// outcome once the analyst's answer is final.
    async fn submit_ask_turn(
        &self,
        _run_id: &RunId,
        _session_id: &str,
        _question: &str,
    ) -> anyhow::Result<crate::AskTurnOutcome> {
        Err(ask_tool_unavailable_error())
    }

    /// `fabro_ask_operator` (denkhaus/work#1974): surface one formulated
    /// question to the OPERATOR of the calling run through its question
    /// surface and wait for the board answer. The door enforces the
    /// interactive gating and the per-run budget; the tool applies the
    /// timeout fallback itself. Only a run-anchored stage-session
    /// backend serves it.
    async fn ask_operator(
        &self,
        _question: &crate::ValidatedAskOperator,
    ) -> anyhow::Result<crate::OperatorAnswer> {
        Err(ask_operator_tool_unavailable_error())
    }
}

fn ask_tool_unavailable_error() -> anyhow::Error {
    ToolError::message(format!("{FABRO_ASK_TOOL_NAME} is not available")).into()
}

fn ask_operator_tool_unavailable_error() -> anyhow::Error {
    ToolError::message(format!(
        "{FABRO_ASK_OPERATOR_TOOL_NAME} is not available on this surface; the operator question \
         door serves run-anchored stage sessions of interactive items"
    ))
    .into()
}

/// The refusal a backend without an operator-answer wait returns
/// (denkhaus/work#2054): the door exists only where the run's worker
/// wired its answer channel.
pub(crate) fn ask_operator_wait_unavailable_error() -> anyhow::Error {
    ask_operator_tool_unavailable_error()
}

fn pair_tool_unavailable_error() -> anyhow::Error {
    ToolError::message(format!("{FABRO_RUN_PAIR_TOOL_NAME} is not available")).into()
}

pub(crate) fn workflow_version_tool_unavailable_error() -> anyhow::Error {
    ToolError::message(format!(
        "{FABRO_WORKFLOW_VERSION_CREATE_TOOL_NAME} is not available"
    ))
    .into()
}

pub(crate) fn work_tool_unavailable_error(tool: &str) -> anyhow::Error {
    ToolError::message(format!("{tool} is not available on this surface")).into()
}

fn run_title_tool_unavailable_error() -> anyhow::Error {
    ToolError::message(format!(
        "{FABRO_RUN_SET_TITLE_TOOL_NAME} is not available on this surface"
    ))
    .into()
}

fn observation_tool_unavailable_error() -> anyhow::Error {
    ToolError::message(format!(
        "{FABRO_OBSERVATION_RECORD_TOOL_NAME} is not available on this surface"
    ))
    .into()
}

fn write_tool_unavailable_error(tool: &str) -> anyhow::Error {
    ToolError::message(format!("{tool} is not available on this surface")).into()
}

fn run_mark_tool_unavailable_error() -> anyhow::Error {
    ToolError::message(format!(
        "{FABRO_RUN_MARK_TOOL_NAME} is not available on this surface"
    ))
    .into()
}

/// The read twins' shared refusal: a surface that serves no queue,
/// observation, radius or comment door (ADR-0039 stage D part 2).
fn read_tool_unavailable_error(tool: &str) -> anyhow::Error {
    ToolError::message(format!("{tool} is not available on this surface")).into()
}

/// The session archaeology tools' shared refusal (ADR-0046 phase 2): a
/// surface that serves no session search or transcript door.
fn session_tool_unavailable_error(tool: &str) -> anyhow::Error {
    ToolError::message(format!("{tool} is not available on this surface")).into()
}

/// One observation or comment body's first line, capped — list
/// renderers show the head; the payload carries the full text.
pub(super) fn first_line_capped(text: &str, cap: usize) -> String {
    let head = text.lines().next().unwrap_or("").trim();
    if head.chars().count() <= cap {
        return head.to_string();
    }
    let mut truncated: String = head.chars().take(cap).collect();
    truncated.push_str("...");
    truncated
}

pub(crate) fn run_sandbox_files_unavailable_error() -> anyhow::Error {
    ToolError::message(
        "reading workflow files from the run sandbox (files_from) is not available on this \
         surface; pass the file contents inline in `files` instead"
            .to_string(),
    )
    .into()
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct RunSummaryResult {
    pub run_id:              String,
    pub parent_id:           Option<String>,
    pub children_count:      u64,
    pub workflow_name:       Option<String>,
    pub workflow_graph_name: Option<String>,
    pub workflow_slug:       Option<String>,
    pub status:              String,
    pub archived:            bool,
    pub created_at:          String,
    pub started_at:          Option<String>,
    pub completed_at:        Option<String>,
    pub labels:              HashMap<String, String>,
    pub source_directory:    Option<String>,
    pub repo_origin_url:     Option<String>,
    pub goal:                String,
    /// The immutable workflow version the run was created from, when pinned.
    /// The revisor's freshness baseline (ADR-0015).
    pub workflow_version_id: Option<String>,
    /// Whether the run's sandbox is live: `true` = retained after release
    /// (or the run is still running on it), `false` = released and removed,
    /// `None` = no sandbox record / no live view (fabro-8d30 analyst rule:
    /// absent disqualifies).
    pub sandbox_available:   Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ToolDefinition {
    pub name:        &'static str,
    pub description: &'static str,
    pub parameters:  Value,
}

pub const FABRO_WORKFLOW_VERSION_CREATE_TOOL_NAME: &str = "fabro_workflow_version_create";
pub const FABRO_RUN_CREATE_TOOL_NAME: &str = "fabro_run_create";
pub const FABRO_RUN_SEARCH_TOOL_NAME: &str = "fabro_run_search";
pub const FABRO_RUN_WAIT_TOOL_NAME: &str = "fabro_run_wait";
pub const FABRO_RUN_GET_TOOL_NAME: &str = "fabro_run_get";
pub const FABRO_RUN_INTERACT_TOOL_NAME: &str = "fabro_run_interact";
pub const FABRO_RUN_GATHER_TOOL_NAME: &str = "fabro_run_gather";
pub const FABRO_RUN_EVENTS_TOOL_NAME: &str = "fabro_run_events";
pub const FABRO_RUN_SET_TITLE_TOOL_NAME: &str = "fabro_run_set_title";
pub const FABRO_RUN_MARK_TOOL_NAME: &str = "fabro_run_mark";
pub const FABRO_OBSERVATION_RECORD_TOOL_NAME: &str = "fabro_observation_record";
pub const FABRO_RUN_PAIR_TOOL_NAME: &str = "fabro_run_pair";
pub const FABRO_ASK_TOOL_NAME: &str = "fabro_ask";
pub const FABRO_ASK_OPERATOR_TOOL_NAME: &str = "fabro_ask_operator";
pub const FABRO_BLOB_TOOL_NAME: &str = "fabro_blob";
pub const FABRO_WORK_NEXT_TOOL_NAME: &str = "fabro_work_next";
pub const FABRO_WORK_SHOW_TOOL_NAME: &str = "fabro_work_show";
pub const FABRO_WORK_LIST_TOOL_NAME: &str = "fabro_work_list";
pub const FABRO_WORK_CREATE_TOOL_NAME: &str = "fabro_work_create";
pub const FABRO_WORK_CLOSE_TOOL_NAME: &str = "fabro_work_close";
pub const FABRO_WORK_UPDATE_TOOL_NAME: &str = "fabro_work_update";
pub const FABRO_WORK_RELEASE_TOOL_NAME: &str = "fabro_work_release";
pub const FABRO_WORK_RELANE_TOOL_NAME: &str = "fabro_work_relane";
pub const FABRO_RUN_QUEUE_TOOL_NAME: &str = "fabro_run_queue";
pub const FABRO_RUN_MERGE_TOOL_NAME: &str = "fabro_run_merge";
pub const FABRO_RUN_PUSH_RESOLUTION_TOOL_NAME: &str = "fabro_run_push_resolution";
pub const FABRO_PR_PUSH_RESOLUTION_TOOL_NAME: &str = "fabro_pr_push_resolution";
pub const FABRO_RUN_DIFFS_TOOL_NAME: &str = "fabro_run_diffs";
pub const FABRO_OBSERVATION_LIST_TOOL_NAME: &str = "fabro_observation_list";
pub const FABRO_WORK_RADIUS_TOOL_NAME: &str = "fabro_work_radius";
pub const FABRO_WORK_COMMENTS_TOOL_NAME: &str = "fabro_work_comments";
pub const FABRO_OBSERVATION_MANAGE_TOOL_NAME: &str = "fabro_observation_manage";
pub const FABRO_OBSERVATION_FEED_TOOL_NAME: &str = "fabro_observation_feed";
pub const FABRO_SESSION_SEARCH_TOOL_NAME: &str = "fabro_session_search";
pub const FABRO_SESSION_READ_TOOL_NAME: &str = "fabro_session_read";
pub const FABRO_RUN_FILES_TOOL_NAME: &str = "fabro_run_files";
pub const FABRO_RUN_FILE_TOOL_NAME: &str = "fabro_run_file";
pub const FABRO_RUN_PULL_REQUEST_CREATE_TOOL_NAME: &str = "fabro_run_pull_request_create";
pub const FABRO_WORK_COMMENT_CREATE_TOOL_NAME: &str = "fabro_work_comment_create";

/// Build a catalog description that names a numeric bound: the bound is
/// formatted from the constant the validation compares against, so the
/// prose and the refusal cannot drift apart. The catalog is built once,
/// so the leaked string is one per tool.
macro_rules! description {
    ($($arg:tt)*) => { String::leak(format!($($arg)*)) };
}

static TOOL_DEFINITIONS: LazyLock<Vec<ToolDefinition>> = LazyLock::new(|| {
    use fabro_store::platform_records::MAX_OBSERVATION_TEXT_CHARS;
    use fabro_store::session_transcript::{DEFAULT_MAX_TOKENS, MAX_MAX_TOKENS};
    use fabro_types::verdict_grammar::VERDICT_SETTLED_WIRE_CODE;
    use fabro_types::{
        BENCH_ORIGIN_LABEL_KEY, MAX_PAIR_MESSAGE_BYTES, MAX_RUN_TITLE_CHARS,
        MAX_WORKFLOW_VERSION_BYTES, MAX_WORKFLOW_VERSION_FILE_BYTES, MAX_WORKFLOW_VERSION_FILES,
        OrchestrationVerdict, RUN_FILE_READ_MAX_BYTES, RunStatusKind,
    };
    use fabro_work::{AcceptanceState, LABEL_DOOR_LABEL, RUN_BRANCH_PREFIX};

    use crate::ask::MAX_QUESTION_CHARS;
    use crate::ask_operator::{
        DEFAULT_OPERATOR_ASK_TIMEOUT_SECONDS, MAX_OPERATOR_ASK_TIMEOUT_SECONDS,
        MAX_OPERATOR_CONTEXT_CHARS, MAX_OPERATOR_OPTION_DESCRIPTION_CHARS,
        MAX_OPERATOR_OPTION_KEY_CHARS, MAX_OPERATOR_OPTION_LABEL_CHARS, MAX_OPERATOR_OPTIONS,
        OPERATOR_ASK_BUDGET_PER_RUN,
    };
    use crate::blob::{DEFAULT_PAGE_LINES, MAX_PAGE_LINES, PAGE_MAX_BYTES};
    use crate::create::MAX_CREATE_RUNS;
    use crate::events::{DEFAULT_EVENTS_FIRST, MAX_EVENTS_FIRST};
    use crate::gather::{
        DEFAULT_GATHER_POLL_INTERVAL_SECONDS, DEFAULT_GATHER_TIMEOUT_SECONDS, MAX_GATHER_RUNS,
        MAX_GATHER_TIMEOUT_SECONDS, MIN_GATHER_POLL_INTERVAL_SECONDS,
    };
    use crate::observation::{DEFAULT_FEED_LIMIT, MAX_FEED_LIMIT};
    use crate::run_files::RUN_FILES_MAX_DEPTH;
    use crate::run_pull_request::{
        DEFAULT_PULL_REQUEST_CREATE_TIMEOUT_MS, MAX_PULL_REQUEST_CREATE_TIMEOUT_MS,
    };
    use crate::search::{MAX_SEARCH_FIRST, MAX_SEARCH_RUN_IDS};
    use crate::session_read::MIN_MAX_TOKENS;
    use crate::session_search::{DEFAULT_SESSION_SEARCH_LIMIT, MAX_SESSION_SEARCH_LIMIT};
    use crate::wait::MAX_WAIT_TIMEOUT_MS;
    use crate::work::{DEFAULT_WORK_LIST_LIMIT, MAX_WORK_LIST_LIMIT, WORK_ITEM_PRIORITY_MAX};

    let in_flight_statuses = RunStatusKind::IN_FLIGHT_KINDS
        .iter()
        .map(RunStatusKind::to_string)
        .collect::<Vec<_>>()
        .join(", ");

    vec![
        tool_definition::<crate::FabroWorkflowVersionCreateParams>(
            FABRO_WORKFLOW_VERSION_CREATE_TOOL_NAME,
            description!(
                "Register supplied workflow file contents and all local dependencies as a \
                 reusable immutable workflow version ID. Obtain files with shell/read tools \
                 first; this does not create or start a run. Pass exactly one of `files` \
                 (inline contents) or `files_from` (a workspace-relative directory of this \
                 run's sandbox); neither or both is refused. At most {MAX_WORKFLOW_VERSION_FILES} \
                 files, each at most {} KiB, {} MiB in total — more is refused. The entrypoint \
                 must be one of the files.",
                MAX_WORKFLOW_VERSION_FILE_BYTES / 1024,
                MAX_WORKFLOW_VERSION_BYTES / (1024 * 1024),
            ),
        ),
        tool_definition::<crate::FabroRunCreateParams>(
            FABRO_RUN_CREATE_TOOL_NAME,
            description!(
                "Create runs from registered workflow_version_id values and canonical RunIntent \
                 settings, 1 to {MAX_CREATE_RUNS} runs per call (fewer or more is refused). \
                 Register contents with fabro_workflow_version_create first. Standalone calls \
                 require an explicit target (`kind: none` for an empty workspace); native \
                 workers may inherit the parent target. An optional `title` is a single line of \
                 at most {MAX_RUN_TITLE_CHARS} characters (blank, multi-line or longer is \
                 refused). A parent never gains a second non-terminal child of the same \
                 workflow version: such a call is refused. Starts runs by default.",
            ),
        ),
        tool_definition::<crate::FabroRunSearchParams>(
            FABRO_RUN_SEARCH_TOOL_NAME,
            description!(
                "Search Fabro workflow runs by id, parent, workflow, labels, status, archival \
                 state, and creation time. `first` returns at most {MAX_SEARCH_FIRST} runs (more \
                 is refused); `run_ids` takes 1 to {MAX_SEARCH_RUN_IDS} selectors (fewer or more \
                 is refused); `created_after` and `created_before` are RFC3339 timestamps or \
                 YYYY-MM-DD dates. `in_flight=true` answers only with runs whose status is still \
                 non-terminal ({in_flight_statuses} — a `removing` run never counts); \
                 `repository` is an exact `owner/repository` match, so another repository's runs \
                 never come back; `pull_request_state` is `open`, `merged`, or `closed`, matched \
                 against the run's recorded pull request outcome — a run with no pull request, or \
                 whose link carries no recorded outcome, matches none. These three filters apply \
                 server-side, before pagination.",
            ),
        ),
        tool_definition::<crate::FabroRunGetParams>(
            FABRO_RUN_GET_TOOL_NAME,
            "Read-only inspection of a Fabro run: returns its summary, projection, and pending \
             questions without mutating state. `run_id` is required (a run id or selector).",
        ),
        tool_definition::<crate::FabroRunInteractParams>(
            FABRO_RUN_INTERACT_TOOL_NAME,
            description!(
                "Control a Fabro run: start, message, interrupt, cancel, archive, unarchive, \
                 link or unlink a parent, inspect or answer questions. Use fabro_run_get for \
                 read-only inspection. `run_id` is required. `message` is required for action \
                 message, `parent_id` is required for action link_parent, and `question_id` plus \
                 `answer` is required for action answer; `reason` is accepted for action deny \
                 only (elsewhere it is refused). Actions approve and deny are refused to a \
                 workflow agent: run approval is a human act through the API, CLI, web UI, or \
                 human MCP server.",
            ),
        ),
        tool_definition::<crate::FabroRunGatherParams>(
            FABRO_RUN_GATHER_TOOL_NAME,
            description!(
                "Wait for Fabro runs to reach terminal states, returning current state on \
                 timeout. `run_ids` takes 1 to {MAX_GATHER_RUNS} selectors (fewer or more is \
                 refused). `timeout_seconds` is at most {MAX_GATHER_TIMEOUT_SECONDS} (default \
                 {DEFAULT_GATHER_TIMEOUT_SECONDS}); `poll_interval_seconds` is at least \
                 {MIN_GATHER_POLL_INTERVAL_SECONDS} (default {DEFAULT_GATHER_POLL_INTERVAL_SECONDS}) \
                 — beyond the bound is refused.",
            ),
        ),
        tool_definition::<crate::FabroRunPairParams>(
            FABRO_RUN_PAIR_TOOL_NAME,
            description!(
                "Inspect, start, message, end, or read transcript for a live Fabro run pairing \
                 session. `run_id` is required. `stage_id` is required for action start; \
                 `pair_id` is required for action get, message, end, and transcript. `text` is \
                 required for action message, at most {MAX_PAIR_MESSAGE_BYTES} bytes (longer is \
                 refused).",
            ),
        ),
        tool_definition::<crate::FabroRunEventsParams>(
            FABRO_RUN_EVENTS_TOOL_NAME,
            description!(
                "List, inspect, or search stored events for a Fabro workflow run. `run_id` is \
                 required. A page returns `first` events (default {DEFAULT_EVENTS_FIRST}, at most \
                 {MAX_EVENTS_FIRST} — more is refused); `direction` is `asc` or `desc` (anything \
                 else is refused); `created_after` and `created_before` are RFC3339 timestamps \
                 or YYYY-MM-DD dates. `event_ids` is required for action details; `query` is \
                 required for action search.",
            ),
        ),
        tool_definition::<crate::FabroRunSetTitleParams>(
            FABRO_RUN_SET_TITLE_TOOL_NAME,
            description!(
                "Set this run's title to what the run actually works on: after claiming a seed, \
                 name the seed's demand (what it demands), never a generic workflow label. \
                 Default run: this run. A blank title is refused; the title is a single line of \
                 at most {MAX_RUN_TITLE_CHARS} characters — one with a line break or longer is \
                 refused.",
            ),
        ),
        tool_definition::<crate::FabroRunMarkParams>(
            FABRO_RUN_MARK_TOOL_NAME,
            description!(
                "Mark one orchestration field of ANOTHER run with a verdict (ADR-0039): `merge` or \
                 `closable`, verdict `enabled`, `refused`, `parked`, or `verified` — `parked` is \
                 an operator escalation the next pass resumes, and `verified` is `merge` only: \
                 the adjudicator verified the target's park (its demand is already satisfied or \
                 its basis stale), so the target leaves the queue while its claim HOLDS until the \
                 close lands it (a `refused` verdict would release the claim first). The settle \
                 rule (work#1968): an already-landed park — its notes carry the planner's \
                 `already landed:` evidence note and the tree verifies it — settles \
                 `merge=verified`, NEVER a repeated `parked`; a re-park re-serves the packet \
                 every lap. `parked` stays for evidence that fails verification or shapes that \
                 are not the already-landed class. The server \
                 refuses `verified` on `closable` with `orchestration_verified_not_closable`. \
                 The write is a transition table: a field whose latest verdict is settled \
                 ({}) accepts NO further write, the same value included — a re-mark answers \
                 409 `{VERDICT_SETTLED_WIRE_CODE}`. Pending (no verdict yet) and parked fields \
                 accept any verdict (park evidence updates, park resolution); the table is per \
                 field. The one settled exception is the pool repair flip: `merge` from \
                 `refused` to `enabled` lands only while the target carries the pool \
                 re-admission evidence shape (terminal, unarchived, an OPEN pull request, a \
                 released claim, item fold `{}`); without that evidence the flip answers \
                 `{VERDICT_SETTLED_WIRE_CODE}` like every settled write. \
                 `run` is the target's full run id; blank is refused. The server refuses a field \
                 this run's workflow did not declare under `[run.grants]`, and a run marking \
                 itself.",
                OrchestrationVerdict::SETTLED
                    .into_iter()
                    .map(|verdict| format!("`{verdict}`"))
                    .collect::<Vec<_>>()
                    .join(", "),
                AcceptanceState::NoClaimOpenItem,
            ),
        ),
        tool_definition::<crate::FabroRunQueueParams>(
            FABRO_RUN_QUEUE_TOOL_NAME,
            "Read the adjudication queue (ADR-0039 stage D): terminal runs whose latest verdict \
             on the field is NOT settled — `pending` (never adjudicated) or `parked` (an open \
             operator escalation) — each with the work item of its latest claim. `field` is \
             `merge` or `closable`; `workflow` narrows to one workflow slug (a blank value is \
             refused). `verdict` is `enabled`, `refused`, or `verified` and lists exactly the \
             runs settled on it. `field=merge` + `verdict=verified` is the closing pass's \
             verified worklist. `requires` is a `field=verdict` pair (for example \
             `merge=enabled`) naming the OTHER field; it cannot combine with `verdict`, and a \
             pair naming the queue's own field is refused. Re-read it to verify a packet \
             summary before you verdict.",
        ),
        tool_definition::<crate::FabroRunMergeParams>(
            FABRO_RUN_MERGE_TOOL_NAME,
            "Merge the target run's pull request server-side (ADR-0039 stage E): the technical \
             integration act behind the merge door. `run` is the target's full run id; blank is \
             refused. The run must carry a pull request whose latest `merge` verdict is `enabled` \
             — this tool never judges content and writes no verdict; mark `closable` through \
             fabro_run_mark after the merge (and your smoke) settles. A conflict answers with the \
             merge_conflict refusal — park the run for the agent pass on exactly that signal.",
        ),
        tool_definition::<crate::FabroRunPushResolutionParams>(
            FABRO_RUN_PUSH_RESOLUTION_TOOL_NAME,
            "Push a conflict-resolution commit onto the target run's own branch (ADR-0047): the \
             resolve pass lands its work after the merge door declined with merge_conflict. `run` \
             is the target's full run id and `commit` the resolution commit's sha as committed on \
             that run branch in THIS checkout — a blank commit is refused. The server transfers \
             the objects itself and pushes with its own credentials; the door refuses any branch \
             but the run's own, refuses non-fast-forward pushes, and records the push in the run \
             stream. After the push, retry fabro_run_merge.",
        ),
        tool_definition::<crate::FabroPrPushResolutionParams>(
            FABRO_PR_PUSH_RESOLUTION_TOOL_NAME,
            description!(
                "Push a conflict-resolution commit onto a SESSION pull request's head branch \
                 (denkhaus/work#1869; the operator decision of 2026-12-01 admits it): the \
                 resolve pass lands its work after the label merge door declined the pull \
                 request with merge_conflict. `pull_request` is the pull request's id (the \
                 packet's), `repo` the repository it lives in (owner/name), and `commit` the \
                 resolution commit's sha as committed on that pull request's head branch in \
                 THIS checkout — a blank value of any of the three is refused. The pull \
                 request must be open and carry the `{LABEL_DOOR_LABEL}` label; the door \
                 refuses a closed or merged pull request, one without that label, and a head \
                 branch equal to the base (line) branch or starting with `{RUN_BRANCH_PREFIX}` \
                 (the run door's namespace). The server transfers the objects itself and \
                 pushes with its own credentials, refuses non-fast-forward pushes, and records \
                 the push in the calling run's stream. After the push, retry the label merge \
                 door (`fabro pr merge-by-id`)."
            ),
        ),
        tool_definition::<crate::FabroObservationListParams>(
            FABRO_OBSERVATION_LIST_TOOL_NAME,
            "Read one run's observation records in seq order (ADR-0038): the painpoints and \
             notes its stages recorded — the facts a packet summarizes. Pass the full run id; a \
             foreign run's facts are readable by design.",
        ),
        tool_definition::<crate::FabroWorkRadiusParams>(
            FABRO_WORK_RADIUS_TOOL_NAME,
            "Read a work item's closure radius (ADR-0038): the item beside the OPEN work items \
             linked to the observations of its runs. Pass its provider-stable `itemKey` (a blank \
             value is refused); omit `project` to use this run's project. An empty radius blocks \
             nothing; open items are what a merge verdict hinges on.",
        ),
        tool_definition::<crate::FabroWorkCommentsParams>(
            FABRO_WORK_COMMENTS_TOOL_NAME,
            "Read a work item's comments, oldest first (ADR-0039 stage D part 2): the ANSWER \
             CHANNEL for parked runs. A parked run whose work item carries a fresh operator \
             comment is your signal to re-adjudicate it. Pass its provider-stable `itemKey` (a \
             blank value is refused); omit `project` to use this run's project. Writing is the \
             human's surface (tracker/UI) or the supervisor write door's \
             fabro_work_comment_create twin, whose comments carry the door-stamped provenance \
             block.",
        ),
        tool_definition::<crate::FabroWorkCommentCreateParams>(
            FABRO_WORK_COMMENT_CREATE_TOOL_NAME,
            "Write one comment on a work item (denkhaus/work#1753): the answer channel's \
             supervisor voice — the door serves the full-access Ask Fabro supervisor's registry. \
             Pass the provider-stable `itemKey` and a non-blank `body` (a blank value of either \
             is refused); omit `project` to use this run's project. The server appends the \
             MANDATORY machine-readable provenance block (a trailing `via fabro` line naming the \
             acting principal) before the comment reaches the tracker, so the author is readable \
             behind the forge account — the body you pass is prose, the marking is the door's. \
             Never write a provenance block yourself: the door owns the marking.",
        ),
        tool_definition::<crate::FabroRunPullRequestCreateParams>(
            FABRO_RUN_PULL_REQUEST_CREATE_TOOL_NAME,
            description!(
                "Durably request a pull request for a COMPLETED run (denkhaus/work#1753): the \
                 tool twin of `fabro pr create` over the same async door. `run` is the target \
                 run's full id; blank is refused. Optional `model` overrides the pull request \
                 body generation model (a blank value is refused); optional `force` regenerates \
                 even when the run's diff is empty. The creation runs server-side after the \
                 request lands: the tool polls its status at the server's own retry cadence and \
                 answers `created` with the pull request URL, `pending` on timeout (call again \
                 to continue waiting — the door returns a pending creation unchanged), or the \
                 server's failure reason. `timeoutMs` is at least 1 and at most \
                 {MAX_PULL_REQUEST_CREATE_TIMEOUT_MS} (beyond the bounds is refused; default \
                 {DEFAULT_PULL_REQUEST_CREATE_TIMEOUT_MS}). Merging is NOT part of this tool: \
                 the merger gear and the human own it (ADR-0054).",
            ),
        ),
        tool_definition::<crate::FabroObservationRecordParams>(
            FABRO_OBSERVATION_RECORD_TOOL_NAME,
            description!(
                "Record one durable observation from THIS stage: a painpoint (friction worth \
                 acting on — what slowed this stage or will slow the next one), a note (context \
                 worth keeping, including the explicit \"nothing durable to record\" entry), or \
                 `deferred` (follow-on work deliberately postponed — a demand to be tracked, not \
                 run friction). The text is at most {MAX_OBSERVATION_TEXT_CHARS} characters; \
                 blank or longer is refused. One call per entry; nodes declaring \
                 x.observations=\"required\" MUST call this at least once before finishing. Only a \
                 workflow stage session can record — a session without a stage is refused.",
            ),
        ),
        tool_definition::<crate::FabroObservationManageParams>(
            FABRO_OBSERVATION_MANAGE_TOOL_NAME,
            "Record one triage decision on one observation record (ADR-0044), keyed to its \
             (runId, seq) identity: `runId` is the full run id. Action `no_filing` with a durable \
             reason means no work item is warranted — the record then reads `reviewed` in the \
             feed, never `untriaged`. Action `link_existing` writes the covering item's link and \
             needs `project` and `itemKey`; it is idempotent — an already-linked pair writes no \
             second row and answers the marker `already_linked` in the reason: that echo is \
             a SUCCESS (the record is disposed), advance to the next record, never \
             re-verify. Action `filing_blocked` parks the record when your \
             filing write FAILED (rate limited, 4xx): it re-derives `untriaged` after the park \
             TTL and returns to the feed. A blank reason is refused. A later filing overrides a \
             decision. The link write is idempotent: an already-linked pair answers \
             `already_linked` in the reason — idempotent success, the record is already \
             disposed; advance, never re-issue the link and never re-verify the record. This \
             door serves runs whose workflow declares the `observation_triage` \
             grant; a decision always wants its reason.",
        ),
        tool_definition::<crate::FabroObservationFeedParams>(
            FABRO_OBSERVATION_FEED_TOOL_NAME,
            description!(
                "Read the global observations feed (ADR-0044): every run's observation records in \
                 one server-paged listing, newest first, with the observation's state \
                 (none, untriaged, filed, in_progress, closed, reviewed, filing_blocked) and \
                 linked work items. `limit` is the page size (default {DEFAULT_FEED_LIMIT}, at most \
                 {MAX_FEED_LIMIT}; larger values are clamped) and `page` is 1-based. Filters \
                 compose: category (`painpoint`, `note`, or `deferred`), triage, one exact run \
                 id, text query `q`, and `sort` (`recorded` for oldest first). A triaging \
                 workflow's worklist is triage=untriaged; `filing_blocked` rows are parked (a \
                 failed filing write) and return to untriaged after the park TTL. Notes are born \
                 `none` — they cannot be triaged and never serve into the untriaged worklist. \
                 Records of bench-originated runs (labeled `{BENCH_ORIGIN_LABEL_KEY}=<id>` at \
                 create) NEVER appear in this feed — page, total and every filter — so a bench \
                 run's observations never reach a triaging worklist; read them with \
                 fabro_observation_list instead.",
            ),
        ),
        tool_definition::<crate::FabroRunWaitParams>(
            FABRO_RUN_WAIT_TOOL_NAME,
            description!(
                "Block until one run reaches a terminal state or its pull request merges, on one \
                 server-side long-poll. `run_id` is required; `until` is `terminal` or `merged`; \
                 `timeout_ms` is at least 1 and at most {MAX_WAIT_TIMEOUT_MS} (beyond the bounds \
                 is refused). On reached=timeout, call again with the same run id to continue \
                 waiting; never sleep-poll.",
            ),
        ),
        tool_definition::<crate::FabroBlobParams>(
            FABRO_BLOB_TOOL_NAME,
            description!(
                "Read a demoted blob back with deterministic paging: pass the blob reference you \
                 met in the context to learn its byte size and line count, then page it by lines \
                 with `offset` (0-based, default 0) and `limit` (default {DEFAULT_PAGE_LINES} \
                 lines, at most {MAX_PAGE_LINES}; larger values are clamped). One page carries at \
                 most {} KiB. The reference stays authoritative. Omit run_id to read from this \
                 run's blob store; on a runless session pass the run id that owns the blob.",
                PAGE_MAX_BYTES / 1024,
            ),
        ),
        tool_definition::<crate::FabroRunDiffsParams>(
            FABRO_RUN_DIFFS_TOOL_NAME,
            "Read a run's diff inventory (ADR-0051): one entry per stage checkpoint's diff — \
             node, Petri position, files/additions/deletions, and the patch's blob reference — \
             plus the run-level diff entry with its base and head commits. Omit run_id to read \
             this run's inventory; on a runless session pass the run id explicitly. Page a \
             patch's content with fabro_blob using the entry's blob reference.",
        ),
        tool_definition::<crate::FabroWorkNextParams>(
            FABRO_WORK_NEXT_TOOL_NAME,
            description!(
                "Atomically claim a work item for this run: pass itemKey to claim exactly that item \
                 (the goal-named fast path; a taken or missing item answers empty), or omit it and \
                 the server picks the highest-priority unclaimed item of the lane, skipping items \
                 blocked by an open Blocked-By edge (work#1682). `lane` is required \
                 (a blank lane is refused). One live claim per item and per run — two runs never get \
                 the same item. A named item whose open Blocked-By edge stands is refused \
                 (claim_blocked_by_open names the blockers). A named item the tracker has CLOSED is \
                 refused (claim_item_closed) — the item's state is re-read live at the tracker \
                 before every grant, and the picker skips a closed item the same way (work#2153). \
                 A pending merge never blocks the picker \
                 (work#2123): one lane claim awaiting its merge does not stop other free items from \
                 being granted. Returns outcome granted (claim + item), \
                 already_held (this run's live claim), empty, or blocked — lane backpressure: the \
                 lane is DRAINED behind a pending merge, the blocking claim, its run, and the \
                 blocking PR's merge state; park this lap and wait for the merge verdict — a retry \
                 cannot open the lane — and a `merged` state means \
                 the pull request is recorded merged and the serving stack lags the repo's land arm, \
                 so route or park instead of spinning claim laps (work#2082). An awaiting_merge claim \
                 older than {} hours escalates to the operator as a run.notice record on the \
                 blocking run (work#2141) — the block is visible, not silent. Release a misrouted or \
                 stale-basis claim with fabro_work_release and call again. Omit project to use this \
                 run's project.",
                fabro_work::AWAITING_MERGE_ESCALATION_AFTER.num_hours()
            ),
        ),
        tool_definition::<crate::FabroWorkShowParams>(
            FABRO_WORK_SHOW_TOOL_NAME,
            "Read one work item of the project by its provider-stable item key (e.g. \
             owner/repo#123): title, body, labels, state. A blank itemKey is refused; omit \
             `project` to use this run's project.",
        ),
        tool_definition::<crate::FabroWorkListParams>(
            FABRO_WORK_LIST_TOOL_NAME,
            description!(
                "List the project's work items read-only: OPEN items (optional lane filter, \
                 priority then recency; `limit` defaults to {DEFAULT_WORK_LIST_LIMIT}, at most \
                 {MAX_WORK_LIST_LIMIT} — larger values are clamped) or — with `query` — a \
                 plain-keyword title+body search INCLUDING closed items, ranked by relevance. A \
                 blank filter value is refused: omit it instead. Use the search for duplicate \
                 checks before filing (one keyword per call); use fabro_work_show for one item's \
                 full body.",
            ),
        ),
        tool_definition::<crate::FabroWorkCreateParams>(
            FABRO_WORK_CREATE_TOOL_NAME,
            description!(
                "File a new work item in the project's tracker: `title` and `body` (both \
                 required; title and body must not be blank); `priority` (integer {}, files \
                 the prio:pN label) and `type` (task|bug|feature|epic, files the type:<t> \
                 label) are required on EVERY filing — the server refuses a create without \
                 both, and the refusal names the missing families (work#2026); a raw labels \
                 entry of the prio:/type: family contradicting the parameters is refused. \
                 Optional `observations` carries the observation records it files from (each \
                 a full run id in `runId` plus its `seq`; a malformed runId is refused). \
                 Optional `lane` is the lane NAME as the project declares it: the server \
                 resolves it to the lane label and refuses an unknown lane, naming the \
                 declared ones; a blank value, or a raw labels entry of the lane: family \
                 contradicting it, is refused. OMIT `lane` to file into NO lane — the \
                 human-triage backlog, which no agent lane claims. Choose the lane by the \
                 fix surface, never by where the finding was recorded: a follow-on whose \
                 fix lands outside this repository, or that waits on a deploy or a live \
                 observation, is filed WITHOUT a lane — no lane's run can land it, and a \
                 laned item costs that lane's run one claim-and-release lap per encounter. \
                 Files immediately; claims nothing. Omit `project` to use this run's project.",
                WORK_ITEM_PRIORITY_MAX,
            ),
        ),
        tool_definition::<crate::FabroWorkCloseParams>(
            FABRO_WORK_CLOSE_TOOL_NAME,
            "Close a work item with a reason (lands as a tracker comment); a blank reason is \
             refused. This run's workflow must declare `work_item_close` under `[run.grants]` — \
             otherwise the server refuses with `close_not_adjudicator`. The item needs a live \
             claim (`close_no_live_claim` otherwise) whose run settled under one of two \
             verdicts: `closable: enabled` (the merger integrated its pull request) or `merge: \
             verified` (the adjudicator verified the run's park; the server accepts that verdict \
             only when a workflow declaring `work_item_close` wrote it). Any other claim state \
             refuses with `close_not_closable`. An open closure radius refuses with \
             `close_radius_open` — the next closing pass retries; this tool never forces. The \
             authorized close LANDS the claim. Omit `project` to use this run's project.",
        ),
        tool_definition::<crate::FabroWorkUpdateParams>(
            FABRO_WORK_UPDATE_TOOL_NAME,
            "Edit a work item's title and/or body in place (spec corrections must reach every \
             later reader, not just this run's brief). Pass a title or a body (at least one; \
             neither is refused), each non-blank (blank is refused). `body` replaces the whole \
             body: re-emit the FULL corrected body.",
        ),
        tool_definition::<crate::FabroWorkReleaseParams>(
            FABRO_WORK_RELEASE_TOOL_NAME,
            "Release a claim back to the queue with the reason (misroute, stale basis, planner \
             skip): `claim` is the claim id fabro_work_next returned; a blank claim or a blank \
             reason is refused.",
        ),
        tool_definition::<crate::FabroWorkRelaneParams>(
            FABRO_WORK_RELANE_TOOL_NAME,
            description!(
                "Move an UNAMBIGUOUSLY misrouted work item to the operator's queue: the \
                 placement is FIXED — every lane label comes off and the free-form `{}` topic \
                 label goes on (the same route an out-of-repo or deploy-conditioned follow-on \
                 files with); the call names no lane, so no other move is possible. `itemKey` \
                 and `evidence` are required; a blank value of either is refused. An \
                 operator-locked item is refused with item_locked — the lock always wins. The \
                 door cannot judge ambiguity: the misroute must be unambiguous from the item's \
                 own text or the repo's declared facts (PROJECT_FACTS); a judgment-call item \
                 stays release-only (fabro_work_release). Every accepted move lands an audit \
                 comment on the item naming the old lane, the new placement and your evidence \
                 sentence — write the evidence a human triager needs. General lane moves stay \
                 the operator's door; this tool is the one narrow exception (operator decision \
                 2026-12-12, work#2154). Omit `project` to use this run's project.",
                fabro_work::OPS_TOPIC_LABEL,
            ),
        ),
        tool_definition::<crate::FabroAskParams>(
            FABRO_ASK_TOOL_NAME,
            description!(
                "Ask one question to the Ask-Fabro analyst of another run and wait for its final \
                 answer. `run_id` (the target run's id or a unique prefix) is required; \
                 `question` is required and at most {MAX_QUESTION_CHARS} characters (longer is \
                 refused). The analyst reads the target run's events, state, and workspace; the \
                 answer comes back as this tool's result.",
            ),
        ),
        tool_definition::<crate::FabroSessionSearchParams>(
            FABRO_SESSION_SEARCH_TOOL_NAME,
            description!(
                "Search across every Ask Fabro conversation (ADR-0046 phase 2): sessions whose \
                 run anchor, title, or recorded message text matches a keyword, last activity \
                 first. `query` must not be blank (a blank query is refused). `limit` is the page \
                 size (default {DEFAULT_SESSION_SEARCH_LIMIT}, at most \
                 {MAX_SESSION_SEARCH_LIMIT}; larger values are clamped) and `offset` the 0-based \
                 page start. Find \"the conversation someone had about run X\" — pass the run id \
                 (or a fragment) as the query — then read the match with fabro_session_read.",
            ),
        ),
        tool_definition::<crate::FabroSessionReadParams>(
            FABRO_SESSION_READ_TOOL_NAME,
            description!(
                "Read ONE Ask Fabro session's transcript, compacted: the conversation folded \
                 server-side into user and assistant messages, tool calls summarized as counts, \
                 capped by a token budget — `max_tokens`, {MIN_MAX_TOKENS} to {MAX_MAX_TOKENS}, \
                 default {DEFAULT_MAX_TOKENS} (out-of-range values are clamped). Use it after \
                 fabro_session_search to see what an earlier conversation settled; the summary \
                 tells you when the budget truncated the transcript.",
            ),
        ),
        tool_definition::<crate::FabroRunFilesParams>(
            FABRO_RUN_FILES_TOOL_NAME,
            description!(
                "List a NAMED run's sandbox files: directory entries with kinds and sizes, a \
                 workspace-relative `path` (default: the run's working directory root) and a walk \
                 `depth` of 1 to {RUN_FILES_MAX_DEPTH} (default 1; larger values are clamped). The \
                 run selector is required — pass the run id you got from fabro_run_search or the \
                 queue. Sensitive-path entries are hidden by the server. Read one file's text with \
                 fabro_run_file.",
            ),
        ),
        tool_definition::<crate::FabroRunFileParams>(
            FABRO_RUN_FILE_TOOL_NAME,
            description!(
                "Read ONE text file from a NAMED run's sandbox, bounded: `run_id` and `path` are \
                 required (a blank path is refused). The read refuses instead of truncating when \
                 the file exceeds {} KiB or is not UTF-8 text, and sensitive paths (.env, keys, \
                 .ssh) are refused outright. Pass the run id and the workspace-relative or \
                 absolute path; use fabro_run_files first to find the path.",
                RUN_FILE_READ_MAX_BYTES / 1024,
            ),
        ),
        tool_definition::<crate::FabroAskOperatorParams>(
            FABRO_ASK_OPERATOR_TOOL_NAME,
            description!(
                "Ask this run's OPERATOR one fine-detail question and wait for the answer \
                 through the board's interview dock — the run's question surface, the same one \
                 human gates use. Ask when two plausible choices diverge in feel and the item \
                 body or copy does not decide; when it does, proceed instead. `question` is \
                 required, at most {MAX_QUESTION_CHARS} characters. Optional `options` (2 to \
                 {MAX_OPERATOR_OPTIONS}, each a key, a label and an optional description — key \
                 at most {MAX_OPERATOR_OPTION_KEY_CHARS}, label at most \
                 {MAX_OPERATOR_OPTION_LABEL_CHARS}, description at most \
                 {MAX_OPERATOR_OPTION_DESCRIPTION_CHARS} characters) turn it into a choice \
                 question; without them it is freeform. Optional `context` carries at most \
                 {MAX_OPERATOR_CONTEXT_CHARS} characters of the fork's background. The door \
                 serves run-anchored stage sessions of interactive items only, and allows at \
                 most {OPERATOR_ASK_BUDGET_PER_RUN} questions per run — a further ask is \
                 refused. `timeout_seconds` bounds the wait (default \
                 {DEFAULT_OPERATOR_ASK_TIMEOUT_SECONDS}, at most \
                 {MAX_OPERATOR_ASK_TIMEOUT_SECONDS}); on timeout the tool RETURNS, never fails: \
                 proceed with your best judgment and record the assumption (\"assumed X because \
                 Y — overridable\") in the run journal and the PR description.",
            ),
        ),
    ]
});

#[must_use]
pub fn tool_definitions() -> &'static [ToolDefinition] {
    TOOL_DEFINITIONS.as_slice()
}

fn tool_definition<T>(name: &'static str, description: &'static str) -> ToolDefinition
where
    T: JsonSchema,
{
    ToolDefinition {
        name,
        description,
        parameters: serde_json::to_value(schemars::schema_for!(T))
            .expect("tool parameter schema should serialize"),
    }
}

pub(super) fn validate_len(name: &str, len: usize, min: usize, max: usize) -> ToolResult<()> {
    if len < min {
        return Err(ToolError::message(format!(
            "{name} must contain at least {min} item(s)"
        )));
    }
    if len > max {
        return Err(ToolError::message(format!(
            "{name} must contain no more than {max} item(s)"
        )));
    }
    Ok(())
}

pub(super) async fn retrieve_run(
    backend: &dyn FabroToolBackend,
    run_id: &RunId,
) -> ToolResult<Run> {
    backend
        .retrieve_run(run_id)
        .await
        .map_err(|err| ToolError::from_anyhow(&err))
}

/// Resolve a batch of run selectors without letting one miss drop the
/// found runs (denkhaus/work#1712). A selector the server answers with
/// 404 is reported by its requested spelling in the second element; any
/// other failure still fails the whole call. The stores keep removal
/// tombstones (`run_tombstones`) but no read door exposes them, so a
/// purged run and a never-existing id are the same "missing" here.
pub(super) async fn resolve_runs_partially(
    backend: &Arc<dyn FabroToolBackend>,
    selectors: &[String],
) -> ToolResult<(Vec<Run>, Vec<String>)> {
    let resolutions = join_all(
        selectors
            .iter()
            .map(|selector| async move { backend.resolve_run(selector).await }),
    )
    .await;

    let mut unique = HashMap::new();
    let mut missing = Vec::new();
    for (selector, resolution) in selectors.iter().zip(resolutions) {
        match resolution {
            Ok(run) => {
                unique.entry(run.id).or_insert(run);
            }
            Err(err) if fabro_client::is_not_found_error(&err) => {
                if !missing.contains(selector) {
                    missing.push(selector.clone());
                }
            }
            Err(err) => return Err(ToolError::from_anyhow(&err)),
        }
    }
    Ok((unique.into_values().collect(), missing))
}

pub(crate) fn run_summary_result(run: &Run) -> RunSummaryResult {
    RunSummaryResult {
        run_id:              run.id.to_string(),
        parent_id:           run.parent_id.map(|parent_id| parent_id.to_string()),
        children_count:      run.children_count,
        workflow_name:       run.workflow.name.clone(),
        workflow_graph_name: run.workflow.graph_name.clone(),
        workflow_slug:       run.workflow.slug.clone(),
        status:              run.lifecycle.status.kind().to_string(),
        archived:            run.lifecycle.archived,
        created_at:          run.timestamps.created_at.to_rfc3339(),
        started_at:          run
            .timestamps
            .started_at
            .map(|timestamp| timestamp.to_rfc3339()),
        completed_at:        run
            .timestamps
            .completed_at
            .map(|timestamp| timestamp.to_rfc3339()),
        labels:              run.labels.clone(),
        source_directory:    run.source_directory.clone(),
        repo_origin_url:     run
            .repository
            .as_ref()
            .and_then(|repository| repository.origin_url.clone()),
        goal:                run.goal.clone(),
        workflow_version_id: run.workflow_version_id.map(|id| id.to_string()),
        sandbox_available:   sandbox_available(run),
    }
}

/// The run's sandbox liveness for agent tools: `Some(true)` when the
/// instance is retained after release or the run is still running on it,
/// `Some(false)` when it was released and removed, `None` when there is
/// no live view (no record, no instance, or a terminal run whose release
/// was not recorded).
fn sandbox_available(run: &Run) -> Option<bool> {
    let instance = run.sandbox.as_ref()?.instance()?;
    match instance.retained {
        Some(retained) => Some(retained),
        // Absent until release: the sandbox is live while the run runs on
        // it; after a terminal state without a release record there is no
        // trustworthy view.
        None if run.lifecycle.status.is_terminal() => None,
        None => Some(true),
    }
}

pub(crate) fn parse_datetime_filter(name: &str, raw: &str) -> ToolResult<DateTime<Utc>> {
    if let Ok(timestamp) = DateTime::parse_from_rfc3339(raw) {
        return Ok(timestamp.with_timezone(&Utc));
    }
    let date = NaiveDate::parse_from_str(raw, "%Y-%m-%d").map_err(|err| {
        ToolError::message(format!("{name} must be RFC3339 or YYYY-MM-DD: {err}"))
    })?;
    let datetime = date
        .and_hms_opt(0, 0, 0)
        .ok_or_else(|| ToolError::message(format!("{name} contains an invalid date")))?;
    Ok(DateTime::from_naive_utc_and_offset(datetime, Utc))
}

fn format_tool_error(err: &anyhow::Error) -> String {
    let mut rendered = format!("{err:#}");
    if exit::exit_class_for(err) == Some(ExitClass::AuthRequired)
        && !rendered.contains("fabro auth login")
    {
        rendered.push_str("\nRun `fabro auth login` to authenticate.");
    }
    rendered
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};
    use fabro_api::types::Usage;
    use fabro_types::{
        RunLifecycle, RunLinks, RunOrigin, RunStatus, RunTimestamps, WorkflowRef, test_support,
    };

    use super::*;

    fn shared_tool_names() -> Vec<&'static str> {
        tool_definitions()
            .iter()
            .map(|definition| definition.name)
            .collect()
    }

    #[test]
    fn shared_tool_definitions_include_run_management_catalog() {
        assert_eq!(shared_tool_names(), vec![
            FABRO_WORKFLOW_VERSION_CREATE_TOOL_NAME,
            FABRO_RUN_CREATE_TOOL_NAME,
            FABRO_RUN_SEARCH_TOOL_NAME,
            FABRO_RUN_GET_TOOL_NAME,
            FABRO_RUN_INTERACT_TOOL_NAME,
            FABRO_RUN_GATHER_TOOL_NAME,
            FABRO_RUN_PAIR_TOOL_NAME,
            FABRO_RUN_EVENTS_TOOL_NAME,
            FABRO_RUN_SET_TITLE_TOOL_NAME,
            FABRO_RUN_MARK_TOOL_NAME,
            FABRO_RUN_QUEUE_TOOL_NAME,
            FABRO_RUN_MERGE_TOOL_NAME,
            FABRO_RUN_PUSH_RESOLUTION_TOOL_NAME,
            FABRO_PR_PUSH_RESOLUTION_TOOL_NAME,
            FABRO_OBSERVATION_LIST_TOOL_NAME,
            FABRO_WORK_RADIUS_TOOL_NAME,
            FABRO_WORK_COMMENTS_TOOL_NAME,
            FABRO_WORK_COMMENT_CREATE_TOOL_NAME,
            FABRO_RUN_PULL_REQUEST_CREATE_TOOL_NAME,
            FABRO_OBSERVATION_RECORD_TOOL_NAME,
            FABRO_OBSERVATION_MANAGE_TOOL_NAME,
            FABRO_OBSERVATION_FEED_TOOL_NAME,
            FABRO_RUN_WAIT_TOOL_NAME,
            FABRO_BLOB_TOOL_NAME,
            FABRO_RUN_DIFFS_TOOL_NAME,
            FABRO_WORK_NEXT_TOOL_NAME,
            FABRO_WORK_SHOW_TOOL_NAME,
            FABRO_WORK_LIST_TOOL_NAME,
            FABRO_WORK_CREATE_TOOL_NAME,
            FABRO_WORK_CLOSE_TOOL_NAME,
            FABRO_WORK_UPDATE_TOOL_NAME,
            FABRO_WORK_RELEASE_TOOL_NAME,
            FABRO_WORK_RELANE_TOOL_NAME,
            FABRO_ASK_TOOL_NAME,
            FABRO_SESSION_SEARCH_TOOL_NAME,
            FABRO_SESSION_READ_TOOL_NAME,
            FABRO_RUN_FILES_TOOL_NAME,
            FABRO_RUN_FILE_TOOL_NAME,
            FABRO_ASK_OPERATOR_TOOL_NAME,
        ]);
    }

    #[test]
    fn workflow_version_create_has_strict_content_schema() {
        let definition = tool_definitions()
            .iter()
            .find(|definition| definition.name == FABRO_WORKFLOW_VERSION_CREATE_TOOL_NAME)
            .expect("workflow version creation should be in the shared catalog");
        let schema = &definition.parameters;
        assert_eq!(schema["additionalProperties"], false);
        // entrypoint, files, files_from — the sandbox-supplied source is
        // optional and never required (fabro-4b29).
        assert_eq!(schema["properties"].as_object().unwrap().len(), 3);
        assert_eq!(schema["required"], serde_json::json!(["entrypoint"]));
    }

    #[test]
    fn run_sandbox_files_error_teaches_the_inline_alternative() {
        let error = run_sandbox_files_unavailable_error();
        let text = format!("{error:#}");
        assert!(
            text.contains("inline"),
            "the teaching error names the inline alternative: {text}"
        );
    }

    #[test]
    fn pair_tool_definition_exposes_pair_schema() {
        let definition = tool_definitions()
            .iter()
            .find(|definition| definition.name == FABRO_RUN_PAIR_TOOL_NAME)
            .expect("pair tool should be in the shared catalog");
        let schema = &definition.parameters;
        let schema_text = schema.to_string();

        assert!(
            definition.description.starts_with(
                "Inspect, start, message, end, or read transcript for a live Fabro run pairing \
                 session."
            ),
            "the pair tool keeps its opening: {}",
            definition.description
        );
        for field in [
            "action",
            "run_id",
            "pair_id",
            "stage_id",
            "text",
            "client_message_id",
            "since_seq",
            "limit",
        ] {
            assert!(
                schema.pointer(&format!("/properties/{field}")).is_some(),
                "pair schema should expose {field}: {schema}"
            );
        }
        for action in ["status", "start", "get", "message", "end", "transcript"] {
            assert!(
                schema_text.contains(&format!("\"{action}\"")),
                "pair schema should expose action {action}: {schema}"
            );
        }
    }

    #[test]
    fn interact_tool_definition_exposes_approval_schema() {
        let definition = tool_definitions()
            .iter()
            .find(|definition| definition.name == FABRO_RUN_INTERACT_TOOL_NAME)
            .expect("interact tool should be in the shared catalog");
        let schema = &definition.parameters;
        let schema_text = schema.to_string();

        assert!(
            definition.description.contains("approve") && definition.description.contains("deny"),
            "interact description should include approval actions: {}",
            definition.description
        );
        for field in ["action", "run_id", "reason"] {
            assert!(
                schema.pointer(&format!("/properties/{field}")).is_some(),
                "interact schema should expose {field}: {schema}"
            );
        }
        for action in ["approve", "deny"] {
            assert!(
                schema_text.contains(&format!("\"{action}\"")),
                "interact schema should expose action {action}: {schema}"
            );
        }
    }

    #[test]
    fn run_summary_result_includes_parent_metadata() {
        let parent_id = run_id("01KRBZW4DW0000000000000002");
        let run = Run {
            id: run_id("01KRBZW5C00000000000000001"),
            parent_id: Some(parent_id),
            claimed_seed_id: None,
            current_work_item: None,
            current_work_item_state: None,
            observation_counts: None,
            deletable: None,
            deletion_blockers: None,
            deletion_state_stale: None,
            pull_request_creation_failed: false,
            children_count: 3,
            title: "test".to_string(),
            goal: "test".to_string(),
            workflow: WorkflowRef {
                slug:       Some("simple".to_string()),
                name:       Some("Simple".to_string()),
                graph_name: Some("GraphName".to_string()),
                node_count: 0,
                edge_count: 0,
            },
            automation: None,
            repository: None,
            created_by: test_support::test_principal(),
            origin: RunOrigin::default(),
            labels: HashMap::new(),
            lifecycle: RunLifecycle::new(RunStatus::Submitted),
            sandbox: None,
            workflow_version_id: None,
            models: Vec::new(),
            source_directory: None,
            timestamps: RunTimestamps {
                created_at:    Utc.with_ymd_and_hms(2026, 5, 11, 12, 0, 0).unwrap(),
                started_at:    None,
                last_event_at: None,
                completed_at:  None,
            },
            timing: None,
            usage: Usage::default(),
            size: fabro_types::RunSize::default(),
            ask_fabro: fabro_types::AskFabro::default(),
            diff: None,
            pull_request: None,
            current_question: None,
            superseded_by: None,
            retried_from: None,
            links: RunLinks { web: None },
        };

        let summary = run_summary_result(&run);

        assert_eq!(summary.parent_id, Some(parent_id.to_string()));
        assert_eq!(summary.children_count, 3);
        assert_eq!(summary.workflow_name.as_deref(), Some("Simple"));
        assert_eq!(summary.workflow_graph_name.as_deref(), Some("GraphName"));
    }

    #[test]
    fn run_summary_result_carries_workflow_version_and_sandbox_liveness() {
        let version_id: fabro_types::WorkflowVersionId =
            fabro_types::BlobHash::new(b"stored").into();
        let instance = |retained: Option<bool>| fabro_types::RunSandboxInstance {
            provider: fabro_types::SandboxProviderKind::DOCKER,
            image: None,
            snapshot: None,
            runtime: fabro_types::RunSandboxRuntime {
                id:                "sandbox-1".to_string(),
                working_directory: "/workspace".to_string(),
                repo_cloned:       None,
                clone_origin_url:  None,
                clone_branch:      None,
                workspace_root:    None,
                repos_root:        None,
                primary_repo_path: None,
                primary_repo_link: None,
            },
            ready_duration_ms: None,
            retained,
        };
        let plan = || fabro_types::RunSandboxPlan {
            provider: fabro_types::SandboxProviderKind::DOCKER,
            image:    None,
            snapshot: None,
        };

        // Retained after release: live for the analyst.
        let mut run = sandbox_test_run(&version_id, fabro_types::RunStatusKind::Succeeded);
        run.sandbox = Some(fabro_types::RunSandbox::ready(plan(), instance(Some(true))));
        let summary = run_summary_result(&run);
        assert_eq!(
            summary.workflow_version_id.as_deref(),
            Some(version_id.to_string().as_str())
        );
        assert_eq!(summary.sandbox_available, Some(true));

        // Released and removed.
        run.sandbox = Some(fabro_types::RunSandbox::ready(
            plan(),
            instance(Some(false)),
        ));
        assert_eq!(run_summary_result(&run).sandbox_available, Some(false));

        // No release record while the run still runs: live by definition.
        let mut running = sandbox_test_run(&version_id, fabro_types::RunStatusKind::Running);
        running.sandbox = Some(fabro_types::RunSandbox::ready(plan(), instance(None)));
        assert_eq!(run_summary_result(&running).sandbox_available, Some(true));

        // No release record and terminal: no trustworthy view.
        let mut terminal = sandbox_test_run(&version_id, fabro_types::RunStatusKind::Failed);
        terminal.sandbox = Some(fabro_types::RunSandbox::ready(plan(), instance(None)));
        assert_eq!(run_summary_result(&terminal).sandbox_available, None);

        // No sandbox record at all: no live view; a run without a pinned
        // version reports none.
        let mut bare = sandbox_test_run(&version_id, fabro_types::RunStatusKind::Running);
        bare.workflow_version_id = None;
        let bare_summary = run_summary_result(&bare);
        assert_eq!(bare_summary.sandbox_available, None);
        assert_eq!(bare_summary.workflow_version_id, None);
    }

    fn sandbox_test_run(
        version_id: &fabro_types::WorkflowVersionId,
        kind: fabro_types::RunStatusKind,
    ) -> Run {
        Run {
            id: run_id("01KRBZW5C00000000000000009"),
            parent_id: None,
            children_count: 0,
            claimed_seed_id: None,
            current_work_item: None,
            current_work_item_state: None,
            observation_counts: None,
            deletable: None,
            deletion_blockers: None,
            deletion_state_stale: None,
            pull_request_creation_failed: false,
            title: "test".to_string(),
            goal: "test".to_string(),
            workflow: WorkflowRef {
                slug:       Some("simple".to_string()),
                name:       Some("Simple".to_string()),
                graph_name: Some("GraphName".to_string()),
                node_count: 0,
                edge_count: 0,
            },
            automation: None,
            repository: None,
            created_by: test_support::test_principal(),
            origin: RunOrigin::default(),
            labels: HashMap::new(),
            lifecycle: RunLifecycle::new(run_status(kind)),
            sandbox: None,
            workflow_version_id: Some(*version_id),
            models: Vec::new(),
            source_directory: None,
            timestamps: RunTimestamps {
                created_at:    Utc.with_ymd_and_hms(2026, 5, 11, 12, 0, 0).unwrap(),
                started_at:    None,
                last_event_at: None,
                completed_at:  None,
            },
            timing: None,
            usage: Usage::default(),
            size: fabro_types::RunSize::default(),
            ask_fabro: fabro_types::AskFabro::default(),
            diff: None,
            pull_request: None,
            current_question: None,
            superseded_by: None,
            retried_from: None,
            links: RunLinks { web: None },
        }
    }

    fn run_status(kind: fabro_types::RunStatusKind) -> RunStatus {
        match kind {
            fabro_types::RunStatusKind::Succeeded => RunStatus::Succeeded {
                reason: fabro_types::SuccessReason::Completed,
            },
            fabro_types::RunStatusKind::Failed => RunStatus::Failed {
                reason: fabro_types::FailureReason::Cancelled,
            },
            fabro_types::RunStatusKind::Running => RunStatus::Running,
            other => unimplemented!("test helper: status {other:?}"),
        }
    }

    fn run_id(raw: &str) -> RunId {
        raw.parse().expect("test run id should parse")
    }
}
