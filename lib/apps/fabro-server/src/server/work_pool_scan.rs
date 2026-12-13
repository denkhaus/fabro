//! The work pool's grant guards, ONE home for both readers
//! (denkhaus/work#2169): the grant walk (`work_next`) and the fire-time
//! worklist (`[[schedule.when_empty]] kind = "claim_pool"`) must answer
//! the SAME question — "would a fresh lap get a grant from this lane?"
//! — with the same guards.
//!
//! Before this module the fire-time read (`schedule_when_empty`'s
//! `read_claim_pool`) knew only the claimed set: a lane whose every
//! free item fails a grant guard (an operator lock, an open blocked-by
//! edge, a live claim's hold, a prior-claim chain lock, a stale basis)
//! read as HoldsWork, the gear fired, `work_next` answered blocked,
//! and the lap parked with zero work done — the 2026-12-10/11 storm
//! parked 79 such laps at a 10-minute cadence, one painpoint and one
//! adjudication packet each. The scan shares the walk's guard sequence
//! so a fire never starts a lap the grant door would refuse.
//!
//! The ledger stays the arbiter (ADR-0032 decision 2): the scan is
//! advisory at fire time, the grant attempt at claim time, and the
//! store's unique index the second net — a lap that races a state
//! change between fire and grant still parks, once, on fresh evidence.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use fabro_work::{TrackerProvider, WorkClaim, WorkItem, WorkProject};

use super::{AppState, acceptance, run_records, work_reconciler};

/// The guards' per-pass context: read once per pool pass, shared by
/// every candidate (the grant walk's prelude, minus the per-run
/// released-item skip — a fresh lap has no release history, so the
/// fire-time scan needs no run id).
pub(crate) struct PoolGuardScan {
    /// The operator lock door (denkhaus/work#1420): an item carrying an
    /// operator-held lock is not grantable — regardless of lane, no
    /// expiry (the operator lifts it).
    locked_items:  HashSet<String>,
    /// The dependency-edge door (denkhaus/work#1682): an item with an
    /// OPEN blocker is not grantable — the blocker's landing (its
    /// close) is what opens the item again. Openness is resolved per
    /// blocker through the tracker and cached for the pass.
    edge_blockers: HashMap<String, Vec<String>>,
    blocker_open:  HashMap<String, bool>,
    /// The claim-hold arm (denkhaus/work#1457, ADR-0045 P1): a live
    /// claim that HOLDS keeps its item out of the pool — the park pin
    /// included. A live claim whose hold lapsed falls through to the
    /// grant attempt; the ledger stays the arbiter.
    live_claims:   HashMap<String, WorkClaim>,
    /// The durable stale-basis skip (denkhaus/work#1377): an item whose
    /// latest release is a stale-basis verdict stays out of the pool
    /// until the ITEM moves past it.
    stale_basis:   HashMap<String, DateTime<Utc>>,
}

/// Read the guards' per-pass context for one work project.
pub(crate) async fn scan_pool_guards(
    state: &AppState,
    project: &WorkProject,
) -> Result<PoolGuardScan, fabro_work::Error> {
    let locked_items: HashSet<String> = state
        .work_store()
        .locked_items(&project.project_id)
        .await?
        .into_iter()
        .collect();
    let mut edge_blockers: HashMap<String, Vec<String>> = HashMap::new();
    for edge in state.work_store().edges(&project.project_id).await? {
        edge_blockers
            .entry(edge.blocked_key)
            .or_default()
            .push(edge.blocking_key);
    }
    let live_claims: HashMap<String, WorkClaim> = state
        .work_store()
        .active_claims(&project.project_id)
        .await?
        .into_iter()
        .map(|claim| (claim.item_key.clone(), claim))
        .collect();
    let stale_basis = state
        .work_store()
        .stale_basis_verdicts(&project.project_id)
        .await?;
    Ok(PoolGuardScan {
        locked_items,
        edge_blockers,
        blocker_open: HashMap::new(),
        live_claims,
        stale_basis,
    })
}

/// The guard sequence one candidate must pass before a grant attempt —
/// the grant walk's cheap skips, shared verbatim. `Ok(Some(item))`:
/// the candidate survives every guard — hand the LIVE item to the
/// caller (the grant attempt / the HoldsWork answer). `Ok(None)`: the
/// candidate is skipped. `Err`: the live re-read failed — the granting
/// handler classifies the tracker error (`tracker_rate_limited`), the
/// fire-time read stays fail-open (an undecidable worklist fires).
pub(crate) async fn pool_guard_item(
    state: &AppState,
    project: &WorkProject,
    tracker: &dyn TrackerProvider,
    scan: &mut PoolGuardScan,
    item: WorkItem,
) -> Result<Option<WorkItem>, anyhow::Error> {
    if scan.locked_items.contains(&item.item_key) {
        tracing::debug!(
            item_key = %item.item_key,
            "work pool: candidate item carries an operator lock; skipped (work#1420)"
        );
        return Ok(None);
    }
    if let Some(blockers) = scan.edge_blockers.get(&item.item_key) {
        let mut blocked = false;
        for blocker in blockers {
            let open = if let Some(open) = scan.blocker_open.get(blocker) {
                *open
            } else {
                let open = tracker
                    .get(project, blocker)
                    .await
                    .ok()
                    .flatten()
                    .is_some_and(|item| item.state == "open");
                scan.blocker_open.insert(blocker.clone(), open);
                open
            };
            if open {
                blocked = true;
                break;
            }
        }
        if blocked {
            tracing::debug!(
                item_key = %item.item_key,
                "work pool: candidate item is blocked by an open item; skipped (work#1682)"
            );
            return Ok(None);
        }
    }
    if let Some(claim) = scan.live_claims.get(&item.item_key) {
        if live_claim_holds(state, claim).await {
            return Ok(None);
        }
    } else {
        // The prior-claim chain lock (denkhaus/work#2100, ADR-0039
        // round-1 decision 5 — the lock span is claim to
        // merge-complete): a candidate with no live claim whose latest
        // prior claim released while its run's pull request still
        // awaits the merge verdict stays out of the pool — a fresh
        // grant would re-implement work that is waiting to land. A
        // read failure holds the item (fail closed, the hold arm's
        // unreadable-projection posture).
        match awaiting_prior_claim(state, &project.project_id, &item.item_key).await {
            Ok(Some(prior)) => {
                tracing::debug!(
                    item_key = %item.item_key,
                    prior_run = %prior.run_id,
                    prior_claim = %prior.claim_id,
                    "work pool: prior claim run awaits the merge verdict; skipped (work#2100)"
                );
                return Ok(None);
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(
                    item_key = %item.item_key,
                    error = ?error,
                    "work pool: prior claim history read failed; holding the item"
                );
                return Ok(None);
            }
        }
    }
    if let Some(released_at) = scan.stale_basis.get(&item.item_key) {
        let moved_past = item
            .updated_at
            .is_some_and(|updated| updated > *released_at);
        if !moved_past {
            return Ok(None);
        }
    }
    // The closed-item net (denkhaus/work#2153): the pool walks the
    // materialized view, which moves only on fabro's own writes — a
    // foreign close (a pull request's close keyword) leaves the row
    // saying open. The state is re-read LIVE; the LIVE answer is the
    // fresher item, handed to the caller.
    match tracker.get_live(project, &item.item_key).await {
        // The live answer is the fresher item: hand it to the caller.
        Ok(Some(live)) if live.state != "closed" => Ok(Some(live)),
        Ok(Some(_)) => {
            tracing::warn!(
                item_key = %item.item_key,
                "work pool: the view lists a closed item as open; skipped and re-materialized \
                 (work#2153)"
            );
            Ok(None)
        }
        // Absent at the tracker: not a state — the view's item stands,
        // the projection fails loudly on it.
        Ok(None) => Ok(Some(item)),
        Err(error) => Err(error),
    }
}

/// The pool policy's hold classification for one live claim
/// (denkhaus/work#1457): fetches the owning run's status and its latest
/// merge verdict, then asks the claim-hold seam (`fabro_work::hold_reason`).
/// `true` = the claim holds and the item stays out of the pool. A run the
/// store cannot serve counts as holding: the reconciler's orphan grace
/// owns that release, and the pool never races a claim it cannot classify.
async fn live_claim_holds(state: &AppState, claim: &fabro_work::WorkClaim) -> bool {
    let Some(projection) = run_records::projection(state, claim.run_id)
        .await
        .ok()
        .flatten()
    else {
        tracing::debug!(
            claim_id = %claim.claim_id,
            run_id = %claim.run_id,
            item_key = %claim.item_key,
            "work pool: candidate's claim names a run without a served projection; holding"
        );
        return true;
    };
    let verdict = work_reconciler::merge_verdict_of_run(state, claim.run_id).await;
    match fabro_work::hold_reason(claim, projection.status, verdict) {
        Some(reason) => {
            tracing::debug!(
                claim_id = %claim.claim_id,
                run_id = %claim.run_id,
                item_key = %claim.item_key,
                hold = %reason,
                "work pool: candidate item is claimed and holds"
            );
            true
        }
        None => false,
    }
}

/// The prior-claim chain lock's read (denkhaus/work#2100): the item's
/// latest claim, asked whether its run still awaits the merge verdict.
pub(crate) async fn awaiting_prior_claim(
    state: &AppState,
    project_id: &str,
    item_key: &str,
) -> Result<Option<WorkClaim>, fabro_work::Error> {
    let mut history = state
        .work_store()
        .claims_for_item(project_id, item_key)
        .await?;
    // `claims_for_item` is oldest-first: the latest claim is the item's
    // current chain position.
    let Some(prior) = history.pop() else {
        return Ok(None);
    };
    let verdict = work_reconciler::merge_verdict_of_run(state, prior.run_id).await;
    let pr_state = acceptance::claim_pr_state(state, &prior).await;
    Ok(fabro_work::prior_claim_awaits_verdict(&prior, verdict, pr_state).then_some(prior))
}
