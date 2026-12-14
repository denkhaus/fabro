//! Fabro's own facts about a Petri run: the platform records.
//!
//! Petri's records are a Petri run's source of truth for everything the
//! engine did. What Fabro itself does for a run (its lifecycle before and
//! after the engine, a checkpoint commit, a pull request, a notification, a
//! pairing) is not a Petri record. Those facts live here, in the
//! `platform_records` table, one row per fact, keyed by `(run_id, seq)`
//! with `seq` per run assigned by the store, and tied to a Petri stage
//! through `(execution, firing)` when they belong to one.
//!
//! [`PlatformRecord`] is the one enum of record kinds, each with its typed
//! payload, tagged by `kind` on the wire; [`PlatformRecordKind`] names the
//! kinds. The writer of a record is whoever performs the effect: the
//! `run.created` and `run.lifecycle` kinds by the run's create and lifecycle
//! paths (the server at create, the worker around the engine), through
//! [`PlatformRecordStore::append`] or the worker's client. The
//! `run.branch`, `git.identity`, `checkpoint`, `artifact.collected`,
//! `run.diff`, `pull_request.created`, `notification.sent` and `run.paired`
//! kinds are defined here and written by the adapters that perform those
//! effects.
//!
//! Every record may carry an [`OperationKey`]: the identity of the external
//! effect it records (the execution, the Petri decision and the effect
//! kind), so the record and the effect share one identity and a retry after
//! a crash finds the effect already done.

use std::collections::BTreeMap;
use std::str::FromStr as _;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use fabro_types::{
    AskFabroCapability, BENCH_ORIGIN_LABEL_KEY, BlobHash, DiffSummary, GitIdentity,
    OrchestrationField, OrchestrationVerdict, PairId, PairTarget, Principal, PullRequestCreationId,
    PullRequestLink, RunId, RunNoticeLevel, RunSpec, SandboxProviderKind, SessionId,
};
use serde::{Deserialize, Serialize};
use sqlx::sqlite::{SqliteConnection, SqliteRow};
use sqlx::{Row as _, Sqlite, SqlitePool};
use strum::{Display, EnumString, IntoStaticStr, VariantArray, VariantNames};

use crate::{Error, Result};

/// What the run summary store calls after it commits a platform record for
/// a run: the server's wake-up for the run's projector.
pub type PlatformRecordHook = Arc<dyn Fn(RunId) + Send + Sync>;

/// The Petri stage a platform record belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagePosition {
    pub execution: u64,
    pub firing:    u64,
}

/// A Petri decision, as the engine's `DecisionId` names it on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionRef {
    ExecutionStart,
    AttemptStart { firing: u64, attempt: u32 },
    Route { firing: u64, attempt: u32 },
}

/// The identity of one external effect Fabro performed for a run: the
/// execution, the Petri decision it was performed under, and the effect
/// kind (`commit`, `push`, `pull_request`, `child_run`, ...). The run key is
/// the record's run. An effect is performed at most once per key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationKey {
    pub execution: u64,
    pub decision:  DecisionRef,
    pub effect:    String,
}

/// The kinds of platform record, as their `kind` tags spell them.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    Display,
    EnumString,
    IntoStaticStr,
    VariantArray,
)]
pub enum PlatformRecordKind {
    #[serde(rename = "run.created")]
    #[strum(serialize = "run.created")]
    RunCreated,
    #[serde(rename = "run.lifecycle")]
    #[strum(serialize = "run.lifecycle")]
    RunLifecycle,
    #[serde(rename = "run.title")]
    #[strum(serialize = "run.title")]
    RunTitle,
    #[serde(rename = "run.parent")]
    #[strum(serialize = "run.parent")]
    RunParent,
    #[serde(rename = "run.archived")]
    #[strum(serialize = "run.archived")]
    RunArchived,
    #[serde(rename = "run.unarchived")]
    #[strum(serialize = "run.unarchived")]
    RunUnarchived,
    #[serde(rename = "run.superseded")]
    #[strum(serialize = "run.superseded")]
    RunSuperseded,
    #[serde(rename = "run.notice")]
    #[strum(serialize = "run.notice")]
    RunNotice,
    #[serde(rename = "interview.answered")]
    #[strum(serialize = "interview.answered")]
    InterviewAnswered,
    #[serde(rename = "operator_question.asked")]
    #[strum(serialize = "operator_question.asked")]
    OperatorQuestionAsked,
    #[serde(rename = "operator_question.expired")]
    #[strum(serialize = "operator_question.expired")]
    OperatorQuestionExpired,
    #[serde(rename = "run.branch")]
    #[strum(serialize = "run.branch")]
    RunBranch,
    #[serde(rename = "git.identity")]
    #[strum(serialize = "git.identity")]
    GitIdentity,
    #[serde(rename = "checkpoint")]
    #[strum(serialize = "checkpoint")]
    Checkpoint,
    #[serde(rename = "artifact.collected")]
    #[strum(serialize = "artifact.collected")]
    ArtifactCollected,
    #[serde(rename = "run.diff")]
    #[strum(serialize = "run.diff")]
    RunDiff,
    #[serde(rename = "pull_request.requested")]
    #[strum(serialize = "pull_request.requested")]
    PullRequestRequested,
    #[serde(rename = "pull_request.created")]
    #[strum(serialize = "pull_request.created")]
    PullRequestCreated,
    #[serde(rename = "pull_request.failed")]
    #[strum(serialize = "pull_request.failed")]
    PullRequestFailed,
    #[serde(rename = "pull_request.linked")]
    #[strum(serialize = "pull_request.linked")]
    PullRequestLinked,
    #[serde(rename = "pull_request.unlinked")]
    #[strum(serialize = "pull_request.unlinked")]
    PullRequestUnlinked,
    #[serde(rename = "pull_request.merged")]
    #[strum(serialize = "pull_request.merged")]
    PullRequestMerged,
    #[serde(rename = "pull_request.closed")]
    #[strum(serialize = "pull_request.closed")]
    PullRequestClosed,
    #[serde(rename = "notification.sent")]
    #[strum(serialize = "notification.sent")]
    NotificationSent,
    #[serde(rename = "run.paired")]
    #[strum(serialize = "run.paired")]
    RunPaired,
    #[serde(rename = "run.branch_published")]
    #[strum(serialize = "run.branch_published")]
    RunBranchPublished,
    #[serde(rename = "run.branch_pushed")]
    #[strum(serialize = "run.branch_pushed")]
    RunBranchPushed,
    #[serde(rename = "work.claimed")]
    #[strum(serialize = "work.claimed")]
    WorkClaimed,
    #[serde(rename = "work.released")]
    #[strum(serialize = "work.released")]
    WorkReleased,
    #[serde(rename = "work.landed")]
    #[strum(serialize = "work.landed")]
    WorkLanded,
    #[serde(rename = "observation.recorded")]
    #[strum(serialize = "observation.recorded")]
    ObservationRecorded,
    #[serde(rename = "run.orchestration")]
    #[strum(serialize = "run.orchestration")]
    RunOrchestration,
    #[serde(rename = "sandbox.reaped")]
    #[strum(serialize = "sandbox.reaped")]
    SandboxReaped,
    #[serde(rename = "session.capability")]
    #[strum(serialize = "session.capability")]
    SessionCapability,
    #[serde(rename = "automation.fired")]
    #[strum(serialize = "automation.fired")]
    AutomationFired,
}

/// One platform record, tagged by `kind` on the wire.
#[allow(
    clippy::large_enum_variant,
    reason = "the created record carries the run spec, as the run's first event does"
)]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum PlatformRecord {
    /// The run exists: the spec Fabro built for it.
    #[serde(rename = "run.created")]
    RunCreated(RunCreatedRecord),
    /// A lifecycle transition Fabro decided before, beside or after the
    /// engine: the queue, approval, a control request, the terminal status
    /// Fabro reports.
    #[serde(rename = "run.lifecycle")]
    RunLifecycle(RunLifecycleRecord),
    #[serde(rename = "run.title")]
    RunTitle(RunTitleRecord),
    #[serde(rename = "run.parent")]
    RunParent(RunParentRecord),
    #[serde(rename = "run.archived")]
    RunArchived,
    #[serde(rename = "run.unarchived")]
    RunUnarchived,
    #[serde(rename = "run.superseded")]
    RunSuperseded(RunSupersededRecord),
    #[serde(rename = "run.notice")]
    RunNotice(RunNoticeRecord),
    /// Who answered a question, beside the answer Petri recorded.
    #[serde(rename = "interview.answered")]
    InterviewAnswered(InterviewAnsweredRecord),
    /// One operator question a run's agent asked through the
    /// `fabro_ask_operator` door (denkhaus/work#1974, #2054): the
    /// question surfaces on the run's question surface and the board's
    /// interview dock answers it. No Petri record exists for it — this
    /// record is the only surface.
    #[serde(rename = "operator_question.asked")]
    OperatorQuestionAsked(OperatorQuestionAskedRecord),
    /// An operator question expired unanswered: the tool proceeded on
    /// its own judgment and the door retires the question.
    #[serde(rename = "operator_question.expired")]
    OperatorQuestionExpired(OperatorQuestionExpiredRecord),
    /// The run branch and base commit Fabro created for the run.
    #[serde(rename = "run.branch")]
    RunBranch(RunBranchRecord),
    #[serde(rename = "git.identity")]
    GitIdentity(GitIdentityRecord),
    /// A stage's files committed on the run branch: the position-to-snapshot
    /// record, written after the commit succeeds.
    #[serde(rename = "checkpoint")]
    Checkpoint(CheckpointRecord),
    /// A file a stage's attempt left in its workspace, collected under
    /// `[run.artifacts] include` into the blob table.
    #[serde(rename = "artifact.collected")]
    ArtifactCollected(ArtifactCollectedRecord),
    /// The run's whole diff, its run branch against its base commit, written
    /// when the run finishes.
    #[serde(rename = "run.diff")]
    RunDiff(RunDiffRecord),
    /// The platform published the run's branch: pushed the run's final
    /// commit from its snapshot repository to the origin, or recorded why
    /// it did not (fabro-ac40).
    #[serde(rename = "run.branch_published")]
    RunBranchPublished(RunBranchPublishedRecord),
    /// The merger resolve door pushed a resolution commit onto the run's
    /// own branch (ADR-0047): the run-stream audit of the push — one
    /// record per push, naming the gear run that drove the door.
    #[serde(rename = "run.branch_pushed")]
    RunBranchPushed(RunBranchPushedRecord),
    /// The run's claim on one work item was granted (ADR-0032).
    #[serde(rename = "work.claimed")]
    WorkClaimed(WorkClaimedRecord),
    /// The run's claim on one work item ended (released or landed).
    #[serde(rename = "work.released")]
    WorkReleased(WorkReleasedRecord),
    /// The run's claim on one work item LANDED — merge-complete, the
    /// adjudicator's close of a closable-enabled item (work#1128: land
    /// and release are distinct events; consumers match the kind, never
    /// a reason string).
    #[serde(rename = "work.landed")]
    WorkLanded(WorkLandedRecord),
    /// A pull request was asked for: the supervisor creates it.
    #[serde(rename = "pull_request.requested")]
    PullRequestRequested(PullRequestRequestedRecord),
    #[serde(rename = "pull_request.created")]
    PullRequestCreated(PullRequestCreatedRecord),
    /// The requested pull request could not be created.
    #[serde(rename = "pull_request.failed")]
    PullRequestFailed(PullRequestFailedRecord),
    /// An existing pull request was linked to the run by hand.
    #[serde(rename = "pull_request.linked")]
    PullRequestLinked(PullRequestLinkedRecord),
    #[serde(rename = "pull_request.unlinked")]
    PullRequestUnlinked(PullRequestLinkedRecord),
    /// The run's pull request merged — the merge door's squash merge, or
    /// the merged-wait's observation of an external merge. Folds the
    /// recorded `state` onto the run's pull request link
    /// (denkhaus/work#1173) and, when the writer saw it, the merge
    /// commit's SHA (denkhaus/work#1933).
    #[serde(rename = "pull_request.merged")]
    PullRequestMerged(PullRequestMergedRecord),
    /// The run's pull request closed without merging — the close door, or
    /// a closed-unmerged wait observation. Folds the recorded `state`
    /// onto the run's pull request link (denkhaus/work#1173).
    #[serde(rename = "pull_request.closed")]
    PullRequestClosed,
    #[serde(rename = "notification.sent")]
    NotificationSent(NotificationSentRecord),
    #[serde(rename = "run.paired")]
    RunPaired(RunPairedRecord),
    /// One durable observation a stage's agent recorded through
    /// `fabro_observation_record` (ADR-0038): the platform-owned half of
    /// the transitive closure chain (work item <- observation <- run).
    /// The genus is the observation; a painpoint is one category of it.
    /// Identity is the record's `(run_id, seq)`; the stage tie is the
    /// `(execution, firing)` pair the recording session carried.
    #[serde(rename = "observation.recorded")]
    ObservationRecorded(ObservationRecordedRecord),
    /// One gear's verdict on one orchestration field of the run
    /// (ADR-0039): the adjudicator writes `merge`, the merger writes
    /// `closable` — one writer per field. The projection folds the
    /// LATEST record per field, so a later verdict transitions the run
    /// (parked → enabled); absent records mean `pending`.
    #[serde(rename = "run.orchestration")]
    RunOrchestration(RunOrchestrationRecord),
    /// The retention arm reaped the run's sandbox (work#1299 disk clock,
    /// #168's decided design): the sandbox resources are gone through
    /// Petri's lease ledger while every run record stays. The projection
    /// folds the instance `retained: false` — the cursor the reap
    /// candidates read.
    #[serde(rename = "sandbox.reaped")]
    SandboxReaped(SandboxReapedRecord),
    /// An Ask Fabro session's tool capability changed (ADR-0046): an
    /// authenticated principal flipped the session between `read_only`
    /// and `full_access`. This record is the run-stream audit of the
    /// flip; the per-session posture itself is the session's own
    /// `run.session.capability.changed` event.
    #[serde(rename = "session.capability")]
    SessionCapability(SessionCapabilityRecord),
    /// One automation fire that created this run (denkhaus/work#2224):
    /// the run-stream counterpart of the structured fire log record
    /// (denkhaus/work#1948), so fire attribution — who or what fired
    /// this run — survives log rotation and retention.
    #[serde(rename = "automation.fired")]
    AutomationFired(AutomationFiredRecord),
}

impl PlatformRecord {
    #[must_use]
    pub fn kind(&self) -> PlatformRecordKind {
        match self {
            Self::RunCreated(_) => PlatformRecordKind::RunCreated,
            Self::RunLifecycle(_) => PlatformRecordKind::RunLifecycle,
            Self::RunTitle(_) => PlatformRecordKind::RunTitle,
            Self::RunParent(_) => PlatformRecordKind::RunParent,
            Self::RunArchived => PlatformRecordKind::RunArchived,
            Self::RunUnarchived => PlatformRecordKind::RunUnarchived,
            Self::RunSuperseded(_) => PlatformRecordKind::RunSuperseded,
            Self::RunNotice(_) => PlatformRecordKind::RunNotice,
            Self::InterviewAnswered(_) => PlatformRecordKind::InterviewAnswered,
            Self::OperatorQuestionAsked(_) => PlatformRecordKind::OperatorQuestionAsked,
            Self::OperatorQuestionExpired(_) => PlatformRecordKind::OperatorQuestionExpired,
            Self::RunBranch(_) => PlatformRecordKind::RunBranch,
            Self::GitIdentity(_) => PlatformRecordKind::GitIdentity,
            Self::Checkpoint(_) => PlatformRecordKind::Checkpoint,
            Self::ArtifactCollected(_) => PlatformRecordKind::ArtifactCollected,
            Self::RunDiff(_) => PlatformRecordKind::RunDiff,
            Self::PullRequestRequested(_) => PlatformRecordKind::PullRequestRequested,
            Self::PullRequestCreated(_) => PlatformRecordKind::PullRequestCreated,
            Self::PullRequestFailed(_) => PlatformRecordKind::PullRequestFailed,
            Self::PullRequestLinked(_) => PlatformRecordKind::PullRequestLinked,
            Self::PullRequestUnlinked(_) => PlatformRecordKind::PullRequestUnlinked,
            Self::PullRequestMerged(_) => PlatformRecordKind::PullRequestMerged,
            Self::PullRequestClosed => PlatformRecordKind::PullRequestClosed,
            Self::NotificationSent(_) => PlatformRecordKind::NotificationSent,
            Self::RunPaired(_) => PlatformRecordKind::RunPaired,
            Self::RunBranchPublished(_) => PlatformRecordKind::RunBranchPublished,
            Self::RunBranchPushed(_) => PlatformRecordKind::RunBranchPushed,
            Self::WorkClaimed(_) => PlatformRecordKind::WorkClaimed,
            Self::WorkReleased(_) => PlatformRecordKind::WorkReleased,
            Self::WorkLanded(_) => PlatformRecordKind::WorkLanded,
            Self::ObservationRecorded(_) => PlatformRecordKind::ObservationRecorded,
            Self::SessionCapability(_) => PlatformRecordKind::SessionCapability,
            Self::AutomationFired(_) => PlatformRecordKind::AutomationFired,
            Self::RunOrchestration(_) => PlatformRecordKind::RunOrchestration,
            Self::SandboxReaped(_) => PlatformRecordKind::SandboxReaped,
        }
    }

    /// The operation identity the record carries, when it records an
    /// external effect.
    #[must_use]
    pub fn operation(&self) -> Option<&OperationKey> {
        match self {
            Self::Checkpoint(record) => record.operation.as_ref(),
            Self::ArtifactCollected(record) => record.operation.as_ref(),
            Self::PullRequestCreated(record) => record.operation.as_ref(),
            Self::NotificationSent(record) => record.operation.as_ref(),
            Self::RunCreated(_)
            | Self::RunLifecycle(_)
            | Self::RunTitle(_)
            | Self::RunParent(_)
            | Self::RunArchived
            | Self::RunUnarchived
            | Self::RunSuperseded(_)
            | Self::RunNotice(_)
            | Self::InterviewAnswered(_)
            | Self::OperatorQuestionAsked(_)
            | Self::OperatorQuestionExpired(_)
            | Self::RunBranch(_)
            | Self::GitIdentity(_)
            | Self::RunDiff(_)
            | Self::PullRequestRequested(_)
            | Self::PullRequestFailed(_)
            | Self::PullRequestLinked(_)
            | Self::PullRequestUnlinked(_)
            | Self::PullRequestMerged(_)
            | Self::PullRequestClosed
            | Self::RunPaired(_)
            | Self::RunBranchPublished(_)
            | Self::RunBranchPushed(_)
            | Self::WorkClaimed(_)
            | Self::WorkReleased(_)
            | Self::WorkLanded(_)
            | Self::ObservationRecorded(_)
            | Self::RunOrchestration(_)
            | Self::SandboxReaped(_)
            | Self::SessionCapability(_)
            | Self::AutomationFired(_) => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunCreatedRecord {
    pub spec:         RunSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title:        Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id:    Option<RunId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retried_from: Option<RunId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_url:      Option<String>,
}

/// Which lifecycle transition a `run.lifecycle` record is.
///
/// The vocabulary lives in `fabro-types` (the shared crate the run
/// stream's consumers read it from); re-exported here for the record
/// enum and the store's existing importers.
pub use fabro_types::RunLifecycleKind;
/// The `run.lifecycle` platform record: a transition Fabro decided for
/// the run, with the status it leads to and why.
///
/// Re-exported from `fabro-types`, the vocabulary's home.
pub use fabro_types::RunLifecycleRecord;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunTitleRecord {
    pub title: String,
}

/// A granted work-item claim (ADR-0032): which item this run now owns.
/// The claim ledger in `fabro-work` is the authority; this record is the
/// run-stream audit entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkClaimedRecord {
    pub claim_id:   String,
    pub project_id: String,
    pub item_key:   String,
    pub lane:       String,
}

/// An ended work-item claim (released or landed); `reason` names why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkReleasedRecord {
    pub claim_id:   String,
    pub project_id: String,
    pub item_key:   String,
    pub reason:     String,
}

/// A LANDED work-item claim (work#1128): merge-complete, the close door
/// land path. The WorkReleased shape MINUS the reason string — the kind
/// itself carries the meaning; no free text rides the typed channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkLandedRecord {
    pub claim_id:   String,
    pub project_id: String,
    pub item_key:   String,
}

/// One observation entry a stage's agent recorded through the
/// `fabro_observation_record` tool (ADR-0038). The entry is append-only
/// and immutable; its identity is the store's `(run_id, seq)` pair.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservationRecordedRecord {
    /// Whether this entry is a painpoint (a friction worth acting on) or
    /// a note (worth keeping, no action demand).
    pub category:  fabro_types::ObservationCategory,
    /// The entry as the agent wrote it, trimmed and non-blank.
    pub text:      String,
    /// The Petri execution the recording stage ran under.
    pub execution: u64,
    /// The Petri firing the recording stage was.
    pub firing:    u64,
}

/// One run's observation record totals (ADR-0038): `total` is every
/// `observation.recorded` record the run's stages recorded; `painpoint`,
/// `note` and `deferred` are the shares of it per category.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ObservationCategoryTotals {
    pub total:     u64,
    pub painpoint: u64,
    pub note:      u64,
    pub deferred:  u64,
}

/// One verdict on one orchestration field (ADR-0039): which field the
/// verdict names, the verdict itself, and the run that wrote it (the
/// adjudicator or merger workflow run; absent for a server-side or
/// operator write). Identity is the record's `(run_id, seq)`;
/// `seq` order decides which verdict is current — the projection folds
/// the latest per field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunOrchestrationRecord {
    /// Which field this verdict applies to: `merge` (the adjudicator's)
    /// or `closable` (the merger's).
    pub field:   OrchestrationField,
    /// The verdict. No `pending` variant: pending is the absence of a
    /// record for the field.
    pub verdict: OrchestrationVerdict,
    /// The gear run that wrote the verdict, when a workflow run did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by_run:  Option<RunId>,
}

/// Why the retention arm reaped a sandbox: the terminal-age floor or the
/// disk brake (work#1299; `strum` per the repo's enum rule).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, strum::Display, strum::EnumString,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum SandboxReapReason {
    /// Past `terminal_sandbox_age_hours` after the run went terminal.
    TerminalAge,
    /// The disk brake widened the reap window below the age floor.
    DiskBrake,
}

/// The retention arm reaped this run's sandbox (work#1299 disk clock):
/// containers, volumes, and the sandbox's host workspace are gone through
/// Petri's lease ledger; every run record stays. `provider_id` keeps the
/// deleted resource addressable for post-mortems.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxReapedRecord {
    /// The provider the sandbox lived on.
    pub provider:    SandboxProviderKind,
    /// The provider's own id of the reaped resource.
    pub provider_id: String,
    /// Why the arm took it: the age floor or the disk brake.
    pub reason:      SandboxReapReason,
}

/// An Ask Fabro session's tool capability changed (ADR-0046). Identity is
/// the record's `(run_id, seq)`; the session the flip belongs to is named
/// by `session_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCapabilityRecord {
    /// The Ask Fabro session whose capability changed.
    pub session_id: SessionId,
    /// The posture the session moved to.
    pub capability: AskFabroCapability,
    /// Who flipped the session, as the principal's login.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor:      Option<String>,
}

/// The publish settle check's two read paths disagreed (denkhaus/work#2313):
/// the per-run index seek and the table scan count different runs as
/// holding a `run.branch_published` record. On a healthy database the
/// counts are equal by construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettleIndexDivergence {
    /// Runs the index seek claims carry a `run.branch_published` record —
    /// the count the settle check effectively reads.
    pub seek_matched: i64,
    /// Runs the table scan proves carry one — the count the rows
    /// themselves support.
    pub scan_matched: i64,
}

/// One [`PlatformRecordStore::heal_settle_index`] pass: what the detector
/// found, whether a REINDEX ran, and what the seek path answers after the
/// (optional) repair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettleIndexHealReport {
    /// The divergence the heal read before repairing, if any.
    pub found:     Option<SettleIndexDivergence>,
    /// Whether a REINDEX ran (it only runs on a detected divergence).
    pub reindexed: bool,
    /// The divergence after the (optional) repair: `None` is the healthy
    /// answer; `Some` after a REINDEX means the fault runs deeper than the
    /// secondary index and needs the operator's `PRAGMA quick_check`.
    pub remains:   Option<SettleIndexDivergence>,
}

/// One automation fire that created this run (denkhaus/work#2224): the
/// run-stream audit of the fire, so fire attribution survives log
/// rotation. The record's run is the run the fire created; the payload
/// mirrors the fire log record's field contract (denkhaus/work#1948) —
/// the caller, the fire source, the automation, the trigger and the
/// due slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutomationFiredRecord {
    /// The automation that fired, as its id string.
    pub automation_id:  String,
    /// The trigger that fired: the api trigger on the manual path, the
    /// schedule trigger otherwise.
    pub trigger_id:     String,
    /// The fire path, in the log's fixed `fire_source` vocabulary
    /// (`api`, `scheduled`, `catch_up`, `line_recovery`).
    pub fire_source:    String,
    /// The slot a scheduled fire was due at; `None` on the api path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due_at:         Option<DateTime<Utc>>,
    /// Who the fire answers to: the principal's kind (`user`, `worker`,
    /// ...), as the log's `caller_kind` field spells it.
    pub caller_kind:    String,
    /// Who the fire answers to, as the principal's display form (the
    /// login, the worker's run id, ...) — the log's `caller_subject`.
    pub caller_subject: String,
}

/// How long one observation entry may be — enforced at the append
/// boundary (the raw record endpoint) so the tool-side cap (fabro-tool)
/// cannot be bypassed by a worker posting a record directly. Entries
/// are one durable thought, not transcripts; the refusal names the
/// limit and the actual length so one trim is enough (#1075
/// ergonomics, applied to the platform surface).
pub const MAX_OBSERVATION_TEXT_CHARS: usize = 2000;

/// One observation record's state, MATERIALIZED beside the record
/// (work#1385): the write doors (record append, link, unlink, decision)
/// re-derive and store it, and the global feed's filter matches this
/// column in SQL. The vocabulary matches the wire's `state` enum; the
/// derivation rules live with the write doors (the server layer holds
/// both stores the derivation reads). The tracker-side-change corner is
/// by design: an item closing in the tracker outside the write doors
/// keeps its materialized state until a write touches the record. One
/// state never materializes through the derivation:
/// [`ObservationState::Archived`] is the READ-TIME archive rule
/// (work#1372) — the feed's filter derives it from the `runs` archive
/// overlay, so the materialized column of an archived run's records
/// keeps its pre-archive state.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Display, EnumString, VariantNames,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum ObservationState {
    /// The birth state of a category=note record (work#2000): a note
    /// cannot be triaged — the triager sweep reads painpoints only — so
    /// the observation carries no handling state: nothing owed, nothing
    /// decided. It never re-serves into the untriaged worklist.
    None,
    /// No linked item and no decision.
    Untriaged,
    /// Linked, no live item state contradicts it.
    Filed,
    /// Linked, an item carries a live claim.
    InProgress,
    /// Linked, every item closed.
    Closed,
    /// A `no_filing` decision and no link — the triager judged no item
    /// was warranted. A later filing overrides it.
    Reviewed,
    /// A `filing_blocked` decision and no link (work#1585) — the
    /// triager's filing write FAILED (rate limited, 4xx) and the record
    /// parked for the decision's bounded TTL. Past the TTL the
    /// derivation (the server layer owns the clock) re-derives
    /// `untriaged`, so the record re-serves; the materialized column
    /// keeps the parked state until a write touches the record.
    FilingBlocked,
    /// The recording run is archived (work#1372, Option B): the operator
    /// archive IS a review decision, so every record of an archived run
    /// derives this TERMINAL state — at READ time, never as a
    /// migration: the materialized column keeps the record's pre-archive
    /// state, and the feed's filter overrides it through the `runs`
    /// archive overlay instead of the side table. No write door ever
    /// materializes it; a filing made before the archive stays visible
    /// beside the state.
    Archived,
}

impl ObservationState {
    /// The birth state of an observation record (work#2000), per
    /// category: a note cannot be triaged — the sweep reads painpoints
    /// only — so it is born `none` and never re-serves into the
    /// untriaged worklist; painpoints and deferred entries owe a triage
    /// decision and are born `untriaged`. The ONE birth rule — the
    /// record append's initial materialization and the derivation's
    /// linkless-without-decision default both read it, so they cannot
    /// disagree.
    #[must_use]
    pub fn birth_state(category: fabro_types::ObservationCategory) -> Self {
        match category {
            fabro_types::ObservationCategory::Note => Self::None,
            fabro_types::ObservationCategory::Painpoint
            | fabro_types::ObservationCategory::Deferred => Self::Untriaged,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunParentRecord {
    /// The parent after the change; absent when the link was removed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id:          Option<RunId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_parent_id: Option<RunId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunSupersededRecord {
    pub new_run_id:                RunId,
    pub target_checkpoint_ordinal: usize,
    pub target_node_id:            String,
    pub target_visit:              usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunNoticeRecord {
    pub level:   RunNoticeLevel,
    pub code:    String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InterviewAnsweredRecord {
    /// The question's id, as Petri's `parsed.question` names it.
    pub question:  String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<Principal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel:   Option<String>,
    /// The question's text, for a reader that shows the answer beside it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text:      Option<String>,
    /// The answer as the person gave it, rendered as text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer:    Option<String>,
}

/// One operator question a run's agent asked through the
/// `fabro_ask_operator` door (denkhaus/work#1974, #2054). The id is the
/// one surface every reader keys on — the projection's pending
/// interviews, the answer door, and the worker's control-interviewer
/// wait.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperatorQuestionAskedRecord {
    /// The question's id (`operator~<uuid>`), stable across the surface.
    pub question_id:     String,
    /// The question for the operator, as the agent formulated it.
    pub question:        String,
    /// The choices the agent offered; empty for a freeform question.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options:         Vec<fabro_types::InterviewOption>,
    /// The fork's background the operator needs to decide.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context:         Option<String>,
    /// The wait bound the door retires the question after, in seconds.
    pub timeout_seconds: u64,
}

/// An operator question that expired unanswered: the door's retirement
/// record, folded like an answer for the question's removal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperatorQuestionExpiredRecord {
    /// The retired question's id.
    pub question_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunBranchRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_sha:   Option<String>,
    /// The Petri workspace the branch was created in: where the run's diff
    /// is measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace:  Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitIdentityRecord {
    #[serde(flatten)]
    pub identity: GitIdentity,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointRecord {
    pub execution:      u64,
    pub firing:         u64,
    /// The attempt whose files the commit holds; absent on a record written
    /// before the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt:        Option<u32>,
    /// The Petri workspace id the commit was made in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace:      Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_commit_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_summary:   Option<DiffSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch_blob:     Option<BlobHash>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation:      Option<OperationKey>,
}

/// One file collected from a stage's workspace after its attempt finished.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactCollectedRecord {
    pub execution: u64,
    pub firing:    u64,
    /// The attempt whose workspace the file was read from, 1-based.
    pub attempt:   u32,
    /// The file's path relative to the workspace root.
    pub path:      String,
    /// The blob that holds the file's bytes.
    pub blob:      BlobHash,
    pub bytes:     u64,
    /// The SHA-256 of the bytes as lowercase hex: with `path`, the identity
    /// a later capture of the same unchanged file is matched by.
    pub digest:    String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<OperationKey>,
}

/// The run's diff: its run branch's head against its base commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunDiffRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_sha:     Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha:     Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_summary: Option<DiffSummary>,
    /// The patch as a text blob; absent when the diff is empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch_blob:   Option<BlobHash>,
}

/// How the platform's publish of a run's branch ended (fabro-ac40): the
/// final commit pushed to the origin, or the reason it was not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum RunBranchPublishOutcome {
    /// The final commit is on the origin under the run branch.
    Published,
    /// Publishing does not apply to this run: push disabled, nothing to
    /// push, or no repository to push to. Terminal.
    Skipped {
        /// Machine-readable skip code (`run_branch_push_disabled`, ...).
        reason: String,
    },
    /// Publishing was attempted and failed terminally after its bounded
    /// retries; the error is the last attempt's.
    Failed { error: String },
}

/// The platform's publish of one run's branch (fabro-ac40): written once
/// per run when it reaches terminal success, after the push from the
/// run's snapshot repository to the origin succeeded, was skipped, or
/// failed terminally.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunBranchPublishedRecord {
    /// The run branch the publish targets (`fabro/run/<id>`).
    pub run_branch: String,
    /// The final commit the publish pushes.
    pub head_sha:   String,
    pub outcome:    RunBranchPublishOutcome,
}

/// One push through the merger resolve door (ADR-0047): the server
/// landed a resolution commit on the run's OWN branch, with the run's
/// server-side credentials — the run-stream audit of the push, the
/// capability-class record for the door (ADR-0019's second instance).
/// Identity is the record's `(run_id, seq)` on the TARGET run's stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunBranchPushedRecord {
    /// The branch the door pushed — always the run's own
    /// `fabro/run/<id>`; the door refuses every other ref.
    pub run_branch: String,
    /// The resolution commit the door landed as the branch head.
    pub head_sha:   String,
    /// The gear run that drove the door (the merger run; the worker
    /// principal's own run).
    pub by_run:     RunId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestCreatedRecord {
    pub number:    u64,
    pub owner:     String,
    pub repo:      String,
    pub html_url:  String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha:  Option<String>,
    #[serde(default)]
    pub draft:     bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<OperationKey>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestRequestedRecord {
    pub creation_id: PullRequestCreationId,
    pub model:       String,
    #[serde(default)]
    pub force:       bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestFailedRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creation_id: Option<PullRequestCreationId>,
    pub error:       String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestLinkedRecord {
    pub owner:  String,
    pub repo:   String,
    pub number: u64,
}

/// What a `pull_request.merged` writer saw. The merge commit's SHA when
/// the writer observed it (denkhaus/work#1933): the files-fallback door
/// resolves a deleted branch through the merge commit's second parent.
/// Every field optional and defaulted, so records stored before the
/// payload existed (`{"kind":"pull_request.merged"}`) still deserialize.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestMergedRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_commit_sha: Option<String>,
}

impl PullRequestLinkedRecord {
    #[must_use]
    pub fn link(&self) -> PullRequestLink {
        PullRequestLink {
            owner:            self.owner.clone(),
            repo:             self.repo.clone(),
            number:           self.number,
            state:            None,
            merge_commit_sha: None,
        }
    }

    #[must_use]
    pub fn from_link(link: &PullRequestLink) -> Self {
        Self {
            owner:  link.owner.clone(),
            repo:   link.repo.clone(),
            number: link.number,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationSentRecord {
    pub route:      String,
    pub event:      String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel:    Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread:     Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question:   Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation:  Option<OperationKey>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunPairedRecord {
    pub pair_id: PairId,
    pub target:  PairTarget,
}

/// A platform record as the store holds it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredPlatformRecord {
    pub seq:         u64,
    /// Milliseconds since the Unix epoch when the record was stored.
    pub recorded_at: u64,
    pub record:      PlatformRecord,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position:    Option<StagePosition>,
}

/// The `platform_records` table.
#[derive(Clone)]
pub struct PlatformRecordStore {
    pool: SqlitePool,
}

impl std::fmt::Debug for PlatformRecordStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlatformRecordStore")
            .finish_non_exhaustive()
    }
}

const SELECT_AFTER_SQL: &str = "SELECT seq, recorded_at, record_json, execution, firing FROM \
                                platform_records WHERE run_id = ? AND seq > ? ORDER BY seq";
const SELECT_KIND_SQL: &str = "SELECT seq, recorded_at, record_json, execution, firing FROM \
                               platform_records WHERE run_id = ? AND kind = ? ORDER BY seq";

impl PlatformRecordStore {
    #[must_use]
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// Store a record at the run's next seq, in a transaction of its own.
    pub async fn append(
        &self,
        run_id: &RunId,
        record: &PlatformRecord,
        position: Option<StagePosition>,
    ) -> Result<StoredPlatformRecord> {
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let stored =
            Self::append_on_connection(&mut transaction, run_id, now_ms(), record, position)
                .await?;
        transaction.commit().await?;
        Ok(stored)
    }

    /// Store a record at the run's next seq on a connection the caller
    /// holds a transaction on.
    pub async fn append_on_connection(
        connection: &mut SqliteConnection,
        run_id: &RunId,
        recorded_at: u64,
        record: &PlatformRecord,
        position: Option<StagePosition>,
    ) -> Result<StoredPlatformRecord> {
        let head: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(seq), 0) FROM platform_records WHERE run_id = ?",
        )
        .bind(run_id.to_string())
        .fetch_one(&mut *connection)
        .await?;
        let seq = u64::try_from(head).unwrap_or(0).saturating_add(1);
        let record_json = serde_json::to_string(record)?;
        sqlx::query(
            "INSERT INTO platform_records (run_id, seq, recorded_at, kind, record_json, \
             execution, firing) VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(run_id.to_string())
        .bind(column(seq))
        .bind(column(recorded_at))
        .bind(record.kind().to_string())
        .bind(record_json)
        .bind(position.map(|position| column(position.execution)))
        .bind(position.map(|position| column(position.firing)))
        .execute(&mut *connection)
        .await?;
        // The record append is the first write door of the observation
        // triage read model (work#1385): the initial derivation rides the
        // same transaction so a state-filtered feed can never miss a
        // stored record. The birth state is PER CATEGORY (work#2000): a
        // note cannot be triaged — the sweep reads painpoints only — so
        // it is born `none` and never re-serves into the untriaged
        // worklist; painpoints and deferred entries owe a triage decision
        // and are born `untriaged` (the one birth rule lives on
        // [`ObservationState::birth_state`]). A fresh `(run_id, seq)`
        // identity cannot carry a link or decision yet — both key on the
        // identity and their doors refuse absent records. `DO NOTHING`
        // keeps a row a door materialized for a pre-linked sequence (a
        // user link written before the record existed) — it is more
        // truthful than the default.
        if let PlatformRecord::ObservationRecorded(observation) = record {
            let initial = ObservationState::birth_state(observation.category);
            sqlx::query(
                "INSERT INTO observation_triage_state (run_id, seq, state, \
                 derived_at_ms) VALUES (?, ?, ?, ?) \
                 ON CONFLICT (run_id, seq) DO NOTHING",
            )
            .bind(run_id.to_string())
            .bind(column(seq))
            .bind(initial.to_string())
            .bind(column(recorded_at))
            .execute(&mut *connection)
            .await?;
        }
        // The record append is also the write door of the latest-verdict
        // read model (work#1621): the (run_id, field) row rides the same
        // transaction, so `latest_verdicts_by_run` answers from an
        // indexed SELECT instead of folding and JSON-decoding every
        // verdict record ever written. The append assigns the run's next
        // seq, so each door write is the latest by construction — a
        // parked → enabled transition simply overwrites. The journal
        // fold survives only as the migration's one-time backfill.
        if let PlatformRecord::RunOrchestration(record) = record {
            sqlx::query(
                "INSERT INTO run_orchestration_verdicts \
                 (run_id, field, verdict, seq, written_at_ms) \
                 VALUES (?, ?, ?, ?, ?) \
                 ON CONFLICT (run_id, field) DO UPDATE SET \
                 verdict = excluded.verdict, \
                 seq = excluded.seq, \
                 written_at_ms = excluded.written_at_ms",
            )
            .bind(run_id.to_string())
            .bind(record.field.to_string())
            .bind(record.verdict.to_string())
            .bind(column(seq))
            .bind(column(recorded_at))
            .execute(&mut *connection)
            .await?;
        }
        Ok(StoredPlatformRecord {
            seq,
            recorded_at,
            record: record.clone(),
            position,
        })
    }

    /// Every record of the run, in seq order.
    pub async fn read(&self, run_id: &RunId) -> Result<Vec<StoredPlatformRecord>> {
        self.read_after(run_id, 0).await
    }

    /// The run's records past `seq`, in seq order.
    pub async fn read_after(&self, run_id: &RunId, seq: u64) -> Result<Vec<StoredPlatformRecord>> {
        let rows = sqlx::query(SELECT_AFTER_SQL)
            .bind(run_id.to_string())
            .bind(column(seq))
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(decode_row).collect()
    }

    /// One page of one record kind ACROSS runs (the global feed's read:
    /// newest or oldest first), narrowed by an optional exact run id, a
    /// case-insensitive text containment over the stored record body,
    /// and — for records whose payload names a category — the exact
    /// serde fragment of one category (`"category":"painpoint"`). The
    /// category filter rides `record_json` the same way the text filter
    /// does; a serde rename of the field would silently widen the
    /// match, so the fragment is pinned by test. `offset` pages after
    /// the sort; the caller derives per-row state and filters beyond
    /// SQL's reach with its own over-fetch strategy. Returns the page
    /// (run id beside each record) and the total count under the SAME
    /// SQL filters (kind, run, text, category) — the pager's exact
    /// total (denkhaus/work#1296).
    ///
    /// `triage` matches the MATERIALIZED triage state
    /// ([`ObservationState`], work#1385): the write doors keep the
    /// side table current, so the filter — page and total alike — rides
    /// an indexed `EXISTS` probe instead of a read-time derivation. The
    /// caller re-resolves the returned page's live states and drops rows
    /// whose live derivation drifted from the filter. The archive
    /// overlay (work#1372) rides the same filter through the `runs`
    /// table: the `archived` state selects archived runs' records, and
    /// every other state excludes them.
    ///
    /// The bench-origin rule (denkhaus/work#1538) rides the SAME `runs`
    /// join, unconditionally: a run labeled `bench=<id>` (the origin
    /// signal the workbench sets at create) contributes NO records to
    /// the feed — page and total alike, whatever the filters — so the
    /// triager sweep never sees a bench run's observations and a bench
    /// pass files no work items into the production tracker. The
    /// per-run read doors ([`PlatformRecordStore::read`]) keep serving
    /// those records: the observations stay, only the global feed (and
    /// the filings it drives) suppresses them.
    pub async fn read_kind_global(
        &self,
        kind: PlatformRecordKind,
        newest_first: bool,
        limit: usize,
        offset: usize,
        run_id: Option<&RunId>,
        text_contains: Option<&str>,
        category: Option<&str>,
        triage: Option<ObservationState>,
    ) -> Result<(Vec<(RunId, StoredPlatformRecord)>, u64)> {
        use sqlx::QueryBuilder;

        // The WHERE body the page fetch and the COUNT share: one
        // definition, so the total can never drift from the page's
        // filters (the drift class denkhaus/work#1296 closes).
        fn push_global_feed_filters(
            query: &mut QueryBuilder<Sqlite>,
            kind_tag: &str,
            run_id: Option<&RunId>,
            text_contains: Option<&str>,
            category: Option<&str>,
            triage: Option<ObservationState>,
        ) {
            query.push(" WHERE kind = ").push_bind(kind_tag);
            // The bench-origin rule (work#1538): records of a run labeled
            // `bench=<id>` never match the feed — page and COUNT share
            // this arm like every other filter, so the exclusion is SQL
            // semantics, not a page-time drop. A run row without the
            // label (or without a runs row at all) reads as NOT
            // bench-originated and keeps the feed's full behavior.
            query.push(format!(
                " AND NOT EXISTS (SELECT 1 FROM runs r \
                 WHERE r.id = platform_records.run_id \
                 AND json_extract(r.summary_json, '$.labels.{BENCH_ORIGIN_LABEL_KEY}') \
                 IS NOT NULL)"
            ));
            if let Some(id) = run_id {
                query.push(" AND run_id = ").push_bind(id.to_string());
            }
            if let Some(needle) = text_contains {
                query
                    .push(" AND instr(lower(record_json), lower(")
                    .push_bind(needle.to_owned())
                    .push(")) > 0");
            }
            if let Some(category) = category {
                query
                    .push(" AND instr(record_json, ")
                    .push_bind(format!("\"category\":\"{category}\""))
                    .push(") > 0");
            }
            if let Some(triage) = triage {
                // The read-time archive overlay (work#1372, Option B):
                // the operator archive IS a review decision, so records
                // of a run with `archived_at_ms` set derive the terminal
                // `archived` state at read time — a derivation, never a
                // migration. The filter mirrors that rule in SQL
                // through the `runs` archive overlay (same pool as the
                // records): the archived state's membership IS the
                // overlay, and every OTHER state excludes archived
                // runs' rows — page and total alike, so the triager
                // sweep (the untriaged filter) and its convergence
                // metric never see a dead run's records. The
                // materialized column of an archived run's records
                // keeps its pre-archive state; the overlay outranks it.
                match triage {
                    ObservationState::Archived => {
                        query.push(
                            " AND EXISTS (SELECT 1 FROM runs r \
                             WHERE r.id = platform_records.run_id \
                             AND r.archived_at_ms IS NOT NULL)",
                        );
                    }
                    live => {
                        // The untriaged filter's membership is WIDENED to the
                        // parked rows (work#1585): a `filing_blocked` decision
                        // materializes `filing_blocked` for the park's whole
                        // TTL — nothing rewrites the column until a write door
                        // touches the record — so an exact match would never
                        // offer an expired park to the page again. The widened
                        // membership rides the SQL; the TTL judgment stays in
                        // the derivation: the page's live overlay drops young
                        // parks (they derive filing_blocked) and keeps
                        // past-TTL rows (they derive untriaged again). The
                        // queried `filing_blocked` state itself stays an exact
                        // match — the park page shows young parks only.
                        let matches: &[ObservationState] = match &live {
                            ObservationState::Untriaged => {
                                &[ObservationState::Untriaged, ObservationState::FilingBlocked]
                            }
                            other => std::slice::from_ref(other),
                        };
                        query.push(
                            " AND EXISTS (SELECT 1 FROM observation_triage_state t \
                               WHERE t.run_id = platform_records.run_id \
                               AND t.seq = platform_records.seq AND t.state IN (",
                        );
                        for (index, state) in matches.iter().enumerate() {
                            if index > 0 {
                                query.push(", ");
                            }
                            query.push_bind(state.to_string());
                        }
                        query.push(
                            ")) AND NOT EXISTS (SELECT 1 FROM runs r \
                             WHERE r.id = platform_records.run_id \
                             AND r.archived_at_ms IS NOT NULL)",
                        );
                    }
                }
            }
        }

        let kind_tag: &str = kind.into();
        let order = if newest_first { "DESC" } else { "ASC" };

        let mut query = QueryBuilder::<Sqlite>::new(
            "SELECT run_id, seq, recorded_at, record_json, execution, firing FROM platform_records",
        );
        push_global_feed_filters(
            &mut query,
            kind_tag,
            run_id,
            text_contains,
            category,
            triage,
        );
        query
            .push(" ORDER BY recorded_at ")
            .push(order)
            .push(", run_id ")
            .push(order)
            .push(", seq ")
            .push(order)
            .push(" LIMIT ")
            .push_bind(i64::try_from(limit).unwrap_or(i64::MAX))
            .push(" OFFSET ")
            .push_bind(i64::try_from(offset).unwrap_or(i64::MAX));
        let rows = query.build().fetch_all(&self.pool).await?;

        let mut count = QueryBuilder::<Sqlite>::new("SELECT COUNT(*) FROM platform_records");
        push_global_feed_filters(
            &mut count,
            kind_tag,
            run_id,
            text_contains,
            category,
            triage,
        );
        let total: i64 = count.build_query_scalar().fetch_one(&self.pool).await?;

        let mut records = Vec::with_capacity(rows.len());
        for row in &rows {
            let raw_run_id: String = row.try_get("run_id")?;
            let stored = decode_row(row)?;
            let run =
                RunId::from_str(&raw_run_id).map_err(|_| crate::Error::InvalidStoredRunId {
                    value: raw_run_id.clone(),
                })?;
            records.push((run, stored));
        }
        Ok((records, total.unsigned_abs()))
    }

    /// The run's records of one kind, in seq order.
    pub async fn read_kind(
        &self,
        run_id: &RunId,
        kind: PlatformRecordKind,
    ) -> Result<Vec<StoredPlatformRecord>> {
        let rows = sqlx::query(SELECT_KIND_SQL)
            .bind(run_id.to_string())
            .bind(kind.to_string())
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(decode_row).collect()
    }

    /// Whether the publish settle check's index seek disagrees with the
    /// record table itself (denkhaus/work#2313). The settle check asks
    /// "does this run carry a `run.branch_published` record?" through the
    /// `platform_records_by_kind` secondary index; every other read
    /// surface (the projector fold, the feed, the observations) reaches
    /// the same rows through the primary key or a scan. A storage fault
    /// that tears the secondary index therefore leaves every other door
    /// truthful while the seek path phantom-settles runs — the scan ran,
    /// the lane reported healthy, and no candidate was ever offered.
    /// `None` is the healthy answer: the seek-shaped count and the
    /// scan-shaped count agree. `Some` carries both counts.
    pub async fn settle_index_divergence(&self) -> Result<Option<SettleIndexDivergence>> {
        // Seek-shaped: the exact formulation the settle check reads
        // through, one equality on `run_id` plus one on `kind` — the
        // shape the secondary index answers.
        let seek_matched: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM runs WHERE EXISTS ( \
               SELECT 1 FROM platform_records AS published \
               WHERE published.run_id = runs.id \
                 AND published.kind = 'run.branch_published')",
        )
        .fetch_one(&self.pool)
        .await?;
        // Scan-shaped: the predicate answered from the table itself, so
        // a torn index cannot lie here.
        let scan_matched: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM runs WHERE runs.id IN ( \
               SELECT run_id FROM platform_records \
               WHERE kind = 'run.branch_published')",
        )
        .fetch_one(&self.pool)
        .await?;
        Ok(
            (seek_matched != scan_matched).then_some(SettleIndexDivergence {
                seek_matched,
                scan_matched,
            }),
        )
    }

    /// Rebuild every index on the platform records table (the secondary
    /// `platform_records_by_kind` beside the primary-key autoindex): the
    /// repair arm of [`Self::settle_index_divergence`]. A REINDEX
    /// re-derives the B-trees from the table rows, so a torn index heals
    /// without moving a single record. Boot-time: the publish supervisor
    /// spawns only after this ran, so the lane's first scan reads
    /// truthful settles.
    pub async fn reindex_settle_index(&self) -> Result<()> {
        sqlx::query("REINDEX platform_records")
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Detect a diverged settle index and repair it in one step: read the
    /// divergence, and when the seek path disagrees with the table, REINDEX
    /// and re-read. The report carries both readings so the caller logs the
    /// fault with its numbers.
    pub async fn heal_settle_index(&self) -> Result<SettleIndexHealReport> {
        let found = self.settle_index_divergence().await?;
        let mut reindexed = false;
        let mut remains = found;
        if found.is_some() {
            self.reindex_settle_index().await?;
            reindexed = true;
            remains = self.settle_index_divergence().await?;
        }
        Ok(SettleIndexHealReport {
            found,
            reindexed,
            remains,
        })
    }

    /// Several runs' records of one kind in one read, ordered by run then
    /// seq (ADR-0057): the deletion indicator's page gatherer reads the
    /// page's observation records and publish records in two of these,
    /// never one query per row. `run_id` rides the answer so the caller
    /// can group per run.
    pub async fn read_kind_for_runs(
        &self,
        run_ids: &[RunId],
        kind: PlatformRecordKind,
    ) -> Result<Vec<(RunId, StoredPlatformRecord)>> {
        if run_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut query = sqlx::QueryBuilder::<Sqlite>::new(
            "SELECT run_id, seq, recorded_at, record_json, execution, firing \
             FROM platform_records WHERE kind = ",
        );
        query.push_bind(kind.to_string()).push(" AND run_id IN (");
        let mut separated = query.separated(", ");
        for run_id in run_ids {
            separated.push_bind(run_id.to_string());
        }
        separated.push_unseparated(") ORDER BY run_id, seq");
        let rows = query.build().fetch_all(&self.pool).await?;
        let mut records = Vec::with_capacity(rows.len());
        for row in rows {
            let raw_run_id: String = row.try_get("run_id")?;
            let run = RunId::from_str(&raw_run_id)
                .map_err(|_| crate::Error::InvalidStoredRunId { value: raw_run_id })?;
            let stored = decode_row(&row)?;
            records.push((run, stored));
        }
        Ok(records)
    }

    /// Several runs' MATERIALIZED triage states in one read, per run
    /// ordered by `seq` (ADR-0057): the deletion indicator's page
    /// gatherer replaces one query per run with this. Runs without rows
    /// have no entry.
    pub async fn observation_triage_states_for_runs(
        &self,
        run_ids: &[RunId],
    ) -> Result<BTreeMap<RunId, Vec<(u64, ObservationState)>>> {
        let mut states = BTreeMap::new();
        if run_ids.is_empty() {
            return Ok(states);
        }
        let mut query = sqlx::QueryBuilder::<Sqlite>::new(
            "SELECT run_id, seq, state FROM observation_triage_state \
             WHERE run_id IN (",
        );
        let mut separated = query.separated(", ");
        for run_id in run_ids {
            separated.push_bind(run_id.to_string());
        }
        separated.push_unseparated(") ORDER BY run_id, seq");
        let rows = query.build().fetch_all(&self.pool).await?;
        for row in rows {
            let raw: String = row.try_get("run_id")?;
            let run_id = RunId::from_str(&raw)
                .map_err(|_| crate::Error::InvalidStoredRunId { value: raw })?;
            let seq_raw: i64 = row.try_get("seq")?;
            let seq = u64::try_from(seq_raw).map_err(|_| crate::Error::InvalidStoredRecord {
                record: "observation triage state",
                field:  "seq",
                value:  seq_raw.to_string(),
            })?;
            let state: String = row.try_get("state")?;
            let state = ObservationState::from_str(&state).map_err(|_| {
                crate::Error::InvalidStoredRecord {
                    record: "observation triage state",
                    field:  "state",
                    value:  state,
                }
            })?;
            states
                .entry(run_id)
                .or_insert_with(Vec::new)
                .push((seq, state));
        }
        Ok(states)
    }

    /// The observation totals of several runs in one read: per run the
    /// number of `observation.recorded` records and each category's
    /// share of it. The untriaged share is derived beside it from the
    /// work store's links (the links live in another store — the
    /// retention gate reads them the same way). A run without a record
    /// has no entry. The list reads call this once per page, never per
    /// row.
    pub async fn observation_totals(
        &self,
        run_ids: &[RunId],
    ) -> Result<BTreeMap<RunId, ObservationCategoryTotals>> {
        let mut totals = BTreeMap::new();
        if run_ids.is_empty() {
            return Ok(totals);
        }
        // The category lives in the record payload (`$.category`, the
        // serde fragment the feed's category filter matches); a CASE per
        // category keeps `total` the authoritative COUNT even when a
        // row's payload named neither.
        let painpoint = fabro_types::ObservationCategory::Painpoint.to_string();
        let note = fabro_types::ObservationCategory::Note.to_string();
        let deferred = fabro_types::ObservationCategory::Deferred.to_string();
        let mut query = sqlx::QueryBuilder::<Sqlite>::new(
            "SELECT run_id, COUNT(*) AS total, \
             SUM(CASE WHEN json_extract(record_json, '$.category') = ",
        );
        query.push_bind(painpoint.clone());
        query.push(
            " THEN 1 ELSE 0 END) AS painpoint, \
                    SUM(CASE WHEN json_extract(record_json, '$.category') = ",
        );
        query.push_bind(note.clone());
        query.push(
            " THEN 1 ELSE 0 END) AS note, \
                    SUM(CASE WHEN json_extract(record_json, '$.category') = ",
        );
        query.push_bind(deferred);
        query.push(
            " THEN 1 ELSE 0 END) AS deferred \
             FROM platform_records WHERE kind = ",
        );
        query.push_bind(PlatformRecordKind::ObservationRecorded.to_string());
        query.push(" AND run_id IN (");
        let mut separated = query.separated(", ");
        for run_id in run_ids {
            separated.push_bind(run_id.to_string());
        }
        separated.push_unseparated(") GROUP BY run_id");
        let rows = query.build().fetch_all(&self.pool).await?;
        for row in rows {
            let raw: String = row.try_get("run_id")?;
            let run_id = raw
                .parse::<RunId>()
                .map_err(|_| Error::InvalidStoredRecord {
                    record: "platform record",
                    field:  "run_id",
                    value:  raw,
                })?;
            let total = u64::try_from(row.try_get::<i64, _>("total")?).unwrap_or(u64::MAX);
            let painpoint = u64::try_from(row.try_get::<i64, _>("painpoint")?).unwrap_or(u64::MAX);
            let note = u64::try_from(row.try_get::<i64, _>("note")?).unwrap_or(u64::MAX);
            let deferred = u64::try_from(row.try_get::<i64, _>("deferred")?).unwrap_or(u64::MAX);
            totals.insert(run_id, ObservationCategoryTotals {
                total,
                painpoint,
                note,
                deferred,
            });
        }
        Ok(totals)
    }

    /// The observation records' category per `(run, seq)` pair in one
    /// read: the run list's decoration uses it to attribute a work-store
    /// link (which names no category of its own) to the linked record's
    /// category. A pair absent here is no observation record — a stale
    /// link.
    pub async fn observation_categories(
        &self,
        run_ids: &[RunId],
    ) -> Result<BTreeMap<(RunId, u64), fabro_types::ObservationCategory>> {
        let mut categories = BTreeMap::new();
        if run_ids.is_empty() {
            return Ok(categories);
        }
        let mut query = sqlx::QueryBuilder::<Sqlite>::new(
            "SELECT run_id, seq, json_extract(record_json, '$.category') AS category \
             FROM platform_records WHERE kind = ",
        );
        query.push_bind(PlatformRecordKind::ObservationRecorded.to_string());
        query.push(" AND run_id IN (");
        let mut separated = query.separated(", ");
        for run_id in run_ids {
            separated.push_bind(run_id.to_string());
        }
        separated.push_unseparated(")");
        let rows = query.build().fetch_all(&self.pool).await?;
        for row in rows {
            let raw: String = row.try_get("run_id")?;
            let run_id = raw
                .parse::<RunId>()
                .map_err(|_| Error::InvalidStoredRecord {
                    record: "platform record",
                    field:  "run_id",
                    value:  raw,
                })?;
            let seq = u64::try_from(row.try_get::<i64, _>("seq")?).unwrap_or(u64::MAX);
            let raw_category: String =
                row.try_get::<Option<String>, _>("category")?
                    .ok_or_else(|| Error::InvalidStoredRecord {
                        record: "platform record",
                        field:  "category",
                        value:  "NULL".to_string(),
                    })?;
            let category = raw_category
                .parse::<fabro_types::ObservationCategory>()
                .map_err(|_| Error::InvalidStoredRecord {
                    record: "platform record",
                    field:  "category",
                    value:  raw_category.clone(),
                })?;
            categories.insert((run_id, seq), category);
        }
        Ok(categories)
    }
    /// Materialize one observation record's derived triage state
    /// (work#1385): the write doors' keyed upsert after they re-derived
    /// the state. Upsert, latest write wins — a re-derivation replaces
    /// the earlier state, exactly like the decision row's upsert beside
    /// which it lives.
    pub async fn materialize_observation_triage(
        &self,
        run_id: &RunId,
        seq: u64,
        triage: ObservationState,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO observation_triage_state (run_id, seq, state, derived_at_ms) \
             VALUES (?, ?, ?, ?) ON CONFLICT (run_id, seq) DO UPDATE SET \
             state = excluded.state, derived_at_ms = excluded.derived_at_ms",
        )
        .bind(run_id.to_string())
        .bind(column(seq))
        .bind(triage.to_string())
        .bind(column(now_ms()))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Every materialized triage state of one run's records, ordered by
    /// `seq` (ADR-0057): the delete door's evaluator reads a run's
    /// records in one round-trip here. A record without a row (it
    /// predates the read model) is absent from the answer; the caller
    /// names the records it asked for.
    pub async fn observation_triage_states_for_run(
        &self,
        run_id: &RunId,
    ) -> Result<Vec<(u64, ObservationState)>> {
        let rows: Vec<(i64, String)> = sqlx::query_as(
            "SELECT seq, state FROM observation_triage_state \
             WHERE run_id = ? ORDER BY seq",
        )
        .bind(run_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|(seq, raw)| {
                let state =
                    ObservationState::from_str(&raw).map_err(|_| Error::InvalidStoredRecord {
                        record: "observation triage state",
                        field:  "state",
                        value:  raw,
                    })?;
                let seq = u64::try_from(seq).map_err(|_| Error::InvalidStoredRecord {
                    record: "observation triage state",
                    field:  "seq",
                    value:  seq.to_string(),
                })?;
                Ok((seq, state))
            })
            .collect()
    }

    /// Remove every materialized triage state of a run's records
    /// (ADR-0057): the chain state dies with the records it describes.
    pub async fn delete_observation_triage_states_for_run(&self, run_id: &RunId) -> Result<()> {
        sqlx::query("DELETE FROM observation_triage_state WHERE run_id = ?")
            .bind(run_id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Remove ONE observation record by its append-only `(run_id, seq)`
    /// identity (denkhaus/work#1550): the record row and its
    /// MATERIALIZED triage state row go together IN ONE TRANSACTION
    /// (denkhaus/work#2203 — a failure between two separate deletes
    /// could leave a state keyed to a removed record), so no read
    /// surface serves a state for a record that no longer exists. The
    /// answer says whether a record was there: `false` is the caller's
    /// 404. Work-store rows keyed to the identity (links, decisions) are
    /// left behind as inert rows — the same state a link written for a
    /// not-yet-appended seq sits in; they never re-materialize because
    /// the re-derive hook only runs from write doors on a live record.
    pub async fn remove_observation(&self, run_id: &RunId, seq: u64) -> Result<bool> {
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let removed = sqlx::query(
            "DELETE FROM platform_records \
             WHERE run_id = ? AND seq = ? AND kind = ?",
        )
        .bind(run_id.to_string())
        .bind(column(seq))
        .bind(PlatformRecordKind::ObservationRecorded.to_string())
        .execute(&mut *transaction)
        .await?
        .rows_affected()
            > 0;
        if removed {
            sqlx::query("DELETE FROM observation_triage_state WHERE run_id = ? AND seq = ?")
                .bind(run_id.to_string())
                .bind(column(seq))
                .execute(&mut *transaction)
                .await?;
        }
        transaction.commit().await?;
        Ok(removed)
    }

    /// One record's MATERIALIZED triage state, `None` before the record's
    /// first write door ran (a record that predates the read model and a
    /// backfill that has not covered it). The pins read this door to
    /// assert the write doors keep the column current.
    pub async fn observation_triage_state(
        &self,
        run_id: &RunId,
        seq: u64,
    ) -> Result<Option<ObservationState>> {
        let state: Option<String> = sqlx::query_scalar(
            "SELECT state FROM observation_triage_state \
                                WHERE run_id = ? AND seq = ?",
        )
        .bind(run_id.to_string())
        .bind(column(seq))
        .fetch_optional(&self.pool)
        .await?;
        state
            .map(|raw| {
                ObservationState::from_str(&raw).map_err(|_| Error::InvalidStoredRecord {
                    record: "observation triage state",
                    field:  "state",
                    value:  raw,
                })
            })
            .transpose()
    }

    /// One observation record's category, read straight off the stored
    /// payload (work#2000): the write-door re-derivation applies the
    /// birth rule, and the links and decisions it already reads do not
    /// carry the category. `None` when no observation record sits at the
    /// `(run_id, seq)` identity — the caller falls back to the
    /// conservative default.
    pub async fn observation_category(
        &self,
        run_id: &RunId,
        seq: u64,
    ) -> Result<Option<fabro_types::ObservationCategory>> {
        let raw: Option<String> = sqlx::query_scalar(
            "SELECT json_extract(record_json, '$.category') FROM platform_records \
             WHERE run_id = ? AND seq = ? AND kind = ?",
        )
        .bind(run_id.to_string())
        .bind(column(seq))
        .bind(PlatformRecordKind::ObservationRecorded.to_string())
        .fetch_optional(&self.pool)
        .await?;
        raw.map(|category| {
            category
                .parse::<fabro_types::ObservationCategory>()
                .map_err(|_| Error::InvalidStoredRecord {
                    record: "observation record",
                    field:  "category",
                    value:  category,
                })
        })
        .transpose()
    }

    /// The last seq stored for the run, or `None` when it has none.
    pub async fn head(&self, run_id: &RunId) -> Result<Option<u64>> {
        let head: Option<i64> =
            sqlx::query_scalar("SELECT MAX(seq) FROM platform_records WHERE run_id = ?")
                .bind(run_id.to_string())
                .fetch_one(&self.pool)
                .await?;
        Ok(head.and_then(|head| u64::try_from(head).ok()))
    }

    /// The LATEST verdict each run carries on one orchestration field
    /// (ADR-0039), ascending by run id — the substrate query the gears
    /// derive their queues from: a run carrying `Enabled` on `merge` is
    /// the merger's queue, a run ABSENT from the `merge` map is
    /// `pending` (the adjudicator's first-pass queue), and `Parked`
    /// marks an open operator escalation. Reads the materialized
    /// `run_orchestration_verdicts` side table the record append keeps
    /// current (work#1621): one indexed SELECT per field — never a fold
    /// over the verdict journal. The journal fold survives only as the
    /// migration's one-time backfill.
    pub async fn latest_verdicts_by_run(
        &self,
        field: OrchestrationField,
    ) -> Result<Vec<(RunId, OrchestrationVerdict)>> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT run_id, verdict FROM run_orchestration_verdicts \
             WHERE field = ? ORDER BY run_id",
        )
        .bind(field.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|(run_id, verdict)| {
                let verdict = verdict.parse::<OrchestrationVerdict>().map_err(|_| {
                    Error::InvalidStoredRecord {
                        record: "run orchestration verdict",
                        field:  "verdict",
                        value:  verdict,
                    }
                })?;
                Ok((
                    RunId::from_str(&run_id)
                        .map_err(|_| Error::InvalidStoredRunId { value: run_id })?,
                    verdict,
                ))
            })
            .collect()
    }

    /// The LATEST verdict ONE run carries on one orchestration field
    /// (work#1126): the single-run form of [`Self::latest_verdicts_by_run`]
    /// — the doors and the reconciler read one run's verdict as one
    /// indexed primary-key lookup (work#1621), not a scan over the
    /// verdict journal. `None` means the field is pending on that run
    /// (no verdict record exists).
    pub async fn latest_verdict_of_run(
        &self,
        field: OrchestrationField,
        run_id: &RunId,
    ) -> Result<Option<OrchestrationVerdict>> {
        let verdict: Option<String> = sqlx::query_scalar(
            "SELECT verdict FROM run_orchestration_verdicts \
             WHERE run_id = ? AND field = ?",
        )
        .bind(run_id.to_string())
        .bind(field.to_string())
        .fetch_optional(&self.pool)
        .await?;
        verdict
            .map(|verdict| {
                verdict
                    .parse::<OrchestrationVerdict>()
                    .map_err(|_| Error::InvalidStoredRecord {
                        record: "run orchestration verdict",
                        field:  "verdict",
                        value:  verdict,
                    })
            })
            .transpose()
    }

    /// The LATEST verdict RECORD one run carries on one orchestration
    /// field (denkhaus/work#1968): the verdict plus the run that wrote
    /// it (`by_run`), which the verdict-only folds drop. The close door
    /// reads it to check WHO vouched for a `verified` park — the
    /// provenance is the record's, never a note's. `None` means the
    /// field is pending on that run.
    pub async fn latest_verdict_record_of_run(
        &self,
        field: OrchestrationField,
        run_id: &RunId,
    ) -> Result<Option<RunOrchestrationRecord>> {
        Ok(self
            .read_kind(run_id, PlatformRecordKind::RunOrchestration)
            .await?
            .into_iter()
            .map(|stored| stored.record)
            .filter_map(|record| match record {
                PlatformRecord::RunOrchestration(record) if record.field == field => Some(record),
                _ => None,
            })
            .next_back())
    }
}

fn decode_row(row: &SqliteRow) -> Result<StoredPlatformRecord> {
    let seq: i64 = row.try_get("seq")?;
    let recorded_at: i64 = row.try_get("recorded_at")?;
    let record_json: String = row.try_get("record_json")?;
    let execution: Option<i64> = row.try_get("execution")?;
    let firing: Option<i64> = row.try_get("firing")?;
    let record: PlatformRecord = serde_json::from_str(&record_json)?;
    let position = match (execution, firing) {
        (Some(execution), Some(firing)) => Some(StagePosition {
            execution: u64::try_from(execution).unwrap_or(0),
            firing:    u64::try_from(firing).unwrap_or(0),
        }),
        _ => None,
    };
    Ok(StoredPlatformRecord {
        seq: u64::try_from(seq).map_err(|_| Error::InvalidStoredTimestamp {
            record: "platform record",
            field:  "seq",
            value:  seq,
        })?,
        recorded_at: u64::try_from(recorded_at).map_err(|_| Error::InvalidStoredTimestamp {
            record: "platform record",
            field:  "recorded_at",
            value:  recorded_at,
        })?,
        record,
        position,
    })
}

fn column(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// Milliseconds since the Unix epoch.
#[must_use]
pub fn now_ms() -> u64 {
    u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use fabro_types::{RunStatus, fixtures, test_support as types_support};
    use serde_json::json;

    use super::*;
    use crate::test_support;

    fn json(records: &[StoredPlatformRecord]) -> serde_json::Value {
        serde_json::to_value(records).expect("stored records serialize")
    }

    fn store() -> PlatformRecordStore {
        PlatformRecordStore::new(test_support::in_memory_pool_with(&[
            fabro_db::PETRI_PROJECTION_MIGRATION_SQL,
            // The runs row the archive overlay (work#1372) joins: the
            // triage filter's archive arms read `runs.archived_at_ms`.
            fabro_db::RUNS_MIGRATION_SQL,
            // The triage read model's write doors run against the record
            // append (work#1385); the side table and the tables its
            // migration's backfill joins install beside the records.
            fabro_db::WORK_QUEUE_MIGRATION_SQL,
            fabro_db::WORK_PROJECT_TARGET_MIGRATION_SQL,
            fabro_db::WORK_OBSERVATION_LINKS_MIGRATION_SQL,
            fabro_db::OBSERVATION_TRIAGE_DECISIONS_MIGRATION_SQL,
            fabro_db::OBSERVATION_TRIAGE_STATE_MIGRATION_SQL,
            fabro_db::OBSERVATION_TRIAGE_FILING_BLOCKED_MIGRATION_SQL,
            fabro_db::OBSERVATION_TRIAGE_NONE_MIGRATION_SQL,
            // The latest-verdict read model's write door runs against the
            // record append (work#1621); the side table installs beside
            // the records.
            fabro_db::RUN_ORCHESTRATION_VERDICTS_MIGRATION_SQL,
        ]))
    }

    fn sample(kind: PlatformRecordKind) -> PlatformRecord {
        match kind {
            PlatformRecordKind::RunCreated => PlatformRecord::RunCreated(RunCreatedRecord {
                spec:         types_support::test_run_spec(),
                title:        Some("A run".to_string()),
                parent_id:    None,
                retried_from: None,
                web_url:      None,
            }),
            PlatformRecordKind::RunLifecycle => PlatformRecord::RunLifecycle(
                RunLifecycleRecord::new(RunLifecycleKind::Running).with_status(RunStatus::Running),
            ),
            PlatformRecordKind::RunTitle => PlatformRecord::RunTitle(RunTitleRecord {
                title: "Renamed".to_string(),
            }),
            PlatformRecordKind::WorkClaimed => PlatformRecord::WorkClaimed(WorkClaimedRecord {
                claim_id:   "claim-1".to_string(),
                project_id: "fabro".to_string(),
                item_key:   "denkhaus/work#1".to_string(),
                lane:       "loop".to_string(),
            }),
            PlatformRecordKind::OperatorQuestionAsked => {
                PlatformRecord::OperatorQuestionAsked(OperatorQuestionAskedRecord {
                    question_id:     "operator~1".to_string(),
                    question:        "Which layout?".to_string(),
                    options:         Vec::new(),
                    context:         None,
                    timeout_seconds: 600,
                })
            }
            PlatformRecordKind::OperatorQuestionExpired => {
                PlatformRecord::OperatorQuestionExpired(OperatorQuestionExpiredRecord {
                    question_id: "operator~1".to_string(),
                })
            }
            PlatformRecordKind::WorkReleased => PlatformRecord::WorkReleased(WorkReleasedRecord {
                claim_id:   "claim-1".to_string(),
                project_id: "fabro".to_string(),
                item_key:   "denkhaus/work#1".to_string(),
                reason:     "run failed".to_string(),
            }),
            PlatformRecordKind::WorkLanded => PlatformRecord::WorkLanded(WorkLandedRecord {
                claim_id:   "claim-1".to_string(),
                project_id: "fabro".to_string(),
                item_key:   "denkhaus/work#1".to_string(),
            }),
            PlatformRecordKind::RunParent => PlatformRecord::RunParent(RunParentRecord {
                parent_id:          Some(fixtures::RUN_2),
                previous_parent_id: None,
            }),
            PlatformRecordKind::RunArchived => PlatformRecord::RunArchived,
            PlatformRecordKind::RunUnarchived => PlatformRecord::RunUnarchived,
            PlatformRecordKind::RunOrchestration => {
                PlatformRecord::RunOrchestration(RunOrchestrationRecord {
                    field:   OrchestrationField::Merge,
                    verdict: OrchestrationVerdict::Enabled,
                    by_run:  Some(fixtures::RUN_2),
                })
            }
            PlatformRecordKind::SandboxReaped => {
                PlatformRecord::SandboxReaped(SandboxReapedRecord {
                    provider:    SandboxProviderKind::DOCKER,
                    provider_id: "petri-env-fixture".to_string(),
                    reason:      SandboxReapReason::TerminalAge,
                })
            }
            PlatformRecordKind::SessionCapability => {
                PlatformRecord::SessionCapability(SessionCapabilityRecord {
                    session_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV"
                        .parse()
                        .expect("a parseable session id"),
                    capability: fabro_types::AskFabroCapability::FullAccess,
                    actor:      Some("octocat".to_string()),
                })
            }
            PlatformRecordKind::AutomationFired => {
                PlatformRecord::AutomationFired(AutomationFiredRecord {
                    automation_id:  "develop".to_string(),
                    trigger_id:     "schedule".to_string(),
                    fire_source:    "scheduled".to_string(),
                    due_at:         Some(DateTime::<Utc>::UNIX_EPOCH),
                    caller_kind:    "system".to_string(),
                    caller_subject: "engine".to_string(),
                })
            }
            PlatformRecordKind::ObservationRecorded => {
                PlatformRecord::ObservationRecorded(ObservationRecordedRecord {
                    category:  fabro_types::ObservationCategory::Painpoint,
                    text:      "the gate refused every push".to_string(),
                    execution: 0,
                    firing:    3,
                })
            }
            PlatformRecordKind::RunSuperseded => {
                PlatformRecord::RunSuperseded(RunSupersededRecord {
                    new_run_id:                fixtures::RUN_2,
                    target_checkpoint_ordinal: 1,
                    target_node_id:            "plan".to_string(),
                    target_visit:              1,
                })
            }
            PlatformRecordKind::RunNotice => PlatformRecord::RunNotice(RunNoticeRecord {
                level:   RunNoticeLevel::Warn,
                code:    "sandbox.slow".to_string(),
                message: "the sandbox took a while".to_string(),
            }),
            PlatformRecordKind::InterviewAnswered => {
                PlatformRecord::InterviewAnswered(InterviewAnsweredRecord {
                    question:  "q-1".to_string(),
                    principal: None,
                    channel:   Some("web".to_string()),
                    text:      None,
                    answer:    None,
                })
            }
            PlatformRecordKind::RunBranch => PlatformRecord::RunBranch(RunBranchRecord {
                run_branch: Some("fabro/run-1".to_string()),
                base_sha:   Some("abc".to_string()),
                workspace:  Some("invocation-0-scope-0".to_string()),
            }),
            PlatformRecordKind::GitIdentity => PlatformRecord::GitIdentity(GitIdentityRecord {
                identity: GitIdentity {
                    name:   "Fabro".to_string(),
                    email:  "fabro@example.com".to_string(),
                    source: fabro_types::GitIdentitySource::Default,
                },
            }),
            PlatformRecordKind::Checkpoint => PlatformRecord::Checkpoint(CheckpointRecord {
                execution:      0,
                firing:         3,
                attempt:        Some(1),
                workspace:      Some("invocation-0-scope-0".to_string()),
                git_commit_sha: Some("def".to_string()),
                diff_summary:   Some(DiffSummary {
                    files_changed: 1,
                    additions:     2,
                    deletions:     0,
                }),
                patch_blob:     None,
                operation:      Some(OperationKey {
                    execution: 0,
                    decision:  DecisionRef::Route {
                        firing:  3,
                        attempt: 1,
                    },
                    effect:    "commit".to_string(),
                }),
            }),
            PlatformRecordKind::ArtifactCollected => {
                PlatformRecord::ArtifactCollected(ArtifactCollectedRecord {
                    execution: 0,
                    firing:    3,
                    attempt:   1,
                    path:      "assets/report.txt".to_string(),
                    blob:      BlobHash::new(b"report"),
                    bytes:     6,
                    digest:    BlobHash::new(b"report").to_string(),
                    operation: Some(OperationKey {
                        execution: 0,
                        decision:  DecisionRef::AttemptStart {
                            firing:  3,
                            attempt: 1,
                        },
                        effect:    "artifact".to_string(),
                    }),
                })
            }
            PlatformRecordKind::RunDiff => PlatformRecord::RunDiff(RunDiffRecord {
                base_sha:     Some("abc".to_string()),
                head_sha:     Some("def".to_string()),
                diff_summary: Some(DiffSummary {
                    files_changed: 1,
                    additions:     2,
                    deletions:     0,
                }),
                patch_blob:   Some(BlobHash::new(b"patch")),
            }),
            PlatformRecordKind::PullRequestCreated => {
                PlatformRecord::PullRequestCreated(PullRequestCreatedRecord {
                    number:    7,
                    owner:     "acme".to_string(),
                    repo:      "widgets".to_string(),
                    html_url:  "https://github.com/acme/widgets/pull/7".to_string(),
                    head_sha:  None,
                    draft:     false,
                    operation: None,
                })
            }
            PlatformRecordKind::PullRequestRequested => {
                PlatformRecord::PullRequestRequested(PullRequestRequestedRecord {
                    creation_id: PullRequestCreationId::new(),
                    model:       "gpt-5.4".to_string(),
                    force:       false,
                })
            }
            PlatformRecordKind::PullRequestFailed => {
                PlatformRecord::PullRequestFailed(PullRequestFailedRecord {
                    creation_id: None,
                    error:       "no remote".to_string(),
                })
            }
            PlatformRecordKind::PullRequestLinked => {
                PlatformRecord::PullRequestLinked(PullRequestLinkedRecord {
                    owner:  "fabro-sh".to_string(),
                    repo:   "fabro".to_string(),
                    number: 7,
                })
            }
            PlatformRecordKind::PullRequestUnlinked => {
                PlatformRecord::PullRequestUnlinked(PullRequestLinkedRecord {
                    owner:  "fabro-sh".to_string(),
                    repo:   "fabro".to_string(),
                    number: 7,
                })
            }
            PlatformRecordKind::PullRequestMerged => {
                PlatformRecord::PullRequestMerged(PullRequestMergedRecord::default())
            }
            PlatformRecordKind::PullRequestClosed => PlatformRecord::PullRequestClosed,
            PlatformRecordKind::NotificationSent => {
                PlatformRecord::NotificationSent(NotificationSentRecord {
                    route:      "slack".to_string(),
                    event:      "run.completed".to_string(),
                    channel:    Some("#runs".to_string()),
                    thread:     None,
                    message_id: None,
                    question:   None,
                    operation:  None,
                })
            }
            PlatformRecordKind::RunPaired => PlatformRecord::RunPaired(RunPairedRecord {
                pair_id: PairId::new(),
                target:  PairTarget {
                    stage_id:   fabro_types::StageId::new("plan", 1),
                    node_label: "Plan".to_string(),
                },
            }),
            PlatformRecordKind::RunBranchPublished => {
                PlatformRecord::RunBranchPublished(RunBranchPublishedRecord {
                    run_branch: "fabro/run/01TEST".to_string(),
                    head_sha:   "abc123".to_string(),
                    outcome:    RunBranchPublishOutcome::Published,
                })
            }
            PlatformRecordKind::RunBranchPushed => {
                PlatformRecord::RunBranchPushed(RunBranchPushedRecord {
                    run_branch: "fabro/run/01TEST".to_string(),
                    head_sha:   "abc123".to_string(),
                    by_run:     fixtures::RUN_2,
                })
            }
        }
    }

    #[test]
    fn every_kind_tags_its_record_the_same_way_it_spells_itself() {
        for kind in PlatformRecordKind::VARIANTS {
            let record = sample(*kind);
            assert_eq!(record.kind(), *kind);
            let value = serde_json::to_value(&record).expect("the record serializes");
            assert_eq!(value["kind"], kind.to_string(), "{kind}");
            assert_eq!(
                serde_json::to_value(kind).expect("the kind serializes"),
                json!(kind.to_string())
            );
            let decoded: PlatformRecord =
                serde_json::from_value(value.clone()).expect("the record round-trips");
            assert_eq!(
                serde_json::to_value(&decoded).expect("the decoded record serializes"),
                value
            );
            assert_eq!(
                kind.to_string().parse::<PlatformRecordKind>().ok(),
                Some(*kind)
            );
        }
    }

    #[tokio::test]
    async fn records_get_seqs_per_run_and_read_back_in_order() {
        let store = store();
        let run = fixtures::RUN_1;
        let other = fixtures::RUN_2;
        let first = store
            .append(&run, &sample(PlatformRecordKind::RunCreated), None)
            .await
            .expect("the first record stores");
        let second = store
            .append(
                &run,
                &sample(PlatformRecordKind::Checkpoint),
                Some(StagePosition {
                    execution: 0,
                    firing:    3,
                }),
            )
            .await
            .expect("the second record stores");
        let elsewhere = store
            .append(&other, &sample(PlatformRecordKind::RunArchived), None)
            .await
            .expect("another run's record stores");
        assert_eq!((first.seq, second.seq, elsewhere.seq), (1, 2, 1));

        let stored = store.read(&run).await.expect("the run reads");
        assert_eq!(json(&stored), json(&[first, second.clone()]));
        assert_eq!(
            json(&store.read_after(&run, 1).await.expect("the tail reads")),
            json(std::slice::from_ref(&second))
        );
        assert_eq!(
            json(
                &store
                    .read_kind(&run, PlatformRecordKind::Checkpoint)
                    .await
                    .expect("the kind reads")
            ),
            json(&[second])
        );
        assert_eq!(store.head(&run).await.expect("the head reads"), Some(2));
        assert_eq!(
            store
                .head(&fixtures::RUN_3)
                .await
                .expect("an empty head reads"),
            None
        );
    }

    /// The global feed's exact total (denkhaus/work#1296): the COUNT
    /// beside the page fetch honors every SQL filter — kind, run, text
    /// AND the category serde fragment — so the pager's total never
    /// disagrees with the page it sits under. The fragment assertion
    /// doubles as the serde-drift guard: a rename of the record's
    /// category field fails here before the SQL filter silently widens.
    #[tokio::test]
    async fn read_kind_global_counts_and_filters_the_exact_total() {
        let store = store();
        let run = fixtures::RUN_1;
        let other = fixtures::RUN_2;
        let painpoint = PlatformRecord::ObservationRecorded(ObservationRecordedRecord {
            category:  fabro_types::ObservationCategory::Painpoint,
            text:      "the pager grew while paging".to_string(),
            execution: 0,
            firing:    1,
        });
        let note = PlatformRecord::ObservationRecorded(ObservationRecordedRecord {
            category:  fabro_types::ObservationCategory::Note,
            text:      "nothing durable to record".to_string(),
            execution: 0,
            firing:    1,
        });
        let encoded = serde_json::to_string(&note).expect("the record serializes");
        assert!(
            encoded.contains("\"category\":\"note\""),
            "the serde fragment the category filter greps: {encoded}"
        );
        store
            .append(&run, &painpoint, None)
            .await
            .expect("the painpoint stores");
        store
            .append(&run, &note, None)
            .await
            .expect("the note stores");
        store
            .append(&other, &painpoint.clone(), None)
            .await
            .expect("the other run's painpoint stores");
        store
            .append(&other, &sample(PlatformRecordKind::RunArchived), None)
            .await
            .expect("a non-observation record stores");

        let (entries, total) = store
            .read_kind_global(
                PlatformRecordKind::ObservationRecorded,
                false,
                10,
                0,
                None,
                None,
                None,
                None,
            )
            .await
            .expect("the unfiltered feed reads");
        assert_eq!((entries.len(), total), (3, 3));

        let (entries, total) = store
            .read_kind_global(
                PlatformRecordKind::ObservationRecorded,
                false,
                10,
                0,
                None,
                None,
                Some("note"),
                None,
            )
            .await
            .expect("the category-filtered feed reads");
        assert_eq!((entries.len(), total), (1, 1));

        let (entries, total) = store
            .read_kind_global(
                PlatformRecordKind::ObservationRecorded,
                false,
                10,
                0,
                None,
                Some("pager grew"),
                None,
                None,
            )
            .await
            .expect("the text-filtered feed reads");
        // Both painpoints share the text (the clone on the other run), so
        // the text filter matches two — page and total agree.
        assert_eq!((entries.len(), total), (2, 2));

        let (entries, total) = store
            .read_kind_global(
                PlatformRecordKind::ObservationRecorded,
                false,
                10,
                0,
                Some(&run),
                None,
                None,
                None,
            )
            .await
            .expect("the run-narrowed feed reads");
        assert_eq!((entries.len(), total), (2, 2));
    }

    /// The observation totals read per category (the runs table's
    /// painpoints, notes and deferred columns, denkhaus/work#1765 and
    /// work#1775): the aggregate stays the authoritative COUNT, each
    /// category's share rides the record payload, and the per-pair
    /// category read attributes a link to the linked record's category.
    #[tokio::test]
    async fn observation_totals_and_categories_count_per_category() {
        let store = store();
        let run = fixtures::RUN_1;
        let other = fixtures::RUN_2;
        let painpoint = PlatformRecord::ObservationRecorded(ObservationRecordedRecord {
            category:  fabro_types::ObservationCategory::Painpoint,
            text:      "a friction".to_string(),
            execution: 0,
            firing:    1,
        });
        let note = PlatformRecord::ObservationRecorded(ObservationRecordedRecord {
            category:  fabro_types::ObservationCategory::Note,
            text:      "a note".to_string(),
            execution: 0,
            firing:    1,
        });
        let deferred = PlatformRecord::ObservationRecorded(ObservationRecordedRecord {
            category:  fabro_types::ObservationCategory::Deferred,
            text:      "a postponed follow-up".to_string(),
            execution: 0,
            firing:    1,
        });
        store
            .append(&run, &painpoint, None)
            .await
            .expect("the first painpoint stores");
        store
            .append(&run, &note, None)
            .await
            .expect("the note stores");
        store
            .append(&run, &painpoint.clone(), None)
            .await
            .expect("the second painpoint stores");
        store
            .append(&run, &deferred, None)
            .await
            .expect("the deferred stores");
        store
            .append(&other, &note, None)
            .await
            .expect("the other run's note stores");
        store
            .append(&run, &sample(PlatformRecordKind::RunArchived), None)
            .await
            .expect("a non-observation record stores");

        let totals = store
            .observation_totals(&[run, other])
            .await
            .expect("the totals read");
        assert_eq!(
            totals.get(&run).copied(),
            Some(ObservationCategoryTotals {
                total:     4,
                painpoint: 2,
                note:      1,
                deferred:  1,
            }),
            "two painpoints, a note and a deferred; the non-observation record never counts"
        );
        assert_eq!(
            totals.get(&other).copied(),
            Some(ObservationCategoryTotals {
                total:     1,
                painpoint: 0,
                note:      1,
                deferred:  0,
            }),
            "the other run counts its own note only"
        );

        let categories = store
            .observation_categories(&[run])
            .await
            .expect("the category read");
        assert_eq!(
            categories.get(&(run, 1)).copied(),
            Some(fabro_types::ObservationCategory::Painpoint),
        );
        assert_eq!(
            categories.get(&(run, 2)).copied(),
            Some(fabro_types::ObservationCategory::Note),
        );
        assert_eq!(
            categories.get(&(run, 3)).copied(),
            Some(fabro_types::ObservationCategory::Painpoint),
        );
        assert_eq!(
            categories.get(&(run, 4)).copied(),
            Some(fabro_types::ObservationCategory::Deferred),
        );
        assert_eq!(
            categories.len(),
            4,
            "the non-observation record names no pair"
        );

        assert!(
            store
                .observation_totals(&[])
                .await
                .expect("the empty totals read")
                .is_empty(),
        );
        assert!(
            store
                .observation_categories(&[])
                .await
                .expect("the empty category read")
                .is_empty(),
        );
    }

    /// The observation state is per category at birth (work#2000): a note
    /// cannot be triaged — it is born `none` and never re-serves into the
    /// untriaged worklist; painpoints and deferred entries owe a triage
    /// decision and stay born `untriaged`.
    #[tokio::test]
    async fn observation_state_derives_per_category_at_birth() {
        let store = store();
        let run = fixtures::RUN_1;
        let observation = |category: fabro_types::ObservationCategory| {
            PlatformRecord::ObservationRecorded(ObservationRecordedRecord {
                category,
                text: "the stage's entry".to_string(),
                execution: 0,
                firing: 1,
            })
        };
        let cases = [
            (
                fabro_types::ObservationCategory::Painpoint,
                ObservationState::Untriaged,
            ),
            (
                fabro_types::ObservationCategory::Note,
                ObservationState::None,
            ),
            (
                fabro_types::ObservationCategory::Deferred,
                ObservationState::Untriaged,
            ),
        ];
        for (category, expected) in &cases {
            let stored = store
                .append(&run, &observation(*category), None)
                .await
                .expect("the observation stores");
            let state = store
                .observation_triage_state(&run, stored.seq)
                .await
                .expect("the state reads")
                .expect("the append materializes the birth state");
            assert_eq!(
                state, *expected,
                "a {category:?} observation births the wrong state"
            );
        }
    }

    /// The removal door (denkhaus/work#1550): removing one observation
    /// record deletes the record row and its MATERIALIZED triage state
    /// together — no read surface serves a state for a record that no
    /// longer exists — answers `false` for an absent identity, and
    /// leaves the run's other records untouched.
    #[tokio::test]
    async fn remove_observation_drops_the_record_and_its_materialized_state() {
        let store = store();
        let run = fixtures::RUN_1;
        let observation = |text: &str| {
            PlatformRecord::ObservationRecorded(ObservationRecordedRecord {
                category:  fabro_types::ObservationCategory::Painpoint,
                text:      text.to_string(),
                execution: 0,
                firing:    1,
            })
        };
        let noise = store
            .append(&run, &observation("noise to clear"), None)
            .await
            .expect("the noise observation stores");
        let signal = store
            .append(&run, &observation("signal to keep"), None)
            .await
            .expect("the signal observation stores");

        assert!(
            store
                .remove_observation(&run, noise.seq)
                .await
                .expect("the removal runs"),
            "a present record reports removed"
        );
        assert_eq!(
            store
                .observation_triage_state(&run, noise.seq)
                .await
                .expect("the removed record's state reads"),
            None,
            "the materialized state dies with the record"
        );
        assert_eq!(
            store
                .observation_triage_state(&run, signal.seq)
                .await
                .expect("the kept record's state reads"),
            Some(ObservationState::Untriaged),
            "the run's other records keep their rows and states"
        );
        assert!(
            !store
                .remove_observation(&run, noise.seq)
                .await
                .expect("the second removal runs"),
            "an absent identity answers false, never an error"
        );
    }

    /// The materialized triage read model (work#1385): the record append
    /// materializes `untriaged` in its own transaction; a write door's
    /// upsert replaces it; the triage filter matches the column and its
    /// COUNT — page and total share one WHERE, so the exact-total
    /// semantics (denkhaus/work#1296) survive as SQL semantics.
    #[tokio::test]
    async fn the_triage_filter_matches_the_materialized_state() {
        use ObservationState as State;

        let store = store();
        let run = fixtures::RUN_1;
        let observation = PlatformRecord::ObservationRecorded(ObservationRecordedRecord {
            category:  fabro_types::ObservationCategory::Painpoint,
            text:      "materialized painpoint".to_string(),
            execution: 0,
            firing:    1,
        });
        let stored = store
            .append(&run, &observation, None)
            .await
            .expect("the observation stores");

        // The append's initial derivation: untriaged, in the append's
        // own transaction — no write door can interleave.
        assert_eq!(
            store
                .observation_triage_state(&run, stored.seq)
                .await
                .expect("the materialized state reads"),
            Some(State::Untriaged),
            "the append materializes the initial derivation"
        );

        // A triage-filtered read with NO materialized state (a foreign
        // run's record predating the read model) matches nothing.
        let (entries, total) = store
            .read_kind_global(
                PlatformRecordKind::ObservationRecorded,
                false,
                10,
                0,
                None,
                None,
                None,
                Some(State::Filed),
            )
            .await
            .expect("the triage-filtered feed reads");
        assert_eq!((entries.len(), total), (0, 0));

        // The write door's upsert: the derivation lands, page and count
        // move together.
        store
            .materialize_observation_triage(&run, stored.seq, State::Filed)
            .await
            .expect("the state materializes");
        let (entries, total) = store
            .read_kind_global(
                PlatformRecordKind::ObservationRecorded,
                false,
                10,
                0,
                None,
                None,
                None,
                Some(State::Filed),
            )
            .await
            .expect("the triage-filtered feed reads");
        assert_eq!((entries.len(), total), (1, 1));
        assert_eq!(entries[0].1.seq, stored.seq);

        // A page of one under three matches: the total stays exact. The
        // extra records ride their own appends (each appends its initial
        // `untriaged` row) and then their write-door upserts.
        let second = store
            .append(&run, &observation, None)
            .await
            .expect("the second observation stores");
        let third = store
            .append(&run, &observation, None)
            .await
            .expect("the third observation stores");
        store
            .materialize_observation_triage(&run, second.seq, State::Filed)
            .await
            .expect("the second record's state materializes");
        store
            .materialize_observation_triage(&run, third.seq, State::Filed)
            .await
            .expect("the third record's state materializes");
        let (entries, total) = store
            .read_kind_global(
                PlatformRecordKind::ObservationRecorded,
                false,
                1,
                0,
                None,
                None,
                None,
                Some(State::Filed),
            )
            .await
            .expect("the paged triage feed reads");
        assert_eq!(entries.len(), 1);
        assert_eq!(total, 3, "the total is the exact materialized membership");

        // The upsert is latest-wins: re-deriving replaces the state.
        store
            .materialize_observation_triage(&run, stored.seq, State::Untriaged)
            .await
            .expect("the re-derivation lands");
        assert_eq!(
            store
                .observation_triage_state(&run, stored.seq)
                .await
                .expect("the re-materialized state reads"),
            Some(State::Untriaged)
        );
    }

    /// The untriaged filter's widened membership (work#1585): the SQL
    /// matches a materialized `filing_blocked` column beside `untriaged`
    /// — the materialized park outlives the TTL (nothing rewrites it
    /// until a write door touches the record), so an exact-match filter
    /// would never offer an expired park to the page again and the
    /// painpoint would strand forever. The widening rides the SQL; the
    /// TTL judgment itself stays in the derivation — the store carries
    /// no clock. `filing_blocked` as the QUERIED state stays an exact
    /// match: the park page shows young parks only.
    #[tokio::test]
    async fn the_untriaged_filter_matches_parked_rows_too() {
        use ObservationState as State;

        let store = store();
        let run = fixtures::RUN_1;
        let observation = PlatformRecord::ObservationRecorded(ObservationRecordedRecord {
            category:  fabro_types::ObservationCategory::Painpoint,
            text:      "parked and plain painpoints".to_string(),
            execution: 0,
            firing:    1,
        });
        let plain = store
            .append(&run, &observation, None)
            .await
            .expect("the plain record stores");
        let parked = store
            .append(&run, &observation, None)
            .await
            .expect("the parked record stores");
        store
            .materialize_observation_triage(&run, parked.seq, State::FilingBlocked)
            .await
            .expect("the parked state materializes — the migration's CHECK accepts it");

        // The untriaged query matches BOTH materialized states: the
        // plain record and the parked one (the widened membership).
        let (entries, total) = store
            .read_kind_global(
                PlatformRecordKind::ObservationRecorded,
                false,
                10,
                0,
                None,
                None,
                None,
                Some(State::Untriaged),
            )
            .await
            .expect("the untriaged feed reads");
        assert_eq!(
            total, 2,
            "the untriaged filter matches untriaged AND parked rows — the widened membership \
             is what lets an expired park re-enter the page"
        );
        let matched: Vec<u64> = entries.iter().map(|(_run, stored)| stored.seq).collect();
        assert!(
            matched.contains(&plain.seq) && matched.contains(&parked.seq),
            "the page carries the plain record beside the parked one: {matched:?}"
        );

        // The parked state queried directly stays an exact match: only
        // the parked row.
        let (entries, total) = store
            .read_kind_global(
                PlatformRecordKind::ObservationRecorded,
                false,
                10,
                0,
                None,
                None,
                None,
                Some(State::FilingBlocked),
            )
            .await
            .expect("the filing_blocked feed reads");
        assert_eq!((entries.len(), total), (1, 1));
        assert_eq!(entries[0].1.seq, parked.seq);

        // Other states are untouched: nothing derives filed here.
        let (_, total) = store
            .read_kind_global(
                PlatformRecordKind::ObservationRecorded,
                false,
                10,
                0,
                None,
                None,
                None,
                Some(State::Filed),
            )
            .await
            .expect("the filed feed reads");
        assert_eq!(total, 0, "the widening never leaks into other states");
    }

    /// Seed one `runs` row and return whether it is archived: the
    /// archive overlay's fixture (work#1372). The row carries the
    /// minimum the join reads — the id and `archived_at_ms`.
    async fn seed_runs_row(store: &PlatformRecordStore, run: &RunId, archived: bool) {
        seed_runs_row_with_summary(store, run, "{}").await;
        if archived {
            sqlx::query("UPDATE runs SET archived_at_ms = 2 WHERE id = ?")
                .bind(run.to_string())
                .execute(&store.pool)
                .await
                .expect("the runs row archives");
        }
    }

    /// Seed one `runs` row with the given `summary_json`: the
    /// bench-origin rule's fixture (work#1538) — the rule reads the
    /// run's labels out of the summary the same way the row decoder
    /// does.
    async fn seed_runs_row_with_summary(store: &PlatformRecordStore, run: &RunId, summary: &str) {
        sqlx::query(
            "INSERT INTO runs (id, source_last_seq, created_at_ms, last_event_at_ms, status, \
             title, summary_json) VALUES (?, 1, 1, 1, 'succeeded', 't', ?)",
        )
        .bind(run.to_string())
        .bind(summary)
        .execute(&store.pool)
        .await
        .expect("the runs row seeds");
    }

    /// The read-time archive overlay (work#1372, Option B): the operator
    /// archive IS a review decision, so the triage filter's membership
    /// rides the `runs` archive overlay INSTEAD of the materialized
    /// column — page and total alike. The archived state selects an
    /// archived run's records whatever the column says; every other
    /// state — the triager sweep's untriaged filter included — excludes
    /// them, so a dead run's untriaged records never re-enter the
    /// sweep's worklist or its convergence count. The materialized
    /// column keeps its pre-archive state (a derivation, never a
    /// migration): the unfiltered read still serves the row.
    #[tokio::test]
    async fn the_triage_filter_derives_archived_runs_terminal_at_read_time() {
        use ObservationState as State;

        let store = store();
        let live = fixtures::RUN_1;
        let dead = fixtures::RUN_2;
        let observation = PlatformRecord::ObservationRecorded(ObservationRecordedRecord {
            category:  fabro_types::ObservationCategory::Painpoint,
            text:      "one painpoint per run".to_string(),
            execution: 0,
            firing:    1,
        });
        let live_record = store
            .append(&live, &observation, None)
            .await
            .expect("the live run's record stores");
        let dead_record = store
            .append(&dead, &observation, None)
            .await
            .expect("the archived run's record stores");
        seed_runs_row(&store, &live, false).await;
        seed_runs_row(&store, &dead, true).await;
        // The archived run's record carries a pre-archive FILING: the
        // materialized column reads `filed` — the filing stays visible,
        // and the overlay still outranks the column.
        store
            .materialize_observation_triage(&dead, dead_record.seq, State::Filed)
            .await
            .expect("the pre-archive filing materializes");

        // The untriaged filter — the triager sweep's worklist — sees the
        // live run's record alone; the archived run's untriaged rows
        // never enter it, and the total agrees (the convergence metric
        // counts no zombie).
        let (entries, total) = store
            .read_kind_global(
                PlatformRecordKind::ObservationRecorded,
                false,
                10,
                0,
                None,
                None,
                None,
                Some(State::Untriaged),
            )
            .await
            .expect("the untriaged feed reads");
        assert_eq!((entries.len(), total), (1, 1));
        assert_eq!(entries[0].0, live);
        assert_eq!(entries[0].1.seq, live_record.seq);

        // The archived state selects the archived run's records — page
        // and total — whatever the materialized column says.
        let (entries, total) = store
            .read_kind_global(
                PlatformRecordKind::ObservationRecorded,
                false,
                10,
                0,
                None,
                None,
                None,
                Some(State::Archived),
            )
            .await
            .expect("the archived feed reads");
        assert_eq!((entries.len(), total), (1, 1));
        assert_eq!(entries[0].0, dead);
        assert_eq!(entries[0].1.seq, dead_record.seq);

        // The filed filter — the pre-archive filing's own state —
        // excludes the archived run's row: the archive outranks the
        // column for every non-archived state.
        let (entries, total) = store
            .read_kind_global(
                PlatformRecordKind::ObservationRecorded,
                false,
                10,
                0,
                None,
                None,
                None,
                Some(State::Filed),
            )
            .await
            .expect("the filed feed reads");
        assert_eq!(
            (entries.len(), total),
            (0, 0),
            "the overlay rules every non-archived state, the materialized filing included"
        );

        // The unfiltered read keeps serving the archived run's record:
        // the read-time derivation colors it; the row itself stays.
        let (entries, total) = store
            .read_kind_global(
                PlatformRecordKind::ObservationRecorded,
                false,
                10,
                0,
                None,
                None,
                None,
                None,
            )
            .await
            .expect("the unfiltered feed reads");
        assert_eq!((entries.len(), total), (2, 2));
    }

    /// The bench-origin rule (denkhaus/work#1538): a run labeled
    /// `bench=<id>` contributes NO records to the global feed — page
    /// and total alike, under every filter combination, the untriaged
    /// worklist (the triager sweep's read) and the run-narrowed feed
    /// included — while the per-run read keeps serving those records
    /// (the observations stay; only the feed and the filings it drives
    /// suppress). A run without the label, or one whose summary carries
    /// other labels, keeps the feed's full behavior: production is
    /// unchanged.
    #[tokio::test]
    async fn the_global_feed_excludes_bench_origin_runs() {
        use ObservationState as State;

        let store = store();
        let production = fixtures::RUN_1;
        let bench = fixtures::RUN_2;
        let labeled_other = fixtures::RUN_3;
        let observation = PlatformRecord::ObservationRecorded(ObservationRecordedRecord {
            category:  fabro_types::ObservationCategory::Painpoint,
            text:      "probe drive painpoint".to_string(),
            execution: 0,
            firing:    1,
        });
        let production_record = store
            .append(&production, &observation, None)
            .await
            .expect("the production run's record stores");
        let bench_record = store
            .append(&bench, &observation, None)
            .await
            .expect("the bench run's record stores");
        store
            .append(&labeled_other, &observation, None)
            .await
            .expect("the other-labeled run's record stores");
        seed_runs_row(&store, &production, false).await;
        seed_runs_row_with_summary(&store, &bench, r#"{"labels":{"bench":"b-17"}}"#).await;
        seed_runs_row_with_summary(&store, &labeled_other, r#"{"labels":{"group":"keep"}}"#).await;

        // The unfiltered feed serves the two non-bench records alone —
        // page and total agree.
        let (entries, total) = store
            .read_kind_global(
                PlatformRecordKind::ObservationRecorded,
                false,
                10,
                0,
                None,
                None,
                None,
                None,
            )
            .await
            .expect("the unfiltered feed reads");
        assert_eq!((entries.len(), total), (2, 2));
        assert!(
            entries.iter().all(|(run, _)| *run != bench),
            "the bench run's records never reach the page"
        );

        // The untriaged filter — the triager sweep's worklist — sees the
        // bench run's untriaged painpoint nowhere: total 2, not 3.
        let (entries, total) = store
            .read_kind_global(
                PlatformRecordKind::ObservationRecorded,
                false,
                10,
                0,
                None,
                None,
                None,
                Some(State::Untriaged),
            )
            .await
            .expect("the untriaged feed reads");
        assert_eq!((entries.len(), total), (2, 2));
        assert!(
            entries.iter().all(|(run, _)| *run != bench),
            "the worklist carries no bench-originated row"
        );

        // Even the run-narrowed feed over the bench run answers empty:
        // the exclusion is unconditional, not a default filter.
        let (entries, total) = store
            .read_kind_global(
                PlatformRecordKind::ObservationRecorded,
                false,
                10,
                0,
                Some(&bench),
                None,
                None,
                None,
            )
            .await
            .expect("the run-narrowed feed reads");
        assert_eq!(
            (entries.len(), total),
            (0, 0),
            "the bench run's own narrowed feed reads empty"
        );

        // The per-run read keeps serving: the observations stay (the
        // probe doors read them this way), only the feed suppresses.
        let stored = store
            .read(&bench)
            .await
            .expect("the bench run's records read");
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].seq, bench_record.seq);
        assert_eq!(
            stored[0].seq, production_record.seq,
            "sanity: both appends share seq 1 — per-run counters"
        );
    }

    /// The migration's backfill (work#1385): records that predate the
    /// read model derive ONCE from the best-effort inputs the migration
    /// can see — link presence (`filed`, the conservative default: the
    /// live item state is unknowable inside a SQL migration and the
    /// feed's live overlay owns the correction) and a `no_filing`
    /// decision (`reviewed`). Everything else lands `untriaged`.
    #[tokio::test]
    async fn the_triage_state_migration_backfills_existing_records() {
        // The upgrade order: everything EXCEPT the triage-state
        // migration installs first, the old-shape data seeds, then the
        // migration file's SQL runs.
        let pool = test_support::in_memory_pool_with(&[
            fabro_db::PETRI_PROJECTION_MIGRATION_SQL,
            fabro_db::WORK_QUEUE_MIGRATION_SQL,
            fabro_db::WORK_PROJECT_TARGET_MIGRATION_SQL,
            fabro_db::WORK_OBSERVATION_LINKS_MIGRATION_SQL,
            fabro_db::OBSERVATION_TRIAGE_DECISIONS_MIGRATION_SQL,
        ]);
        let run = fixtures::RUN_1;
        let observation = PlatformRecord::ObservationRecorded(ObservationRecordedRecord {
            category:  fabro_types::ObservationCategory::Painpoint,
            text:      "backfilled painpoint".to_string(),
            execution: 0,
            firing:    1,
        });
        let record_json = serde_json::to_string(&observation).expect("the record serializes");
        // The OLD binary's append shape — plain rows, no side table (the
        // read model's append door does not exist yet at this point in
        // the upgrade).
        for seq in 1..=3 {
            sqlx::query(
                "INSERT INTO platform_records (run_id, seq, recorded_at, kind, record_json) \
                 VALUES (?, ?, ?, 'observation.recorded', ?)",
            )
            .bind(run.to_string())
            .bind(seq)
            .bind(1000 + seq)
            .bind(&record_json)
            .execute(&pool)
            .await
            .expect("the pre-migration observation stores");
        }
        // The link and decision rows the derivation reads. The link keys
        // a project (the FK), the decision keys the record alone.
        sqlx::query(
            "INSERT INTO work_projects (project_id, display_name, tracker_provider, \
             tracker_repo, project_label, created_at_ms, updated_at_ms) \
             VALUES ('fabro', 'Fabro', 'github', 'denkhaus/work', 'project:fabro', 0, 0)",
        )
        .execute(&pool)
        .await
        .expect("the project seeds");
        sqlx::query(
            "INSERT INTO work_observation_links (project_id, item_key, run_id, seq, \
             linked_at_ms) VALUES ('fabro', 'denkhaus/work#1', ?, 1, 0)",
        )
        .bind(run.to_string())
        .execute(&pool)
        .await
        .expect("the link seeds");
        sqlx::query(
            "INSERT INTO observation_triage_decisions (run_id, seq, decision, reason, \
             decided_at_ms) VALUES (?, 2, 'no_filing', 'one-off', 0)",
        )
        .bind(run.to_string())
        .execute(&pool)
        .await
        .expect("the decision seeds");

        sqlx::raw_sql(fabro_db::OBSERVATION_TRIAGE_STATE_MIGRATION_SQL)
            .execute(&pool)
            .await
            .expect("the migration runs");

        let state_of = |seq: u64| {
            let pool = pool.clone();
            async move {
                let state: Option<String> = sqlx::query_scalar(
                    "SELECT triage_state FROM observation_triage_state WHERE run_id = ? AND seq = ?",
                )
                .bind(run.to_string())
                .bind(i64::try_from(seq).expect("seq fits"))
                .fetch_one(&pool)
                .await
                .expect("the backfilled row reads");
                state
            }
        };
        assert_eq!(
            state_of(1).await.as_deref(),
            Some("filed"),
            "a linked record materializes the conservative filed default"
        );
        assert_eq!(
            state_of(2).await.as_deref(),
            Some("reviewed"),
            "a linkless no_filing decision materializes reviewed"
        );
        assert_eq!(
            state_of(3).await.as_deref(),
            Some("untriaged"),
            "a record with neither link nor decision materializes untriaged"
        );
    }

    /// The gear substrate query (ADR-0039): `latest_verdicts_by_run`
    /// keeps the LATEST verdict per run per FIELD — a parked → enabled
    /// transition overwrites, the two fields stay independent, and a
    /// run with no verdict on a field is absent (pending needs no
    /// row). Ascending by run id so a gear's queue is deterministic.
    #[tokio::test]
    async fn latest_verdicts_by_run_keeps_the_latest_per_field() {
        use OrchestrationVerdict as Verdict;

        let store = store();
        let run_a = RunId::new();
        let run_b = RunId::new();
        let mark = |field, verdict, by_run| {
            PlatformRecord::RunOrchestration(RunOrchestrationRecord {
                field,
                verdict,
                by_run,
            })
        };
        let merge = OrchestrationField::Merge;
        let closable = OrchestrationField::Closable;

        // run_a: the escalation resolves — parked then enabled on merge.
        store
            .append(&run_a, &mark(merge, Verdict::Parked, None), None)
            .await
            .expect("the parked verdict stores");
        store
            .append(&run_a, &mark(merge, Verdict::Enabled, Some(run_b)), None)
            .await
            .expect("the enabled verdict stores");
        // run_b: merge refused, closable enabled — independent fields.
        store
            .append(&run_b, &mark(merge, Verdict::Refused, None), None)
            .await
            .expect("the refused verdict stores");
        store
            .append(&run_b, &mark(closable, Verdict::Enabled, None), None)
            .await
            .expect("the closable verdict stores");

        let merge_verdicts = store
            .latest_verdicts_by_run(merge)
            .await
            .expect("the merge verdicts read");
        let want = if run_a < run_b {
            vec![(run_a, Verdict::Enabled), (run_b, Verdict::Refused)]
        } else {
            vec![(run_b, Verdict::Refused), (run_a, Verdict::Enabled)]
        };
        assert_eq!(
            merge_verdicts, want,
            "the LATEST merge verdict wins per run"
        );

        let closable_verdicts = store
            .latest_verdicts_by_run(closable)
            .await
            .expect("the closable verdicts read");
        assert_eq!(closable_verdicts, vec![(run_b, Verdict::Enabled)]);
    }

    /// The single-run form (work#1126) answers ONE run's verdict as an
    /// indexed lookup (work#1621): `None` while the field is pending,
    /// the latest verdict after the append door materializes it.
    #[tokio::test]
    async fn latest_verdict_of_run_answers_the_latest_or_none() {
        use OrchestrationVerdict as Verdict;

        let store = store();
        let run = RunId::new();
        let field = OrchestrationField::Merge;
        let mark = |verdict, by_run| {
            PlatformRecord::RunOrchestration(RunOrchestrationRecord {
                field,
                verdict,
                by_run,
            })
        };

        assert_eq!(
            store
                .latest_verdict_of_run(field, &run)
                .await
                .expect("the pending field reads"),
            None,
            "a field with no verdict record is pending"
        );
        store
            .append(&run, &mark(Verdict::Parked, None), None)
            .await
            .expect("the parked verdict stores");
        assert_eq!(
            store
                .latest_verdict_of_run(field, &run)
                .await
                .expect("the parked field reads"),
            Some(Verdict::Parked)
        );
        store
            .append(&run, &mark(Verdict::Enabled, Some(run)), None)
            .await
            .expect("the enabled verdict stores");
        assert_eq!(
            store
                .latest_verdict_of_run(field, &run)
                .await
                .expect("the enabled field reads"),
            Some(Verdict::Enabled),
            "the LATEST verdict wins after the transition"
        );
        // The fields stay independent: a merge verdict never answers a
        // closable read.
        assert_eq!(
            store
                .latest_verdict_of_run(OrchestrationField::Closable, &run)
                .await
                .expect("the other field reads"),
            None
        );
    }

    /// The latest-verdict migration backfills the materialized rows from
    /// the verdict journal ONE time (work#1621): an upgrading database
    /// whose verdicts were written by the old append — plain
    /// `platform_records` rows, no side table — folds once inside the
    /// migration, keeping the LATEST verdict per (run, field) and
    /// skipping other kinds' records.
    #[tokio::test]
    async fn the_verdict_migration_backfills_the_latest_per_field() {
        use OrchestrationVerdict as Verdict;

        // The upgrade order: the records schema installs first, the
        // old-shape verdicts seed, then the migration file's SQL runs.
        let pool = test_support::in_memory_pool_with(&[fabro_db::PETRI_PROJECTION_MIGRATION_SQL]);
        let run = fixtures::RUN_1;
        let record_json = |field: &str, verdict: &str, by_run: Option<String>| {
            let mut json = serde_json::json!({ "field": field, "verdict": verdict });
            if let Some(by_run) = by_run {
                json["by_run"] = serde_json::json!(by_run);
            }
            json.to_string()
        };
        // The old binary's append shape — plain rows, no side table.
        let seed = |seq: i64, kind: &str, record_json: &str| {
            let pool = pool.clone();
            let run = run.to_string();
            let record_json = record_json.to_string();
            let kind = kind.to_string();
            async move {
                sqlx::query(
                    "INSERT INTO platform_records (run_id, seq, recorded_at, kind, record_json) \
                     VALUES (?, ?, ?, ?, ?)",
                )
                .bind(run)
                .bind(seq)
                .bind(1000 + seq)
                .bind(kind)
                .bind(record_json)
                .execute(&pool)
                .await
                .expect("the pre-migration record stores");
            }
        };
        seed(1, "run.created", &record_json("merge", "parked", None)).await;
        seed(
            2,
            "run.orchestration",
            &record_json("merge", "parked", None),
        )
        .await;
        seed(
            3,
            "run.orchestration",
            &record_json("merge", "enabled", None),
        )
        .await;
        seed(
            4,
            "run.orchestration",
            &record_json("closable", "refused", None),
        )
        .await;
        seed(
            5,
            "run.orchestration",
            &record_json("merge", "refused", None),
        )
        .await;

        sqlx::raw_sql(fabro_db::RUN_ORCHESTRATION_VERDICTS_MIGRATION_SQL)
            .execute(&pool)
            .await
            .expect("the migration runs");

        let store = PlatformRecordStore::new(pool);
        let merge = store
            .latest_verdicts_by_run(OrchestrationField::Merge)
            .await
            .expect("the merge verdicts read");
        assert_eq!(
            merge,
            vec![(run, Verdict::Refused)],
            "the backfill keeps the LATEST merge verdict per run"
        );
        assert_eq!(
            store
                .latest_verdict_of_run(OrchestrationField::Closable, &run)
                .await
                .expect("the closable verdict reads"),
            Some(Verdict::Refused),
            "each field backfills independently"
        );
    }

    /// The provenance read (denkhaus/work#1968): the latest verdict
    /// record carries its WRITER, the verdict-only folds drop it. The
    /// record is the latest on the NAMED field, whatever came after it
    /// on the other field.
    #[tokio::test]
    async fn latest_verdict_record_of_run_carries_the_writer() {
        use OrchestrationVerdict as Verdict;

        let store = store();
        let run = RunId::new();
        let writer = RunId::new();
        let verdict = |field, verdict, by_run| {
            PlatformRecord::RunOrchestration(RunOrchestrationRecord {
                field,
                verdict,
                by_run,
            })
        };
        assert!(
            store
                .latest_verdict_record_of_run(OrchestrationField::Merge, &run)
                .await
                .expect("the pending read")
                .is_none(),
            "no record: the field is pending"
        );
        store
            .append(
                &run,
                &verdict(OrchestrationField::Merge, Verdict::Parked, None),
                None,
            )
            .await
            .expect("the park stores");
        store
            .append(
                &run,
                &verdict(OrchestrationField::Merge, Verdict::Verified, Some(writer)),
                None,
            )
            .await
            .expect("the verified verdict stores");
        store
            .append(
                &run,
                &verdict(OrchestrationField::Closable, Verdict::Enabled, None),
                None,
            )
            .await
            .expect("the closable verdict stores");

        let latest = store
            .latest_verdict_record_of_run(OrchestrationField::Merge, &run)
            .await
            .expect("the verdict record read")
            .expect("the merge verdict exists");
        assert_eq!(latest.verdict, Verdict::Verified, "the latest merge record");
        assert_eq!(latest.by_run, Some(writer), "the record names its writer");
    }

    /// The publish settle check's two read paths agree on healthy records
    /// (denkhaus/work#2313): a settled run, a run with only foreign records
    /// and an unpublished run count identically through the index seek and
    /// through the table scan, so the divergence read answers `None` and the
    /// heal is a no-op. This pins the healthy baseline the production
    /// incident violated: the seek path phantom-settled runs whose records
    /// the scan path could not see.
    #[tokio::test]
    async fn the_settle_index_reads_agree_on_healthy_records() {
        let store = store();
        let settled = fixtures::RUN_1;
        let foreign = fixtures::RUN_2;
        let owed = fixtures::RUN_3;
        for run in [settled, foreign, owed] {
            seed_runs_row_with_summary(&store, &run, r#"{"id":"x"}"#).await;
        }
        store
            .append(
                &settled,
                &PlatformRecord::RunBranchPublished(RunBranchPublishedRecord {
                    run_branch: "fabro/run/healthy".to_string(),
                    head_sha:   "abc123".to_string(),
                    outcome:    RunBranchPublishOutcome::Published,
                }),
                None,
            )
            .await
            .expect("the publish outcome stores");
        store
            .append(
                &foreign,
                &PlatformRecord::RunTitle(RunTitleRecord {
                    title: "not a publish outcome".to_string(),
                }),
                None,
            )
            .await
            .expect("the foreign record stores");

        let divergence = store
            .settle_index_divergence()
            .await
            .expect("the divergence read");
        assert_eq!(divergence, None, "healthy records read identically");

        let heal = store.heal_settle_index().await.expect("the heal read");
        assert_eq!(heal.found, None, "nothing to heal");
        assert!(!heal.reindexed, "a healthy table is never reindexed");
        assert_eq!(heal.remains, None);

        // The repair statement itself executes on a healthy table: the
        // boot heal's REINDEX arm must never be the first time it runs.
        store
            .reindex_settle_index()
            .await
            .expect("the reindex runs on healthy records");
    }
}
