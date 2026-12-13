//! The delete door's authority (ADR-0057, denkhaus/work#1843): a pure
//! evaluator of a run's deletion blockers over gathered facts, the
//! gatherer that reads those facts from the stores, and the chain-state
//! cleanup a successful delete performs.
//!
//! Three pieces, kept apart so the indicator (denkhaus/work#1842) can
//! reuse the decision without the display and without a third copy of
//! the rule:
//!
//! - [`DeletionBlocker`] — the ten fixed codes, in their fixed order.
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

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use axum::http::StatusCode;
use fabro_store::platform_records::{
    ObservationState, PlatformRecord, PlatformRecordKind, RunBranchPublishOutcome,
};
use fabro_types::{
    DeletionBlocker, DeletionBlockerDetail, DeletionBlockerItem, PullRequestState, RunId, RunStatus,
};
use tokio::process::Command;
use tokio::time::timeout;

use super::super::{AppState, git_work_dir, run_publish};
use crate::error::ApiError;
use crate::run_files_fallback::redact;
use crate::server::run_records;

/// The refusal's error code: the run stands under at least one
/// deletion blocker; the codes are in the entry's `meta.deletion_blockers`.
pub(in crate::server) const RUN_NOT_DELETABLE_CODE: &str = "run_not_deletable";

/// The mirror-freshness threshold of the deletion verdict's trust mark
/// (ADR-0057): a directly linked item's materialized view row last
/// fetched further back than this makes the run's verdict state-stale —
/// a foreign move (a close, a reopen) the mirror has not yet seen could
/// change the verdict. The mark never moves the blockers themselves:
/// the SAME verdict, only the confidence flag differs. 24 hours — the
/// mirror's catch-up window; a row younger than this is fresh.
pub(in crate::server) const LINKED_ITEM_STATE_STALE_AFTER_MS: i64 = 24 * 60 * 60 * 1000;

// The deletion blockers of ADR-0057 (the current-item code from
// denkhaus/work#2055) live in the shared product
// vocabulary (`fabro_types::DeletionBlocker`, imported above) so the run
// summary's `deletion_blockers` field, the generated API type and this
// door name the same codes in the same order — declaration order is the
// wire order, and the indicator (denkhaus/work#1842) reuses the type
// verbatim.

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
    /// Every observation record's triage state AS THE DELETION SURFACES
    /// READ IT ([`ObservationState`], work#1385): the materialized state
    /// (or the write doors' derivation when the read model has no row),
    /// EXCEPT that an archived run's records read the terminal `archived`
    /// state (work#1926 — the read-time archive rule of work#1372,
    /// extended to the delete verdict): the operator's archive decision
    /// IS a review decision, so it settles every record whatever state
    /// materialized before the archive.
    pub(in crate::server) observations:                 Vec<ObservationState>,
    /// The DISTINCT directly linked items that are open and not worked
    /// (work#2120): the concrete evidence behind the
    /// [`DeletionBlocker::OpenLinkedItems`] code — each with the state
    /// the evaluator read (the view's state, or `open` for an item the
    /// view never saw: unknown counts open).
    pub(in crate::server) open_linked_items:            Vec<DeletionBlockerItem>,
    /// The number of DISTINCT directly linked items that are worked by
    /// a live claim (any run's).
    pub(in crate::server) in_progress_linked_items:     usize,
    /// The run's `current_work_item` resolves to an OPEN item
    /// (denkhaus/work#2055): the association the claim named outlives
    /// the terminal run, and a run whose work is un-landed is not
    /// deletable however empty its link chain reads.
    pub(in crate::server) open_current_work_item:       bool,
    /// The run's pull request: absent, present with an unobserved
    /// state, or present with the observed state.
    pub(in crate::server) pull_request:                 PullRequestFact,
    /// The run's `run.branch_published` record carries `Published`.
    pub(in crate::server) branch_published:             bool,
    /// The run's pull request creation is recorded as failed.
    pub(in crate::server) pull_request_creation_failed: bool,
    /// A directly linked item's materialized view row was last fetched
    /// before [`LINKED_ITEM_STATE_STALE_AFTER_MS`] ago: the verdict's
    /// linked-item inputs may be outdated. Rides the facts but is NOT
    /// an evaluator input — the blockers derive identically either way.
    pub(in crate::server) state_stale:                  bool,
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

/// Whether a linked item's materialized view row is older than the
/// mirror-freshness threshold: stale only when the row EXISTS and its
/// fetch age passed [`LINKED_ITEM_STATE_STALE_AFTER_MS`]. A row the
/// view has never seen is an honest absence (the wire's not-found
/// distinction), not a stale one — and the verdict's conservative
/// `open` default is not an aged observation.
#[must_use]
pub(in crate::server) fn linked_state_stale(fetched_at_ms: Option<i64>, now_ms: i64) -> bool {
    fetched_at_ms.is_some_and(|fetched_at_ms| {
        now_ms.saturating_sub(fetched_at_ms) >= LINKED_ITEM_STATE_STALE_AFTER_MS
    })
}

/// One linked item's blocker classification (work#2120, ADR-0050): the
/// concrete evidence behind the `open_linked_items` blocker — the
/// state as the evaluator read it, `open` for an item the view never
/// saw (unknown counts open, so the state the blocker asserts is the
/// state serialized). Returns whether the item's view state was stale
/// and the item row to record when it stays open (a known-closed item
/// answers None); the caller owns the in-progress claim branch and the
/// accumulation.
#[must_use]
fn classify_linked_item(
    item_key: &str,
    view: Option<&fabro_work::MaterializedItem>,
    now_ms: i64,
) -> (bool, Option<DeletionBlockerItem>) {
    let closed = view.is_some_and(|view| view.item.state == "closed");
    let stale = linked_state_stale(view.map(|view| view.fetched_at.timestamp_millis()), now_ms);
    let row = (!closed).then(|| DeletionBlockerItem {
        item_key:   item_key.to_string(),
        item_state: view.map_or_else(|| "open".to_string(), |view| view.item.state.clone()),
    });
    (stale, row)
}

/// One observation record's state as the delete door and the
/// indicator's page gatherer both read it: the MATERIALIZED state when
/// the read model has a row for the record, otherwise the write doors'
/// own derivation as a conservative fallback — a link makes the record
/// `filed` (the item's live state is the item blockers' to name;
/// [`super::observation_triage::LinkedItemState::Open`] is the safe
/// reading without the item reads), linkless the decision decides and,
/// absent one, the record sits at its birth state per category
/// (work#2000). Extracted so the door and the indicator cannot drift.
#[must_use]
pub(in crate::server) fn record_triage_state(
    category: fabro_types::ObservationCategory,
    seq: u64,
    triage: &mut HashMap<u64, ObservationState>,
    links: &[fabro_work::ObservationLink],
    decisions: &HashMap<u64, (String, i64)>,
    now_ms: i64,
) -> ObservationState {
    triage.remove(&seq).unwrap_or_else(|| {
        let linked: [Option<super::observation_triage::LinkedItemState>; 1] =
            [Some(super::observation_triage::LinkedItemState::Open)];
        let item_states: &[Option<super::observation_triage::LinkedItemState>] =
            if links.iter().any(|link| link.seq == seq) {
                &linked
            } else {
                &[]
            };
        super::observation_triage::derive_triage(
            category,
            item_states,
            decisions
                .get(&seq)
                .map(|(decision, decided_at_ms)| (decision.as_str(), *decided_at_ms)),
            now_ms,
        )
    })
}

/// Evaluate a run's deletion blockers from its facts. PURE.
///
/// A record is settled when its derived triage state is `closed` or
/// `reviewed`; every other state blocks through one of the two record
/// blockers (the `filed` and `in_progress` states are named by the
/// item-state blockers instead, so a record linked to a closed item
/// passes even if its own materialized state still reads `filed`).
/// The terminal `archived` state (work#1926) settles the same way: the
/// gatherers hand an archived run's records that state through the
/// read-time archive rule (work#1372), so neither record blocker ever
/// names an archived run.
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
    if facts.open_current_work_item {
        blockers.push(DeletionBlocker::OpenCurrentWorkItem);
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

/// The blockers as the wire carries them (work#2120): every code with
/// its server-rendered meaning, and `open_linked_items` with the
/// concrete items behind the code — the run summary's
/// `deletion_blockers` and the delete refusal's meta serialize this
/// list, so the web renders meanings and evidence without a
/// client-side map. The order is the evaluator's.
#[must_use]
pub(in crate::server) fn deletion_blocker_details(
    facts: &DeletionFacts,
) -> Vec<DeletionBlockerDetail> {
    evaluate_deletion_blockers(facts)
        .into_iter()
        .map(|code| {
            // The one code with structured evidence (design decision 3,
            // work#2120): only open_linked_items names its items.
            let blocking_items =
                (code == DeletionBlocker::OpenLinkedItems).then(|| facts.open_linked_items.clone());
            DeletionBlockerDetail {
                meaning: code.meaning().to_owned(),
                blocking_items,
                code,
            }
        })
        .collect()
}

/// Gather a run's deletion facts from the stores and evaluate them.
/// The delete doors call this; the indicator (denkhaus/work#1842) can
/// call it for a page of runs through [`deletion_facts_of`] instead.
/// Fail-closed: a failed read is an error, never an empty list.
pub(in crate::server) async fn deletion_blockers_of(
    state: &AppState,
    run_id: &RunId,
) -> Result<Vec<DeletionBlockerDetail>, ApiError> {
    let blockers = deletion_blocker_details(&deletion_facts_of(state, run_id).await?);
    Ok(blockers)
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
    let mut triage: HashMap<u64, ObservationState> = state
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
    // The read-time archive rule as the delete door reads it (work#1926,
    // on work#1372's Option B): an archived run's observation records
    // are SETTLED — every record reads the terminal `archived` state,
    // its materialized pre-archive state notwithstanding, so
    // `untriaged_observations` and `filing_blocked` never block an
    // ARCHIVED run's delete. The feed already renders those records as
    // terminally `archived` through the same rule; the delete verdict now
    // agrees with it. A NON-archived run's records keep the
    // materialized/derived reading unchanged, and every other blocker
    // (the link-derived ones included) keeps its own reading for
    // archived runs too.
    let observations = if summary.lifecycle.archived_at.is_some() {
        records.iter().map(|_| ObservationState::Archived).collect()
    } else {
        records
            .iter()
            .map(|record| {
                let category = match &record.record {
                    PlatformRecord::ObservationRecorded(observation) => observation.category,
                    // read_kind names ObservationRecorded only; the
                    // conservative owes-a-decision default otherwise.
                    _ => fabro_types::ObservationCategory::Painpoint,
                };
                record_triage_state(
                    category,
                    record.seq,
                    &mut triage,
                    &links,
                    &decisions,
                    chrono::Utc::now().timestamp_millis(),
                )
            })
            .collect()
    };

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
    let mut open_linked_items: Vec<DeletionBlockerItem> = Vec::new();
    let mut in_progress_linked_items = 0;
    let mut state_stale = false;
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
        let (stale, row) = classify_linked_item(
            &item.1,
            view.as_ref(),
            chrono::Utc::now().timestamp_millis(),
        );
        if stale {
            state_stale = true;
        }
        if let Some(row) = row {
            open_linked_items.push(row);
        }
    }

    // The run's own association (denkhaus/work#2055): the summary row's
    // `current_work_item` names the item the run's claim declared, and
    // the ledger's latest claim of the run names the project it belongs
    // to (a RELEASED claim still names it — the association outlives
    // the claim). The state reads the materialized view, the linked
    // items' own rule: an item is known closed only when the view says
    // so, so an unresolvable project or a view row never seen counts
    // open — the conservative side for a delete.
    let current_item = summary.current_work_item.as_deref();
    let mut current_item_project: Option<Option<String>> = None;
    if let Some(item_key) = current_item {
        let claims = state
            .work_store()
            .latest_claims_of_runs(std::slice::from_ref(run_id))
            .await
            .map_err(|err| read_failed(run_id, "run claims", &err))?;
        current_item_project = Some(
            claims
                .into_iter()
                .find(|claim| claim.item_key == item_key)
                .map(|claim| claim.project_id),
        );
    }
    let mut open_current_work_item = false;
    if let Some(item_key) = current_item {
        let view = match current_item_project.flatten() {
            Some(project) => state
                .stores
                .work_item_views
                .get(&project, item_key)
                .await
                .map_err(|err| read_failed(run_id, "materialized item view", &err))?,
            // No ledger row names the item's project: no view row can
            // say closed, and unknown counts open.
            None => None,
        };
        if linked_state_stale(
            view.as_ref().map(|view| view.fetched_at.timestamp_millis()),
            chrono::Utc::now().timestamp_millis(),
        ) {
            state_stale = true;
        }
        let closed = view
            .as_ref()
            .is_some_and(|view| view.item.state == "closed");
        open_current_work_item = !closed;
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
        open_current_work_item,
        pull_request,
        branch_published,
        pull_request_creation_failed,
        state_stale,
    })
}

/// Branch lifetime = run lifetime (denkhaus/work#1933): a run's published
/// origin branch dies with the run. The delete door cascades the
/// `fabro/run/<id>` branch deletion after the blocker check —
/// ADR-0057's `pr_open` blocker guarantees a deletable run has no open
/// pull request, so the cascade never orphans one. The operator's repo
/// setting `delete_branch_on_merge=false` (ADR-0058) is what keeps the
/// branch alive until exactly this moment.
///
/// Fail-closed: a forge write that fails refuses the delete (the run
/// stays, the operator retries when the forge answers); a branch that is
/// already gone is success — the cascade is idempotent under retries and
/// under a branch deleted by hand. A run with no published branch has
/// nothing to cascade.
pub(in crate::server) async fn delete_run_origin_branch(
    state: &AppState,
    run_id: &RunId,
) -> Result<(), ApiError> {
    let records = state
        .stores
        .run_summaries
        .platform_records()
        .read_kind(run_id, PlatformRecordKind::RunBranchPublished)
        .await
        .map_err(|err| read_failed(run_id, "publish records", &err))?;
    let published_branches: Vec<String> = records
        .iter()
        .filter_map(|stored| match &stored.record {
            PlatformRecord::RunBranchPublished(published)
                if published.outcome == RunBranchPublishOutcome::Published =>
            {
                Some(published.run_branch.clone())
            }
            _ => None,
        })
        .collect();
    if published_branches.is_empty() {
        return Ok(());
    }
    let projection = run_records::projection(state, *run_id)
        .await
        .map_err(|err| read_failed(run_id, "projection", &err))?;
    let Some(origin_url) = projection.as_ref().and_then(|projection| {
        projection
            .spec
            .git
            .as_ref()
            .map(|git| git.origin_url.clone())
    }) else {
        tracing::warn!(
            run_id = %run_id,
            branches = ?published_branches,
            "the run published a branch without a git context; skipping the branch cascade"
        );
        return Ok(());
    };
    for branch in published_branches {
        delete_origin_branch(state, run_id, &origin_url, &branch).await?;
    }
    Ok(())
}

/// Delete one branch on the origin. Two arms (denkhaus/work#2068),
/// dispatched on the origin's forge:
///
/// - GitHub origins delete the ref through the forge API — no git process and
///   no repo context at all.
/// - Every other origin pushes with git FROM the server-owned repo context
///   ([`git_work_dir::ensure_git_work_dir`]), never the server process's
///   working directory — in the prod container that cwd is `/`, and git failed
///   locally before the forge was contacted.
///
/// Both arms fail closed exactly the same: the server's push
/// credentials (the token never in argv, a URL or a log), a forge write
/// that fails refuses the delete, and only a confirmed-missing ref
/// counts as success.
async fn delete_origin_branch(
    state: &AppState,
    run_id: &RunId,
    origin_url: &str,
    branch: &str,
) -> Result<(), ApiError> {
    let https_url = fabro_github::ssh_url_to_https(origin_url);
    match fabro_github::parse_github_owner_repo(&https_url) {
        Ok((owner, repo)) => {
            delete_github_origin_branch(state, run_id, origin_url, &owner, &repo, branch).await
        }
        Err(_) => delete_local_origin_branch(state, run_id, origin_url, branch).await,
    }
}

/// The GitHub arm: the forge API deletes
/// `refs/heads/{branch}` (`DELETE
/// /repos/{owner}/{repo}/git/refs/heads/{branch}`,
/// [`fabro_github::delete_ref_with_client`]) with the same minted push
/// token today's push used — fail closed when minting fails, a silent
/// skip would strand the branch forever, since the run that owns it is
/// being deleted. A confirmed-missing ref (422 "Reference does not
/// exist", or a 404) is success: the cascade is idempotent under
/// retries and under a branch deleted by hand.
async fn delete_github_origin_branch(
    state: &AppState,
    run_id: &RunId,
    origin_url: &str,
    owner: &str,
    repo: &str,
    branch: &str,
) -> Result<(), ApiError> {
    let token_pair = run_publish::mint_push_token(state, origin_url)
        .await
        .map_err(|mint| match mint {
            run_publish::TokenMint::Unavailable => ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "deleting the run's origin branch needs the GitHub integration; \
                 configure it or delete the branch by hand",
            ),
            run_publish::TokenMint::Failed(error) => {
                tracing::error!(
                    run_id = %run_id,
                    error = %error,
                    "minting the branch-deletion push token failed"
                );
                ApiError::new(
                    StatusCode::BAD_GATEWAY,
                    "minting the branch-deletion push token failed",
                )
            }
        })?;
    let (_, token) = token_pair;
    // Values that must never reach the log: the token authenticates the
    // API call, and forge answers ride the rendered error below, so the
    // error path scrubs the token before anything is logged (the same
    // discipline the git arm applies to its stderr).
    let sensitive = [token.clone()];
    let client = state.http_client().map_err(|err| {
        tracing::error!(
            run_id = %run_id,
            error = %err,
            "building the branch-deletion HTTP client failed"
        );
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "deleting the run's origin branch failed to build an HTTP client",
        )
    })?;
    let answer = timeout(
        BRANCH_DELETE_TIMEOUT,
        fabro_github::delete_ref_with_client(
            &client,
            state.github_api_base_url.as_str(),
            &token,
            owner,
            repo,
            branch,
        ),
    )
    .await;
    let outcome = match answer {
        Ok(outcome) => outcome,
        Err(_elapsed) => {
            tracing::error!(
                run_id = %run_id,
                branch = %branch,
                "deleting the run's origin branch timed out"
            );
            return Err(ApiError::new(
                StatusCode::BAD_GATEWAY,
                "deleting the run's origin branch timed out",
            ));
        }
    };
    match outcome {
        Ok(_) => {
            tracing::info!(
                run_id = %run_id,
                branch = %branch,
                "the run's origin branch died with the run"
            );
            Ok(())
        }
        Err(error) => {
            // The credentials leave with the scrub: the log and the
            // error path see only redacted text (the strategy prohibits
            // raw forge answers carrying credential-shaped material).
            let rendered = redact(&error.to_string(), Some(&sensitive));
            tracing::error!(
                run_id = %run_id,
                branch = %branch,
                error = %rendered,
                "deleting the run's origin branch failed"
            );
            Err(ApiError::new(
                StatusCode::BAD_GATEWAY,
                "deleting the run's origin branch failed; the run stays until the forge answers",
            ))
        }
    }
}

/// The non-GitHub arm (a local fixture, a self-hosted remote): the git
/// push, run FROM the server-owned repo context with git's ambient
/// credentials. The context directory is what git needs — a valid
/// repository to call home — not a source tree; it is bare, nothing
/// ever checks out in it, and `core.hooksPath=/dev/null` keeps whatever
/// hooks an operator might place there out of the cascade (the cascade
/// is a forge write, never a hook's concern — the same pattern
/// `run_files.rs` uses for its sandbox git reads).
async fn delete_local_origin_branch(
    state: &AppState,
    run_id: &RunId,
    origin_url: &str,
    branch: &str,
) -> Result<(), ApiError> {
    let work_dir = git_work_dir::ensure_git_work_dir(&state.server_storage_dir())
        .await
        .map_err(|error| {
            tracing::error!(
                run_id = %run_id,
                error = %error,
                "preparing the server git work directory failed"
            );
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "deleting the run's origin branch failed to prepare the server git work directory",
            )
        })?;
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(&work_dir)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "push",
            "--delete",
            origin_url,
            &format!("refs/heads/{branch}"),
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let attempt = timeout(BRANCH_DELETE_TIMEOUT, command.output()).await;
    let output = match attempt {
        Ok(output) => output.map_err(|err| {
            tracing::error!(run_id = %run_id, error = %err, "spawning git push failed");
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "deleting the run's origin branch failed to run git",
            )
        })?,
        Err(_elapsed) => {
            tracing::error!(
                run_id = %run_id,
                branch = %branch,
                "deleting the run's origin branch timed out"
            );
            return Err(ApiError::new(
                StatusCode::BAD_GATEWAY,
                "deleting the run's origin branch timed out",
            ));
        }
    };
    // No minted token on this arm (ambient credentials), so the scrub
    // list is empty and only the base redaction applies.
    let sensitive: Vec<String> = Vec::new();
    let raw_stderr = String::from_utf8_lossy(&output.stderr);
    // The credentials leave with the scrub: the log and the error path
    // see only redacted text (the strategy prohibits raw git stderr —
    // it routinely embeds credential-bearing URLs).
    let stderr = redact(&raw_stderr, Some(&sensitive));
    if output.status.success() || stderr.to_lowercase().contains("remote ref does not exist") {
        tracing::info!(
            run_id = %run_id,
            branch = %branch,
            "the run's origin branch died with the run"
        );
        return Ok(());
    }
    tracing::error!(
        run_id = %run_id,
        branch = %branch,
        stderr = %stderr.trim(),
        "deleting the run's origin branch failed"
    );
    Err(ApiError::new(
        StatusCode::BAD_GATEWAY,
        "deleting the run's origin branch failed; the run stays until the forge answers",
    ))
}

/// One branch deletion's budget: a forge push is network work.
const BRANCH_DELETE_TIMEOUT: Duration = Duration::from_secs(45);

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

/// The page gatherer's answer: the deletion indicator per run plus the
/// derived triage states the observation counts read, so one derivation
/// feeds both and the list cannot disagree with itself.
pub(in crate::server) struct PageDeletion {
    /// Per run, the blockers in [`DeletionBlocker`]'s fixed order — each
    /// as its wire detail (code, meaning, and `open_linked_items`'
    /// concrete items, work#2120); empty for a deletable run. Every run
    /// passed in has an entry.
    pub(in crate::server) blockers:      BTreeMap<RunId, Vec<DeletionBlockerDetail>>,
    /// Per run, per observation record, the record's derived triage
    /// state (the same states the evaluator read).
    pub(in crate::server) triage_states: BTreeMap<RunId, BTreeMap<u64, ObservationState>>,
    /// Per run, whether the verdict's linked-item inputs are
    /// potentially stale (a view row older than the mirror-freshness
    /// threshold). Every run passed in has an entry; the mark never
    /// moves the blockers.
    pub(in crate::server) state_stale:   BTreeMap<RunId, bool>,
}

/// The deletion indicator for a PAGE of runs (denkhaus/work#1842): the
/// same evaluator the delete door answers through
/// ([`evaluate_deletion_blockers`]), over facts gathered in a CONSTANT
/// number of page-batched reads — every store read here keys on the
/// page's run ids or the page's distinct linked items, never on one row
/// (ADR-0057 decision 4: the run row carries the run-local facts, the
/// work store is read once per page from the materialized view, and no
/// forge is called while paging).
///
/// Where the door's gatherer settles the projector and loads the fold
/// for `pull_request_creation` (fail-closed: the delete must not miss a
/// fact), the page reads the run row's lifted
/// `pull_request_creation_failed` — the projector writes it in the same
/// transaction as the projection, so the row cannot disagree with the
/// fold. The status reads the live managed status over the row, the
/// door's own rule. The evaluator, the record fallback derivation and
/// the code order are THE door's; only the gathering differs.
///
/// Errors: a failed read fails the whole page; the decoration layer
/// decides the display posture (fail-open) on top.
pub(in crate::server) async fn page_deletion(
    state: &AppState,
    runs: &[fabro_types::Run],
) -> anyhow::Result<PageDeletion> {
    let run_ids: Vec<RunId> = runs.iter().map(|run| run.id).collect();
    if run_ids.is_empty() {
        return Ok(PageDeletion {
            blockers:      BTreeMap::new(),
            triage_states: BTreeMap::new(),
            state_stale:   BTreeMap::new(),
        });
    }

    // Page-batched reads (local SQLite only, no forge): the page's
    // observation records and their materialized triage states, the
    // work store's links, decisions and claims, the page's distinct
    // linked items' claims and view rows, and the page's publish
    // records.
    let records = state
        .stores
        .run_summaries
        .platform_records()
        .read_kind_for_runs(&run_ids, PlatformRecordKind::ObservationRecorded)
        .await?;
    let materialized = state
        .stores
        .run_summaries
        .platform_records()
        .observation_triage_states_for_runs(&run_ids)
        .await?;
    let links = state
        .work_store()
        .linked_observations_for_runs(&run_ids)
        .await?;
    let decisions: HashMap<RunId, HashMap<u64, (String, i64)>> = state
        .work_store()
        .decisions_for_runs(&run_ids)
        .await?
        .into_iter()
        .fold(HashMap::new(), |mut acc, decision| {
            acc.entry(decision.run_id).or_default().insert(
                decision.seq,
                (decision.decision, decision.decided_at.timestamp_millis()),
            );
            acc
        });
    let branch_records = state
        .stores
        .run_summaries
        .platform_records()
        .read_kind_for_runs(&run_ids, PlatformRecordKind::RunBranchPublished)
        .await?;
    let branch_published: HashSet<RunId> = branch_records
        .into_iter()
        .filter(|(_, stored)| {
            matches!(
                &stored.record,
                PlatformRecord::RunBranchPublished(published)
                    if published.outcome == RunBranchPublishOutcome::Published
            )
        })
        .map(|(run_id, _)| run_id)
        .collect();
    let live_run_claims: HashSet<RunId> = state
        .work_store()
        .active_claims_for_runs(&run_ids)
        .await?
        .into_iter()
        .filter(|claim| {
            matches!(
                claim.state,
                fabro_work::ClaimState::Granted | fabro_work::ClaimState::Active
            )
        })
        .map(|claim| claim.run_id)
        .collect();

    // Every DISTINCT directly linked item of the page resolves once:
    // one claim-ledger read and one view read for the whole set
    // (ADR-0057 decision 3: only DIRECTLY linked items count). The
    // page's current work items (denkhaus/work#2055) join the same
    // set — the run's own association resolves through the same
    // batched reads, and the ledger's latest claim of each run names
    // the project its `current_work_item` belongs to.
    let current_threads: HashMap<RunId, (String, String)> = state
        .work_store()
        .latest_claims_of_runs(&run_ids)
        .await?
        .into_iter()
        .filter_map(|claim| {
            let item_key = runs
                .iter()
                .find(|run| run.id == claim.run_id)
                .and_then(|run| run.current_work_item.clone())?;
            // The ledger row must name the SAME item the row carries:
            // a run whose claim history moved past its
            // `current_work_item` has no thread to resolve, and the
            // unknown project counts open below.
            (claim.item_key == item_key).then_some((claim.run_id, (claim.project_id, item_key)))
        })
        .collect();
    let mut distinct: Vec<(String, String)> = links
        .iter()
        .map(|link| (link.project_id.clone(), link.item_key.clone()))
        .collect();
    distinct.extend(current_threads.values().cloned());
    distinct.sort();
    distinct.dedup();
    let claimed_items: HashSet<(String, String)> = state
        .work_store()
        .live_claims_for_items(&distinct)
        .await?
        .into_iter()
        .map(|claim| (claim.project_id, claim.item_key))
        .collect();
    let views = state.stores.work_item_views.get_many(&distinct).await?;

    let now_ms = chrono::Utc::now().timestamp_millis();
    let mut blockers = BTreeMap::new();
    let mut triage_states = BTreeMap::new();
    let mut state_stale = BTreeMap::new();
    for run in runs {
        let run_id = run.id;
        // A record the read model never saw derives with the write
        // doors' rule — the SAME helper the delete door reads
        // ([`record_triage_state`]).
        let owned_links: Vec<fabro_work::ObservationLink> = links
            .iter()
            .filter(|link| link.run_id == run_id)
            .cloned()
            .collect();
        let run_decisions = decisions.get(&run_id).cloned().unwrap_or_default();
        let mut triage_map: HashMap<u64, ObservationState> = materialized
            .get(&run_id)
            .map(|rows| rows.iter().copied().collect())
            .unwrap_or_default();
        let page_records: Vec<&fabro_store::StoredPlatformRecord> = records
            .iter()
            .filter(|(record_run_id, _)| *record_run_id == run_id)
            .map(|(_, stored)| stored)
            .collect();
        let mut observations = BTreeMap::new();
        for record in &page_records {
            let category = match &record.record {
                PlatformRecord::ObservationRecorded(observation) => observation.category,
                // The gatherer reads observation records only; the
                // conservative owes-a-decision default otherwise.
                _ => fabro_types::ObservationCategory::Painpoint,
            };
            let state = record_triage_state(
                category,
                record.seq,
                &mut triage_map,
                &owned_links,
                &run_decisions,
                now_ms,
            );
            observations.insert(record.seq, state);
        }
        // The door's own read-time archive rule (work#1926): the facts
        // the evaluator reads carry the terminal `archived` state for
        // EVERY record of an archived run, materialized pre-archive
        // states notwithstanding — the page indicator and the delete
        // door agree. The `triage_states` map above (the untriaged
        // counts' input) keeps the materialized reading: this rule
        // moves the deletion verdict only.
        let record_states: Vec<ObservationState> = if run.lifecycle.archived_at.is_some() {
            page_records
                .iter()
                .map(|_| ObservationState::Archived)
                .collect()
        } else {
            observations.values().copied().collect()
        };
        triage_states.insert(run_id, observations);

        // The linked items' states, one level deep: a live claim makes
        // the item in progress whatever the view last saw; an item the
        // view has never seen counts open (known closed only when the
        // view says so — ADR-0050).
        let mut distinct_items: Vec<(String, String)> = owned_links
            .iter()
            .map(|link| (link.project_id.clone(), link.item_key.clone()))
            .collect();
        distinct_items.sort();
        distinct_items.dedup();
        let mut open_linked_items: Vec<DeletionBlockerItem> = Vec::new();
        let mut in_progress_linked_items = 0usize;
        let mut run_state_stale = false;
        for item in &distinct_items {
            if claimed_items.contains(item) {
                in_progress_linked_items += 1;
                continue;
            }
            let view = views.get(item);
            let (stale, row) = classify_linked_item(&item.1, view, now_ms);
            if stale {
                run_state_stale = true;
            }
            if let Some(row) = row {
                open_linked_items.push(row);
            }
        }

        // The run's own association (denkhaus/work#2055): the row's
        // `current_work_item` blocks while the item is not known
        // closed — an item the view never saw counts open, the
        // conservative side, and a stale row marks the verdict's
        // confidence without moving the blockers.
        let mut open_current_work_item = false;
        if run.current_work_item.is_some() {
            let view = current_threads
                .get(&run_id)
                .and_then(|item| views.get(item));
            if linked_state_stale(view.map(|view| view.fetched_at.timestamp_millis()), now_ms) {
                run_state_stale = true;
            }
            let closed = view.is_some_and(|view| view.item.state == "closed");
            open_current_work_item = !closed;
        }

        // The run-local facts off the row: the live managed status is
        // the truth the delete door reads; the pull request link and
        // the lifted creation-failed flag are row-carried.
        let status = state
            .runs
            .lock()
            .ok()
            .and_then(|runs| runs.get(&run_id).map(|managed_run| managed_run.status))
            .unwrap_or(run.lifecycle.status);
        let pull_request = match run.pull_request.as_ref() {
            None => PullRequestFact::None,
            Some(link) => match link.state {
                None => PullRequestFact::Unknown,
                Some(state) => PullRequestFact::Observed(state),
            },
        };
        let facts = DeletionFacts {
            run_active: status.requires_force_to_delete(),
            human_needed: status == RunStatus::HumanNeeded,
            live_claim: live_run_claims.contains(&run_id),
            observations: record_states,
            open_linked_items,
            in_progress_linked_items,
            open_current_work_item,
            pull_request,
            branch_published: branch_published.contains(&run_id),
            pull_request_creation_failed: run.pull_request_creation_failed,
            state_stale: run_state_stale,
        };
        blockers.insert(run_id, deletion_blocker_details(&facts));
        state_stale.insert(run_id, facts.state_stale);
    }

    Ok(PageDeletion {
        blockers,
        triage_states,
        state_stale,
    })
}

/// Build the refusal: a 409 whose entry carries `run_not_deletable` and
/// the blockers in `meta.deletion_blockers` — each as its wire detail
/// (code, meaning, and `open_linked_items`' concrete items, work#2120),
/// so the refusal toast names the blocking items and renders the
/// server's meanings.
pub(in crate::server) fn not_deletable_error(
    run_id: &RunId,
    blockers: &[DeletionBlockerDetail],
) -> ApiError {
    let details = serde_json::to_value(blockers).unwrap_or(serde_json::Value::Array(Vec::new()));
    let detail = format!(
        "run {} is not deletable: {}",
        run_id,
        blockers
            .iter()
            .map(|blocker| blocker.code.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    );
    ApiError::with_code_and_meta(
        StatusCode::CONFLICT,
        detail,
        RUN_NOT_DELETABLE_CODE,
        serde_json::Map::from_iter([
            ("deletable".to_string(), serde_json::Value::Bool(false)),
            ("deletion_blockers".to_string(), details),
        ]),
    )
}
