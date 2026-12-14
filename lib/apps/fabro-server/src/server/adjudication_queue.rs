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
use fabro_api::types::{
    RunQueueEntry, RunQueueEntryClosableVerdict, RunQueueEntryMergeVerdict, RunQueueEntryVerdict,
};
use fabro_store::{RunSummaryListQuery, RunSummarySort, RunSummaryVisibility};
use fabro_types::{
    OrchestrationField, OrchestrationVerdict, PullRequestState, RunId, RunStatusKind,
};
use fabro_work::{AcceptanceState, RunItemAssociation};

use super::{AppState, acceptance};

/// The absent-means-pending verdict fold (denkhaus/work#2214): ONE
/// definition serves every wire mapping of an orchestration verdict —
/// the queried-field echo and the two field-named verdict columns
/// differ only in the generated wire enum they target, and a From impl
/// cannot bridge three distinct generated types. A new
/// OrchestrationVerdict variant compiles through every mapping with
/// ZERO edits while the catch-all pending arm is the right answer for
/// it (a brand-new verdict means no wire vocabulary for it yet, so
/// absent-means-pending covers it), and ONE edit to this body the day
/// it earns a distinct wire variant — never three synchronized
/// matches again.
macro_rules! wire_verdict_fold {
    ($(#[$meta:meta])* $name:ident, $source:ident, $wire:ty) => {
        $(#[$meta])*
        fn $name(verdict: Option<&$source>) -> $wire {
            match verdict {
                Some($source::Parked) => <$wire>::Parked,
                Some($source::Enabled) => <$wire>::Enabled,
                Some($source::Refused) => <$wire>::Refused,
                Some($source::Verified) => <$wire>::Verified,
                // Absent — and any verdict the fold does not name —
                // reads as pending: no orchestration record for the
                // field yet (ADR-0039: pending is the absence of a
                // verdict, never a variant of it).
                _ => <$wire>::Pending,
            }
        }
    };
}

wire_verdict_fold!(
    /// The queried-field echo (denkhaus/work#1616): the
    /// absent-means-pending fold on the field the query asked about.
    wire_queried_verdict,
    OrchestrationVerdict,
    RunQueueEntryVerdict
);

wire_verdict_fold!(
    /// The MERGE field's verdict column (denkhaus/work#1616): the
    /// absent-means-pending fold on the merge field's own map.
    wire_merge_verdict,
    OrchestrationVerdict,
    RunQueueEntryMergeVerdict
);

wire_verdict_fold!(
    /// The CLOSABLE field's verdict column (denkhaus/work#1616): the
    /// absent-means-pending fold on the closable field's own map.
    wire_closable_verdict,
    OrchestrationVerdict,
    RunQueueEntryClosableVerdict
);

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
    // claim's own project, never a hardcoded one. The association door
    // (work#2233) reads the ledger once — no caller builds the
    // run → (project, item) association itself.
    let associations = state
        .work_store()
        .run_item_associations(&run_ids)
        .await
        .context("reading the queued runs' item associations")?;

    let data = state.decorate_run_summaries(runs).await;
    let mut entries = Vec::with_capacity(data.len());
    for run in data {
        let verdict = wire_queried_verdict(verdicts.get(&run.id));
        // The field-named verdict columns (denkhaus/work#1616): the
        // ambiguous queried-field echo above kept a reader from telling
        // the merge verdict from the closable verdict — the 2026-11-22
        // #1615 incident read a closable-pending row as "the merge
        // verdict is unset". Both columns come from the SAME verdict-map
        // pair the whole assembly reads once, so the decoration costs no
        // extra store round-trip.
        let merge_verdict = wire_merge_verdict(merge_verdicts.get(&run.id));
        let closable_verdict = wire_closable_verdict(closable_verdicts.get(&run.id));
        let (work_item, project, acceptance) = match associations.get(&run.id) {
            Some(association) => {
                // The claimed entry carries the item's acceptance fold
                // (denkhaus/work#1555): re-derived per read, never
                // stored — and folded ONCE per item per read through
                // the memo the pool walk already shares.
                let fold = memo
                    .fold(state, &association.project_id, &association.item_key, maps)
                    .await?;
                (
                    Some(association.item_key.clone()),
                    Some(association.project_id.clone()),
                    Some(fold),
                )
            }
            None => (None, None, None),
        };
        entries.push(RunQueueEntry {
            work_item,
            project,
            run,
            verdict,
            merge_verdict,
            closable_verdict,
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
    // `None` filters nothing (work#2117): the read's store query applies
    // no workflow filter for an unscoped read, and the Rust-side filter
    // must match that no-filter shape — not silently keep only runs
    // whose slug is None.
    let candidates: Vec<_> = candidates
        .data
        .into_iter()
        .filter(|run| workflow.is_none_or(|slug| run.workflow.slug.as_deref() == Some(slug)))
        .collect();
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<RunId> = candidates.iter().map(|run| run.id).collect();
    let associations = state
        .work_store()
        .run_item_associations(&ids)
        .await
        .context("reading the candidates' item associations")?;
    let mut admitted = Vec::new();
    for run in candidates {
        let Some(association) = associations.get(&run.id) else {
            // Never claimed: no item chain to re-anchor.
            continue;
        };
        let merge_verdict = verdicts.0.get(&run.id).copied();
        let fold = memo
            .fold(
                state,
                &association.project_id,
                &association.item_key,
                verdicts,
            )
            .await?;
        if readmits_pool_run(Some(association), merge_verdict, fold) {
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
/// item, landed work — keeps the candidate out. Shared verbatim with
/// the mark door's repair-flip evidence check (denkhaus/work#2172), so
/// the queue arm and the door cannot drift.
pub(in crate::server) fn readmits_pool_run(
    association: Option<&RunItemAssociation>,
    merge_verdict: Option<OrchestrationVerdict>,
    item_fold: AcceptanceState,
) -> bool {
    match association {
        // Never claimed: no item chain to re-anchor.
        None => false,
        Some(association) => {
            if association.claim_state.holds_item() {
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

/// The mark door's repair-flip evidence check (denkhaus/work#2172):
/// whether ONE target run qualifies as a pool re-admission candidate —
/// the row-resolved form of the walk above, for the one repair flip the
/// transition table admits (`merge` from `refused` to `enabled`).
/// The projection carries the run half (terminal, unarchived, an OPEN
/// pull request), the work store the claim half (a latest claim that no
/// longer holds the item), and the item fold the chain half
/// ([`AcceptanceState::NoClaimOpenItem`] — nothing landed, nothing
/// live). The pure decision is [`readmits_pool_run`], shared verbatim
/// with the queue walk, so the door and the queue read the same
/// evidence shape. `current_merge_verdict` is the target's materialized
/// latest `merge` verdict as the door read it — the walk's
/// not-already-enabled arm.
pub(in crate::server) async fn pool_readmission_evidence(
    state: &AppState,
    target: &RunId,
    current_merge_verdict: Option<OrchestrationVerdict>,
) -> Result<bool> {
    let Some(projection) = state
        .stores
        .run_summaries
        .load_petri_projection(target)
        .await
        .context("reading the target run's stored projection")?
    else {
        // No projection: no run half to anchor a chain on.
        return Ok(false);
    };
    if !RunStatusKind::TERMINAL_KINDS.contains(&projection.status.kind()) {
        return Ok(false);
    }
    if projection.archived_at.is_some() {
        return Ok(false);
    }
    if projection.pull_request.as_ref().and_then(|link| link.state) != Some(PullRequestState::Open)
    {
        return Ok(false);
    }
    let association = state
        .work_store()
        .run_item_associations(std::slice::from_ref(target))
        .await
        .context("reading the target run's item association")?
        .get(target)
        .cloned();
    let Some(association) = association else {
        // Never claimed: no item chain to re-anchor.
        return Ok(false);
    };
    let verdicts = acceptance::verdict_maps(state).await?;
    let fold = acceptance::item_fold(
        state,
        &association.project_id,
        &association.item_key,
        (&verdicts.0, &verdicts.1),
    )
    .await
    .context("folding the claimed item")?;
    Ok(readmits_pool_run(
        Some(&association),
        current_merge_verdict,
        fold,
    ))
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The one-definition pin (denkhaus/work#2214, the close-when
    /// criterion): the fold's source and target enums are macro
    /// parameters, so a verdict enum carrying a variant
    /// OrchestrationVerdict does NOT carry yet folds through the SAME
    /// body with zero edits — the catch-all arm answers pending, which
    /// is exactly what a brand-new variant means before any gear
    /// writes it — and a fresh wire target needs one macro call, never
    /// a fourth hand-written match. Before the collapse this shape
    /// forced three synchronized matches to gain a variant; now the
    /// macro instantiation below COMPILES, proving the criterion.
    #[test]
    fn a_new_verdict_variant_compiles_through_one_fold_definition() {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum VerdictWithNewVariant {
            Parked,
            Enabled,
            Refused,
            Verified,
            Superseded,
        }

        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum WireVerdict {
            Parked,
            Enabled,
            Refused,
            Verified,
            Pending,
        }

        wire_verdict_fold!(fold_new_verdict, VerdictWithNewVariant, WireVerdict);

        // The named verdicts fold through unchanged...
        for (verdict, expected) in [
            (VerdictWithNewVariant::Parked, WireVerdict::Parked),
            (VerdictWithNewVariant::Enabled, WireVerdict::Enabled),
            (VerdictWithNewVariant::Refused, WireVerdict::Refused),
            (VerdictWithNewVariant::Verified, WireVerdict::Verified),
        ] {
            assert_eq!(fold_new_verdict(Some(&verdict)), expected);
        }
        // ...the NEW variant — the drift risk that used to demand three
        // synchronized edits — compiles and folds to pending without
        // touching the macro body, and so does the absent case.
        assert_eq!(
            fold_new_verdict(Some(&VerdictWithNewVariant::Superseded)),
            WireVerdict::Pending
        );
        assert_eq!(fold_new_verdict(None), WireVerdict::Pending);
    }

    /// The lockstep pin (denkhaus/work#2214): for every verdict
    /// OrchestrationVerdict carries — plus the absent case — the three
    /// production folds (the queried-field echo and the two
    /// field-named columns) agree on the wire variant, so the three
    /// instantiations of the one definition can never drift apart.
    #[test]
    fn the_three_wire_folds_agree_on_every_verdict() {
        for input in [
            None,
            Some(OrchestrationVerdict::Parked),
            Some(OrchestrationVerdict::Enabled),
            Some(OrchestrationVerdict::Refused),
            Some(OrchestrationVerdict::Verified),
        ] {
            let expected = match input {
                None => "Pending".to_string(),
                Some(verdict) => format!("{verdict:?}"),
            };
            for folded in [
                format!("{:?}", wire_queried_verdict(input.as_ref())),
                format!("{:?}", wire_merge_verdict(input.as_ref())),
                format!("{:?}", wire_closable_verdict(input.as_ref())),
            ] {
                assert_eq!(
                    folded, expected,
                    "every wire fold maps {input:?} to the same variant"
                );
            }
        }
    }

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

        fn association(state: ClaimState) -> RunItemAssociation {
            RunItemAssociation {
                project_id:  "fabro".to_string(),
                item_key:    "denkhaus/work#1".to_string(),
                lane:        "develop".to_string(),
                claim_state: state,
            }
        }

        let released = association(ClaimState::Released);
        let live = association(ClaimState::Active);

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

    /// A registered project to grant against (the grant validates the
    /// project row exists).
    async fn state_with_project() -> (
        std::sync::Arc<crate::server::AppState>,
        fabro_work::WorkStore,
    ) {
        let state = crate::test_support::TestAppStateBuilder::new().build();
        let store = fabro_work::WorkStore::new(state.db_pool.clone());
        store
            .upsert_project(&fabro_work::WorkProject {
                project_id:               "fabro".to_string(),
                display_name:             "Fabro".to_string(),
                tracker_provider:         "github".to_string(),
                tracker_repo:             "denkhaus/work".to_string(),
                target_repo:              None,
                project_label:            "project:fabro".to_string(),
                lane_labels:              [("develop".to_string(), "lane:develop".to_string())]
                    .into_iter()
                    .collect(),
                claim_label_prefix:       "fabro:run:".to_string(),
                claim_comment_enabled:    false,
                backpressure_open_pr_cap: 0,
            })
            .await
            .expect("project upserts");
        (state, store)
    }

    /// Seed one terminal run whose runs row carries the open pull
    /// request (the summary copy the pool walk's candidate listing
    /// reads), plus the petri projection row the fold reads.
    async fn seed_terminal_pr_run(state: &crate::server::AppState, run_id: fabro_types::RunId) {
        let mut projection = fabro_types::RunProjection::new(
            "the pool candidate".to_string(),
            fabro_types::RunSpec {
                run_id,
                settings: fabro_types::WorkflowSettings::default(),
                graph: fabro_types::RunGraph::new("test"),
                graph_source: None,
                workflow_slug: Some("develop".to_string()),
                workflow_version_id: None,
                target: None,
                automation: None,
                source_directory: None,
                labels: std::collections::HashMap::new(),
                provenance: fabro_types::test_support::test_run_provenance(),
                definition_blob: None,
                spec_blob: None,
                git: None,
                fork_source_ref: None,
                admission: fabro_types::PetriAdmission::default(),
            },
            chrono::Utc::now(),
        );
        projection.status = fabro_types::RunStatus::Succeeded {
            reason: fabro_types::SuccessReason::Completed,
        };
        projection.pull_request = Some(fabro_types::PullRequestLink {
            owner:            "denkhaus".to_string(),
            repo:             "fabro".to_string(),
            number:           4242,
            state:            Some(fabro_types::PullRequestState::Open),
            merge_commit_sha: None,
        });
        let pool = state.stores.run_summaries.pool();
        let mut tx = pool.begin().await.expect("seed tx");
        fabro_store::RunSummaryStore::write_petri_run_row_on_connection(
            &mut tx,
            &run_id,
            &projection,
        )
        .await
        .expect("run row seed");
        let projection_json = serde_json::to_string(&projection).expect("projection json");
        sqlx::query(
            "INSERT INTO petri_projection (run_id, projection_json, fold_json, \
             positions_json, stream_seq, updated_at_ms) VALUES (?, ?, '{}', '{}', 0, 0) \
             ON CONFLICT(run_id) DO UPDATE SET projection_json = excluded.projection_json",
        )
        .bind(run_id.to_string())
        .bind(projection_json)
        .execute(&mut *tx)
        .await
        .expect("projection row seed");
        tx.commit().await.expect("seed commit");
    }

    /// THE POOL ARM'S SHAPE PIN (denkhaus/work#2168 clause 2, ADR-0061
    /// decision 4: every terminal run with an open pull request is
    /// reachable by at least one worklist): the pool re-admission walk
    /// END TO END — a terminal run with an open pull request, its claim
    /// RELEASED (the run-exit release shape), the item open, and a
    /// `refused` merge verdict. The refusal is SETTLED, so the plain
    /// anti-join drops the run — only the pool arm can list it, and
    /// this pin proves the walk does, on the SCOPED read the queue's
    /// declared consumers use (`--workflow develop`; the adjudicator's
    /// fast path, the closing-pass smoke). The merger-worklist shape
    /// (an enabled run kept by the fold's PR copy despite a stale
    /// summary) is work#2167's regression test
    /// (`closable_queue_keeps_an_enabled_run_when_only_the_fold_carries_the_pr`,
    /// fabro-store `run_summary_store.rs`); together the two pins close
    /// clause 2's worklists.
    ///
    /// Found while pinning, fixed as work#2117: the walk's candidate
    /// filter used to compare `run.workflow.slug.as_deref() ==
    /// workflow`, so an UNFILTERED read (`workflow = None`) kept only
    /// slug-less runs — a semantic mismatch with the store SQL, which
    /// applies no workflow filter for `None`. The filter now skips
    /// itself for `None` (the no-filter call shape); the pin
    /// `the_pool_readmission_walk_admits_slug_carrying_runs_unfiltered`
    /// proves it end to end.
    /// Residual gap, documented as work#2167's fix direction item 2
    /// (unlanded): the walk's candidate listing reads the SUMMARY PR
    /// copy — a stale summary hides a pool candidate the petri fold
    /// carries.
    #[tokio::test]
    async fn the_pool_readmission_walk_reaches_a_refused_pr_carrying_run() {
        let (state, store) = state_with_project().await;
        let run_id = fabro_types::RunId::new();
        let granted = store
            .grant(&fabro_work::GrantRequest {
                project_id: "fabro".to_string(),
                item_key: format!("denkhaus/work/{run_id}"),
                run_id,
                lane: "develop".to_string(),
            })
            .await
            .expect("grant");
        let fabro_work::GrantOutcome::Granted(claim) = granted else {
            panic!("the grant wins");
        };
        // The run-exit release: the claim leaves the ledger, the run
        // stays behind with its open pull request.
        store
            .release(&claim.claim_id, "run failed pre-verdict")
            .await
            .expect("release");
        seed_terminal_pr_run(&state, run_id).await;
        // The settled refusal that drops the run from the anti-join.
        state
            .stores
            .run_summaries
            .platform_records()
            .append(
                &run_id,
                &fabro_store::platform_records::PlatformRecord::RunOrchestration(
                    fabro_store::platform_records::RunOrchestrationRecord {
                        field:   fabro_types::OrchestrationField::Merge,
                        verdict: fabro_types::OrchestrationVerdict::Refused,
                        by_run:  None,
                    },
                ),
                None,
            )
            .await
            .expect("verdict seed");

        // The merge field's PLAIN sweep, workflow-scoped (the declared
        // consumers' shape: the adjudicator's fast path reads
        // `--workflow develop`).
        let page = queue(
            &state,
            &AdjudicationQueueQuery {
                field:       OrchestrationField::Merge,
                workflow:    Some("develop".to_string()),
                verdict:     None,
                requirement: None,
            },
            10,
        )
        .await
        .expect("the queue reads");

        assert!(
            page.entries.iter().any(|entry| entry.run.id == run_id),
            "the pool arm re-admits the refused PR-carrying run: the settled \
             refusal must not strand a terminal run's open pull request \
             outside every worklist (work#2168 clause 2); got {:?}",
            page.entries
                .iter()
                .map(|entry| entry.run.id)
                .collect::<Vec<_>>()
        );
    }

    /// The no-filter call shape's pin (work#2117): the pool arm's
    /// Rust-side workflow filter skips itself when workflow is None,
    /// matching the store SQL's no-filter behavior — a slug-carrying
    /// pool candidate is admitted on the unscoped read, where the old
    /// equality comparison against the Option silently kept only runs
    /// whose slug was None.
    #[tokio::test]
    async fn the_pool_readmission_walk_admits_slug_carrying_runs_unfiltered() {
        let (state, store) = state_with_project().await;
        let run_id = fabro_types::RunId::new();
        let granted = store
            .grant(&fabro_work::GrantRequest {
                project_id: "fabro".to_string(),
                item_key: format!("denkhaus/work/{run_id}"),
                run_id,
                lane: "develop".to_string(),
            })
            .await
            .expect("grant");
        let fabro_work::GrantOutcome::Granted(claim) = granted else {
            panic!("the grant wins");
        };
        store
            .release(&claim.claim_id, "run failed pre-verdict")
            .await
            .expect("release");
        // The seeded run's workflow slug is Some("develop") — exactly
        // the shape the old filter dropped on the unscoped read.
        seed_terminal_pr_run(&state, run_id).await;
        state
            .stores
            .run_summaries
            .platform_records()
            .append(
                &run_id,
                &fabro_store::platform_records::PlatformRecord::RunOrchestration(
                    fabro_store::platform_records::RunOrchestrationRecord {
                        field:   fabro_types::OrchestrationField::Merge,
                        verdict: fabro_types::OrchestrationVerdict::Refused,
                        by_run:  None,
                    },
                ),
                None,
            )
            .await
            .expect("verdict seed");

        // The merge field's PLAIN sweep, UNSCOPED (workflow = None): the
        // no-filter call shape whose Rust-side filter must match the
        // store SQL's no-filter behavior.
        let page = queue(
            &state,
            &AdjudicationQueueQuery {
                field:       OrchestrationField::Merge,
                workflow:    None,
                verdict:     None,
                requirement: None,
            },
            10,
        )
        .await
        .expect("the queue reads");

        assert!(
            page.entries.iter().any(|entry| entry.run.id == run_id),
            "the pool arm admits the slug-carrying run on the unscoped \
             read (work#2117): the Rust-side filter must skip itself for \
             workflow = None like the store SQL does; got {:?}",
            page.entries
                .iter()
                .map(|entry| entry.run.id)
                .collect::<Vec<_>>()
        );
    }
}
