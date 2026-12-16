use std::fmt;

use serde::{Deserialize, Serialize};
use strum::{Display, EnumString, IntoStaticStr, VariantArray};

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
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum RunStatusKind {
    Submitted,
    Pending,
    Runnable,
    Starting,
    Running,
    Blocked,
    Paused,
    Removing,
    Succeeded,
    Failed,
    HumanNeeded,
    Dead,
}

impl RunStatusKind {
    /// The status kinds of a run still in flight (denkhaus/work#227):
    /// the non-terminal set the develop planner's IN-FLIGHT EXCLUSION
    /// step needs — `removing` never counts (a run being deleted never
    /// comes back), and neither does a terminal verdict. One slice for
    /// the store's listing filter, the run tool's `in_flight` description
    /// and its client-side retain, pinned by
    /// `in_flight_set_covers_exactly_the_non_terminal_statuses` so the
    /// set cannot drift from the taxonomy.
    pub const IN_FLIGHT_KINDS: [Self; 7] = [
        Self::Submitted,
        Self::Pending,
        Self::Runnable,
        Self::Starting,
        Self::Running,
        Self::Blocked,
        Self::Paused,
    ];

    /// The terminal status kinds (denkhaus/work#2115): the exact
    /// complement of [`RunStatusKind::IN_FLIGHT_KINDS`] minus `removing`
    /// (a run being deleted never comes back). One slice for every
    /// terminal-set consumer — the store's queue SQL derives its list
    /// from here, and the queue's pool re-admission walk lists terminal
    /// candidates off it — pinned beside the in-flight slice so the two
    /// cannot drift from the taxonomy.
    pub const TERMINAL_KINDS: [Self; 4] =
        [Self::Succeeded, Self::Failed, Self::HumanNeeded, Self::Dead];

    /// Whether the run's status kind is still in flight
    /// ([`RunStatusKind::IN_FLIGHT_KINDS`]).
    #[must_use]
    pub fn is_in_flight(self) -> bool {
        Self::IN_FLIGHT_KINDS.contains(&self)
    }

    /// Position of this status in the run-board column order. A rank is
    /// the position of the status's mapped board column in the API
    /// `BoardColumn` enum (pending 0, runnable 1, initializing 2, running
    /// 3, blocked 4, human_needed 5, succeeded 6, failed 7, archived 8,
    /// removing 9). The single kind→column mapping is
    /// `fabro_api::board_column` — a free function over this enum in the
    /// generated API crate, because fabro-types cannot depend on fabro-api
    /// without a cycle — and the rank stays here only because the store's
    /// SQL status sort consumes it without pulling in the API crate. The
    /// conformance test
    /// `lib/foundation/fabro-api/tests/board_column_conformance.rs` ties
    /// the mapping, these ranks, and the YAML enum together, so the three
    /// cannot drift. The decision column (#1072) sits between the
    /// attention states and the outcome columns; rank 8 is reserved for
    /// archived runs, which are an overlay flag rather than a status.
    #[must_use]
    pub fn board_rank(self) -> u8 {
        match self {
            Self::Submitted | Self::Pending => 0,
            Self::Runnable => 1,
            Self::Starting => 2,
            Self::Running | Self::Paused => 3,
            Self::Blocked => 4,
            Self::HumanNeeded => 5,
            Self::Succeeded => 6,
            Self::Failed | Self::Dead => 7,
            Self::Removing => 9,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RunStatus {
    Submitted,
    Pending { reason: PendingReason },
    Runnable,
    Starting,
    Running,
    Blocked { blocked_reason: BlockedReason },
    Paused { prior_block: Option<BlockedReason> },
    Removing,
    Succeeded { reason: SuccessReason },
    Failed { reason: FailureReason },
    HumanNeeded,
    Dead,
}

impl RunStatus {
    pub fn kind(self) -> RunStatusKind {
        self.into()
    }

    /// Whether the run has reached a terminal outcome and stops poll loops,
    /// finalization, and similar "done" handling.
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Succeeded { .. } | Self::Failed { .. } | Self::HumanNeeded | Self::Dead
        )
    }

    /// Whether the run is a parked, resumable park (fabro-2c4a): its worker
    /// finished — nothing writes its records — but its status is not a
    /// terminal verdict. A quota-class park keeps the run's work and
    /// the operator resumes it through retry/rewind once the provider window
    /// reopens (ADR-0021; the fork's coordinator writes
    /// `Blocked { QuotaRateLimit }` for a window that closed in flight).
    /// The post-flip park (work#1908, `Blocked { Parked }`) is the same
    /// shape: the worker concluded at a deadlock exit or escalation, and
    /// the dispositions — retry, retry-on-latest, archive — are the way
    /// out. The first-strike soft-stop park (work#1995, `Blocked {
    /// SoftStop }`) is the same shape over a soft exit: the worker
    /// concluded, the park pins the claim, and the retry is a fresh lap.
    /// An active block (`HumanInputRequired`) is NOT a park: that run
    /// waits for an answer, not for a resume.
    #[must_use]
    pub fn is_resumable_park(self) -> bool {
        match self {
            Self::Blocked { blocked_reason } => {
                Self::RESUMABLE_PARK_REASONS.contains(&blocked_reason)
            }
            _ => false,
        }
    }

    /// The blocked reasons the run-resolve door settles — the parks
    /// [`Self::is_resumable_park`] admits, as one slice every consumer
    /// derives its park set from: the fire-time worklist read
    /// (`when_empty` kind `resumable_parks`) binds exactly these reasons,
    /// so the store's SQL set and the predicate cannot drift. The active
    /// block (`HumanInputRequired`) and `OwnerPending` are NOT here.
    pub const RESUMABLE_PARK_REASONS: [BlockedReason; 3] = [
        BlockedReason::QuotaRateLimit,
        BlockedReason::Parked,
        BlockedReason::SoftStop,
    ];

    /// Whether the run is a park whose WORKER HAS FINISHED
    /// (denkhaus/work#2130): the run stands in the blocked column only
    /// because a park record holds it there — a deadlock or escalation
    /// exit (`Parked`), a soft stop (`SoftStop`), or an owner's retry
    /// intent over a terminal verdict (`OwnerPending`). A server
    /// restart must read the recorded status and keep it: re-deriving
    /// one of these runs (resuming a worker, or failing it as
    /// incomplete) un-parks it and silently releases the work-item
    /// claim the park was pinning. A quota park is NOT this shape —
    /// that run's worker is in flight waiting for the provider window —
    /// and neither is an active block (`HumanInputRequired`).
    #[must_use]
    pub fn is_finished_park(self) -> bool {
        match self {
            Self::Blocked { blocked_reason } => {
                Self::FINISHED_PARK_REASONS.contains(&blocked_reason)
            }
            _ => false,
        }
    }

    /// The blocked reasons whose worker HAS FINISHED — the parks
    /// [`Self::is_finished_park`] admits, as one slice every consumer
    /// derives its park set from (denkhaus/work#2155: the adjudication
    /// queue's SQL widens its status set by exactly these reasons, so
    /// the store's list can never drift from the predicate). A quota
    /// park (`QuotaRateLimit`) is NOT here — that worker is in flight
    /// — and neither is the active block (`HumanInputRequired`).
    pub const FINISHED_PARK_REASONS: [BlockedReason; 3] = [
        BlockedReason::Parked,
        BlockedReason::SoftStop,
        BlockedReason::OwnerPending,
    ];

    /// The status the run's terminal lifecycle record carries for an
    /// engine verdict (denkhaus/work#2012). The engine reports the run it
    /// executed; the projection fold may have reclassified that very
    /// finish — an `x.kind="deadlock"` exit edge parks a green finish
    /// (`Blocked { Parked }`), a closed provider window parks it as
    /// quota-blocked. The green verdict is then not the run's status, and
    /// the record written from it would un-park the run: the channel below
    /// lets a resumable park move to `Succeeded`. So a green verdict over
    /// a resumable park carries the park's status, and the verdict only
    /// names the transition. Every other pair is the verdict unchanged:
    /// an ordinary success or failure, no folded status, and a failure
    /// verdict over a park alike (the failure matrix decides those).
    #[must_use]
    pub fn terminal_record_status(verdict: Self, folded: Option<Self>) -> Self {
        match folded {
            Some(folded)
                if folded.is_resumable_park() && matches!(verdict, Self::Succeeded { .. }) =>
            {
                folded
            }
            _ => verdict,
        }
    }

    /// Whether the run's status is frozen and cannot transition outbound
    /// through normal lifecycle events. Deletion and the `* -> Dead` escape
    /// hatch are allowed separately.
    pub fn is_immutable(self) -> bool {
        matches!(
            self,
            Self::Succeeded { .. } | Self::Failed { .. } | Self::HumanNeeded | Self::Dead
        )
    }

    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Submitted
                | Self::Pending { .. }
                | Self::Runnable
                | Self::Starting
                | Self::Running
                | Self::Blocked { .. }
                | Self::Paused { .. }
                | Self::Removing
        )
    }

    pub fn requires_force_to_delete(self) -> bool {
        self.is_active() && !matches!(self, Self::Removing)
    }

    pub fn blocked_reason(self) -> Option<BlockedReason> {
        match self {
            Self::Blocked { blocked_reason } => Some(blocked_reason),
            Self::Paused { prior_block } => prior_block,
            _ => None,
        }
    }

    /// The status a pause takes the run to: paused, remembering the block
    /// the run was under so the unpause can restore it.
    #[must_use]
    pub fn paused(self) -> Self {
        Self::Paused {
            prior_block: self.blocked_reason(),
        }
    }

    /// The status an unpause takes the run to: back to the block the pause
    /// remembered, else running.
    #[must_use]
    pub fn unpaused(self) -> Self {
        match self {
            Self::Paused {
                prior_block: Some(blocked_reason),
            } => Self::Blocked { blocked_reason },
            _ => Self::Running,
        }
    }

    pub fn terminal_status(self) -> Option<TerminalStatus> {
        match self {
            Self::Succeeded { reason } => Some(TerminalStatus::Succeeded { reason }),
            Self::Failed { reason } => Some(TerminalStatus::Failed { reason }),
            Self::HumanNeeded => Some(TerminalStatus::HumanNeeded),
            Self::Dead => Some(TerminalStatus::Dead),
            _ => None,
        }
    }

    pub fn can_transition_to(self, to: Self) -> bool {
        if matches!(to, Self::Dead) {
            return true;
        }
        if matches!(to, Self::Removing) {
            return !matches!(self, Self::Removing);
        }
        if matches!((self, to), (Self::Failed { .. }, Self::Submitted)) {
            return true;
        }
        // Owner park (work#1345): a user-driven gesture parks a failed or
        // human-needed run as owner-pending, and the disposition restores
        // the terminal verdict the park deferred. Both arms precede the
        // immutable check, like the retry escape above — the parked run's
        // terminal status is frozen, but the park channel may cross it.
        if matches!(
            (self, to),
            (Self::Failed { .. } | Self::HumanNeeded, Self::Blocked {
                blocked_reason: BlockedReason::OwnerPending,
            }) | (
                Self::Blocked {
                    blocked_reason: BlockedReason::OwnerPending,
                },
                Self::Failed { .. } | Self::HumanNeeded
            )
        ) {
            return true;
        }
        // The interview answer (work#1908): the question's close is the one
        // outbound transition the frozen decision request allows. The
        // operator answered, the engine continues — the resume is the
        // answer, never a late verdict (those stay refused below).
        if matches!((self, to), (Self::HumanNeeded, Self::Running)) {
            return true;
        }
        // The publish-strand park (denkhaus/work#1952): a terminal SUCCESS
        // run whose origin branch publish failed repeatedly is flipped to
        // the parked shape — visibly done but practically unreachable —
        // and a later successful publish re-drive restores the succeeded
        // verdict the park deferred. Like the owner park, both arms
        // precede the immutable check: the parked run's terminal status is
        // frozen, but the publish channel may cross it.
        //
        // Why this channel exists at all: the publish sweep's resume path
        // (`run_publish::restore_from_publish_park`) is its caller — the
        // only writer that turns a parked run back into a succeeded one.
        // The channel keys on `BlockedReason::Parked`, which every other
        // park shares (the publish park, the `x.kind="deadlock"` park the
        // projection fold sets at `run.finished`, the same wire shape,
        // different writers) — so a writer that does not mean the publish
        // resume CAN take this road, and one did: the server's terminal
        // lifecycle record, derived from the engine's `Success` verdict,
        // un-parked every deadlock park right after the fold set it
        // (denkhaus/work#2012; production runs 01M95YRF32K6D2AFCWFH7QSPJ6
        // and 01M960FGKZJD741CQ96ZRA857F). The matrix stays open for the
        // publish resume; the guard is the server rule
        // [`RunStatus::terminal_record_status`]: a terminal record a green
        // engine verdict wrote over a resumable park carries the park's
        // status, never the green verdict. Separating the publish park
        // into its own BlockedReason variant — so the matrix can tell the
        // parks apart and this channel can narrow — is work#1958 demand 3
        // and rides there.
        if matches!(
            (self, to),
            (Self::Succeeded { .. }, Self::Blocked {
                blocked_reason: BlockedReason::Parked,
            }) | (
                Self::Blocked {
                    blocked_reason: BlockedReason::Parked,
                },
                Self::Succeeded { .. }
            )
        ) {
            return true;
        }
        // The resolve door's channel (denkhaus/work#2081): a resumable
        // park whose worker concluded may settle to the terminal verdict
        // the run's own conclusion recorded — the run-resolve door is a
        // DELIBERATE park-crossing writer beside the publish resume, and
        // a green recorded conclusion over a soft-stop or quota park
        // (shapes the channel above never covered) reaches `Succeeded`
        // only through it. The door derives the verdict from the
        // recorded conclusion (never invents one), refuses every
        // non-park shape, and the work#2012 guard
        // [`RunStatus::terminal_record_status`] is unchanged.
        if self.is_resumable_park() && matches!(to, Self::Succeeded { .. }) {
            return true;
        }
        // A resumable park is never "terminated" (fabro-2c4a, re-learned
        // by the probe-06 drive race on the blocked-parked shape,
        // 2026-12-03): the park means the worker CONCLUDED its run — a
        // worker-died-mid-run verdict is a category error on it, and the
        // exit watcher's stale read must never write through the park
        // while the fold lags. Every other failure reason stays writable
        // (an operator cancel is Failed{Cancelled}, not a termination).
        // The park set reads off is_resumable_park — one home, so the
        // next park variant cannot drift the refusal.
        if self.is_resumable_park()
            && matches!(to, Self::Failed {
                reason: FailureReason::Terminated,
            })
        {
            return false;
        }
        if self.is_immutable() {
            return false;
        }
        // A worker can fail before it appends `RunStarting`, while the durable run is
        // still Runnable. This guards live appends only: replay synthesizes the
        // missing intermediate statuses instead of rejecting the event.
        if let (Self::Runnable, Self::Failed { reason }) = (self, to) {
            return reason.can_occur_before_start();
        }
        matches!(
            (self, to),
            (Self::Submitted, Self::Pending { .. } | Self::Runnable)
                | (
                    Self::Pending { .. }
                        | Self::Runnable
                        | Self::Starting
                        | Self::Running
                        | Self::Blocked { .. }
                        | Self::Paused { .. }
                        | Self::Removing
                        | Self::Failed { .. },
                    Self::Submitted
                )
                | (Self::Pending { .. }, Self::Runnable)
                | (Self::Runnable, Self::Starting)
                | (Self::Submitted | Self::Pending { .. }, Self::Failed {
                    reason: FailureReason::Cancelled,
                })
                | (Self::Pending { .. }, Self::Failed {
                    reason: FailureReason::ApprovalDenied,
                })
                | (
                    Self::Starting | Self::Paused { .. } | Self::Blocked { .. },
                    Self::Running
                )
                | (
                    Self::Starting
                        | Self::Running
                        | Self::Blocked { .. }
                        | Self::Paused { .. }
                        | Self::Removing,
                    Self::Failed { .. } | Self::HumanNeeded,
                )
                | (
                    Self::Running,
                    Self::Succeeded { .. }
                        | Self::Blocked { .. }
                        | Self::Paused { .. }
                        | Self::Removing
                )
                | (Self::Blocked { .. }, Self::Paused { .. })
                | (Self::Paused { .. }, Self::Paused { .. })
                | (Self::Paused { .. }, Self::Blocked { .. })
                | (Self::Paused { .. }, Self::Removing)
        )
    }

    pub fn transition_to(self, to: Self) -> Result<Self, InvalidTransition> {
        if self.can_transition_to(to) {
            Ok(to)
        } else {
            Err(InvalidTransition { from: self, to })
        }
    }
}

impl From<RunStatus> for RunStatusKind {
    fn from(status: RunStatus) -> Self {
        match status {
            RunStatus::Submitted => Self::Submitted,
            RunStatus::Pending { .. } => Self::Pending,
            RunStatus::Runnable => Self::Runnable,
            RunStatus::Starting => Self::Starting,
            RunStatus::Running => Self::Running,
            RunStatus::Blocked { .. } => Self::Blocked,
            RunStatus::Paused { .. } => Self::Paused,
            RunStatus::Removing => Self::Removing,
            RunStatus::Succeeded { .. } => Self::Succeeded,
            RunStatus::Failed { .. } => Self::Failed,
            RunStatus::HumanNeeded => Self::HumanNeeded,
            RunStatus::Dead => Self::Dead,
        }
    }
}

impl fmt::Display for RunStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Submitted => f.write_str("submitted"),
            Self::Pending { reason } => write!(f, "pending({reason})"),
            Self::Runnable => f.write_str("runnable"),
            Self::Starting => f.write_str("starting"),
            Self::Running => f.write_str("running"),
            Self::Blocked { blocked_reason } => write!(f, "blocked({blocked_reason})"),
            Self::Paused {
                prior_block: Some(blocked_reason),
            } => write!(f, "paused({blocked_reason})"),
            Self::Paused { prior_block: None } => f.write_str("paused"),
            Self::Removing => f.write_str("removing"),
            Self::Succeeded { reason } => write!(f, "succeeded({reason})"),
            Self::Failed { reason } => write!(f, "failed({reason})"),
            Self::HumanNeeded => f.write_str("human_needed"),
            Self::Dead => f.write_str("dead"),
        }
    }
}
#[derive(Debug, Clone, PartialEq)]
pub struct InvalidTransition {
    pub from: RunStatus,
    pub to:   RunStatus,
}

impl fmt::Display for InvalidTransition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid status transition: {} -> {}", self.from, self.to)
    }
}

impl std::error::Error for InvalidTransition {}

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
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum PendingReason {
    ApprovalRequired,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Display, EnumString, IntoStaticStr,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum SuccessReason {
    Completed,
    PartialSuccess,
    /// The run reached a graph boundary without the goal's terminal stage
    /// (fork taxonomy, fabro-08b4): work preserved, classified as success.
    Boundary,
    /// The run's graph finished green but its pull-request publish failed
    /// (fork taxonomy, fabro-67e5): work is preserved on the run branch or
    /// in checkpoints; only delivery is incomplete.
    PublishBlocked,
}

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    Display,
    EnumString,
    IntoStaticStr,
    VariantArray,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum FailureReason {
    WorkflowError,
    PublishFailed,
    Cancelled,
    ApprovalDenied,
    /// Approval TTL expiry (fork, fabro-54f0): pending approval runs do
    /// not wait forever.
    ApprovalTimeout,
    Terminated,
    TransientInfra,
    BudgetExhausted,
    LaunchFailed,
    BootstrapFailed,
    SandboxInitFailed,
    /// Cycle guard tripped (fork, fabro-b907/ADR-0010): deadlock exits
    /// preserve work; a human decides.
    Deadlock,
    /// LEGACY wire shape (work#1995, operator grill 2026-12-06): no
    /// producer ends a run `failed(soft_stop)` anymore — a soft stop
    /// parks `Blocked { SoftStop }` on the first strike. The variant
    /// stays so historical wire shapes (stored projections, old
    /// lifecycle records) deserialize; new runs never carry it.
    SoftStop,
}

impl FailureReason {
    /// Whether a run can fail for this reason before its worker reaches
    /// `Starting`.
    ///
    /// Launch, bootstrap, and engine failures, a worker dying early, and
    /// cancellation all happen before the worker appends `RunStarting`.
    /// Every other reason implies the run already progressed past
    /// `Starting` (sandbox init, publish, budget, transient infra) or
    /// belongs to the approval flow.
    #[must_use]
    pub fn can_occur_before_start(self) -> bool {
        match self {
            Self::Cancelled
            | Self::LaunchFailed
            | Self::WorkflowError
            | Self::Terminated
            | Self::BootstrapFailed => true,
            Self::PublishFailed
            | Self::ApprovalDenied
            | Self::ApprovalTimeout
            | Self::TransientInfra
            | Self::BudgetExhausted
            | Self::SandboxInitFailed
            // Fork taxonomy (ADR-0010, fabro-54f0): every one of these
            // classifies a run that already started (SoftStop is the
            // work#1995 legacy wire shape — kept for deserialization).
            | Self::Deadlock
            | Self::SoftStop => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TerminalStatus {
    Succeeded { reason: SuccessReason },
    Failed { reason: FailureReason },
    HumanNeeded,
    Dead,
}

impl fmt::Display for TerminalStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Succeeded { reason } => write!(f, "succeeded({reason})"),
            Self::Failed { reason } => write!(f, "failed({reason})"),
            Self::HumanNeeded => f.write_str("human_needed"),
            Self::Dead => f.write_str("dead"),
        }
    }
}

impl From<TerminalStatus> for RunStatus {
    fn from(value: TerminalStatus) -> Self {
        match value {
            TerminalStatus::Succeeded { reason } => Self::Succeeded { reason },
            TerminalStatus::Failed { reason } => Self::Failed { reason },
            TerminalStatus::HumanNeeded => Self::HumanNeeded,
            TerminalStatus::Dead => Self::Dead,
        }
    }
}
/// The `source` the publish sweep's (denkhaus/work#1952) lifecycle
/// records carry on a run's stream — the park flip and the resume. The
/// single home for the identity: the runs-store stranded query binds it
/// as a parameter and the sweep writes it, so neither side hard-codes
/// the literal.
pub const PUBLISH_SWEEP_SOURCE: &str = "publish_sweep";

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Display, EnumString, IntoStaticStr,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum BlockedReason {
    HumanInputRequired,
    /// Fork (fabro-986b/ADR-0021, PR #240 heritage): the run is parked on a
    /// quota-class provider outage with its work preserved; the pre-fire
    /// provider gate re-fires when the window reopens. The fork's
    /// coordinator writes this for a provider usage window that closed
    /// while the run was in flight (fabro-2e7b, generalized by fabro-6ac5);
    /// the operator resumes the run through retry/rewind (fabro-2c4a).
    QuotaRateLimit,
    /// Owner park (work#1345): the owner dragged a FAILED or HUMAN-NEEDED
    /// run into the blocked column, signalling retry intent. The park pins
    /// the run's work-item claim (the run is non-terminal, so the claim
    /// holds) and clears when a disposition — retry, retry-on-latest,
    /// archive — restores the terminal verdict the park deferred.
    OwnerPending,
    /// The post-flip park shape (work#1908): the park policy — deadlock
    /// exits and escalations, the "something is not in order" signal —
    /// parks the run here instead of the terminal `HumanNeeded` request.
    /// The operator reads the blocked column to investigate and exits
    /// through the dispositions (retry, retry-on-latest, archive); the
    /// run's worker has finished, so the retry is a fresh lap.
    Parked,
    /// The first-strike soft-stop park (work#1995, operator grill
    /// 2026-12-06): a soft exit — `x.kind="soft"` over a success-shaped
    /// finish — parks the run HERE, never `failed`. A retry only
    /// self-heals when it can change the outcome; a soft stop is a
    /// situation that needs a human reading the reason, and the park
    /// pins the claim so the item cannot re-enter the pool while parked
    /// (the release-and-reclaim treadmill). The exit edge's DOT label
    /// (work#1418) is the park card's cause; the dispositions (retry,
    /// archive, fix-forward) are the way out, and the retry is a fresh
    /// lap. Supersedes ADR-0010's `Failed { SoftStop }` shape.
    SoftStop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunControlAction {
    Cancel,
    Pause,
    Unpause,
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use strum::VariantArray;

    use super::{
        BlockedReason, FailureReason, InvalidTransition, PendingReason, RunStatus, SuccessReason,
    };

    /// #1072: `human_needed` is a TERMINAL kind — the deadlock-exit
    /// family parks a run as a decision request, never as a failure.
    /// It is immutable, boards in the DECISION column (rank 5, ahead of
    /// the outcome columns), and only active states reach it.
    #[test]
    fn human_needed_is_a_terminal_decision_request() {
        let status = RunStatus::HumanNeeded;

        assert_eq!(status.to_string(), "human_needed");
        assert!(status.is_terminal());
        assert!(status.is_immutable());
        assert!(!status.is_active());
        assert_eq!(
            status.terminal_status(),
            Some(super::TerminalStatus::HumanNeeded)
        );
        assert_eq!(RunStatus::HumanNeeded.kind().board_rank(), 5);

        // Wire names (OpenAPI parity rides the same serde tag).
        assert_eq!(
            serde_json::to_string(&status).unwrap(),
            r#"{"kind":"human_needed"}"#
        );
        assert_eq!(
            serde_json::to_string(&RunStatus::HumanNeeded.kind()).unwrap(),
            "\"human_needed\""
        );
    }

    /// denkhaus/work#227: the in-flight set covers EXACTLY the kinds that
    /// are neither terminal nor being removed — every kind in the slice is
    /// in flight, every in-flight kind is in the slice. The taxonomy and
    /// the slice cannot drift apart (the `terminal_set_covers_exactly…`
    /// precedent in the store).
    #[test]
    fn in_flight_set_covers_exactly_the_non_terminal_statuses() {
        fn sample_status(kind: super::RunStatusKind) -> RunStatus {
            match kind {
                super::RunStatusKind::Submitted => RunStatus::Submitted,
                super::RunStatusKind::Pending => RunStatus::Pending {
                    reason: PendingReason::ApprovalRequired,
                },
                super::RunStatusKind::Runnable => RunStatus::Runnable,
                super::RunStatusKind::Starting => RunStatus::Starting,
                super::RunStatusKind::Running => RunStatus::Running,
                super::RunStatusKind::Blocked => RunStatus::Blocked {
                    blocked_reason: BlockedReason::HumanInputRequired,
                },
                super::RunStatusKind::Paused => RunStatus::Paused { prior_block: None },
                super::RunStatusKind::Removing => RunStatus::Removing,
                super::RunStatusKind::Succeeded => RunStatus::Succeeded {
                    reason: SuccessReason::Completed,
                },
                super::RunStatusKind::HumanNeeded => RunStatus::HumanNeeded,
                super::RunStatusKind::Failed => RunStatus::Failed {
                    reason: FailureReason::WorkflowError,
                },
                super::RunStatusKind::Dead => RunStatus::Dead,
            }
        }

        for kind in super::RunStatusKind::VARIANTS {
            let status = sample_status(*kind);
            let expected = !status.is_terminal() && status.kind() != super::RunStatusKind::Removing;
            let in_slice = super::RunStatusKind::IN_FLIGHT_KINDS.contains(kind);
            assert_eq!(
                in_slice, expected,
                "kind {kind}: in-slice={in_slice} non-terminal-and-not-removing={expected}"
            );
            assert_eq!(
                kind.is_in_flight(),
                in_slice,
                "kind {kind}: is_in_flight disagrees with the slice"
            );
        }
    }

    /// denkhaus/work#2115: the terminal slice covers EXACTLY the kinds
    /// whose status is terminal — and is the exact complement of the
    /// in-flight slice (removing belongs to neither: a run being deleted
    /// never comes back). Consumers derive terminal sets from here, so
    /// the slice and the taxonomy cannot drift apart.
    #[test]
    fn terminal_slice_covers_exactly_the_terminal_statuses() {
        for kind in super::RunStatusKind::VARIANTS {
            let status = match kind {
                super::RunStatusKind::Submitted => RunStatus::Submitted,
                super::RunStatusKind::Pending => RunStatus::Pending {
                    reason: PendingReason::ApprovalRequired,
                },
                super::RunStatusKind::Runnable => RunStatus::Runnable,
                super::RunStatusKind::Starting => RunStatus::Starting,
                super::RunStatusKind::Running => RunStatus::Running,
                super::RunStatusKind::Blocked => RunStatus::Blocked {
                    blocked_reason: BlockedReason::HumanInputRequired,
                },
                super::RunStatusKind::Paused => RunStatus::Paused { prior_block: None },
                super::RunStatusKind::Removing => RunStatus::Removing,
                super::RunStatusKind::Succeeded => RunStatus::Succeeded {
                    reason: SuccessReason::Completed,
                },
                super::RunStatusKind::HumanNeeded => RunStatus::HumanNeeded,
                super::RunStatusKind::Failed => RunStatus::Failed {
                    reason: FailureReason::WorkflowError,
                },
                super::RunStatusKind::Dead => RunStatus::Dead,
            };
            let in_slice = super::RunStatusKind::TERMINAL_KINDS.contains(kind);
            assert_eq!(
                in_slice,
                status.is_terminal(),
                "kind {kind}: in-terminal-slice={in_slice} terminal={}",
                status.is_terminal()
            );
            // Every kind is exactly one of in-flight, terminal, or
            // removing — the three sets partition the taxonomy.
            let flags = [
                super::RunStatusKind::IN_FLIGHT_KINDS.contains(kind),
                in_slice,
                *kind == super::RunStatusKind::Removing,
            ];
            assert_eq!(
                flags.iter().filter(|flag| **flag).count(),
                1,
                "kind {kind}: in-flight/terminal/removing must partition the taxonomy, got {flags:?}"
            );
        }
    }

    #[test]
    fn active_states_reach_human_needed_and_it_is_frozen() {
        let running = RunStatus::Running;
        let blocked = RunStatus::Blocked {
            blocked_reason: BlockedReason::HumanInputRequired,
        };
        let paused = RunStatus::Paused { prior_block: None };
        let needed = RunStatus::HumanNeeded;

        assert!(running.can_transition_to(needed));
        assert!(blocked.can_transition_to(needed));
        assert!(paused.can_transition_to(needed));
        // Terminal: no outbound transition except the escape hatches —
        // and, since work#1908, the interview answer's resume.
        assert!(needed.can_transition_to(RunStatus::Running));
        assert!(!needed.can_transition_to(RunStatus::Submitted));
        assert!(needed.can_transition_to(RunStatus::Dead));
    }

    /// work#1908: the interview answer resumes the frozen decision
    /// request. Post-flip the interview door parks the run at
    /// `HumanNeeded` (terminal); the question's close — the operator
    /// answered, the engine continues — is the one outbound transition
    /// the freeze allows. Every verdict stays refused: the work#1194
    /// divergence machinery must keep catching a late terminal record
    /// under a standing question.
    #[test]
    fn the_interview_answer_resumes_the_frozen_decision_request() {
        let needed = RunStatus::HumanNeeded;

        assert!(
            needed.can_transition_to(RunStatus::Running),
            "the interview answer resumes the run"
        );
        // The freeze keeps for every verdict: only the question's close
        // moves the run, never a late engine record.
        assert!(!needed.can_transition_to(RunStatus::Succeeded {
            reason: SuccessReason::Completed,
        }));
        assert!(!needed.can_transition_to(RunStatus::Failed {
            reason: FailureReason::WorkflowError,
        }));
        assert!(!needed.can_transition_to(RunStatus::Submitted));
    }

    /// work#1908: the post-flip park shape. The park policy writes
    /// `Blocked { parked }` — active, non-terminal, the wire name the
    /// board's blocked column and the cards read. The worker has
    /// finished, so the park is a resumable park: the retry door accepts
    /// it and the retry is a fresh lap (reruns_last stays quota-only).
    #[test]
    fn a_parked_block_is_the_post_flip_park_shape() {
        let parked = RunStatus::Blocked {
            blocked_reason: BlockedReason::Parked,
        };

        assert_eq!(parked.to_string(), "blocked(parked)");
        assert_eq!(
            serde_json::to_string(&parked).unwrap(),
            r#"{"kind":"blocked","blocked_reason":"parked"}"#
        );
        assert!(parked.is_active());
        assert!(!parked.is_terminal());
        assert!(parked.is_resumable_park(), "the park is a resumable park");
        // The park exits through its dispositions: failed, running, the
        // owner-park dance — and, since work#1952, the publish channel's
        // resume: a publish park whose re-drive lands the branch restores
        // the succeeded verdict the park deferred. Running is no longer
        // the only source the matrix grants success from.
        assert!(parked.can_transition_to(RunStatus::Failed {
            reason: FailureReason::WorkflowError,
        }));
        assert!(parked.can_transition_to(RunStatus::Running));
        assert!(
            parked.can_transition_to(RunStatus::Succeeded {
                reason: SuccessReason::Completed,
            }),
            "the publish channel resumes a publish park to succeeded"
        );
        // The worker-exit race never clobbers a park: a parked run's
        // worker CONCLUDED — a termination (the worker died mid-run
        // verdict) is a category error on it. The quota park learned this
        // the hard way (fabro-2c4a: the exit path clobbered the park with
        // Failed{Terminated}); the blocked-parked shape inherits the
        // refusal (the probe-06 drive race, 2026-12-03: the watcher's
        // stale read wrote terminated through the fresh park while the
        // fold lagged).
        assert!(!parked.can_transition_to(RunStatus::Failed {
            reason: FailureReason::Terminated,
        }));
    }

    /// work#1995 (operator grill 2026-12-06): the first-strike soft-stop
    /// park. A soft exit parks `Blocked { soft_stop }` — the same
    /// resumable-park shape as `blocked(parked)`: active (the claim holds
    /// through ordinary uniqueness, the item never re-enters the pool
    /// while parked), non-terminal (no breaker strike), retry-able as a
    /// fresh lap, and the terminated-refusal the quota park learned
    /// (fabro-2c4a) applies to it alike.
    #[test]
    fn a_soft_stop_park_is_the_first_strike_park_shape() {
        let soft_park = RunStatus::Blocked {
            blocked_reason: BlockedReason::SoftStop,
        };

        assert_eq!(soft_park.to_string(), "blocked(soft_stop)");
        assert_eq!(
            serde_json::to_string(&soft_park).unwrap(),
            r#"{"kind":"blocked","blocked_reason":"soft_stop"}"#
        );
        assert!(soft_park.is_active());
        assert!(!soft_park.is_terminal());
        assert!(
            soft_park.is_resumable_park(),
            "the soft park is a resumable park"
        );
        assert!(
            soft_park.can_transition_to(RunStatus::Running),
            "the retry door accepts the park: a fresh lap"
        );
        assert!(
            soft_park.can_transition_to(RunStatus::Failed {
                reason: FailureReason::WorkflowError,
            }),
            "the park may end failed through a disposition"
        );
        assert!(
            !soft_park.can_transition_to(RunStatus::Failed {
                reason: FailureReason::Terminated,
            }),
            "the worker-exit race never clobbers the park (fabro-2c4a)"
        );
        // The resolve door's channel (work#2081): a soft-stop park whose
        // recorded conclusion was green settles to succeeded through the
        // run-resolve door — the resume-equivalent verdict, without
        // spawning a worker.
        assert!(
            soft_park.can_transition_to(RunStatus::Succeeded {
                reason: SuccessReason::Completed,
            }),
            "the resolve door settles a soft-stop park to its recorded verdict"
        );
    }

    /// The park set and the predicate are one source
    /// (denkhaus/work#2329): the slice the store's park reads bind is
    /// exactly the set `is_resumable_park` admits, over EVERY blocked
    /// reason — a variant added to one and not the other fails here.
    #[test]
    fn the_resumable_park_reasons_are_exactly_the_predicate() {
        let every_reason = [
            BlockedReason::HumanInputRequired,
            BlockedReason::QuotaRateLimit,
            BlockedReason::OwnerPending,
            BlockedReason::Parked,
            BlockedReason::SoftStop,
        ];
        for reason in every_reason {
            let park = RunStatus::Blocked {
                blocked_reason: reason,
            };
            assert_eq!(
                park.is_resumable_park(),
                RunStatus::RESUMABLE_PARK_REASONS.contains(&reason),
                "{reason} must read the same through the predicate and the slice"
            );
        }
        assert_eq!(RunStatus::RESUMABLE_PARK_REASONS.len(), 3);
        assert!(!RunStatus::Running.is_resumable_park());
    }

    /// denkhaus/work#2130: the finished-park set — the parks whose
    /// worker has CONCLUDED, so a server restart reads the recorded
    /// status and keeps it. The quota park and the active blocks are
    /// deliberately outside it: their workers are in flight.
    #[test]
    fn the_finished_park_set_covers_the_parks_whose_worker_concluded() {
        let finished = [
            RunStatus::Blocked {
                blocked_reason: BlockedReason::Parked,
            },
            RunStatus::Blocked {
                blocked_reason: BlockedReason::SoftStop,
            },
            RunStatus::Blocked {
                blocked_reason: BlockedReason::OwnerPending,
            },
        ];
        for status in finished {
            assert!(status.is_finished_park(), "{status} is a finished park");
        }
        let in_flight = [
            RunStatus::Blocked {
                blocked_reason: BlockedReason::QuotaRateLimit,
            },
            RunStatus::Blocked {
                blocked_reason: BlockedReason::HumanInputRequired,
            },
            RunStatus::Running,
            RunStatus::Paused { prior_block: None },
            RunStatus::Succeeded {
                reason: SuccessReason::Completed,
            },
        ];
        for status in in_flight {
            assert!(
                !status.is_finished_park(),
                "{status} is not a finished park"
            );
        }
    }

    #[test]
    fn pending_runnable_and_blocked_are_active() {
        let pending = RunStatus::Pending {
            reason: PendingReason::ApprovalRequired,
        };
        let runnable = RunStatus::Runnable;
        let blocked = RunStatus::Blocked {
            blocked_reason: BlockedReason::HumanInputRequired,
        };

        assert_eq!(pending.to_string(), "pending(approval_required)");
        assert!(pending.is_active());
        assert!(!pending.is_terminal());

        assert_eq!(runnable.to_string(), "runnable");
        assert!(runnable.is_active());
        assert!(!runnable.is_terminal());

        assert_eq!(blocked.to_string(), "blocked(human_input_required)");
        assert!(blocked.is_active());
        assert!(!blocked.is_terminal());
    }

    #[test]
    fn canonical_blocked_transitions_are_allowed() {
        let submitted = RunStatus::Submitted;
        let pending = RunStatus::Pending {
            reason: PendingReason::ApprovalRequired,
        };
        let runnable = RunStatus::Runnable;
        let running = RunStatus::Running;
        let blocked = RunStatus::Blocked {
            blocked_reason: BlockedReason::HumanInputRequired,
        };
        let paused = RunStatus::Paused {
            prior_block: Some(BlockedReason::HumanInputRequired),
        };
        let failed = RunStatus::Failed {
            reason: FailureReason::WorkflowError,
        };

        assert!(submitted.can_transition_to(pending));
        assert!(submitted.can_transition_to(runnable));
        assert!(!submitted.can_transition_to(RunStatus::Starting));
        assert!(submitted.can_transition_to(RunStatus::Failed {
            reason: FailureReason::Cancelled,
        }));
        assert!(pending.can_transition_to(RunStatus::Submitted));
        assert!(runnable.can_transition_to(RunStatus::Submitted));
        assert!(failed.can_transition_to(RunStatus::Submitted));
        assert!(pending.can_transition_to(runnable));
        assert!(runnable.can_transition_to(RunStatus::Starting));
        assert!(pending.can_transition_to(RunStatus::Failed {
            reason: FailureReason::Cancelled,
        }));
        assert!(pending.can_transition_to(RunStatus::Failed {
            reason: FailureReason::ApprovalDenied,
        }));
        assert!(!pending.can_transition_to(RunStatus::Failed {
            reason: FailureReason::Terminated,
        }));
        assert!(runnable.can_transition_to(RunStatus::Failed {
            reason: FailureReason::Cancelled,
        }));
        assert!(running.can_transition_to(blocked));
        assert!(blocked.can_transition_to(running));
        assert!(blocked.can_transition_to(paused));
        assert!(blocked.can_transition_to(RunStatus::Failed {
            reason: FailureReason::WorkflowError,
        }));
    }

    #[test]
    fn runnable_accepts_only_failures_that_can_occur_before_start() {
        let pre_start = [
            FailureReason::Cancelled,
            FailureReason::LaunchFailed,
            FailureReason::WorkflowError,
            FailureReason::Terminated,
            FailureReason::BootstrapFailed,
        ];
        for reason in FailureReason::VARIANTS.iter().copied() {
            let expected = pre_start.contains(&reason);
            assert_eq!(
                reason.can_occur_before_start(),
                expected,
                "{reason} pre-start classification"
            );
            let failed = RunStatus::Failed { reason };
            assert_eq!(
                RunStatus::Runnable.can_transition_to(failed),
                expected,
                "Runnable -> {reason}"
            );
            if reason != FailureReason::Cancelled {
                assert!(
                    !RunStatus::Submitted.can_transition_to(failed),
                    "Submitted should reject {reason}"
                );
                assert_eq!(
                    RunStatus::Pending {
                        reason: PendingReason::ApprovalRequired,
                    }
                    .can_transition_to(failed),
                    reason == FailureReason::ApprovalDenied,
                    "Pending -> {reason}"
                );
            }
        }
    }

    #[test]
    fn success_and_failure_reasons_parse_and_round_trip() {
        let success = SuccessReason::from_str("completed").expect("completed should parse");
        assert_eq!(success, SuccessReason::Completed);
        assert_eq!(success.to_string(), "completed");

        let failure = FailureReason::from_str("cancelled").expect("cancelled should parse");
        assert_eq!(failure, FailureReason::Cancelled);
        assert_eq!(failure.to_string(), "cancelled");

        let pending =
            PendingReason::from_str("approval_required").expect("approval_required should parse");
        assert_eq!(pending, PendingReason::ApprovalRequired);
        assert_eq!(pending.to_string(), "approval_required");
    }

    #[test]
    fn run_statuses_can_transition_to_removing_for_deletion() {
        let removing = RunStatus::Removing;
        for status in [
            RunStatus::Submitted,
            RunStatus::Pending {
                reason: PendingReason::ApprovalRequired,
            },
            RunStatus::Runnable,
            RunStatus::Starting,
            RunStatus::Running,
            RunStatus::Blocked {
                blocked_reason: BlockedReason::HumanInputRequired,
            },
            RunStatus::Paused { prior_block: None },
            RunStatus::Succeeded {
                reason: SuccessReason::Completed,
            },
            RunStatus::Failed {
                reason: FailureReason::Cancelled,
            },
            RunStatus::Dead,
        ] {
            assert!(
                status.can_transition_to(removing),
                "{status} should transition to removing"
            );
        }
        assert!(!removing.can_transition_to(removing));
    }

    #[test]
    fn immutable_terminal_statuses_are_also_terminal() {
        for status in [
            RunStatus::Succeeded {
                reason: SuccessReason::Completed,
            },
            RunStatus::Failed {
                reason: FailureReason::Cancelled,
            },
            RunStatus::Dead,
        ] {
            assert!(status.is_terminal(), "{status} should be terminal");
            assert!(status.is_immutable(), "{status} should be immutable");
        }
    }

    #[test]
    fn invalid_transition_carries_from_and_to() {
        let from = RunStatus::Succeeded {
            reason: SuccessReason::Completed,
        };
        let to = RunStatus::Running;
        let err = from.transition_to(to).expect_err("should reject");
        assert_eq!(err, InvalidTransition { from, to });
    }

    #[test]
    fn owner_park_and_restore_cross_the_frozen_terminal_boundary() {
        // work#1345: the drag gesture parks a failed or human-needed run;
        // the disposition restores the deferred terminal verdict.
        let park = RunStatus::Blocked {
            blocked_reason: BlockedReason::OwnerPending,
        };
        for terminal in [
            RunStatus::Failed {
                reason: FailureReason::WorkflowError,
            },
            RunStatus::HumanNeeded,
        ] {
            assert!(terminal.can_transition_to(park), "{terminal} -> {park}");
            assert_eq!(terminal.transition_to(park), Ok(park));
            assert!(park.can_transition_to(terminal), "{park} -> {terminal}");
            assert_eq!(park.transition_to(terminal), Ok(terminal));
        }
    }

    #[test]
    fn owner_park_is_not_a_general_terminal_exit() {
        // Only the owner-park reason crosses the frozen boundary, and only
        // from the retry-intent terminals — a succeeded or dead run never
        // parks. (The generic `blocked -> running` row stays: it is the
        // live-block row a worker consumes; a parked run's worker is gone,
        // so nothing writes it.)
        let park = RunStatus::Blocked {
            blocked_reason: BlockedReason::OwnerPending,
        };
        assert!(
            !RunStatus::Succeeded {
                reason: SuccessReason::Completed,
            }
            .can_transition_to(park)
        );
        assert!(!RunStatus::Dead.can_transition_to(park));
        assert!(
            !RunStatus::Failed {
                reason: FailureReason::WorkflowError,
            }
            .can_transition_to(RunStatus::Blocked {
                blocked_reason: BlockedReason::HumanInputRequired,
            })
        );
    }

    #[test]
    fn owner_pending_serializes_snake_case() {
        let reason = BlockedReason::OwnerPending;
        assert_eq!(serde_json::to_string(&reason).unwrap(), "\"owner_pending\"");
        assert_eq!(
            serde_json::from_str::<BlockedReason>("\"owner_pending\"").unwrap(),
            reason
        );
        assert_eq!(reason.to_string(), "owner_pending");
    }

    /// The publish-strand park channel (denkhaus/work#1952): a terminal
    /// SUCCESS run whose branch publish failed repeatedly parks as
    /// `Blocked { parked }` — the blocked column carries it — and a
    /// later successful publish re-drive restores the succeeded verdict
    /// the park deferred. Both arms cross the freeze; nothing else does.
    #[test]
    fn the_publish_park_channel_crosses_a_succeeded_run() {
        let succeeded = RunStatus::Succeeded {
            reason: SuccessReason::Completed,
        };
        let publish_parked = RunStatus::Blocked {
            blocked_reason: BlockedReason::Parked,
        };

        assert!(succeeded.can_transition_to(publish_parked));
        assert!(publish_parked.can_transition_to(succeeded));
        // The park is a resumable park: non-terminal, not immutable.
        assert!(!publish_parked.is_terminal());
        assert!(publish_parked.is_resumable_park());
        // The reverse arm above is why the server rule exists
        // (denkhaus/work#2012): a terminal record that carried the green
        // verdict is accepted over the park.
    }

    /// The server rule that holds an x.kind park through the engine
    /// verdict (denkhaus/work#2012): the fold parks the green finish, so
    /// the terminal lifecycle record the green verdict names carries the
    /// park's status. Both resumable parks, the deadlock park and the
    /// quota park.
    #[test]
    fn a_green_verdict_over_a_resumable_park_carries_the_park_status() {
        let completed = RunStatus::Succeeded {
            reason: SuccessReason::Completed,
        };
        for parked in [
            RunStatus::Blocked {
                blocked_reason: BlockedReason::Parked,
            },
            RunStatus::Blocked {
                blocked_reason: BlockedReason::QuotaRateLimit,
            },
        ] {
            assert_eq!(
                RunStatus::terminal_record_status(completed, Some(parked)),
                parked,
                "{parked} must survive the terminal record of a green verdict"
            );
        }
    }

    /// The rule touches the green verdict over a resumable park and
    /// nothing else: an ordinary success (with or without a folded
    /// status), an ordinary failure, and a failure verdict over a park
    /// all stay the verdict — the failure matrix decides the last.
    #[test]
    fn a_terminal_record_keeps_every_verdict_but_a_green_one_over_a_park() {
        let completed = RunStatus::Succeeded {
            reason: SuccessReason::Completed,
        };
        let failed = RunStatus::Failed {
            reason: FailureReason::WorkflowError,
        };
        let parked = RunStatus::Blocked {
            blocked_reason: BlockedReason::Parked,
        };

        assert_eq!(
            RunStatus::terminal_record_status(completed, None),
            completed
        );
        assert_eq!(
            RunStatus::terminal_record_status(completed, Some(completed)),
            completed
        );
        assert_eq!(RunStatus::terminal_record_status(failed, None), failed);
        assert_eq!(
            RunStatus::terminal_record_status(failed, Some(failed)),
            failed
        );
        assert_eq!(
            RunStatus::terminal_record_status(failed, Some(parked)),
            failed
        );
        // An active block is not a park: the green verdict stands.
        assert_eq!(
            RunStatus::terminal_record_status(
                completed,
                Some(RunStatus::Blocked {
                    blocked_reason: BlockedReason::HumanInputRequired,
                })
            ),
            completed
        );
    }

    /// The publish channel is the ONLY block that a succeeded run
    /// reaches: the owner park stays a failed/human-needed gesture, and
    /// the succeeded verdict stays frozen against every other outbound
    /// transition.
    #[test]
    fn a_succeeded_run_parks_only_through_the_publish_channel() {
        let succeeded = RunStatus::Succeeded {
            reason: SuccessReason::Completed,
        };
        assert!(!succeeded.can_transition_to(RunStatus::Blocked {
            blocked_reason: BlockedReason::OwnerPending,
        }));
        assert!(!succeeded.can_transition_to(RunStatus::Blocked {
            blocked_reason: BlockedReason::HumanInputRequired,
        }));
        assert!(!succeeded.can_transition_to(RunStatus::Failed {
            reason: FailureReason::Terminated,
        }));
        assert!(!succeeded.can_transition_to(RunStatus::Running));
    }

    /// A worker-died verdict never writes through the publish park: the
    /// parked run's worker concluded; the resumable-park refusal covers
    /// the publish-strand park the same as every other park.
    #[test]
    fn a_terminated_failure_never_writes_through_the_publish_park() {
        let publish_parked = RunStatus::Blocked {
            blocked_reason: BlockedReason::Parked,
        };
        assert!(!publish_parked.can_transition_to(RunStatus::Failed {
            reason: FailureReason::Terminated,
        }));
        assert!(publish_parked.can_transition_to(RunStatus::Failed {
            reason: FailureReason::WorkflowError,
        }));
    }
}

/// What made a run runnable: its start request, or its approval.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    strum::Display,
    strum::EnumString,
    strum::IntoStaticStr,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum RunRunnableSource {
    StartRequested,
    Approved,
}
