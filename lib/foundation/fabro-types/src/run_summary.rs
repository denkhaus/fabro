use std::collections::HashMap;

use chrono::{DateTime, Utc};
use lithos_llm::types::{Cost, Usage};
use serde::{Deserialize, Serialize};

use crate::{
    DeletionBlockerDetail, DiffSummary, GitRunTarget, InterviewQuestionRecord, Principal,
    PullRequestLink, RepositoryRef, RunControlAction, RunId, RunSandbox, RunStatus, RunTiming,
    WorkflowVersionId,
};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskFabro {
    pub available:          bool,
    #[serde(default)]
    pub unavailable_reason: Option<AskFabroUnavailableReason>,
    #[serde(default)]
    pub default_model:      Option<String>,
}

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    strum::Display,
    strum::EnumString,
    strum::IntoStaticStr,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum AskFabroUnavailableReason {
    NoSandbox,
    SandboxNotReady,
    LlmUnconfigured,
}

/// The run-label key that marks a run as bench-originated
/// (denkhaus/work#1538): the workbench's specimen runs and probe
/// drives carry it (value: the bench id) from create. The global
/// observation feed excludes such runs' records — their observations
/// stay readable through the per-run read doors, but they never enter
/// the triager sweep's worklist, so a bench pass files no work items
/// into the production tracker. Production runs carry no such label
/// and keep the feed's full behavior.
pub const BENCH_ORIGIN_LABEL_KEY: &str = "bench";

/// The run's current work item's live state, as the read-time
/// decoration resolved it (denkhaus/work#1511): one shared state
/// vocabulary with the observation links' `item_state` — `open` (no
/// live claim), `in_progress` (a live claim works it), `merged` (the
/// closure rode a merged PR), `closed`. Null when the tracker could
/// not resolve the item; `state_stale` then names whether the null is
/// a degradation (the read failed) or a verdict (not found).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunCurrentWorkItemState {
    /// The item's live state in the observations links' vocabulary;
    /// null when the tracker could not resolve the item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state:       Option<RunCurrentWorkItemLiveState>,
    /// True when the null `state` is a degradation, not a verdict
    /// (the tracker read failed — denkhaus/work#1364).
    #[serde(default)]
    pub state_stale: bool,
    /// The item's tracker URL, resolved server-side beside the state
    /// (#1235: clients never build forge URLs). Null when unresolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url:         Option<String>,
}

/// The live-state vocabulary a run's current work item shares with the
/// observation links' `item_state` (denkhaus/work#1298).
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    strum::Display,
    strum::EnumString,
    strum::IntoStaticStr,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum RunCurrentWorkItemLiveState {
    Open,
    InProgress,
    Merged,
    Closed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Run {
    pub id: RunId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<RunId>,
    #[serde(default)]
    pub children_count: u64,
    /// The seed this run works on, lifted from the claiming planner's
    /// `current_seed_id` context update (fabro-9711/3a5e). Absent until
    /// declared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_seed_id: Option<String>,
    /// The work item this run owns, as its claim's `work.claimed` record
    /// declared it (ADR-0032; provider-stable key, e.g. `owner/repo#123`).
    /// Cleared by `work.released`. Absent until the run claims.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_work_item: Option<String>,
    /// The current work item's live state and tracker URL, resolved at
    /// read time beside the summary (denkhaus/work#1511: a run's
    /// work-item links color by the tracked work's observed state —
    /// the observations surfaces' link vocabulary, served where the
    /// board tiles and runs table read it). Absent when the run owns
    /// no work item or the decoration did not run; inside it, a null
    /// `state` is the tracker's honest "not resolved" and
    /// `state_stale` names a FAILED read (the #1364 degradation
    /// contract).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_work_item_state: Option<RunCurrentWorkItemState>,
    /// How many observation records the run carries, and how many of them
    /// are untriaged: their derived triage state (ADR-0057, read-time) is
    /// neither `closed` nor `reviewed`. A read-time decoration of the list
    /// and detail reads: absent on a summary that was not decorated, and
    /// when the count read failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation_counts: Option<RunObservationCounts>,
    /// Whether the run may be deleted (ADR-0057, denkhaus/work#1842): no
    /// deletion blocker stands on it. A read-time decoration of the list
    /// and detail reads, derived through the delete door's own evaluator;
    /// absent on a summary that was not decorated, and when the
    /// indicator's reads failed. The delete door is the authority — it
    /// re-checks every blocker at delete time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deletable: Option<bool>,
    /// The deletion blockers standing on the run (ADR-0057,
    /// work#2120), in the evaluator's fixed order: each as its wire
    /// detail — the code, its server-rendered meaning, and for
    /// `open_linked_items` the concrete blocking items. Empty when
    /// [`Run::deletable`] is true; absent beside it when the indicator
    /// was not evaluated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deletion_blockers: Option<Vec<DeletionBlockerDetail>>,
    /// Whether the deletion verdict above rests on potentially stale
    /// state (ADR-0057 trust layer): a directly linked item's
    /// materialized view row was last fetched before the evaluator's
    /// mirror-freshness threshold, so a foreign move the mirror has not
    /// seen could change the verdict. `false` is a fresh verdict;
    /// absent beside an unevaluated indicator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deletion_state_stale: Option<bool>,
    /// The run's pull request creation is recorded as failed: the
    /// projection's `pull_request_creation` fold stands at `Failed`. The
    /// projector lifts it onto the row in the same transaction as the
    /// projection, so the deletion indicator reads it without loading
    /// the fold (one input of the `publish_without_pr` blocker).
    #[serde(default)]
    pub pull_request_creation_failed: bool,
    pub title: String,
    pub goal: String,
    pub workflow: WorkflowRef,
    #[serde(default)]
    pub automation: Option<AutomationRef>,
    #[serde(default)]
    pub repository: Option<RepositoryRef>,
    pub created_by: Principal,
    pub origin: RunOrigin,
    pub labels: HashMap<String, String>,
    pub lifecycle: RunLifecycle,
    #[serde(default)]
    pub sandbox: Option<RunSandbox>,
    /// The immutable workflow version the run was created from, when the
    /// creating intent pinned one. Absent for pre-version runs; the
    /// revisor's freshness rule (ADR-0015) reads it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_version_id: Option<WorkflowVersionId>,
    pub models: Vec<RunModel>,
    #[serde(default)]
    pub source_directory: Option<String>,
    pub timestamps: RunTimestamps,
    /// Run-level timing rollup. `None` until the run has measurable timing
    /// data; populated once a terminal event or partial rollup is available.
    #[serde(default)]
    pub timing: Option<RunTiming>,
    /// The run's usage summed across every stage visit so far: the
    /// conclusion's total once the run ended, else the sum of the stages'.
    #[serde(default)]
    pub usage: Usage,
    #[serde(default)]
    pub size: RunSize,
    #[serde(default)]
    pub ask_fabro: AskFabro,
    #[serde(default)]
    pub diff: Option<DiffSummary>,
    #[serde(default)]
    pub pull_request: Option<PullRequestLink>,
    #[serde(default)]
    pub current_question: Option<InterviewQuestionRecord>,
    #[serde(default)]
    pub superseded_by: Option<RunId>,
    #[serde(default)]
    pub retried_from: Option<RunId>,
    pub links: RunLinks,
}

/// The observation records of one run, counted (ADR-0038): `total` is
/// every record the run's stages recorded; `untriaged` is the share whose
/// derived triage state (ADR-0057, read-time) is neither `closed` nor
/// `reviewed` — the backlog a triage pass still has to work through.
/// `painpoints`, `notes` and `deferred` count the same way per
/// [`ObservationCategory`], one column each on the runs table.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunObservationCounts {
    pub total:      u64,
    pub untriaged:  u64,
    pub painpoints: RunObservationCategoryCounts,
    pub notes:      RunObservationCategoryCounts,
    pub deferred:   RunObservationCategoryCounts,
}

/// One category's share of a run's observation records, counted the way
/// [`RunObservationCounts`] counts the aggregate: the records of the
/// category and the share of them whose derived triage state (ADR-0057,
/// read-time) is neither `closed` nor `reviewed`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunObservationCategoryCounts {
    pub total:     u64,
    pub untriaged: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowRef {
    #[serde(default)]
    pub slug:       Option<String>,
    #[serde(default)]
    pub name:       Option<String>,
    #[serde(default)]
    pub graph_name: Option<String>,
    /// Number of nodes in the workflow graph.
    #[serde(default)]
    pub node_count: i64,
    /// Number of edges in the workflow graph.
    #[serde(default)]
    pub edge_count: i64,
}

impl WorkflowRef {
    /// Best available human-facing workflow name: explicit name, then graph
    /// name, then slug.
    #[must_use]
    pub fn display_name(&self) -> Option<&str> {
        self.name
            .as_deref()
            .or(self.graph_name.as_deref())
            .or(self.slug.as_deref())
    }
}

/// Requested workflow-source coordinate and the immutable commit selected for
/// one automation run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedAutomationGitWorkflowSource {
    pub repo:         String,
    pub branch:       String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag:          Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha:          Option<String>,
    pub resolved_sha: String,
}

impl ResolvedAutomationGitWorkflowSource {
    #[must_use]
    pub fn from_requested(source: GitRunTarget, resolved_sha: String) -> Self {
        Self {
            repo: source.repo,
            branch: source.branch,
            tag: source.tag,
            sha: source.sha,
            resolved_sha,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutomationRef {
    pub id:              String,
    #[serde(default)]
    pub name:            Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_id:      Option<String>,
    /// Boxed because this metadata is uncommon and run specs cross many async
    /// server boundaries where their inline size matters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_source: Option<Box<ResolvedAutomationGitWorkflowSource>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunOrigin {
    pub kind: RunOriginKind,
}

impl Default for RunOrigin {
    fn default() -> Self {
        Self {
            kind: RunOriginKind::Api,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunOriginKind {
    Api,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunModel {
    #[serde(default)]
    pub provider: Option<String>,
    pub name:     String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunLifecycle {
    pub status:             RunStatus,
    /// The conclusion's failure, verbatim, once the run ended with one
    /// (fork, fabro-986b): carries reason + signature for quota-park
    /// classification where the status alone cannot express it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conclusion_failure: Option<crate::RunFailure>,
    #[serde(default)]
    pub approval:           Option<RunApproval>,
    #[serde(default)]
    pub pending_control:    Option<RunControlAction>,
    #[serde(default)]
    pub queue_position:     Option<u32>,
    #[serde(default)]
    pub error:              Option<RunError>,
    pub archived:           bool,
    #[serde(default)]
    pub archived_at:        Option<DateTime<Utc>>,
}

impl RunLifecycle {
    /// A lifecycle that carries a status and nothing else: every overlay
    /// field empty, not archived. The constructor the hand-rolled
    /// field-list copies around the workspace used to spell out
    /// (work#1521) — each copy drifted the day a field was added; this
    /// one cannot.
    #[must_use]
    pub fn new(status: RunStatus) -> Self {
        Self {
            status,
            conclusion_failure: None,
            approval: None,
            pending_control: None,
            queue_position: None,
            error: None,
            archived: false,
            archived_at: None,
        }
    }

    /// Whether this lifecycle may anchor a run-less Ask-Fabro conversation
    /// (work#1506, work#1521): not archived and not terminal, so the run's
    /// sandbox is either live or restartable by the supervisor's attach
    /// path. The predicate's ONE home — the server's live-anchor read door
    /// answers from it, and no client re-derives it.
    #[must_use]
    pub fn is_anchorable(&self) -> bool {
        !self.archived && !self.status.is_terminal()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunApproval {
    pub state:         RunApprovalState,
    pub requested_at:  DateTime<Utc>,
    #[serde(default)]
    pub decided_at:    Option<DateTime<Utc>>,
    #[serde(default)]
    pub denial_reason: Option<String>,
}

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    strum::Display,
    strum::EnumString,
    strum::IntoStaticStr,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum RunApprovalState {
    Pending,
    Approved,
    Denied,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunError {
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunTimestamps {
    pub created_at:    DateTime<Utc>,
    #[serde(default)]
    pub started_at:    Option<DateTime<Utc>>,
    #[serde(default)]
    pub last_event_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub completed_at:  Option<DateTime<Utc>>,
}

#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    strum::Display,
    strum::EnumString,
    strum::IntoStaticStr,
)]
#[serde(rename_all = "UPPERCASE")]
#[strum(serialize_all = "UPPERCASE")]
pub enum RunSize {
    #[default]
    Xs,
    S,
    M,
    L,
    Xl,
}

impl RunSize {
    /// Inclusive upper bounds in USD micros for each bucket below [`Self::Xl`],
    /// ordered smallest to largest. Shared with the SQLite size sort so both
    /// stay in step.
    pub const BUCKET_MAX_USD_MICROS: [(Self, u64); 4] = [
        (Self::Xs, 20_000_000),
        (Self::S, 50_000_000),
        (Self::M, 100_000_000),
        (Self::L, 200_000_000),
    ];

    /// The bucket for a run's cost; a run with no cost data is [`Self::Xs`].
    #[must_use]
    pub fn from_cost(cost: Option<Cost>) -> Self {
        let total = cost.map_or(0, |cost| cost.usd_micros);
        Self::BUCKET_MAX_USD_MICROS
            .iter()
            .find(|(_, max)| total <= *max)
            .map_or(Self::Xl, |(size, _)| *size)
    }
}

#[cfg(test)]
mod tests {
    use lithos_llm::types::{Cost, CostSource};

    use super::{RunLifecycle, RunSize};

    #[test]
    fn run_size_uses_cost_thresholds() {
        let cost = |usd_micros: u64| {
            Some(Cost {
                usd_micros,
                source: CostSource::Catalog,
            })
        };
        assert_eq!(RunSize::from_cost(None), RunSize::Xs);
        assert_eq!(RunSize::from_cost(cost(20_000_000)), RunSize::Xs);
        assert_eq!(RunSize::from_cost(cost(20_000_001)), RunSize::S);
        assert_eq!(RunSize::from_cost(cost(50_000_000)), RunSize::S);
        assert_eq!(RunSize::from_cost(cost(50_000_001)), RunSize::M);
        assert_eq!(RunSize::from_cost(cost(100_000_000)), RunSize::M);
        assert_eq!(RunSize::from_cost(cost(100_000_001)), RunSize::L);
        assert_eq!(RunSize::from_cost(cost(200_000_000)), RunSize::L);
        assert_eq!(RunSize::from_cost(cost(200_000_001)), RunSize::Xl);
    }

    #[test]
    fn run_size_serializes_as_uppercase_string() {
        assert_eq!(serde_json::to_value(RunSize::Xs).unwrap(), "XS");
        assert_eq!(serde_json::to_value(RunSize::Xl).unwrap(), "XL");
    }

    /// The constructor leaves every overlay field empty: the field-list
    /// copies it absorbs (work#1521) carried exactly this shape.
    #[test]
    fn lifecycle_new_carries_a_status_and_nothing_else() {
        let lifecycle = RunLifecycle::new(crate::RunStatus::Running);
        assert_eq!(lifecycle.status, crate::RunStatus::Running);
        assert_eq!(lifecycle.conclusion_failure, None);
        assert_eq!(lifecycle.approval, None);
        assert_eq!(lifecycle.pending_control, None);
        assert_eq!(lifecycle.queue_position, None);
        assert_eq!(lifecycle.error, None);
        assert!(!lifecycle.archived);
        assert_eq!(lifecycle.archived_at, None);
    }

    /// The run-less anchor only accepts runs that own a live (or
    /// attach-restartable) sandbox (work#1506): the incident anchored a
    /// global conversation to a terminal run whose sandbox was already
    /// reaped, and the first turn failed `sandbox_unavailable`. The
    /// predicate's one home (work#1521) — the CLI copy this test replaced
    /// is deleted.
    #[test]
    fn the_run_less_anchor_skips_terminal_and_archived_lifecycles() {
        use crate::{FailureReason, RunStatus, SuccessReason};

        let lifecycle = |status: RunStatus, archived: bool| {
            let mut lifecycle = RunLifecycle::new(status);
            lifecycle.archived = archived;
            lifecycle
        };

        assert!(lifecycle(RunStatus::Running, false).is_anchorable());
        assert!(
            lifecycle(
                RunStatus::Blocked {
                    blocked_reason: crate::BlockedReason::HumanInputRequired,
                },
                false
            )
            .is_anchorable()
        );
        assert!(
            !lifecycle(
                RunStatus::Succeeded {
                    reason: SuccessReason::Completed,
                },
                false
            )
            .is_anchorable()
        );
        assert!(
            !lifecycle(
                RunStatus::Failed {
                    reason: FailureReason::WorkflowError,
                },
                false
            )
            .is_anchorable()
        );
        assert!(!lifecycle(RunStatus::HumanNeeded, false).is_anchorable());
        // The archived overlay disqualifies even a live status.
        assert!(!lifecycle(RunStatus::Running, true).is_anchorable());
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunLinks {
    #[serde(default)]
    pub web: Option<String>,
}
