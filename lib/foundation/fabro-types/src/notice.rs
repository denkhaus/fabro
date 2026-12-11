//! A run notice: something Fabro wants a reader to know about a run that
//! is not the engine's own event, recorded as a `run.notice` platform
//! record.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunNoticeLevel {
    Info,
    Warn,
    Error,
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
pub enum RunNoticeCode {
    ArtifactCollectionFailed,
    ArtifactOffloadFailed,
    ArtifactSyncFailed,
    ArtifactUploadFailed,
    /// The work reconciler's lane-backpressure escalation
    /// (denkhaus/work#2141): an `awaiting_merge` claim held past the
    /// escalation bound names the stall on the blocking run's stream —
    /// the operator-visible record instead of a lane that blocks every
    /// grant in silence.
    AwaitingMergeStalled,
    CheckpointMetadataDegraded,
    CheckpointMetadataPushFailed,
    CheckpointMetadataWriteFailed,
    DirtyWorktree,
    GitDiffFailed,
    GitIdentityFallback,
    GitPushFailed,
    GithubTokenFailed,
    GithubTokenRefreshLimited,
    ModelFallbackChainEmpty,
    ModelFallbackSkipped,
    NonBlockingHookFailed,
    PullRequestFailed,
    /// The publish sweep (denkhaus/work#1952) found the run's origin
    /// branch missing while the run stands terminal success: the work is
    /// done but not delivered. The re-drive machinery names the strand
    /// once per episode on the run's stream.
    PublishStranded,
    SandboxCleanupFailed,
    SandboxGitUnavailable,
    SandboxPreserved,
    StageEnvelopeQuarantined,
    WorktreeSkippedNoGit,
}

impl RunNoticeCode {
    #[must_use]
    pub fn is_metadata_snapshot_compat(self) -> bool {
        matches!(
            self,
            Self::CheckpointMetadataWriteFailed | Self::CheckpointMetadataPushFailed
        )
    }
}
