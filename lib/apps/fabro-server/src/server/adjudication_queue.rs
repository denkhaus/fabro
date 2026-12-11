//! The adjudication-queue assembly (denkhaus/work#2125): the ONE home
//! that answers "which runs does the adjudicator/merger work now?" for
//! every consumer — the HTTP handler (`GET /runs/queue`), and through
//! it the CLI and agent-tool twins. The module owns the whole assembly:
//! the verdict maps (one read pair, shared by every consumer of the
//! pass), the pool re-admission walk (denkhaus/work#2115), the
//! fold-once item memo (the pool walk and the entry decoration fold
//! each item exactly once), the store call (the anti-join itself lives
//! in the store's SQL over `run_orchestration_verdicts`), and the wire
//! mapping onto the API entry types.
//!
//! Before this module the assembly was smeared across three homes: the
//! handler read the verdict maps, `server/acceptance.rs` walked pool
//! re-admission folding items, the store re-read the same
//! latest-verdict folds and bound run-id strings into `IN`/`NOT IN`
//! lists, and the handler folded the SAME items again per entry. The
//! fold-once memo and the single verdict-map read are the invariants
//! this module exists to hold — they are unit-tested below without
//! driving the HTTP layer.
//!
//! The pure halves are separable by design: [`ItemFoldMemo`] takes an
//! injected resolver, and [`readmits_pool_run`] is a pure decision over
//! the walk's evidence. The store keeps THIN reads — terminal runs
//! (plus, on the plain merge sweep, the finished parks,
//! denkhaus/work#2155) filtered by the anti-join, requirement, and
//! workflow — with the join
//! executed in SQL over the materialized `run_orchestration_verdicts`
//! table (the `denkhaus/work#2125` direction's sanctioned option), so
//! no assembly step re-reads a verdict fold the module already holds.

use std::collections::HashMap;
use std::future::Future;

use anyhow::{Context, Result};
use chrono::Utc;
use fabro_api::types::{RunQueueEntry, RunQueueEntryAcceptance, RunQueueEntryVerdict};
use fabro_store::{RunSummaryListQuery, RunSummarySort, RunSummaryVisibility};
use fabro_types::{
    OrchestrationField, OrchestrationVerdict, PullRequestState, RunId, RunStatusKind,
};
use fabro_work::{AcceptanceState, WorkClaim};

use super::{AppState, acceptance};

/// One parsed queue read — the typed shape the shared grammar
/// (`fabro_types::queue_grammar`) produces and this module consumes.
#[derive(Debug, Clone)]
pub(crate) struct AdjudicationQueueQuery {
    /// The field whose anti-join the worklist reads.
    pub field:       OrchestrationField,
    /// Only runs of this workflow slug; `None` reads every workflow.
    pub workflow:    Option<String>,
    /// The settled-verdict filter (stage E): flips the anti-join — the
    /// queue lists exactly the runs whose latest verdict on the field IS
    /// this value. The closing pass reads `closable = enabled`.
    pub verdict:     Option<OrchestrationVerdict>,
    /// The other-field requirement (work#1126): the anti-join restricted
    /// to runs whose latest verdict on the NAMED other field IS this
    /// verdict — the merger's worklist is `field=closable` +
    /// `requires=merge=enabled`.
    pub requirement: Option<(OrchestrationField, OrchestrationVerdict)>,
}

/// One queue page: the wire-ready entries (the module owns the mapping
/// onto the API types) plus the honest `has_more` the +1 probe computes.
#[derive(Debug)]
pub(crate) struct QueuePage {
    pub entries:  Vec<RunQueueEntry>,
    pub has_more: bool,
}

/// Assemble one queue read (denkhaus/work#2125): verdict maps (one read
/// pair), pool re-admission (the merge field's plain read only), the
/// store's anti-join, and the entry decoration with the fold-once item
/// memo. `limit` is the page size; the module fetches `limit + 1` and
/// answers `has_more` off the probe (a worklist bigger than one page
/// must never read as complete — the fast path would sweep only the
/// first page and route "Queue empty" beside a full backlog).
pub(crate) async fn queue(
    state: &AppState,
    query: &AdjudicationQueueQuery,
    limit: u32,
) -> Result<QueuePage> {
    // The verdict maps are read ONCE for the whole assembly: the pool
    // re-admission walk, the parked/entry decoration, and the item
    // folds all consume this pair — the store's anti-join reads its own
    // SQL over `run_orchestration_verdicts` and never re-enters here.
    let (merge_verdicts, closable_verdicts) = acceptance::verdict_maps(state).await?;
    let maps = (&merge_verdicts, &closable_verdicts);
    let mut memo = ItemFoldMemo::new();
    // The pool re-admission arm (denkhaus/work#2115): only the merge
    // field's plain sweep read (no settled-verdict filter, no
    // other-field requirement) — the merger's worklist and the closing
    // pass keep their own joins untouched. The walk folds its
    // candidates' items through the SHARED memo, so an item that also
    // backs a listed entry folds once for the whole read.
    let pool_readmission_ids = if query.field == OrchestrationField::Merge
        && query.verdict.is_none()
        && query.requirement.is_none()
    {
        pool_readmission(state, query.workflow.as_deref(), maps, &mut memo).await?
    } else {
        Vec::new()
    };
    let fetched = match query.verdict {
        // The settled-verdict read (stage E): the closing pass's
        // worklist — exactly the runs settled on the named verdict.
        Some(verdict) => {
            state
                .stores
                .run_summaries
                .verdict_queue(
                    query.field,
                    verdict,
                    query.workflow.as_deref(),
                    limit.saturating_add(1),
                    Utc::now(),
                )
                .await
        }
        None => {
            state
                .stores
                .run_summaries
                .adjudication_queue(
                    query.field,
                    query.requirement,
                    query.workflow.as_deref(),
                    limit.saturating_add(1),
                    Utc::now(),
                    &pool_readmission_ids,
                )
                .await
        }
    };
    let fetched = fetched.context("reading the adjudication queue")?;
    let limit = usize::try_from(limit).expect("a page limit that fits a usize");
    let has_more = fetched.len() > limit;
    let runs = if has_more {
        fetched[..limit].to_vec()
    } else {
        fetched
    };
    // The verdict map names the parked runs: the queue holds pending
    // and parked entries, and only the parked ones re-entered by
    // escalation.
    let verdicts = match query.field {
        OrchestrationField::Merge => &merge_verdicts,
        OrchestrationField::Closable => &closable_verdicts,
    };
    let run_ids = runs.iter().map(|run| run.id).collect::<Vec<_>>();
    // The decoration carries the claim's item AND project (work#1113):
    // queue consumers read scoped doors (the closure radius) with the
    // claim's own project, never a hardcoded one.
    let claim_by_run: HashMap<RunId, WorkClaim> = state
        .work_store()
        .latest_claims_of_runs(&run_ids)
        .await
        .context("reading the queued runs' latest claims")?
        .into_iter()
        .map(|claim| (claim.run_id, claim))
        .collect();

    let data = state.decorate_run_summaries(runs).await;
    let mut entries = Vec::with_capacity(data.len());
    for run in data {
        let verdict = match verdicts.get(&run.id) {
            Some(OrchestrationVerdict::Parked) => RunQueueEntryVerdict::Parked,
            Some(OrchestrationVerdict::Enabled) => RunQueueEntryVerdict::Enabled,
            Some(OrchestrationVerdict::Refused) => RunQueueEntryVerdict::Refused,
            Some(OrchestrationVerdict::Verified) => RunQueueEntryVerdict::Verified,
            _ => RunQueueEntryVerdict::Pending,
        };
        let (work_item, project, acceptance) = match claim_by_run.get(&run.id) {
            Some(claim) => {
                // The claimed entry carries the item's acceptance fold
                // (denkhaus/work#1555): re-derived per read, never
                // stored — and folded ONCE per item per read through
                // the memo the pool walk already shares.
                let fold = memo
                    .fold(state, &claim.project_id, &claim.item_key, maps)
                    .await?;
                (
                    Some(claim.item_key.clone()),
                    Some(claim.project_id.clone()),
                    Some(wire_acceptance(fold)),
                )
            }
            None => (None, None, None),
        };
        entries.push(RunQueueEntry {
            work_item,
            project,
            run,
            verdict,
            acceptance,
        });
    }
    Ok(QueuePage { entries, has_more })
}

/// How many pool re-admission candidates one walk inspects
/// (denkhaus/work#2115): terminal runs with an OPEN pull request,
/// newest first. The lane backpressure caps open PRs in practice; the
/// bound is the walk's safety, never a correctness limit — a candidate
/// past the bound joins the NEXT read (newest-first keeps the set
/// stable).
const POOL_READMISSION_CANDIDATE_LIMIT: u32 = 100;

/// The merge queue's pool re-admission walk (denkhaus/work#2115): the
/// runs the merge queue must list DESPITE a settled verdict — terminal,
/// unarchived, carrying an OPEN pull request, whose item folds to
/// [`AcceptanceState::NoClaimOpenItem`] (no live claim anywhere on the
/// item, nothing landed), and whose latest `merge` verdict is not
/// `enabled` (an enabled verdict already reached the merger's
/// worklist). The PR anchors the chain post-exit: the run-exit claim
/// release (the pool fold) pulled the run out of the claim chain, but
/// the open PR still carries unlanded work — without re-admission a
/// verdict written in the PR-creation race (between
/// `pull_request.requested` and `pull_request.created`) starves the PR
/// outside every door (the PR #921 shape: refusal at 00:16:21Z, PR
/// created 00:17:07Z). The adjudicator re-verdicts against the PR the
/// run now carries; refused stays the releaser (the walk never touches
/// claims) and the merger's `closable` queue is untouched (a
/// re-admitted run enters only through the merge field's plain read).
///
/// The item folds go through the caller's [`ItemFoldMemo`] — the walk
/// and the entry decoration of the same read fold each item once.
async fn pool_readmission(
    state: &AppState,
    workflow: Option<&str>,
    verdicts: (
        &HashMap<RunId, OrchestrationVerdict>,
        &HashMap<RunId, OrchestrationVerdict>,
    ),
    memo: &mut ItemFoldMemo,
) -> Result<Vec<RunId>> {
    let candidates = state
        .stores
        .run_summaries
        .list(
            &RunSummaryListQuery {
                visibility: RunSummaryVisibility::Selected {
                    statuses: RunStatusKind::TERMINAL_KINDS.to_vec(),
                    archived: false,
                },
                pull_request_state: Some(PullRequestState::Open),
                sort: RunSummarySort::CreatedAt,
                limit: POOL_READMISSION_CANDIDATE_LIMIT,
                ..RunSummaryListQuery::default()
            },
            Utc::now(),
        )
        .await
        .context("listing terminal runs with an open pull request")?;
    let candidates: Vec<_> = candidates
        .data
        .into_iter()
        .filter(|run| run.workflow.slug.as_deref() == workflow)
        .collect();
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<RunId> = candidates.iter().map(|run| run.id).collect();
    let claim_by_run: HashMap<RunId, WorkClaim> = state
        .work_store()
        .latest_claims_of_runs(&ids)
        .await
        .context("reading the candidates' latest claims")?
        .into_iter()
        .map(|claim| (claim.run_id, claim))
        .collect();
    let mut admitted = Vec::new();
    for run in candidates {
        let Some(claim) = claim_by_run.get(&run.id) else {
            // Never claimed: no item chain to re-anchor.
            continue;
        };
        let merge_verdict = verdicts.0.get(&run.id).copied();
        let fold = memo
            .fold(state, &claim.project_id, &claim.item_key, verdicts)
            .await?;
        if readmits_pool_run(Some(claim), merge_verdict, fold) {
            admitted.push(run.id);
        }
    }
    Ok(admitted)
}

/// The walk's admit decision, pure (denkhaus/work#2125): a candidate
/// re-enters the merge queue only with a RELEASED claim (a live claim
/// keeps the run in the queue through the plain anti-join), an item
/// whose chain holds nothing for it ([`AcceptanceState::NoClaimOpenItem`]
/// — nothing landed), and a latest `merge` verdict that is not already
/// `enabled` (re-admitting an enabled run would re-mark it every lap).
/// Every other fold state — a live claim's waiting states, a closed
/// item, landed work — keeps the candidate out.
fn readmits_pool_run(
    claim: Option<&WorkClaim>,
    merge_verdict: Option<OrchestrationVerdict>,
    item_fold: AcceptanceState,
) -> bool {
    match claim {
        // Never claimed: no item chain to re-anchor.
        None => false,
        Some(claim) => {
            if claim.state.holds_item() {
                // A live claim keeps the run in the queue through the
                // plain anti-join — the walk only re-admits pool runs.
                return false;
            }
            if merge_verdict == Some(OrchestrationVerdict::Enabled) {
                // The enabled verdict already handed the run to the
                // merger; re-admitting it would re-mark it every lap.
                return false;
            }
            item_fold == AcceptanceState::NoClaimOpenItem
        }
    }
}

/// The fold-once item memo (denkhaus/work#2125): one queue read folds
/// each `(project, item)` pair EXACTLY ONCE — the pool re-admission
/// walk and the entry decoration shared the same item folds before
/// this struct existed only by accident (the handler folded per entry,
/// the walk folded per candidate, and an item claimed by both paid
/// twice). The resolver is injected so the memo's core is unit-testable
/// without a store: the counting test below proves the once-ness.
#[derive(Debug, Default)]
struct ItemFoldMemo {
    folds: HashMap<(String, String), AcceptanceState>,
}

impl ItemFoldMemo {
    fn new() -> Self {
        Self::default()
    }

    /// Fold one item through an injected resolver, memoized per
    /// `(project, item)`: the resolver runs at most once per key.
    async fn fold_with<F, Fut>(
        &mut self,
        project_id: &str,
        item_key: &str,
        resolver: F,
    ) -> Result<AcceptanceState>
    where
        F: FnOnce(String, String) -> Fut,
        Fut: Future<Output = Result<AcceptanceState>>,
    {
        let key = (project_id.to_string(), item_key.to_string());
        if let Some(fold) = self.folds.get(&key) {
            return Ok(*fold);
        }
        let fold = resolver(key.0.clone(), key.1.clone()).await?;
        self.folds.insert(key, fold);
        Ok(fold)
    }

    /// Fold one item against the stores through the acceptance row
    /// resolver (`acceptance::item_fold`), memoized per `(project,
    /// item)`.
    async fn fold(
        &mut self,
        state: &AppState,
        project_id: &str,
        item_key: &str,
        verdicts: (
            &HashMap<RunId, OrchestrationVerdict>,
            &HashMap<RunId, OrchestrationVerdict>,
        ),
    ) -> Result<AcceptanceState> {
        self.fold_with(project_id, item_key, |project_id, item_key| async move {
            acceptance::item_fold(state, &project_id, &item_key, verdicts).await
        })
        .await
    }
}

/// The wire acceptance state for a derived one (denkhaus/work#1555):
/// the API type stays the generated enum — no parallel DTO, the same
/// posture as the observation feed's `wire_state`.
fn wire_acceptance(state: AcceptanceState) -> RunQueueEntryAcceptance {
    match state {
        AcceptanceState::NoClaimOpenItem => RunQueueEntryAcceptance::NoClaimOpenItem,
        AcceptanceState::NoClaimClosedItem => RunQueueEntryAcceptance::NoClaimClosedItem,
        AcceptanceState::WaitingForMergeVerdict => RunQueueEntryAcceptance::WaitingForMergeVerdict,
        AcceptanceState::MergeRefused => RunQueueEntryAcceptance::MergeRefused,
        AcceptanceState::WaitingForClosable => RunQueueEntryAcceptance::WaitingForClosable,
        AcceptanceState::VerifiedAwaitingClose => RunQueueEntryAcceptance::VerifiedAwaitingClose,
        AcceptanceState::ClosableLanded => RunQueueEntryAcceptance::ClosableLanded,
        AcceptanceState::ClosedUnlanded => RunQueueEntryAcceptance::ClosedUnlanded,
        AcceptanceState::LandedClosed => RunQueueEntryAcceptance::LandedClosed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fold-once invariant (denkhaus/work#2125): the memo resolves
    /// each `(project, item)` at most ONCE no matter how many consumers
    /// ask — the pool walk and the entry decoration of one read share
    /// the answer, and a repeated ask returns the memoized fold.
    #[tokio::test]
    async fn the_item_fold_memo_folds_each_item_once() {
        let mut memo = ItemFoldMemo::new();
        let resolver_calls = std::cell::RefCell::new(0u32);
        let resolver = |project: String, item: String| {
            let calls = &resolver_calls;
            async move {
                *calls.borrow_mut() += 1;
                // A distinguishable fold per item: the memo must return
                // THIS value for every ask of the same key.
                Ok(match (project.as_str(), item.as_str()) {
                    ("fabro", "denkhaus/work#1") => AcceptanceState::NoClaimOpenItem,
                    _ => AcceptanceState::WaitingForMergeVerdict,
                })
            }
        };

        // The pool walk asks for the item, then the entry decoration
        // asks again — one fold, two answers.
        let first = memo
            .fold_with("fabro", "denkhaus/work#1", resolver)
            .await
            .expect("the first fold resolves");
        let second = memo
            .fold_with("fabro", "denkhaus/work#1", resolver)
            .await
            .expect("the memoized ask resolves");
        assert_eq!(first, AcceptanceState::NoClaimOpenItem);
        assert_eq!(
            first, second,
            "a repeated ask answers the memoized fold, not a new one"
        );

        // A DIFFERENT item folds once more — the memo never mixes keys.
        let other = memo
            .fold_with("fabro", "denkhaus/work#2", resolver)
            .await
            .expect("the other item resolves");
        assert_eq!(other, AcceptanceState::WaitingForMergeVerdict);
        assert_eq!(
            *resolver_calls.borrow(),
            2,
            "two items, two resolver runs — the repeat was served from the memo"
        );
    }

    /// The admit-set semantics (denkhaus/work#2115): only a RELEASED
    /// claim on an OPEN, unlanded item re-admits — a live claim, an
    /// enabled merge verdict, a closed or landed item, and no claim at
    /// all all keep the candidate out of the pool arm.
    #[test]
    fn the_pool_readmission_decision_admits_only_released_open_items() {
        use fabro_work::ClaimState;

        fn claim(state: ClaimState) -> WorkClaim {
            WorkClaim {
                claim_id: "claim-1".to_string(),
                project_id: "fabro".to_string(),
                item_key: "denkhaus/work#1".to_string(),
                run_id: fabro_types::RunId::new(),
                lane: "develop".to_string(),
                state,
                granted_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
                released_at: None,
                release_reason: None,
                pr_url: None,
                label_projected_at: None,
                label_cleared_at: None,
                merge_stall_escalated_at: None,
            }
        }

        let released = claim(ClaimState::Released);
        let live = claim(ClaimState::Active);

        let open_pool = AcceptanceState::NoClaimOpenItem;
        // The one admitting shape: released claim, open unlanded item,
        // no enabled verdict.
        assert!(readmits_pool_run(Some(&released), None, open_pool));
        assert!(readmits_pool_run(
            Some(&released),
            Some(OrchestrationVerdict::Refused),
            open_pool
        ));

        // A live claim stays out: the plain anti-join already lists it.
        assert!(!readmits_pool_run(Some(&live), None, open_pool));
        // An enabled verdict already reached the merger's worklist.
        assert!(!readmits_pool_run(
            Some(&released),
            Some(OrchestrationVerdict::Enabled),
            open_pool
        ));
        // Never claimed: no item chain to re-anchor.
        assert!(!readmits_pool_run(None, None, open_pool));
        // Every other fold state keeps the candidate out — a closed or
        // landed item has nothing unlanded to re-anchor.
        for fold in [
            AcceptanceState::NoClaimClosedItem,
            AcceptanceState::WaitingForMergeVerdict,
            AcceptanceState::MergeRefused,
            AcceptanceState::WaitingForClosable,
            AcceptanceState::VerifiedAwaitingClose,
            AcceptanceState::ClosableLanded,
            AcceptanceState::ClosedUnlanded,
            AcceptanceState::LandedClosed,
        ] {
            assert!(
                !readmits_pool_run(Some(&released), None, fold),
                "the fold {fold} never re-admits a pool run"
            );
        }
    }
}
