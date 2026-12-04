//! The delete door's authority (ADR-0057, denkhaus/work#1843): a pure
//! evaluator of a run's deletion blockers over gathered facts, the
//! gatherer that reads those facts from the stores, and the chain-state
//! cleanup a successful delete performs.
//!
//! Three pieces, kept apart so the indicator (denkhaus/work#1842) can
//! reuse the decision without the display and without a third copy of
//! the rule:
//!
//! - [`DeletionBlocker`] — the nine fixed codes, in their fixed order.
//! - [`evaluate_deletion_blockers`] — PURE: facts in, blockers out. No I/O, no
//!   clock but the one the caller passes. The run list, the detail view and
//!   every delete door answer "is this run deletable" through this one
//!   function.
//! - [`deletion_blockers_of`] — the gatherer: reads the run's records, its
//!   materialized triage states, its direct links, the linked items'
//!   materialized view rows and the claim ledger, and hands the facts to the
//!   evaluator. It never calls the forge (ADR-0050: the materialized tracker
//!   view is the read; a foreign close the view has not seen keeps the item
//!   blocking until a refresh — the conservative side is the safe one for a
//!   delete).
//!
//! Fail-closed: a read the gatherer cannot complete refuses the delete
//! with an error, never with an empty blocker list.

use std::collections::{HashMap, HashSet};

use axum::http::StatusCode;
use fabro_store::platform_records::{
    ObservationTriageState, PlatformRecord, PlatformRecordKind, RunBranchPublishOutcome,
};
use fabro_types::{PullRequestState, RunId, RunStatus};

use super::super::AppState;
use crate::error::ApiError;
use crate::server::run_records;

/// The refusal's error code: the run stands under at least one
/// deletion blocker; the codes are in the entry's `meta.deletion_blockers`.
pub(in crate::server) const RUN_NOT_DELETABLE_CODE: &str = "run_not_deletable";

/// The nine deletion blockers of ADR-0057, in the order a refusal
/// names them (declaration order is the wire order).
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    strum::Display,
    strum::EnumString,
    strum::IntoStaticStr,
    strum::VariantArray,
)]
#[strum(serialize_all = "snake_case")]
pub(in crate::server) enum DeletionBlocker {
    /// The run is not terminal.
    RunActive,
    /// The run waits for a human answer.
    HumanNeeded,
    /// The run holds a claim in state granted or active.
    LiveClaim,
    /// A record's derived triage state is `untriaged`.
    UntriagedObservations,
    /// A record's derived triage state is `filing_blocked`.
    FilingBlocked,
    /// A directly linked item is open.
    OpenLinkedItems,
    /// A directly linked item is being worked.
    InProgressLinkedItems,
    /// The run's pull request is open, or its state is unknown.
    PrOpen,
    /// The run published a branch, or its pull request creation failed,
    /// and has no pull request.
    PublishWithoutPr,
}

/// The run's pull request as the evaluator reads it. Three states, not
/// an `Option<Option<_>>`: no pull request passes the pull request
/// condition and hands over to the publish condition; an unknown state
/// counts as open (ADR-0057 decision 2).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(in crate::server) enum PullRequestFact {
    /// The run has no pull request.
    #[default]
    None,
    /// The run has a pull request whose outcome no writer observed.
    Unknown,
    /// The run has a pull request with the observed outcome.
    Observed(PullRequestState),
}

/// What the gatherer learned about one run, as plain data: everything
/// the evaluator needs and nothing it does not.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(in crate::server) struct DeletionFacts {
    /// The run's status is active (not terminal, not `removing`).
    pub(in crate::server) run_active:                   bool,
    /// The run's status is `human_needed`.
    pub(in crate::server) human_needed:                 bool,
    /// The run holds a claim in state granted or active.
    pub(in crate::server) live_claim:                   bool,
    /// Every observation record's materialized triage state.
    /// Every observation record's materialized triage state
    /// ([`ObservationTriageState`], work#1385).
    pub(in crate::server) observations:                 Vec<ObservationTriageState>,
    /// The number of DISTINCT directly linked items that are open and
    /// not worked.
    pub(in crate::server) open_linked_items:            usize,
    /// The number of DISTINCT directly linked items that are worked by
    /// a live claim (any run's).
    pub(in crate::server) in_progress_linked_items:     usize,
    /// The run's pull request: absent, present with an unobserved
    /// state, or present with the observed state.
    pub(in crate::server) pull_request:                 PullRequestFact,
    /// The run's `run.branch_published` record carries `Published`.
    pub(in crate::server) branch_published:             bool,
    /// The run's pull request creation is recorded as failed.
    pub(in crate::server) pull_request_creation_failed: bool,
}

#[cfg(test)]
impl DeletionFacts {
    /// A run with no blocker standing on it: terminal, no claim, no
    /// records, no links, no pull request, nothing published.
    #[must_use]
    pub(in crate::server) fn settled() -> Self {
        Self::default()
    }
}

/// Evaluate a run's deletion blockers from its facts. PURE.
///
/// A record is settled when its derived triage state is `closed` or
/// `reviewed`; every other state blocks through one of the two record
/// blockers (the `filed` and `in_progress` states are named by the
/// item-state blockers instead, so a record linked to a closed item
/// passes even if its own materialized state still reads `filed`).
/// Only DIRECTLY linked items count: the run protects its records while
/// a linked item is open; a later run working that item protects its
/// own reasons in turn (ADR-0057 decision 3).
///
/// A run without a pull request passes the pull request condition; a
/// run with a pull request whose state is unknown or open does not. A
/// run that published a branch, or whose pull request creation failed,
/// and has no pull request, blocks. The codes come back in
/// [`DeletionBlocker`]'s declaration order.
#[must_use]
pub(in crate::server) fn evaluate_deletion_blockers(facts: &DeletionFacts) -> Vec<DeletionBlocker> {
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
    if facts
        .observations
        .contains(&ObservationTriageState::Untriaged)
    {
        blockers.push(DeletionBlocker::UntriagedObservations);
    }
    if facts
        .observations
        .contains(&ObservationTriageState::FilingBlocked)
    {
        blockers.push(DeletionBlocker::FilingBlocked);
    }
    if facts.open_linked_items > 0 {
        blockers.push(DeletionBlocker::OpenLinkedItems);
    }
    if facts.in_progress_linked_items > 0 {
        blockers.push(DeletionBlocker::InProgressLinkedItems);
    }
    match facts.pull_request {
        // No pull request: the pull request condition passes, and the
        // publish condition asks whether a branch went out without one.
        PullRequestFact::None => {
            if facts.branch_published || facts.pull_request_creation_failed {
                blockers.push(DeletionBlocker::PublishWithoutPr);
            }
        }
        // Unknown counts as open.
        PullRequestFact::Unknown | PullRequestFact::Observed(PullRequestState::Open) => {
            blockers.push(DeletionBlocker::PrOpen);
        }
        PullRequestFact::Observed(PullRequestState::Merged | PullRequestState::Closed) => {}
    }
    blockers
}

/// Gather a run's deletion facts from the stores and evaluate them.
/// The delete doors call this; the indicator (denkhaus/work#1842) can
/// call it for a page of runs through [`deletion_facts_of`] instead.
/// Fail-closed: a failed read is an error, never an empty list.
pub(in crate::server) async fn deletion_blockers_of(
    state: &AppState,
    run_id: &RunId,
) -> Result<Vec<DeletionBlocker>, ApiError> {
    Ok(evaluate_deletion_blockers(
        &deletion_facts_of(state, run_id).await?,
    ))
}

/// The gatherer's error mapping: a curated public message (the store
/// error never reaches the wire) and the full cause in the log.
fn read_failed(run_id: &RunId, what: &str, err: &dyn std::fmt::Display) -> ApiError {
    tracing::error!(
        run_id = %run_id,
        error = %err,
        "delete check: reading the run's facts failed"
    );
    ApiError::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("reading the run's {what} for the delete check failed"),
    )
}

/// The gatherer: one run's [`DeletionFacts`] from the stores. No forge
/// call — the linked items' states come from the materialized tracker
/// view (ADR-0050). A linked item the view has never seen counts as
/// OPEN: an item is known closed only when the view says so.
pub(in crate::server) async fn deletion_facts_of(
    state: &AppState,
    run_id: &RunId,
) -> Result<DeletionFacts, ApiError> {
    let summary = state
        .stores
        .run_summaries
        .get(run_id, chrono::Utc::now())
        .await
        .map_err(|err| read_failed(run_id, "row", &err))?
        .ok_or_else(|| ApiError::not_found(format!("Run {run_id} not found.")))?;
    // The managed run's status is the live truth; the summary row is
    // rewritten by a projection pass that lags the finish. A run this
    // process holds settles at its managed status, as the delete
    // always judged it; a run this process does not hold (after a
    // restart, or a worker-held run) is judged by its row.
    let status = state
        .runs
        .lock()
        .ok()
        .and_then(|runs| runs.get(run_id).map(|managed_run| managed_run.status))
        .unwrap_or(summary.lifecycle.status);
    let projection = run_records::projection(state, *run_id)
        .await
        .map_err(|err| read_failed(run_id, "projection", &err));

    // A run whose projection cannot be loaded is not deletable on the
    // door's say-so: the pull request facts are unknown, and unknown is
    // the blocking side.
    let projection = match projection {
        Ok(projection) => projection,
        Err(error) => return Err(error),
    };

    let records = state
        .stores
        .run_summaries
        .platform_records()
        .read_kind(run_id, PlatformRecordKind::ObservationRecorded)
        .await
        .map_err(|err| read_failed(run_id, "observation records", &err))?;
    // The archive freeze (work#1372): the operator archive IS a review
    // decision, so the derivation the door runs reads the run's archive
    // stamp too — an archived run's linkless records are reviewed, not
    // untriaged, and do not block the delete.
    let run_archived = super::observation_triage::run_is_archived(state, run_id).await;
    let mut triage: HashMap<u64, ObservationTriageState> = state
        .stores
        .run_summaries
        .platform_records()
        .observation_triage_states_for_run(run_id)
        .await
        .map_err(|err| read_failed(run_id, "triage states", &err))?
        .into_iter()
        .collect();
    let decisions: HashMap<u64, (String, i64)> = state
        .work_store()
        .decisions_for_run(run_id)
        .await
        .map_err(|err| read_failed(run_id, "triage decisions", &err))?
        .into_iter()
        .map(|decision| {
            (
                decision.seq,
                (decision.decision, decision.decided_at.timestamp_millis()),
            )
        })
        .collect();
    let links = state
        .work_store()
        .linked_items_for_run(run_id)
        .await
        .map_err(|err| read_failed(run_id, "observation links", &err))?;
    let observations = records
        .iter()
        .map(|record| {
            triage.remove(&record.seq).unwrap_or_else(|| {
                // A record the read model never saw derives with the
                // rule the write doors run: a link makes it filed (the
                // item's live state is the item blocker's to name),
                // linkless the decision decides.
                let linked: [Option<super::observation_triage::LinkedItemState>; 1] =
                    [super::observation_triage::LinkedItemState::Open.into()];
                let item_states: &[Option<super::observation_triage::LinkedItemState>] =
                    if links.iter().any(|link| link.seq == record.seq) {
                        &linked
                    } else {
                        &[]
                    };
                super::observation_triage::derive_triage(
                    item_states,
                    decisions
                        .get(&record.seq)
                        .map(|(decision, decided_at_ms)| (decision.as_str(), *decided_at_ms)),
                    chrono::Utc::now().timestamp_millis(),
                    run_archived,
                )
            })
        })
        .collect();

    // Only DIRECTLY linked items count (ADR-0057 decision 3).
    let mut distinct: Vec<(String, String)> = links
        .iter()
        .map(|link| (link.project_id.clone(), link.item_key.clone()))
        .collect();
    distinct.sort();
    distinct.dedup();
    // A live claim outranks the view's state, as the triage derivation
    // ranks it: an item a run is working is in progress whatever the
    // view last saw.
    let claimed_items: HashSet<(String, String)> = state
        .work_store()
        .live_claims_for_items(&distinct)
        .await
        .map_err(|err| read_failed(run_id, "claim ledger", &err))?
        .into_iter()
        .map(|claim| (claim.project_id, claim.item_key))
        .collect();
    let mut open_linked_items = 0;
    let mut in_progress_linked_items = 0;
    for item in &distinct {
        if claimed_items.contains(item) {
            in_progress_linked_items += 1;
            continue;
        }
        let view = state
            .stores
            .work_item_views
            .get(&item.0, &item.1)
            .await
            .map_err(|err| read_failed(run_id, "materialized item view", &err))?;
        let closed = view.is_some_and(|view| view.item.state == "closed");
        if !closed {
            open_linked_items += 1;
        }
    }

    let branch_records = state
        .stores
        .run_summaries
        .platform_records()
        .read_kind(run_id, PlatformRecordKind::RunBranchPublished)
        .await
        .map_err(|err| read_failed(run_id, "publish records", &err))?;
    let branch_published = branch_records.iter().any(|record| {
        matches!(
            &record.record,
            PlatformRecord::RunBranchPublished(published) if published.outcome
                == RunBranchPublishOutcome::Published
        )
    });

    // The pull request link as the run's summary row carries it (the row
    // is written from the projection): its state is absent until a
    // writer observed it — unknown, which counts as open.
    let pull_request = match summary.pull_request.as_ref() {
        None => PullRequestFact::None,
        Some(link) => match link.state {
            None => PullRequestFact::Unknown,
            Some(state) => PullRequestFact::Observed(state),
        },
    };
    let pull_request_creation_failed = projection.as_ref().is_some_and(|projection| {
        projection
            .pull_request_creation
            .as_ref()
            .is_some_and(|creation| {
                creation.status == fabro_types::PullRequestCreationStatus::Failed
            })
    });

    Ok(DeletionFacts {
        // A row in `removing` is a delete already admitted and left
        // stuck — the reaper finishes it; it is not a running run.
        run_active: status.requires_force_to_delete(),
        human_needed: status == RunStatus::HumanNeeded,
        live_claim: state
            .work_store()
            .active_claim_for_run(run_id)
            .await
            .map_err(|err| read_failed(run_id, "run claim", &err))?
            .is_some_and(|claim| {
                matches!(
                    claim.state,
                    fabro_work::ClaimState::Granted | fabro_work::ClaimState::Active
                )
            }),
        observations,
        open_linked_items,
        in_progress_linked_items,
        pull_request,
        branch_published,
        pull_request_creation_failed,
    })
}

/// Remove the chain state that names the run's records: observation
/// links, triage decisions and the materialized triage state. Claim
/// rows stay as released history; the run tombstone stays. Called by
/// the delete door in the same operation as the record delete.
pub(in crate::server) async fn delete_run_chain_state(
    state: &AppState,
    run_id: &RunId,
) -> Result<(), ApiError> {
    state
        .work_store()
        .delete_observation_chain_state_for_run(run_id)
        .await
        .map_err(|err| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("removing the run's observation links failed: {err}"),
            )
        })?;
    state
        .stores
        .run_summaries
        .platform_records()
        .delete_observation_triage_states_for_run(run_id)
        .await
        .map_err(|err| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("removing the run's triage states failed: {err}"),
            )
        })?;
    Ok(())
}

/// Build the refusal: a 409 whose entry carries `run_not_deletable` and
/// the codes in `meta.deletion_blockers`.
pub(in crate::server) fn not_deletable_error(
    run_id: &RunId,
    blockers: &[DeletionBlocker],
) -> ApiError {
    let codes: Vec<serde_json::Value> = blockers
        .iter()
        .map(|blocker| serde_json::Value::String(blocker.to_string()))
        .collect();
    let detail = format!(
        "run {} is not deletable: {}",
        run_id,
        blockers
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    );
    ApiError::with_code_and_meta(
        StatusCode::CONFLICT,
        detail,
        RUN_NOT_DELETABLE_CODE,
        serde_json::Map::from_iter([
            ("deletable".to_string(), serde_json::Value::Bool(false)),
            (
                "deletion_blockers".to_string(),
                serde_json::Value::Array(codes),
            ),
        ]),
    )
}
