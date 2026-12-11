//! The claim-hold seam (denkhaus/work#1457): the one home answering "does
//! this claim hold, and what releases it?".
//!
//! Five surfaces used to re-derive that answer independently — the
//! reconciler's verdict-driven release (ADR-0039 stage E), the grant
//! window's ledger uniqueness ("while non-terminal", the GLOSSARY wording
//! ADR-0045 supersedes), push-gate.nu, terminal_status.nu, and the
//! adjudicator fast-path park arms. This module carries the rule once;
//! the reconciler and the grant path (`claim_next`'s pool policy) consume
//! it instead of re-deriving.
//!
//! Arms, in evaluation order:
//!
//! 1. Terminal claim states (`Landed` / `Released`) hold nothing.
//! 2. An `AwaitingMerge` claim holds while its pull request is open; a refused
//!    merge verdict releases it (ADR-0039 stage E).
//! 3. A `granted`/`active` claim on a live (non-terminal) run holds by the
//!    ledger's uniqueness — the ordinary case.
//! 4. A `granted`/`active` claim on a terminal run: a refused merge verdict
//!    releases (stage E, verbatim); the park pin (work#1419, work#1448) holds a
//!    waiting run's claim against everything but its operator's disposition —
//!    post-flip (work#1908) the interview-frozen `human_needed` run; every
//!    other terminal state holds until the adjudicator verdicts.
//!
//! Across every live claim shape, a `verified` merge verdict
//! (denkhaus/work#1968) HOLDS the claim under `VerifiedAwaitingClose`: the
//! adjudicator verified the run's park, and the claim stays until the close
//! lands it — the one verdict that settles the run without releasing anything.
//!
//! The orphan grace is NOT an arm here: a claim whose run record is gone
//! releases through the reconciler's grace window, which stays where it
//! is (work_reconciler.rs). The ledger stays the authority (ADR-0032
//! decision 2) — this module is vocabulary over a claim row, never a
//! second ledger.

use fabro_types::{OrchestrationVerdict, PullRequestState, RunId, RunStatus};

use crate::store::{ClaimState, WorkClaim};

/// Why a live claim holds its work item. `None` from [`hold_reason`]
/// means the claim no longer holds and the item is free.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, strum::Display, strum::EnumString, strum::IntoStaticStr,
)]
#[strum(serialize_all = "snake_case")]
pub enum HoldReason {
    /// The owning run is still live: the ledger's uniqueness holds the
    /// item until the run ends and releases (or hands the claim on).
    RunActive,
    /// The owning run is parked (ADR-0045): a waiting state, not a
    /// terminal one. Post-flip (work#1908) this is the interview-frozen
    /// run (`human_needed`); a `blocked(parked)` park holds through the
    /// non-terminal arm below. The claim yields to nothing but the
    /// operator's disposition — never to a fresh lap's grant (the
    /// production burn on denkhaus/work#1312, runs 01M7NWYS…/01M7QB9Y…).
    ParkPinned,
    /// The owning run ended without a pull request and has no releasing
    /// verdict yet: the claim holds until the adjudicator verdicts
    /// (ADR-0039 stage E — the lock span is claim to merge-complete).
    /// The failed family is the exception (denkhaus/work#1620): a
    /// terminal-failed run with no verdict never reaches the
    /// adjudicator, so [`failed_pre_verdict`] releases it instead —
    /// this arm is the succeeded (or verdicted) run's wait.
    AdjudicationPending,
    /// The claim sits at `awaiting_merge`: an open pull request is not
    /// an available item. The merger and the closing pass land it.
    AwaitingMerge,
    /// The adjudicator verified the run's park (denkhaus/work#1968):
    /// the demand is already satisfied or its basis is stale, and the
    /// verdict HOLDS the claim until the close lands it. A refusal
    /// would release the claim before the close door could read it —
    /// this arm is what keeps `verified` distinct from `refused`.
    VerifiedAwaitingClose,
}

/// Whether this claim holds its work item, and under what name. `None`
/// releases: the item is free for a fresh grant.
#[must_use]
pub fn hold_reason(
    claim: &WorkClaim,
    run_status: RunStatus,
    merge_verdict: Option<OrchestrationVerdict>,
) -> Option<HoldReason> {
    match claim.state {
        ClaimState::Landed | ClaimState::Released => None,
        // The verified verdict holds EVERY live claim shape through the
        // close (denkhaus/work#1968): the close door reads the claim.
        _ if merge_verdict == Some(OrchestrationVerdict::Verified) => {
            Some(HoldReason::VerifiedAwaitingClose)
        }
        ClaimState::AwaitingMerge => {
            if merge_verdict == Some(OrchestrationVerdict::Refused) {
                // ADR-0039 stage E: a PR the adjudicator refused never
                // merges — the verdict releases the claim.
                None
            } else {
                Some(HoldReason::AwaitingMerge)
            }
        }
        ClaimState::Granted | ClaimState::Active => {
            if !run_status.is_terminal() {
                // The owning run is live: the ledger's uniqueness holds
                // the item (the owner park, work#1345, included — a
                // non-terminal park holds through ordinary uniqueness).
                Some(HoldReason::RunActive)
            } else if merge_verdict == Some(OrchestrationVerdict::Refused) {
                // ADR-0039 stage E, verbatim: the refused verdict
                // releases; the adjudicator rejected the run.
                None
            } else if matches!(run_status, RunStatus::HumanNeeded) {
                // The park pin (work#1419, work#1448, ADR-0045 P1): a
                // parked decision-request run is WAITING, not done — its
                // claim yields to nothing but the operator's disposition,
                // never to a fresh lap's grant.
                Some(HoldReason::ParkPinned)
            } else if failed_pre_verdict(run_status, merge_verdict) {
                // denkhaus/work#1620: a terminal-failed run with no
                // verdict never enters the adjudicator's queue, so
                // AdjudicationPending would hold this claim forever (the
                // work#1510/#1545 stranding class the planner prompt's
                // RELEASE-BEFORE-FAILED-EXIT rule papered over). The
                // reconciler's terminal-run arm releases it on its next
                // pass; a run that carries a verdict — or succeeded —
                // keeps its own arms above and below.
                None
            } else {
                // ADR-0039 stage E: any other terminal state holds until
                // the adjudicator verdicts (the lock span is claim to
                // merge-complete).
                Some(HoldReason::AdjudicationPending)
            }
        }
    }
}

/// Whether a terminal run's ending releases its claim before any
/// adjudication verdict (denkhaus/work#1620): the failed family of
/// terminal statuses (`failed`, `dead`) with no merge verdict yet. Such
/// a run never enters the adjudicator's queue, so the pending hold
/// would last forever — the reconciler's terminal-run arm releases the
/// claim with the named reason on its next pass instead. The park pin
/// (`human_needed`) and every verdicted run keep their own arms: a
/// refused verdict already releases through
/// [`hold_reason`]'s verdict arm, and an `enabled`/`parked` verdict (or
/// a succeeded run) still waits for the adjudicator.
#[must_use]
pub fn failed_pre_verdict(
    run_status: RunStatus,
    merge_verdict: Option<OrchestrationVerdict>,
) -> bool {
    merge_verdict.is_none() && matches!(run_status, RunStatus::Failed { .. } | RunStatus::Dead)
}

/// Whether a RELEASED prior claim's run still owns the item's chain
/// (denkhaus/work#2100, ADR-0039 round-1 decision 5 — the lock span is
/// claim to merge-complete): the claim ledger ends at the release, but
/// a run whose pull request still awaits the merge verdict must not
/// hand its item to a fresh lap — a new grant would re-implement work
/// that is already waiting to land. The claim pool's prior-claim arm
/// and the grant door's refusal read this seam.
///
/// Arms:
/// - only a `released` claim awaits: a live claim is the hold seam's own
///   ([`hold_reason`]), and a `landed` claim is the closing pass's input —
///   neither is this seam's.
/// - a `refused` merge verdict frees the item (the adjudicator's rejection —
///   the same release [`hold_reason`] names for live claims).
/// - an observed-merged PR frees it: the work IS in the target; the
///   landed-but-open class owns the rest.
/// - an `enabled` or `verified` verdict awaits (the merger, or the close),
///   whatever the PR evidence says.
/// - a pending verdict (`None` / `parked`) awaits exactly while PR evidence
///   stands: an observed open or closed PR, or a PR the claim row itself
///   recorded with its outcome unobserved. No PR evidence at all is the
///   misroute / stale-basis class — the item stays claimable.
#[must_use]
pub fn prior_claim_awaits_verdict(
    claim: &WorkClaim,
    merge_verdict: Option<OrchestrationVerdict>,
    pr_state: Option<PullRequestState>,
) -> bool {
    if claim.state != ClaimState::Released {
        return false;
    }
    match merge_verdict {
        Some(OrchestrationVerdict::Refused) => return false,
        Some(OrchestrationVerdict::Enabled | OrchestrationVerdict::Verified) => return true,
        None | Some(OrchestrationVerdict::Parked) => {}
    }
    match pr_state {
        Some(PullRequestState::Merged) => false,
        Some(PullRequestState::Open | PullRequestState::Closed) => true,
        None => claim.pr_url.is_some(),
    }
}

/// The push gate's blocking classification (denkhaus/work#1474, the
/// loop→core promotion of terminal_status.nu's `gate-classification`):
/// which runs are still working, and which claims hold the line. The
/// server computes it once over its own stores (the door
/// `GET /projects/{projectId}/gate-verdict`); `push-gate.nu` is a thin
/// caller that prints the verdict and fails closed on unreachability.
///
/// Inputs are the FULL run listing (every non-archived run — the door
/// drops archived rows first (the shelf exclusion, work#1952: an
/// archived run is SHELVED, never flight work), and classifies
/// terminality itself, never the server's `is_active` scoping) beside
/// the project's live claims.
///
/// Run arm: a run is active unless its status is terminal.
///
/// Claim arm — a claim blocks while its work is genuinely in flight:
/// - live states only (granted / active / awaiting_merge);
/// - a claim on an ACTIVE run blocks;
/// - a claim on a parked (`human_needed`) run does NOT block — the park is a
///   DELIBERATE hold (the same park pin [`hold_reason`] names `ParkPinned`: the
///   claim stays pinned for the GRANT window, so the item never re-claims while
///   the park stands), but a parked needs-human run is WAITING on the operator,
///   not working — counting its claim as in flight is the hold-model blind spot
///   that stranded the 2026-11-21 version-bump push (denkhaus/work#1591). The
///   verdict reports those claims in `parked` instead, so the refusal can name
///   them and the operator can disposition them directly;
/// - a claim on another terminal run (succeeded / failed / dead) does NOT
///   block: the reconciler heals it (run status is the truth; the 2026-11-13
///   incident class — an orphan claim holding the trunk for an hour with
///   nothing in flight);
/// - a claim whose run id resolves to no row of the listing (deleted run) stays
///   reconciler territory, never a block.
///
/// The nu mirror's prefix table and undecodable-row skew arm retired
/// with the promotion: run ids compare EXACTLY here (the 26-char
/// prefix compare was a wire-shape workaround over JSON strings), and
/// the server decodes its own rows — the CLI/server-skew class
/// (denkhaus/work#1833) has no local classification left to hit.
///
/// ADR-0045's waiting-family future (its P2/P3, reshaped by the
/// work#1908 flip) lands HERE alone: change the park semantics in this
/// seam and the door's tests re-run — no nu edit, no fixture battery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateVerdict {
    /// The runs still working (non-terminal), the gate's condition (a).
    pub active:   Vec<RunId>,
    /// The live claims that hold the line, the gate's condition (b).
    pub blocking: Vec<WorkClaim>,
    /// The live claims on parked (`human_needed`) runs — deliberate
    /// holds, not work in flight (denkhaus/work#1591). They do not
    /// block the push, but the verdict names them so the refusal (and
    /// the open line) can tell the operator what awaits disposition.
    pub parked:   Vec<WorkClaim>,
}

/// Classify the push gate's two conditions over the captured inputs
/// (see [`GateVerdict`] for the arms). Deterministic in input order.
#[must_use]
pub fn gate_verdict(runs: &[(RunId, RunStatus)], claims: &[WorkClaim]) -> GateVerdict {
    let active = runs
        .iter()
        .filter(|(_, status)| !status.is_terminal())
        .map(|(id, _)| *id)
        .collect();
    let mut blocking = Vec::new();
    let mut parked = Vec::new();
    for claim in claims {
        // Live states only — landed and released claims hold nothing.
        if claim.state.is_terminal() {
            continue;
        }
        let Some((_, status)) = runs.iter().find(|(id, _)| *id == claim.run_id) else {
            // No row resolves the claim's run (deleted run): the
            // reconciler's grace window owns it, never the gate.
            continue;
        };
        if matches!(status, RunStatus::HumanNeeded) {
            // A parked needs-human run is WAITING on the operator, not
            // working (denkhaus/work#1591): its claim holds the item
            // (the park pin, work#1072/#1419) but never the trunk.
            parked.push(claim.clone());
            continue;
        }
        // A live state on a live run blocks; on any other terminal
        // run it is the reconciler's to heal.
        if !status.is_terminal() {
            blocking.push(claim.clone());
        }
    }
    GateVerdict {
        active,
        blocking,
        parked,
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use fabro_types::{OrchestrationVerdict, PullRequestState, RunId, RunStatus};

    use super::{HoldReason, gate_verdict, hold_reason};
    use crate::store::{ClaimState, WorkClaim};

    fn claim(state: ClaimState) -> WorkClaim {
        WorkClaim {
            claim_id: "claim-1".to_string(),
            project_id: "fabro".to_string(),
            item_key: "denkhaus/work#1".to_string(),
            run_id: "01M7NWYS000000000000000000".parse().unwrap(),
            lane: "loop".to_string(),
            state,
            granted_at: Utc::now(),
            updated_at: Utc::now(),
            released_at: None,
            release_reason: None,
            pr_url: None,
            label_projected_at: None,
            label_cleared_at: None,
            merge_stall_escalated_at: None,
        }
    }

    fn running() -> RunStatus {
        RunStatus::Running
    }

    /// The decision-request freeze (ADR-0045; post-flip work#1908 this is
    /// the interview-waiting run): terminal, a WAITING state to the hold
    /// seam.
    fn parked() -> RunStatus {
        RunStatus::HumanNeeded
    }

    /// The post-flip park (work#1908): non-terminal, holding through the
    /// ordinary live-run arm.
    fn blocked_parked() -> RunStatus {
        RunStatus::Blocked {
            blocked_reason: fabro_types::BlockedReason::Parked,
        }
    }

    fn failed() -> RunStatus {
        RunStatus::Failed {
            reason: fabro_types::FailureReason::WorkflowError,
        }
    }

    /// THE PARK PIN (work#1419, work#1448; the production burn on
    /// denkhaus/work#1312): a live claim on a parked `human_needed` run
    /// HOLDS. The grant window must see this arm — a fresh lap's grant
    /// attempt against the parked run's item is refused, and the item
    /// never re-claims while the park stands.
    #[test]
    fn a_parked_runs_live_claim_holds_park_pinned() {
        let held = claim(ClaimState::Active);
        assert_eq!(
            hold_reason(&held, parked(), None),
            Some(HoldReason::ParkPinned),
            "the park pin: a parked run's live claim holds"
        );
        assert_eq!(
            hold_reason(&held, parked(), Some(OrchestrationVerdict::Parked)),
            Some(HoldReason::ParkPinned),
            "the parked verdict is the park's own echo, still a hold"
        );
        let granted = claim(ClaimState::Granted);
        assert_eq!(
            hold_reason(&granted, parked(), None),
            Some(HoldReason::ParkPinned),
            "a not-yet-activated claim pins the same way"
        );
    }

    /// The post-flip park (work#1908): `blocked(parked)` is non-terminal,
    /// so its live claim holds through ordinary uniqueness (RunActive) —
    /// the same protection the owner park (work#1345) rides.
    /// The verified verdict holds the claim THROUGH the close
    /// (denkhaus/work#1968): the park pin yields to a refusal, so the
    /// settling verdict must not be the refusal — a `verified` claim on
    /// a parked `human_needed` run, on a failed run, and on a run at
    /// `awaiting_merge` all hold under their own name, and only the
    /// close (the item closing) releases them.
    #[test]
    fn a_verified_verdict_holds_the_claim_through_the_close() {
        let held = claim(ClaimState::Active);
        assert_eq!(
            hold_reason(&held, parked(), Some(OrchestrationVerdict::Verified)),
            Some(HoldReason::VerifiedAwaitingClose),
            "the park pin yields to a refusal only: verified keeps the claim"
        );
        assert_eq!(
            hold_reason(&held, failed(), Some(OrchestrationVerdict::Verified)),
            Some(HoldReason::VerifiedAwaitingClose),
            "a terminal run's verified claim holds for the close"
        );
        let awaiting = claim(ClaimState::AwaitingMerge);
        assert_eq!(
            hold_reason(&awaiting, failed(), Some(OrchestrationVerdict::Verified)),
            Some(HoldReason::VerifiedAwaitingClose),
            "an awaiting-merge claim holds under the verified verdict too"
        );
        assert_eq!(
            hold_reason(&held, parked(), Some(OrchestrationVerdict::Refused)),
            None,
            "the refused verdict still releases: the two verdicts differ here"
        );
    }

    #[test]
    fn a_blocked_parked_runs_live_claim_holds_run_active() {
        let held = claim(ClaimState::Active);
        assert_eq!(
            hold_reason(&held, blocked_parked(), None),
            Some(HoldReason::RunActive),
            "the non-terminal park holds through ordinary uniqueness"
        );
    }

    /// ADR-0039 stage E, verbatim: a terminal run WITHOUT a pull request
    /// whose merge verdict is refused RELEASES its claim; any other
    /// verdict holds (the no-verdict case has its own work#1620 arm —
    /// see `a_terminal_failed_run_without_a_verdict_releases`).
    #[test]
    fn a_refused_verdict_releases_and_every_other_verdict_holds() {
        let held = claim(ClaimState::Active);
        assert_eq!(
            hold_reason(&held, failed(), Some(OrchestrationVerdict::Refused)),
            None,
            "stage E: the refused verdict releases"
        );
        assert_eq!(
            hold_reason(&held, failed(), Some(OrchestrationVerdict::Parked)),
            Some(HoldReason::AdjudicationPending),
            "stage E: an open operator escalation holds"
        );
        assert_eq!(
            hold_reason(&held, failed(), Some(OrchestrationVerdict::Enabled)),
            Some(HoldReason::AdjudicationPending),
            "stage E: an approved-but-unlanded verdict holds"
        );
        let succeeded = RunStatus::Succeeded {
            reason: fabro_types::SuccessReason::Completed,
        };
        assert_eq!(
            hold_reason(&held, succeeded, Some(OrchestrationVerdict::Refused)),
            None,
            "the release rule is verdict-driven, not failure-driven"
        );
        assert_eq!(
            hold_reason(&held, succeeded, None),
            Some(HoldReason::AdjudicationPending),
            "a succeeded run without a verdict still waits for the adjudicator"
        );
    }

    /// denkhaus/work#1620 (the loop→core promotion of the planner
    /// prompt's RELEASE-BEFORE-FAILED-EXIT rule): a terminal-FAILED run
    /// with NO verdict yet releases — the failed family never enters
    /// the adjudicator's queue, so the stage-E pending hold was a
    /// forever-hold (the work#1510/#1545 stranding class). `dead` is
    /// the family's escape-hatch member; a verdicted run and a
    /// succeeded run keep the stage-E arms.
    #[test]
    fn a_terminal_failed_run_without_a_verdict_releases() {
        assert_eq!(
            hold_reason(&claim(ClaimState::Granted), failed(), None),
            None,
            "the granted claim releases at the failed ending pre-verdict"
        );
        assert_eq!(
            hold_reason(&claim(ClaimState::Active), failed(), None),
            None,
            "the activated claim releases the same way"
        );
        assert_eq!(
            hold_reason(&claim(ClaimState::Granted), RunStatus::Dead, None),
            None,
            "the dead ending (the escape hatch) is the failed family too"
        );
        // Verdicts keep their stage-E arms: the family's release is the
        // NO-verdict case alone.
        assert_eq!(
            hold_reason(
                &claim(ClaimState::Granted),
                failed(),
                Some(OrchestrationVerdict::Enabled)
            ),
            Some(HoldReason::AdjudicationPending),
            "an approved-but-unlanded verdict still holds the failed run's claim"
        );
        assert_eq!(
            hold_reason(
                &claim(ClaimState::Granted),
                failed(),
                Some(OrchestrationVerdict::Parked)
            ),
            Some(HoldReason::AdjudicationPending),
            "an open operator escalation still holds the failed run's claim"
        );
    }

    /// The soft-stop park (work#1995, operator grill 2026-12-06): a soft
    /// stop parks `blocked(soft_stop)` on the FIRST strike — non-terminal,
    /// so its claim holds through ordinary uniqueness (RunActive) and the
    /// claimed item stays out of the pool while parked. The former
    /// terminal `failed / soft_stop` ending — the pre-verdict release
    /// (work#1774's incident, work#1620's rule) — was the
    /// release-and-reclaim treadmill itself (the live burn: run
    /// 01M95Q192XN399QK495Y8F28E6 on work#1542): the item freed, the next
    /// lap re-claimed it, the same wall repeated. No soft_stop arm
    /// remains in the hold seam — the reconciler's soft-stop park door
    /// (work#2091) releases the parked claim instead, so the pin here
    /// spans only the gap between the park and the reconciler's next
    /// pass, never a human's manual release.
    #[test]
    fn a_soft_stop_park_pins_the_claim_through_uniqueness() {
        let soft_stop = RunStatus::Blocked {
            blocked_reason: fabro_types::BlockedReason::SoftStop,
        };
        let granted = claim(ClaimState::Granted);
        assert_eq!(
            hold_reason(&granted, soft_stop, None),
            Some(HoldReason::RunActive),
            "the soft-stop park holds the granted claim: the item cannot re-claim"
        );
        assert_eq!(
            hold_reason(&claim(ClaimState::Active), soft_stop, None),
            Some(HoldReason::RunActive),
            "the soft-stop park holds the activated claim the same way"
        );
        assert_eq!(
            hold_reason(&granted, soft_stop, Some(OrchestrationVerdict::Parked)),
            Some(HoldReason::RunActive),
            "an open operator escalation holds the soft-stopped run's claim too"
        );
    }

    /// A live run's claim holds by the ledger's uniqueness — the ordinary
    /// case the grant window's "while non-terminal" used to name.
    #[test]
    fn a_live_runs_claim_holds_by_uniqueness() {
        let held = claim(ClaimState::Granted);
        assert_eq!(
            hold_reason(&held, running(), None),
            Some(HoldReason::RunActive)
        );
        let blocked = RunStatus::Blocked {
            blocked_reason: fabro_types::BlockedReason::OwnerPending,
        };
        assert_eq!(
            hold_reason(&held, blocked, None),
            Some(HoldReason::RunActive),
            "the owner park (work#1345) is non-terminal: ordinary uniqueness holds"
        );
    }

    /// An `awaiting_merge` claim holds while the PR is open; the refused
    /// verdict releases it (the reconciler's AwaitingMerge arm, stage E).
    #[test]
    fn an_awaiting_merge_claim_holds_until_the_verdict_refuses() {
        let mut held = claim(ClaimState::AwaitingMerge);
        held.pr_url = Some("https://github.com/denkhaus/fabro/pull/1".to_string());
        assert_eq!(
            hold_reason(&held, failed(), None),
            Some(HoldReason::AwaitingMerge)
        );
        assert_eq!(
            hold_reason(&held, failed(), Some(OrchestrationVerdict::Refused)),
            None,
            "a PR the adjudicator refused never merges: the verdict releases"
        );
    }

    /// Terminal claim states hold nothing — the item is free.
    #[test]
    fn terminal_claim_states_hold_nothing() {
        for state in [ClaimState::Landed, ClaimState::Released] {
            assert_eq!(hold_reason(&claim(state), failed(), None), None);
        }
    }

    /// A claim on a given run, for the gate classification tests.
    fn claim_on_run(state: ClaimState, run_id: RunId) -> WorkClaim {
        let mut held = claim(state);
        held.run_id = run_id;
        held
    }

    fn entry(run_id: RunId, status: RunStatus) -> (RunId, RunStatus) {
        (run_id, status)
    }

    /// A valid 26-char ULID from a Crockford-safe tag (I, L, O and U are
    /// not ULID alphabet), zero-padded.
    fn rid(tag: &str) -> RunId {
        let mut raw = tag.to_string();
        while raw.len() < 26 {
            raw.push('0');
        }
        raw.parse().unwrap()
    }

    fn parked_id() -> RunId {
        rid("PARKED")
    }

    fn live_id() -> RunId {
        rid("ACT10N")
    }

    fn done_id() -> RunId {
        rid("D0NE")
    }

    fn ghost_id() -> RunId {
        rid("GH0ST")
    }

    /// The gate's run arm: a live run is active; a parked run is not
    /// (terminal_not_blocking, work#1446 — a parked run never blocks
    /// pushes BY ITSELF).
    #[test]
    fn gate_run_arm_classifies_terminality_itself() {
        let verdict = gate_verdict(
            &[
                entry(live_id(), running()),
                entry(parked_id(), parked()),
                entry(done_id(), failed()),
            ],
            &[],
        );
        assert_eq!(
            verdict.active,
            vec![live_id()],
            "only the live run is active"
        );
        assert!(verdict.blocking.is_empty());
        // The post-flip park (work#1908): `blocked(parked)` is
        // non-terminal — an active run through the run arm.
        let verdict = gate_verdict(&[entry(parked_id(), blocked_parked())], &[]);
        assert_eq!(verdict.active, vec![parked_id()]);
    }

    /// The gate's claim arm does NOT pin the park (denkhaus/work#1591):
    /// a live claim on a parked `human_needed` run is a deliberate hold,
    /// not work in flight — it lands in `parked`, never `blocking`; the
    /// parked run without a claim stays quiet the same way. The claim
    /// itself still holds for the GRANT window (`hold_reason` pins it).
    #[test]
    fn gate_claim_arm_parks_needs_human_claims_instead_of_blocking() {
        let held = claim_on_run(ClaimState::Active, parked_id());
        let verdict = gate_verdict(&[entry(parked_id(), parked())], std::slice::from_ref(&held));
        assert_eq!(verdict.active, Vec::<RunId>::new());
        assert!(
            verdict.blocking.is_empty(),
            "a parked needs-human claim never blocks the trunk"
        );
        assert_eq!(
            verdict.parked,
            vec![held],
            "the parked claim is named instead"
        );
        let verdict = gate_verdict(&[entry(parked_id(), parked())], &[]);
        assert!(verdict.blocking.is_empty());
        assert!(verdict.parked.is_empty());
        // Any live claim state rides the parked arm the same way.
        for state in [ClaimState::Granted, ClaimState::AwaitingMerge] {
            let verdict = gate_verdict(&[entry(parked_id(), parked())], &[claim_on_run(
                state,
                parked_id(),
            )]);
            assert!(verdict.blocking.is_empty(), "{state:?} parks, never blocks");
            assert_eq!(verdict.parked.len(), 1, "{state:?} is named in parked");
        }
        // The park pin itself stays for the grant window: the claim
        // still holds its item against a fresh lap's grant.
        assert_eq!(
            hold_reason(&claim(ClaimState::Active), parked(), None),
            Some(HoldReason::ParkPinned),
            "the gate change never weakens the grant-window pin"
        );
    }

    /// A live run blocks through both arms — work genuinely in flight.
    #[test]
    fn gate_blocks_on_live_run_work() {
        let held = claim_on_run(ClaimState::Granted, live_id());
        let verdict = gate_verdict(&[entry(live_id(), running())], std::slice::from_ref(&held));
        assert_eq!(verdict.active, vec![live_id()]);
        assert_eq!(verdict.blocking, vec![held]);
    }

    /// Terminal-run orphan claims are the RECONCILER's to heal, never
    /// the gate's to wait on (the 2026-11-13 incident class).
    #[test]
    fn gate_leaves_terminal_orphans_to_the_reconciler() {
        let succeeded = RunStatus::Succeeded {
            reason: fabro_types::SuccessReason::Completed,
        };
        let dead = RunStatus::Dead;
        for status in [failed(), succeeded, dead] {
            let verdict = gate_verdict(&[entry(done_id(), status)], &[claim_on_run(
                ClaimState::Granted,
                done_id(),
            )]);
            assert!(
                verdict.blocking.is_empty(),
                "an orphan claim on a {status:?} run is the reconciler's"
            );
        }
        // A claim whose run id resolves to no row (deleted run) is
        // reconciler territory too — never a block.
        let verdict = gate_verdict(&[entry(done_id(), failed())], &[claim_on_run(
            ClaimState::Granted,
            ghost_id(),
        )]);
        assert!(
            verdict.blocking.is_empty(),
            "a claim on an unresolvable run id does not block"
        );
    }

    /// Terminal claim states never block the gate — the item is free.
    #[test]
    fn gate_terminal_claim_states_never_block() {
        for state in [ClaimState::Landed, ClaimState::Released] {
            let verdict = gate_verdict(&[entry(live_id(), running())], &[claim_on_run(
                state,
                live_id(),
            )]);
            assert!(
                verdict.blocking.is_empty(),
                "{state:?} holds nothing at the gate"
            );
        }
    }

    // ---- The prior-claim chain lock (denkhaus/work#2100) ------------

    /// A released prior claim whose run carries PR evidence and a
    /// pending verdict: the chain still owns the item. An open PR is
    /// the incident's shape; a closed PR without a verdict still waits
    /// for one (the acceptance fold's own wording); a PR link on the
    /// claim row with the outcome unobserved is evidence too.
    fn released_claim_with_pr() -> WorkClaim {
        let mut row = claim(ClaimState::Released);
        row.release_reason = Some("run failed pre-verdict".to_string());
        row.pr_url = Some("https://github.com/denkhaus/fabro/pull/901".to_string());
        row
    }

    fn released_claim_without_pr() -> WorkClaim {
        let mut row = claim(ClaimState::Released);
        row.release_reason = Some("misroute".to_string());
        row
    }

    #[test]
    fn a_released_claim_with_pr_evidence_and_a_pending_verdict_awaits() {
        let row = released_claim_with_pr();
        for pr in [
            Some(PullRequestState::Open),
            Some(PullRequestState::Closed),
            None,
        ] {
            assert!(
                super::prior_claim_awaits_verdict(&row, None, pr),
                "pending verdict, PR state {pr:?}: the chain owns the item"
            );
        }
        assert!(
            super::prior_claim_awaits_verdict(
                &row,
                Some(OrchestrationVerdict::Parked),
                Some(PullRequestState::Open)
            ),
            "an open operator escalation is an unsettled verdict: still awaiting"
        );
    }

    #[test]
    fn a_refused_verdict_or_a_merged_pr_frees_the_released_prior_claim() {
        let row = released_claim_with_pr();
        for pr in [Some(PullRequestState::Open), None] {
            assert!(
                !super::prior_claim_awaits_verdict(&row, Some(OrchestrationVerdict::Refused), pr),
                "refused verdict, PR state {pr:?}: the adjudicator's rejection frees the item"
            );
        }
        assert!(
            !super::prior_claim_awaits_verdict(&row, None, Some(PullRequestState::Merged)),
            "integration evidence: the landed-but-open class owns it, never a fresh grant"
        );
    }

    #[test]
    fn an_enabled_or_verified_verdict_awaits_the_chain_without_pr_evidence() {
        let row = released_claim_without_pr();
        assert!(
            super::prior_claim_awaits_verdict(&row, Some(OrchestrationVerdict::Enabled), None),
            "an approved-but-unlanded verdict holds the chain (the hold seam's own arm)"
        );
        assert!(
            super::prior_claim_awaits_verdict(&row, Some(OrchestrationVerdict::Verified), None),
            "the verified park holds for the close"
        );
    }

    #[test]
    fn no_pr_evidence_and_a_pending_verdict_is_the_misroute_class() {
        let row = released_claim_without_pr();
        assert!(
            !super::prior_claim_awaits_verdict(&row, None, None),
            "a misroute release stays claimable for other runs (work#1186 pin)"
        );
    }

    #[test]
    fn live_and_landed_claims_never_take_the_prior_await_arm() {
        for state in [
            ClaimState::Granted,
            ClaimState::Active,
            ClaimState::AwaitingMerge,
            ClaimState::Landed,
        ] {
            let mut row = claim(state);
            row.pr_url = Some("https://github.com/denkhaus/fabro/pull/901".to_string());
            assert!(
                !super::prior_claim_awaits_verdict(&row, None, Some(PullRequestState::Open)),
                "{state:?} is the hold seam's or the closing pass's, never this seam's"
            );
        }
    }
}
