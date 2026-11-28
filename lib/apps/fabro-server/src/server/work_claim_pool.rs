//! The claim pool (denkhaus/work#1488): the one bounded lane read that
//! answers "is there a work item a lap could claim". Two consumers read
//! it so their answers cannot disagree — the claim door
//! (`handler::work_items::claim_next`) and the declared fire condition
//! (`schedule_when_empty`, the `claim_pool` worklist a workflow
//! definition can declare).

use fabro_work::WorkItemStateFilter;

/// The claim pool's read parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::server) struct ClaimPoolSpec {
    /// The lane read's page size (claim_next's `limit`).
    pub(in crate::server) page:  usize,
    /// Which item states the pool enumerates.
    pub(in crate::server) state: WorkItemStateFilter,
}

/// `Open` is the claimable reality: the pool answers "is there work a lap
/// could claim", not "is there any item" — a closed item is no lap's work.
pub(in crate::server) const CLAIM_POOL: ClaimPoolSpec = ClaimPoolSpec {
    page:  50,
    state: WorkItemStateFilter::Open,
};
