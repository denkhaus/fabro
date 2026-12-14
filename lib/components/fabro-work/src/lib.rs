//! The work domain (ADR-0032): forge-agnostic work items, the tracker port,
//! and the server-owned claim ledger.
//!
//! Two planes, two owners: work-item content lives in a forge behind
//! [`TrackerProvider`]; assignment and queue state live in [`WorkStore`].
//! Neither names a forge. The first adapter (`fabro-github`) talks to GitHub
//! Issues in one central private repository; a Forgejo adapter slots in
//! beside it without changes here.

mod acceptance;
mod forge_pr;
mod hold;
mod materialization;
mod store;
mod tracker;
mod tracker_error;

pub use acceptance::{AcceptanceState, ClaimFold, acceptance_fold};
pub use forge_pr::{
    ForgeMergeMethod, ForgePullRequest, ForgePullRequestDetail, ForgePullRequestError,
    LABEL_DOOR_LABEL, PullRequestForge, RUN_BRANCH_PREFIX,
};
pub use hold::{
    GateVerdict, HoldReason, failed_pre_verdict, gate_verdict, hold_reason,
    prior_claim_awaits_verdict,
};
pub use materialization::{
    MaterializedItem, MaterializedTracker, SeedBreaker, WalkReport, WorkItemViewStore,
};
pub use store::{
    AWAITING_MERGE_ESCALATION_AFTER, AddEdgeOutcome, ClaimState, DEFAULT_CLAIM_LABEL_PREFIX,
    GrantOutcome, GrantRequest, LinkOutcome, ObservationDecision, ObservationLink, ProjectDeletion,
    ProjectionMarker, RunFiledItem, RunItemAssociation, TransferOutcome, TransferRefusal,
    TransferRequest, WorkClaim, WorkClaimEvent, WorkItemEdge, WorkOutboxEntry, WorkProject,
    WorkStore,
};
pub use tracker::{
    NullTracker, OPS_TOPIC_LABEL, TrackerProvider, WorkItem, WorkItemComment, WorkItemDraft,
    WorkItemFilter, WorkItemPage, WorkItemSort, WorkItemStateFilter,
};
pub use tracker_error::TrackerError;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("SQLite error: {0}")]
    Sqlite(#[from] sqlx::Error),
    #[error("Serialization error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("work project not found: {0}")]
    WorkProjectNotFound(String),
    #[error("work claim not found: {0}")]
    WorkClaimNotFound(String),
    #[error(
        "work project {project_id} holds {count} live claim(s) — a project with a live claim \
         cannot be deleted"
    )]
    WorkProjectHasLiveClaims {
        project_id: String,
        count:      usize,
    },
    #[error("work claim conflict: {0}")]
    WorkClaimConflict(String),
    #[error("work item is locked: {0}")]
    WorkItemLocked(String),
    #[error("an item cannot be blocked by itself: {item_key}")]
    WorkItemEdgeSelfLoop { item_key: String },
    #[error(
        "adding the edge {blocked_key} blocked-by {blocking_key} closes a dependency cycle: \
         {blocking_key} is already blocked by {blocked_key} through {chain}"
    )]
    WorkItemEdgeCycle {
        blocked_key:  String,
        blocking_key: String,
        chain:        String,
    },
    #[error("work outbox entry not found: {0}")]
    WorkOutboxEntryNotFound(String),
    #[error("invalid work claim state: {0}")]
    InvalidClaimState(String),
    #[error("invalid work claim transition: {from} -> {to}")]
    InvalidClaimTransition { from: ClaimState, to: ClaimState },
    #[error("stored work record has an invalid {field} timestamp: {value}")]
    InvalidStoredTimestamp {
        record: &'static str,
        field:  &'static str,
        value:  i64,
    },
    #[error("stored observation link seq is out of range: {0}")]
    InvalidStoredObservationSeq(String),
    #[error("{0}")]
    Other(String),
}
