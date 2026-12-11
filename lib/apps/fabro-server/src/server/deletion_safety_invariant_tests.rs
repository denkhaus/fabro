//! The safety-table invariant lane's Rust teeth (denkhaus/work#2056):
//! the deletion-safety invariant as a PROPERTY over the whole fact
//! space the evaluator can read — the composition-class cure the
//! 2026-12-07 incidents demanded. Class-to-test map (the lane's
//! documented invariant-to-incident mapping; the board-shaped
//! properties — claim lifecycle, reap protection, park disposition —
//! ride the fixture lane at `scripts/safety-invariants-fixtures.nu`):
//!
//! - deletion safety — `deletable` implies no open `current_work_item`, no live
//!   claim, no open pull request, and no untriaged triageable observations —
//!   denkhaus/work#2055: a SUCCEEDED run with an OPEN current item read
//!   deletable because the association dimension existed in no spec; the
//!   property below fails on the pre-fix evaluator by construction (every fact
//!   shape with `open_current_work_item` must carry the blocker).
//!
//! The second test is the regression proof the item demands: a replica
//! of the PRE-FIX evaluator (the 2026-12-07 shape, minus the
//! `open_current_work_item` branch) reads the work#2055 incident facts
//! as deletable — the invariant property FAILS on that verdict — while
//! the real evaluator returns the blocker and the property holds.

use fabro_store::platform_records::ObservationState;
use fabro_types::{DeletionBlocker, PullRequestState};

use super::handler::deletion::{DeletionFacts, PullRequestFact, evaluate_deletion_blockers};

/// Every observation state the triage read model can materialize: the
/// property enumerates them so a blocker dropped for ONE state cannot
/// slip through a hand-picked fixture.
const OBSERVATION_STATES: [ObservationState; 8] = [
    ObservationState::None,
    ObservationState::Untriaged,
    ObservationState::Filed,
    ObservationState::InProgress,
    ObservationState::Closed,
    ObservationState::Reviewed,
    ObservationState::FilingBlocked,
    ObservationState::Archived,
];

/// Every pull-request fact shape the evaluator branches on.
const PULL_REQUEST_FACTS: [PullRequestFact; 5] = [
    PullRequestFact::None,
    PullRequestFact::Unknown,
    PullRequestFact::Observed(PullRequestState::Open),
    PullRequestFact::Observed(PullRequestState::Merged),
    PullRequestFact::Observed(PullRequestState::Closed),
];

/// The deletion-safety invariant (denkhaus/work#2055, ADR-0057): a run
/// the evaluator reads as DELETABLE satisfies every safety condition —
/// no open current work item, no live claim, no open or unknown pull
/// request, no untriaged or filing-blocked observation, nothing
/// published without a pull request, and no open or in-progress linked
/// item. `deletable` is the evaluator's verdict, never a restatement of
/// the facts: this is the property that fails when a blocker branch is
/// lost.
fn assert_deletion_safety(facts: &DeletionFacts) {
    let blockers = evaluate_deletion_blockers(facts);
    if !blockers.is_empty() {
        return;
    }
    assert!(!facts.run_active, "deletable with an active run: {facts:?}");
    assert!(
        !facts.human_needed,
        "deletable with a human-needed run: {facts:?}"
    );
    assert!(!facts.live_claim, "deletable with a live claim: {facts:?}");
    assert!(
        !facts.open_current_work_item,
        "deletable with an open current work item — the work#2055 shape: {facts:?}"
    );
    assert!(
        !facts.observations.contains(&ObservationState::Untriaged),
        "deletable with an untriaged observation: {facts:?}"
    );
    assert!(
        !facts
            .observations
            .contains(&ObservationState::FilingBlocked),
        "deletable with a filing-blocked observation: {facts:?}"
    );
    assert!(
        facts.open_linked_items.is_empty(),
        "deletable with an open linked item: {facts:?}"
    );
    assert_eq!(
        facts.in_progress_linked_items, 0,
        "deletable with an in-progress linked item: {facts:?}"
    );
    match facts.pull_request {
        PullRequestFact::None => assert!(
            !facts.branch_published && !facts.pull_request_creation_failed,
            "deletable with a branch published and no pull request: {facts:?}"
        ),
        PullRequestFact::Unknown | PullRequestFact::Observed(PullRequestState::Open) => {
            panic!("deletable with an open or unknown pull request: {facts:?}");
        }
        PullRequestFact::Observed(PullRequestState::Merged | PullRequestState::Closed) => {}
    }
}

/// The work#2055 PRE-FIX evaluator: the ten-branch shape as it stood on
/// 2026-12-07, minus the `open_current_work_item` branch — the
/// historical bug, kept as the regression proof's sparring partner. It
/// drifts from the live evaluator only in that one branch, and the
/// second test's assertions pin BOTH sides of that difference.
fn pre_fix_evaluate_deletion_blockers(facts: &DeletionFacts) -> Vec<DeletionBlocker> {
    let mut blockers = Vec::with_capacity(<DeletionBlocker as strum::VariantArray>::VARIANTS.len());
    if facts.run_active {
        blockers.push(DeletionBlocker::RunActive);
    }
    if facts.human_needed {
        blockers.push(DeletionBlocker::HumanNeeded);
    }
    if facts.live_claim {
        blockers.push(DeletionBlocker::LiveClaim);
    }
    if facts.observations.contains(&ObservationState::Untriaged) {
        blockers.push(DeletionBlocker::UntriagedObservations);
    }
    if facts
        .observations
        .contains(&ObservationState::FilingBlocked)
    {
        blockers.push(DeletionBlocker::FilingBlocked);
    }
    if !facts.open_linked_items.is_empty() {
        blockers.push(DeletionBlocker::OpenLinkedItems);
    }
    if facts.in_progress_linked_items > 0 {
        blockers.push(DeletionBlocker::InProgressLinkedItems);
    }
    match facts.pull_request {
        PullRequestFact::None => {
            if facts.branch_published || facts.pull_request_creation_failed {
                blockers.push(DeletionBlocker::PublishWithoutPr);
            }
        }
        PullRequestFact::Unknown | PullRequestFact::Observed(PullRequestState::Open) => {
            blockers.push(DeletionBlocker::PrOpen);
        }
        PullRequestFact::Observed(PullRequestState::Merged | PullRequestState::Closed) => {}
    }
    blockers
}

/// The deletion-safety property over EVERY fact shape the evaluator can
/// read: all boolean facts, all pull-request shapes, every observation
/// multiset of size two or less, and both linked-item counts. Exhaustive
/// by construction — a dropped blocker branch leaves a fact shape whose
/// verdict is deletable while a safety condition is violated, and this
/// test names the shape.
#[test]
fn deletion_safety_invariant_holds_over_every_fact_shape() {
    // Every observation multiset of size <= 2: empty, all singles, all
    // ordered pairs (duplicates included — a repeated state is a legal
    // board).
    let mut observation_sets: Vec<Vec<ObservationState>> = Vec::with_capacity(73);
    observation_sets.push(Vec::new());
    for a in OBSERVATION_STATES {
        observation_sets.push(vec![a]);
        for b in OBSERVATION_STATES {
            observation_sets.push(vec![a, b]);
        }
    }
    for run_active in [false, true] {
        for human_needed in [false, true] {
            for live_claim in [false, true] {
                for open_current_work_item in [false, true] {
                    for branch_published in [false, true] {
                        for pull_request_creation_failed in [false, true] {
                            for pull_request in PULL_REQUEST_FACTS {
                                for observations in &observation_sets {
                                    for open_linked_count in [0usize, 1] {
                                        let open_linked_items: Vec<
                                            fabro_types::DeletionBlockerItem,
                                        > = (open_linked_count == 0).then(Vec::new).unwrap_or_else(
                                            || {
                                                vec![fabro_types::DeletionBlockerItem {
                                                    item_key:   "denkhaus/work#1".to_string(),
                                                    item_state: "open".to_string(),
                                                }]
                                            },
                                        );
                                        for in_progress_linked_items in [0usize, 1] {
                                            let facts = DeletionFacts {
                                                run_active,
                                                human_needed,
                                                live_claim,
                                                observations: observations.clone(),
                                                open_linked_items: open_linked_items.clone(),
                                                in_progress_linked_items,
                                                open_current_work_item,
                                                pull_request,
                                                branch_published,
                                                pull_request_creation_failed,
                                                state_stale: false,
                                            };
                                            assert_deletion_safety(&facts);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    // The mirror-freshness mark never moves the blockers (the facts
    // carry it, the evaluator does not read it): the same shape must
    // evaluate identically either way.
    let mut stale = DeletionFacts {
        live_claim: true,
        ..DeletionFacts::settled()
    };
    let fresh_blockers = evaluate_deletion_blockers(&stale);
    stale.state_stale = true;
    assert_eq!(
        evaluate_deletion_blockers(&stale),
        fresh_blockers,
        "state_stale must not move the blockers"
    );
}

/// The regression proof (denkhaus/work#2056 closes-when): the invariant
/// test FAILS on the pre-fix evaluator and passes post-fix. The
/// incident facts are the work#2055 production shape — a SUCCEEDED run
/// whose `current_work_item` resolves to an OPEN item, everything else
/// clean. The pre-fix evaluator reads it deletable (the bug); the real
/// evaluator stands the blocker and the property holds.
#[test]
fn pre_fix_evaluator_reads_the_incident_board_deletable() {
    let incident = DeletionFacts {
        open_current_work_item: true,
        ..DeletionFacts::settled()
    };
    // The pre-fix verdict: deletable — the production bug of 2026-12-07.
    let pre_fix = pre_fix_evaluate_deletion_blockers(&incident);
    assert!(
        pre_fix.is_empty(),
        "the pre-fix replica must read the incident facts as deletable: {pre_fix:?}"
    );
    // So the invariant property FAILS on the pre-fix evaluator: a
    // deletable verdict standing over an open current work item is
    // exactly the violation the property exists to name.
    let pre_fix_deletable = pre_fix.is_empty();
    assert!(
        pre_fix_deletable && incident.open_current_work_item,
        "the regression proof arm lost its teeth: the pre-fix shape no longer reproduces the incident"
    );
    // The post-fix verdict: the blocker stands, and the invariant holds
    // over the incident shape.
    assert_eq!(
        evaluate_deletion_blockers(&incident),
        vec![DeletionBlocker::OpenCurrentWorkItem],
        "the real evaluator must block the incident facts"
    );
    assert_deletion_safety(&incident);
}
