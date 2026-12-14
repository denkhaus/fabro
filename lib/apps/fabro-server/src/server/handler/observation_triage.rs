//! The observation triage read model's shared half (work#1385): the
//! linked-item resolution the feed pages and the write-door
//! re-derivation both ride, the derivation itself, and the hook every
//! write door calls to materialize the derived state beside the record.
//!
//! Two databases, one server: the observation RECORDS (and the
//! materialized triage state beside them) live in the summaries/records
//! store, while the LINKS and DECISIONS the derivation reads live in
//! the work store. The re-derive hook therefore lives HERE — the
//! handler layer holds both stores — never inside fabro-work. Every
//! write door that can change a record's derived state calls
//! [`rederive_and_materialize`] once per write: the record append, the
//! link and unlink doors, the create door's filing links, and the
//! manage door's decision writes.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::Utc;
use fabro_api::types::{
    GlobalObservationState, ObservationTriageDecision, ObservationWorkItemLinkItemState,
};
use fabro_store::platform_records::ObservationState;
use fabro_types::RunId;
use fabro_work::{ClaimState, ObservationDecision};
use futures_util::future::join_all;

use super::super::AppState;

/// The wire name of the `no_filing` decision — the one value the
/// derivation's linkless branch keys on; a const so the wire vocabulary
/// has one owner beside the OpenAPI enum.
pub(super) const NO_FILING_DECISION: &str = "no_filing";

/// The wire name of the `filing_blocked` decision (work#1585) — the park
/// decision a FAILED filing write leaves behind; a const beside
/// [`NO_FILING_DECISION`] so the wire vocabulary has one owner beside the
/// OpenAPI enum.
pub(super) const FILING_BLOCKED_DECISION: &str = "filing_blocked";

/// The bounded concurrency of one record's tracker resolution joins
/// (work#1379): a page with hundreds of distinct linked items must not
/// fire unbounded concurrent tracker reads — the secondary-rate-limit
/// generator the #570 stale-degradation backoff then pays for.
pub(super) const RESOLVE_CONCURRENCY: usize = 16;

/// The `filing_blocked` park's TTL (work#1585, user call): 6 hours. The
/// decision row's `decided_at` is the clock; each retry re-parks with a
/// fresh timestamp. The TTL's ONE truth lives in the derivation — never
/// as a cutoff in SQL.
pub(super) const FILING_BLOCKED_TTL_MS: i64 = 6 * 60 * 60 * 1000;

/// The derivation (work#1385): one observation record's state from its
/// category, its linked items' resolved live states and its decision
/// row. Link presence beats the decision row (ADR-0044): a filing
/// overrides wherever both exist. Linkless WITHOUT a decision, the
/// record is at its birth state — per category (work#2000), the ONE
/// rule [`ObservationState::birth_state`] owns: a note reads `none` (a
/// note cannot be triaged; nothing was owed, nothing was decided),
/// painpoints and deferred entries read `untriaged`. Linkless, a
/// `no_filing` decision reads `reviewed` — the triager judged and no
/// item was warranted — and everything else reads `untriaged`. A
/// `filing_blocked` decision (work#1585) reads `filing_blocked` while
/// it is YOUNGER than the park TTL ([`FILING_BLOCKED_TTL_MS`], clocked
/// against `now_ms` on the decision's `decided_at`) and re-derives the
/// record's birth state once the park expires (`untriaged` for a
/// painpoint, `none` for a note) — the record comes back without a
/// write touching it. An unresolved item (the tracker answered
/// not-found, or the read failed) counts as not-closed: the record
/// keeps `filed` rather than guessing a terminal state.
///
/// This derivation never returns [`ObservationState::Archived`]:
/// that state is the READ-TIME archive rule (work#1372, Option B) —
/// the operator archive IS a review decision, so the feed read derives
/// the terminal `archived` state for EVERY record of a run whose
/// `lifecycle.archived_at` is set, links and decisions notwithstanding
/// (filings made before the archive stay visible beside the state).
/// The feed's SQL filter mirrors the rule through the `runs` archive
/// overlay; the write doors keep materializing THIS derivation's
/// states, so the archive never rides a write or a migration.
pub(super) fn derive_triage(
    category: fabro_types::ObservationCategory,
    linked_items: &[Option<LinkedItemState>],
    decision: Option<(&str, i64)>,
    now_ms: i64,
) -> ObservationState {
    if linked_items.is_empty() {
        let Some((decision, decided_at_ms)) = decision else {
            // No links and no decision: the record sits at its birth
            // state (work#2000) — per category, the append door's rule.
            return ObservationState::birth_state(category);
        };
        if decision == NO_FILING_DECISION {
            return ObservationState::Reviewed;
        }
        // The park arm (work#1585): a young `filing_blocked` decision
        // keeps the record parked; past the TTL the record re-derives
        // its birth state and re-serves (a painpoint reads `untriaged`,
        // a note reads `none` — work#2000) — the decision row's
        // `decided_at` is the clock, each retry re-parks fresh. A
        // negative age (clock skew after the park) still parks.
        if decision == FILING_BLOCKED_DECISION && now_ms - decided_at_ms < FILING_BLOCKED_TTL_MS {
            return ObservationState::FilingBlocked;
        }
        return ObservationState::birth_state(category);
    }
    if linked_items.contains(&Some(LinkedItemState::InProgress)) {
        return ObservationState::InProgress;
    }
    if linked_items
        .iter()
        .any(|state| *state != Some(LinkedItemState::Closed))
    {
        return ObservationState::Filed;
    }
    ObservationState::Closed
}

/// The wire state for a derived one (the API type stays the generated
/// enum — no parallel DTO, no bridge beyond this match).
pub(super) fn wire_state(state: ObservationState) -> GlobalObservationState {
    match state {
        ObservationState::None => GlobalObservationState::None,
        ObservationState::Untriaged => GlobalObservationState::Untriaged,
        ObservationState::Filed => GlobalObservationState::Filed,
        ObservationState::InProgress => GlobalObservationState::InProgress,
        ObservationState::Closed => GlobalObservationState::Closed,
        ObservationState::Reviewed => GlobalObservationState::Reviewed,
        ObservationState::FilingBlocked => GlobalObservationState::FilingBlocked,
        ObservationState::Archived => GlobalObservationState::Archived,
    }
}

/// The wire triage block (ADR-0044's read side, work#2031): the
/// decision row as stored — what was judged, the mandatory reason, the
/// clock and the writing run. Every field null when no decision exists
/// (records without one carry the all-null block; the record's BIRTH
/// stays fieldless). A work-item link outranks the row in the DERIVED
/// state (a later filing overrides); this block surfaces the decision
/// row itself, so the rationale is readable wherever it was written.
pub(super) fn wire_triage_decision(
    decision: Option<&ObservationDecision>,
) -> ObservationTriageDecision {
    match decision {
        Some(decision) => ObservationTriageDecision {
            decision:   Some(decision.decision.clone()),
            reason:     Some(decision.reason.clone()),
            decided_at: Some(decision.decided_at),
            by_run:     decision.by_run.map(|run| run.to_string()),
        },
        None => ObservationTriageDecision {
            decision:   None,
            reason:     None,
            decided_at: None,
            by_run:     None,
        },
    }
}

/// The live item state behind one wire link, as the observations column
/// shows it: open, open with a live claim (a run is working it), closed,
/// or merged (denkhaus/work#1298: the closure rode a merged PR).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LinkedItemState {
    Open,
    InProgress,
    Merged,
    Closed,
}

impl LinkedItemState {
    pub(super) fn into_wire(self) -> ObservationWorkItemLinkItemState {
        match self {
            Self::Open => ObservationWorkItemLinkItemState::Open,
            Self::InProgress => ObservationWorkItemLinkItemState::InProgress,
            Self::Merged => ObservationWorkItemLinkItemState::Merged,
            Self::Closed => ObservationWorkItemLinkItemState::Closed,
        }
    }
}

/// Resolve one linked item's state. The claim ledger outranks the
/// tracker read: a live claim means the item is open and being worked,
/// whatever the provider's indexing lag says.
///
/// The answer says WHY a state is missing (denkhaus/work#1364):
/// [`LinkedItemResolution::NotFound`] is the tracker's verdict that the
/// item is gone, [`LinkedItemResolution::Stale`] is a degradation — the
/// tracker could not be asked (project gone, credentials) or failed the
/// read (installation budget exhausted even after the client's
/// rate-limit retries). The feed surfaces stale as
/// `item_state_stale` instead of silently null.
#[derive(Clone, Debug)]
pub(super) enum LinkedItemResolution {
    /// The tracker answered with the item's live state and URL.
    Resolved(ResolvedLinkedItem),

    /// The tracker answered: no such item — a verdict, not a failure.
    NotFound,

    /// The read FAILED (rate limit, transport, configuration) — the
    /// null state is a degradation, not a verdict.
    Stale,
}

impl LinkedItemResolution {
    /// The state half of the resolution as the derivation reads it:
    /// an unresolved item (not-found, stale) contributes `None`, the
    /// wire's honest null.
    pub(super) fn state(&self) -> Option<LinkedItemState> {
        match self {
            Self::Resolved(item) => Some(item.state),
            Self::NotFound | Self::Stale => None,
        }
    }
}

/// A linked work item's live state and tracker URL, resolved together in one
/// tracker round-trip (denkhaus/work#1235: the client never builds forge
/// URLs — the work item is an abstract interface).
#[derive(Clone, Debug)]
pub(super) struct ResolvedLinkedItem {
    pub state: LinkedItemState,
    pub url:   String,
}

pub(super) async fn resolve_linked_item(
    state: &AppState,
    project_id: &str,
    item_key: &str,
) -> LinkedItemResolution {
    let Some(project) = state.work_store().project(project_id).await.ok().flatten() else {
        return LinkedItemResolution::Stale;
    };
    let Ok(tracker) = state.work_tracker_for_project(&project).await else {
        return LinkedItemResolution::Stale;
    };
    let item = match tracker.get(&project, item_key).await {
        Ok(Some(item)) => item,
        // The tracker answered: the item is gone — a verdict.
        Ok(None) => return LinkedItemResolution::NotFound,
        // The read failed (rate-limit budget exhausted, transport) — a
        // degradation the feed must mark, not hide (denkhaus/work#1364).
        Err(_) => return LinkedItemResolution::Stale,
    };
    let state = if matches!(
        state
            .work_store()
            .active_claim_for_item(project_id, item_key)
            .await,
        Ok(Some(_))
    ) {
        LinkedItemState::InProgress
    } else {
        match item.state.as_str() {
            // The tracker's closed verdict colors `merged` when the
            // item's closure rode a merged PR (denkhaus/work#1298): its
            // latest landed claim carries the pull-request URL. One
            // memoized read per distinct item — the resolver's cache
            // dedupes. A failed ledger read degrades to the tracker's
            // verdict — plain closed, not a stale column: the tracker
            // answered; only the merged refinement is lost.
            "closed" => {
                if matches!(
                    state
                        .work_store()
                        .landed_claim_with_pr_for_item(project_id, item_key)
                        .await,
                    Ok(Some(_))
                ) {
                    LinkedItemState::Merged
                } else {
                    LinkedItemState::Closed
                }
            }
            _ => LinkedItemState::Open,
        }
    };
    LinkedItemResolution::Resolved(ResolvedLinkedItem {
        state,
        url: item.url,
    })
}

/// The per-request batch of linked item states (denkhaus/work#1362):
/// each distinct (project, item) resolves EXACTLY ONCE per request —
/// the tracker read and the claim-ledger read behind
/// [`resolve_linked_item`] are memoized here, so a page of records
/// linking the same item costs one round-trip, not one per record per
/// link. One resolver lives for one HTTP request (or one write-door
/// derivation) and is dropped with it: no cross-request state, no
/// invalidation, no stale columns.
pub(super) struct LinkedItemResolver<'a> {
    state:               &'a AppState,
    // The memoized resolutions, keyed by distinct (project, item): the
    // page join probes and fills it directly (the module pair shares
    // one visibility scope).
    pub(super) resolved: HashMap<(String, String), LinkedItemResolution>,
}

impl<'a> LinkedItemResolver<'a> {
    pub(super) fn new(state: &'a AppState) -> Self {
        Self {
            state,
            resolved: HashMap::new(),
        }
    }

    pub(super) async fn resolve(
        &mut self,
        project_id: &str,
        item_key: &str,
    ) -> LinkedItemResolution {
        let cache_key = (project_id.to_owned(), item_key.to_owned());
        if let Some(hit) = self.resolved.get(&cache_key) {
            return hit.clone();
        }
        let resolved = resolve_linked_item(self.state, project_id, item_key).await;
        self.resolved.insert(cache_key, resolved.clone());
        resolved
    }
}

/// Decorate a page of run summaries with each run's CURRENT work item's
/// live state (denkhaus/work#1511): the run rows the board tiles and
/// the runs table render carry the same state vocabulary the
/// observation links serve, so every work-item link surface colors by
/// the tracked work's observed state — never by which surface renders
/// it.
///
/// The claim ledger names the (project, item) pair each run worked —
/// read through the association door (work#2233), the ONE run → item
/// policy: the ledger's latest claim, live or terminal, never the row
/// copy the projection fold clears at `WorkLanded`/`WorkReleased`
/// (work#1128 — the row-copy join left a landed run's board tile
/// undecorated while its deletion blocker still named the item). A
/// landed claim RESTORES the item the fold cleared; a live claim
/// refreshes the copy to the ledger's item when a stale copy drifted;
/// a released claim re-enters nothing — the released association keeps
/// the claimed-seed neutral fallback (work#2058: the released claim's
/// state is not the tile's to color). The per-request resolver resolves
/// each DISTINCT pair once (work#1362). Fail-open by design: a failed
/// ledger read or a failed tracker read never loses the list — the
/// affected rows keep the field absent (a tracker failure inside the
/// resolver marks `state_stale`, the #1364 degradation contract) and
/// the loss is logged.
pub(in crate::server) async fn decorate_current_work_item_states(
    state: &AppState,
    runs: &mut [fabro_types::Run],
) {
    let run_ids = runs.iter().map(|run| run.id).collect::<Vec<_>>();
    let associations = match state.work_store().run_item_associations(&run_ids).await {
        Ok(associations) => associations,
        Err(error) => {
            tracing::warn!(
                error = ?error,
                runs = run_ids.len(),
                "run list claim read failed; serving the page without work-item states"
            );
            return;
        }
    };
    let mut resolver = LinkedItemResolver::new(state);
    for run in runs.iter_mut() {
        let Some(association) = associations.get(&run.id) else {
            // Never claimed: nothing to resolve through.
            continue;
        };
        if association.claim_state == ClaimState::Released {
            // A released claim re-enters nothing (work#2058): the
            // neutral claimed-seed fallback owns the released
            // association — this surface does not color it.
            continue;
        }
        // A LIVE claim refreshes a drifted copy to the ledger's item;
        // a LANDED claim restores the item the fold cleared. Either
        // way the ledger's item is the decoration's key.
        run.current_work_item = Some(association.item_key.clone());
        let resolution = resolver
            .resolve(&association.project_id, &association.item_key)
            .await;
        let current = match resolution {
            LinkedItemResolution::Resolved(item) => fabro_types::RunCurrentWorkItemState {
                state:       Some(match item.state {
                    LinkedItemState::Open => fabro_types::RunCurrentWorkItemLiveState::Open,
                    LinkedItemState::InProgress => {
                        fabro_types::RunCurrentWorkItemLiveState::InProgress
                    }
                    LinkedItemState::Merged => fabro_types::RunCurrentWorkItemLiveState::Merged,
                    LinkedItemState::Closed => fabro_types::RunCurrentWorkItemLiveState::Closed,
                }),
                state_stale: false,
                url:         Some(item.url),
            },
            LinkedItemResolution::NotFound => fabro_types::RunCurrentWorkItemState {
                state:       None,
                state_stale: false,
                url:         None,
            },
            LinkedItemResolution::Stale => fabro_types::RunCurrentWorkItemState {
                state:       None,
                state_stale: true,
                url:         None,
            },
        };
        run.current_work_item_state = Some(current);
    }
}

/// The write doors' re-derive hook (work#1385): read the record's links
/// and decision from the work store, resolve the linked items' live
/// states (memoized per distinct item), derive the triage state, and
/// materialize it beside the record. Every door calls this once per
/// write; the record append's door additionally guarantees an initial
/// `untriaged` row transactionally inside the store itself, so a
/// triage-filtered feed can never miss a stored record.
///
/// Fail-open by design: a failed re-derivation logs and leaves the
/// previous materialized state in place — the write itself succeeded,
/// and the corner (the state stays materialized until the next write)
/// is the documented contract, not a hidden drift. A link written for a
/// sequence that has no record yet materializes its state too — the row
/// is inert until the record exists, and a later append keeps it
/// (`DO NOTHING`), so the pre-linked sequence reads truthfully.
pub(super) async fn rederive_and_materialize(state: &Arc<AppState>, run_id: &RunId, seq: u64) {
    if let Err(error) = try_rederive_and_materialize(state, run_id, seq).await {
        tracing::warn!(
            error = ?error,
            run_id = %run_id,
            seq,
            "observation triage re-derivation failed; the record keeps its materialized \
             state until the next write touches it"
        );
    }
}

async fn try_rederive_and_materialize(
    state: &Arc<AppState>,
    run_id: &RunId,
    seq: u64,
) -> anyhow::Result<()> {
    // The birth rule is per category (work#2000), so the derivation
    // reads the record's category off the stored payload — the links and
    // decisions below do not carry it. A vanished record derives the
    // conservative owes-a-decision default (the pre-work#2000 reading).
    let category = state
        .stores
        .run_summaries
        .platform_records()
        .observation_category(run_id, seq)
        .await?
        .unwrap_or(fabro_types::ObservationCategory::Painpoint);
    let work = state.work_store();
    let links: Vec<fabro_work::ObservationLink> = work
        .linked_items_for_run(run_id)
        .await?
        .into_iter()
        .filter(|link| link.seq == seq)
        .collect();
    let decision = work
        .decisions_for_run(run_id)
        .await?
        .into_iter()
        .find(|decision| decision.seq == seq)
        .map(|decision| (decision.decision, decision.decided_at.timestamp_millis()));
    let now_ms = Utc::now().timestamp_millis();
    let decision = decision
        .as_ref()
        .map(|(decision, decided_at_ms)| (decision.as_str(), *decided_at_ms));
    let derived = if links.is_empty() {
        // Linkless records derive from the decision row alone — no
        // tracker I/O (the presence short-circuit, work#1379, holds at
        // write time too).
        derive_triage(category, &[], decision, now_ms)
    } else {
        // The distinct linked items resolve once each, in bounded
        // concurrent joins; the resolver memoizes across the record.
        let mut pending: Vec<(String, String)> = Vec::new();
        for link in &links {
            let key = (link.project_id.clone(), link.item_key.clone());
            if !pending.contains(&key) {
                pending.push(key);
            }
        }
        let mut resolutions = Vec::with_capacity(pending.len());
        for chunk in pending.chunks(RESOLVE_CONCURRENCY) {
            let part =
                join_all(chunk.iter().map(|(project_id, item_key)| {
                    resolve_linked_item(state, project_id, item_key)
                }))
                .await;
            resolutions.extend(part);
        }
        let states: Vec<Option<LinkedItemState>> = resolutions
            .iter()
            .map(LinkedItemResolution::state)
            .collect();
        derive_triage(category, &states, decision, now_ms)
    };
    state
        .stores
        .run_summaries
        .platform_records()
        .materialize_observation_triage(run_id, seq, derived)
        .await?;
    tracing::debug!(
        run_id = %run_id,
        seq,
        state = %derived,
        "observation state materialized"
    );
    Ok(())
}

#[cfg(test)]
mod link_resolution_tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use fabro_work::{TrackerProvider, WorkItem, WorkItemDraft, WorkItemFilter, WorkProject};

    use super::{LinkedItemResolution, LinkedItemState};
    use crate::server::AppState;
    use crate::test_support::TestAppStateBuilder;

    /// A tracker whose `get` answers one scripted item — the seam the
    /// observation tables' link resolution reads through
    /// (denkhaus/work#1235: state and URL resolve together, one
    /// round-trip). `get_fails` scripts the degraded read of
    /// denkhaus/work#1364: the installation budget is exhausted and the
    /// client's retries are spent.
    struct UrlScriptedTracker {
        item:      Option<WorkItem>,
        get_fails: bool,
    }

    #[async_trait]
    impl TrackerProvider for UrlScriptedTracker {
        async fn list(
            &self,
            _project: &WorkProject,
            _filter: WorkItemFilter,
        ) -> anyhow::Result<Vec<WorkItem>> {
            Ok(Vec::new())
        }

        async fn get(
            &self,
            _project: &WorkProject,
            _item_key: &str,
        ) -> anyhow::Result<Option<WorkItem>> {
            if self.get_fails {
                anyhow::bail!("API rate limit exceeded for installation ID 161242007");
            }
            Ok(self.item.clone())
        }

        async fn create(
            &self,
            _project: &WorkProject,
            _draft: WorkItemDraft,
        ) -> anyhow::Result<WorkItem> {
            anyhow::bail!("not needed")
        }

        async fn update(
            &self,
            _project: &WorkProject,
            _item_key: &str,
            _title: Option<&str>,
            _body: Option<&str>,
        ) -> anyhow::Result<WorkItem> {
            anyhow::bail!("not needed")
        }

        async fn close(
            &self,
            _project: &WorkProject,
            _item_key: &str,
            _reason: &str,
        ) -> anyhow::Result<()> {
            anyhow::bail!("not needed")
        }

        async fn comment(
            &self,
            _project: &WorkProject,
            _item_key: &str,
            _body: &str,
        ) -> anyhow::Result<()> {
            anyhow::bail!("not needed")
        }

        async fn project_claim(
            &self,
            _project: &WorkProject,
            _item_key: &str,
            _run_id: &str,
        ) -> anyhow::Result<()> {
            anyhow::bail!("not needed")
        }

        async fn clear_claim(
            &self,
            _project: &WorkProject,
            _item_key: &str,
            _run_id: &str,
        ) -> anyhow::Result<()> {
            anyhow::bail!("not needed")
        }
    }

    fn scripted_item(state: &str, url: &str) -> WorkItem {
        WorkItem {
            item_key:   "denkhaus/work#12".to_string(),
            title:      "Scripted".to_string(),
            body:       String::new(),
            state:      state.to_string(),
            labels:     Vec::new(),
            priority:   2,
            url:        url.to_string(),
            updated_at: None,
            created_at: None,
            closed_at:  None,
        }
    }

    async fn state_with(tracker: UrlScriptedTracker) -> Arc<AppState> {
        let state = TestAppStateBuilder::new()
            .work_tracker(Arc::new(tracker) as Arc<dyn TrackerProvider>)
            .build();
        let store = fabro_work::WorkStore::new(state.db_pool.clone());
        store
            .upsert_project(&WorkProject {
                project_id:               "fabro".to_string(),
                display_name:             "Fabro".to_string(),
                tracker_provider:         "github".to_string(),
                tracker_repo:             "denkhaus/work".to_string(),
                target_repo:              None,
                project_label:            "project:fabro".to_string(),
                lane_labels:              [("loop".to_string(), "lane:loop".to_string())]
                    .into_iter()
                    .collect(),
                claim_label_prefix:       "fabro:run:".to_string(),
                claim_comment_enabled:    false,
                backpressure_open_pr_cap: 0,
            })
            .await
            .expect("project upserts");
        state
    }

    #[tokio::test]
    async fn a_resolved_link_carries_its_state_and_tracker_url_together() {
        let state = state_with(UrlScriptedTracker {
            item:      Some(scripted_item(
                "open",
                "https://tracker.example/denkhaus/work/issues/12",
            )),
            get_fails: false,
        })
        .await;

        let resolved = super::resolve_linked_item(&state, "fabro", "denkhaus/work#12").await;

        let LinkedItemResolution::Resolved(resolved) = resolved else {
            panic!("the scripted item resolves: {resolved:?}");
        };
        assert!(
            matches!(resolved.state, LinkedItemState::Open),
            "the live state rides the resolution"
        );
        assert_eq!(
            resolved.url, "https://tracker.example/denkhaus/work/issues/12",
            "the tracker URL rides the SAME round-trip — clients never build forge URLs"
        );
    }

    #[tokio::test]
    async fn a_closed_item_resolves_closed_with_its_url() {
        let state = state_with(UrlScriptedTracker {
            item:      Some(scripted_item(
                "closed",
                "https://tracker.example/denkhaus/work/issues/12",
            )),
            get_fails: false,
        })
        .await;

        let resolved = super::resolve_linked_item(&state, "fabro", "denkhaus/work#12").await;

        let LinkedItemResolution::Resolved(resolved) = resolved else {
            panic!("the scripted item resolves: {resolved:?}");
        };
        assert!(matches!(resolved.state, LinkedItemState::Closed));
        assert_eq!(
            resolved.url,
            "https://tracker.example/denkhaus/work/issues/12"
        );
    }

    #[tokio::test]
    async fn an_absent_item_is_the_trackers_verdict_not_a_stale_read() {
        let state = state_with(UrlScriptedTracker {
            item:      None,
            get_fails: false,
        })
        .await;

        assert!(
            matches!(
                super::resolve_linked_item(&state, "fabro", "denkhaus/work#13").await,
                LinkedItemResolution::NotFound
            ),
            "the tracker answered — honest nulls, no staleness"
        );
    }

    #[tokio::test]
    async fn a_failed_tracker_read_is_stale_not_silently_null() {
        let state = state_with(UrlScriptedTracker {
            item:      None,
            get_fails: true,
        })
        .await;

        assert!(
            matches!(
                super::resolve_linked_item(&state, "fabro", "denkhaus/work#12").await,
                LinkedItemResolution::Stale
            ),
            "the failed read is the explicit degradation denkhaus/work#1364 names"
        );
    }

    /// The derivation's truth table (work#1385): the linkless arms key
    /// on the decision row and, absent one, on the record's birth state
    /// per category (work#2000 — a note reads `none`, a painpoint reads
    /// `untriaged`), the linked arms rank in_progress over filed over
    /// closed, and an unresolved item keeps the record `filed` rather
    /// than guessing a terminal state.
    #[test]
    fn the_derivation_ranks_links_over_decisions_and_states_over_presence() {
        use fabro_store::platform_records::ObservationState as State;

        use super::derive_triage;

        let painpoint = fabro_types::ObservationCategory::Painpoint;
        let note = fabro_types::ObservationCategory::Note;

        assert_eq!(
            derive_triage(painpoint, &[], None, 0),
            State::Untriaged,
            "a linkless painpoint without a decision reads its birth state untriaged"
        );
        assert_eq!(
            derive_triage(note, &[], None, 0),
            State::None,
            "a linkless note without a decision reads its birth state none (work#2000) — \
             no judgment was made and none is owed"
        );
        assert_eq!(
            derive_triage(note, &[], Some((super::NO_FILING_DECISION, 0)), 0),
            State::Reviewed,
            "a no_filing decision reads reviewed regardless of category — \
             the triager judged"
        );
        assert_eq!(
            derive_triage(painpoint, &[], Some((super::NO_FILING_DECISION, 0)), 0),
            State::Reviewed,
            "a linkless no_filing decision reads reviewed"
        );
        assert_eq!(
            derive_triage(
                note,
                &[Some(LinkedItemState::Open)],
                Some((super::NO_FILING_DECISION, 0)),
                0
            ),
            State::Filed,
            "link rows beat the decision row — a filing overrides (ADR-0044), notes included"
        );
        assert_eq!(
            derive_triage(
                painpoint,
                &[
                    Some(LinkedItemState::Open),
                    Some(LinkedItemState::InProgress)
                ],
                None,
                0
            ),
            State::InProgress,
            "a live claim outranks the plain open state"
        );
        assert_eq!(
            derive_triage(painpoint, &[Some(LinkedItemState::Open)], None, 0),
            State::Filed
        );
        assert_eq!(
            derive_triage(
                painpoint,
                &[Some(LinkedItemState::Closed), Some(LinkedItemState::Merged)],
                None,
                0
            ),
            State::Filed,
            "a merged item is not a plain close — the record keeps filed"
        );
        assert_eq!(
            derive_triage(painpoint, &[Some(LinkedItemState::Closed)], None, 0),
            State::Closed
        );
        assert_eq!(
            derive_triage(painpoint, &[None], None, 0),
            State::Filed,
            "an unresolved item counts as not-closed, never a guessed terminal state"
        );
    }

    /// The park's derivation truth table (work#1585): a linkless YOUNG
    /// `filing_blocked` decision derives `filing_blocked`; past the
    /// 6-hour TTL it re-derives its birth state (`untriaged` for a
    /// painpoint, `none` for a note) — the record returns to the feed
    /// with no write touching it. The boundary is exclusive (an age
    /// of exactly the TTL reads untriaged), a negative age (clock skew)
    /// still parks, link presence beats the park decision like any other,
    /// and `no_filing` is unchanged. The clock is INJECTED — no sleeps,
    /// no real time.
    #[test]
    fn the_filing_blocked_park_derives_by_the_decision_clock() {
        use fabro_store::platform_records::ObservationState as State;

        use super::{FILING_BLOCKED_DECISION, FILING_BLOCKED_TTL_MS, derive_triage};

        let decided_at = 1_000_000_000_000i64;
        let young = decided_at + FILING_BLOCKED_TTL_MS - 1;
        let boundary = decided_at + FILING_BLOCKED_TTL_MS;
        let past = decided_at + FILING_BLOCKED_TTL_MS + 1;
        let park = Some((FILING_BLOCKED_DECISION, decided_at));
        let painpoint = fabro_types::ObservationCategory::Painpoint;

        assert_eq!(
            derive_triage(painpoint, &[], park, young),
            State::FilingBlocked,
            "a linkless young park reads filing_blocked"
        );
        assert_eq!(
            derive_triage(painpoint, &[], park, boundary),
            State::Untriaged,
            "the TTL boundary is exclusive — an age of exactly the TTL releases the park"
        );
        assert_eq!(
            derive_triage(painpoint, &[], park, past),
            State::Untriaged,
            "a past-TTL park re-derives untriaged — the record re-serves"
        );
        assert_eq!(
            derive_triage(
                painpoint,
                &[],
                Some((FILING_BLOCKED_DECISION, young)),
                decided_at
            ),
            State::FilingBlocked,
            "a negative age (clock skew after the park) still parks"
        );
        assert_eq!(
            derive_triage(painpoint, &[Some(LinkedItemState::Open)], park, young),
            State::Filed,
            "link presence beats the park decision — a filing overrides (ADR-0044)"
        );
        assert_eq!(
            derive_triage(
                painpoint,
                &[],
                Some((super::NO_FILING_DECISION, decided_at)),
                young
            ),
            State::Reviewed,
            "no_filing is unchanged by the park arm"
        );
        assert_eq!(
            derive_triage(painpoint, &[], Some(("something_else", decided_at)), young),
            State::Untriaged,
            "any other decision keeps the record untriaged"
        );
        assert_eq!(
            derive_triage(fabro_types::ObservationCategory::Note, &[], park, past),
            State::None,
            "a note's expired park re-derives its birth state none (work#2000 follow-up) — a \
             note never re-enters the untriaged worklist or blocks a deletion"
        );
    }
}

/// The run-summary state decoration (denkhaus/work#1511): the runs list
/// and detail carry each claimed run's CURRENT work item's live state,
/// resolved through the same resolver the observation links ride — so
/// every work-item link surface colors by the tracked work's observed
/// state, never by which surface renders it.
#[cfg(test)]
mod run_state_decoration_tests {
    use std::sync::Arc;

    use chrono::{TimeZone, Utc};

    use super::super::super::AppState;
    use super::decorate_current_work_item_states;
    use crate::test_support::TestAppStateBuilder;

    /// A tracker answering ONE scripted item for the claimed key; a
    /// failing `get` scripts the #1364 degraded read.
    struct RunStateScriptedTracker {
        state:     &'static str,
        get_fails: bool,
    }

    #[async_trait::async_trait]
    impl fabro_work::TrackerProvider for RunStateScriptedTracker {
        async fn list(
            &self,
            _project: &fabro_work::WorkProject,
            _filter: fabro_work::WorkItemFilter,
        ) -> anyhow::Result<Vec<fabro_work::WorkItem>> {
            Ok(Vec::new())
        }

        async fn get(
            &self,
            _project: &fabro_work::WorkProject,
            item_key: &str,
        ) -> anyhow::Result<Option<fabro_work::WorkItem>> {
            if self.get_fails {
                anyhow::bail!("installation budget exhausted");
            }
            Ok(
                (item_key == "denkhaus/work#12").then(|| fabro_work::WorkItem {
                    item_key:   item_key.to_owned(),
                    title:      "Run-state fixture item".to_owned(),
                    body:       String::new(),
                    state:      self.state.to_owned(),
                    labels:     Vec::new(),
                    priority:   2,
                    url:        "https://tracker.example/denkhaus/work/issues/12".to_owned(),
                    updated_at: None,
                    created_at: None,
                    closed_at:  None,
                }),
            )
        }

        async fn create(
            &self,
            _project: &fabro_work::WorkProject,
            _draft: fabro_work::WorkItemDraft,
        ) -> anyhow::Result<fabro_work::WorkItem> {
            anyhow::bail!("not needed")
        }

        async fn update(
            &self,
            _project: &fabro_work::WorkProject,
            _item_key: &str,
            _title: Option<&str>,
            _body: Option<&str>,
        ) -> anyhow::Result<fabro_work::WorkItem> {
            anyhow::bail!("not needed")
        }

        async fn close(
            &self,
            _project: &fabro_work::WorkProject,
            _item_key: &str,
            _reason: &str,
        ) -> anyhow::Result<()> {
            anyhow::bail!("not needed")
        }

        async fn comment(
            &self,
            _project: &fabro_work::WorkProject,
            _item_key: &str,
            _body: &str,
        ) -> anyhow::Result<()> {
            anyhow::bail!("not needed")
        }

        async fn project_claim(
            &self,
            _project: &fabro_work::WorkProject,
            _item_key: &str,
            _run_id: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn clear_claim(
            &self,
            _project: &fabro_work::WorkProject,
            _item_key: &str,
            _run_id: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    async fn state_with(tracker: RunStateScriptedTracker) -> Arc<AppState> {
        let state = TestAppStateBuilder::new()
            .work_tracker(Arc::new(tracker) as Arc<dyn fabro_work::TrackerProvider>)
            .build();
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
        state
    }

    fn run_with(item: Option<&str>) -> fabro_types::Run {
        fabro_types::Run {
            id: fabro_types::RunId::new(),
            parent_id: None,
            children_count: 0,
            claimed_seed_id: None,
            current_work_item: item.map(str::to_string),
            current_work_item_state: None,
            observation_counts: None,
            deletable: None,
            deletion_blockers: None,
            deletion_state_stale: None,
            pull_request_creation_failed: false,
            title: "run".to_string(),
            goal: "run".to_string(),
            workflow: fabro_types::WorkflowRef {
                slug:       Some("develop".to_string()),
                name:       Some("Develop".to_string()),
                graph_name: None,
                node_count: 0,
                edge_count: 0,
            },
            automation: None,
            repository: None,
            created_by: fabro_types::test_support::test_principal(),
            origin: fabro_types::RunOrigin::default(),
            labels: std::collections::HashMap::new(),
            lifecycle: fabro_types::RunLifecycle::new(fabro_types::RunStatus::Submitted),
            sandbox: None,
            workflow_version_id: None,
            models: Vec::new(),
            source_directory: None,
            timestamps: fabro_types::RunTimestamps {
                created_at:    Utc.with_ymd_and_hms(2026, 12, 5, 0, 0, 0).unwrap(),
                started_at:    None,
                last_event_at: None,
                completed_at:  None,
            },
            timing: None,
            usage: fabro_api::types::Usage::default(),
            size: fabro_types::RunSize::default(),
            ask_fabro: fabro_types::AskFabro::default(),
            diff: None,
            pull_request: None,
            current_question: None,
            superseded_by: None,
            retried_from: None,
            links: fabro_types::RunLinks { web: None },
        }
    }

    /// Grant a claim for `run_id` on the given item, so the ledger
    /// names the (project, item) pair the decoration resolves through.
    /// Returns the claim id for lifecycle fixtures (land, release).
    async fn grant_claim(state: &AppState, run_id: &fabro_types::RunId, item_key: &str) -> String {
        let store = fabro_work::WorkStore::new(state.db_pool.clone());
        match store
            .grant(&fabro_work::GrantRequest {
                project_id: "fabro".to_string(),
                item_key:   item_key.to_string(),
                run_id:     *run_id,
                lane:       "develop".to_string(),
            })
            .await
            .expect("claim grants")
        {
            fabro_work::GrantOutcome::Granted(claim)
            | fabro_work::GrantOutcome::AlreadyHeld(claim) => claim.claim_id,
            fabro_work::GrantOutcome::Conflict(_) => panic!("the fixture item must be free"),
        }
    }

    #[tokio::test]
    async fn a_claimed_runs_current_work_item_resolves_in_progress_with_its_url() {
        let state = state_with(RunStateScriptedTracker {
            state:     "open",
            get_fails: false,
        })
        .await;
        let run = run_with(Some("denkhaus/work#12"));
        grant_claim(&state, &run.id, "denkhaus/work#12").await;
        let mut runs = [run];

        decorate_current_work_item_states(&state, &mut runs).await;

        let current = runs[0].current_work_item_state.as_ref().expect("decorated");
        // The claim ledger outranks the tracker's open: a live claim
        // means the item is being worked — in_progress.
        assert!(matches!(
            current.state,
            Some(fabro_types::RunCurrentWorkItemLiveState::InProgress)
        ));
        assert!(!current.state_stale);
        assert_eq!(
            current.url.as_deref(),
            Some("https://tracker.example/denkhaus/work/issues/12")
        );
    }

    #[tokio::test]
    async fn a_failed_tracker_read_marks_the_state_stale_not_silently_absent() {
        let state = state_with(RunStateScriptedTracker {
            state:     "open",
            get_fails: true,
        })
        .await;
        let run = run_with(Some("denkhaus/work#12"));
        grant_claim(&state, &run.id, "denkhaus/work#12").await;
        let mut runs = [run];

        decorate_current_work_item_states(&state, &mut runs).await;

        let current = runs[0].current_work_item_state.as_ref().expect("decorated");
        assert!(current.state.is_none());
        assert!(
            current.state_stale,
            "the failed read is the #1364 degradation, not a verdict"
        );
    }

    #[tokio::test]
    async fn runs_without_a_claim_stay_undecorated_and_the_ledger_outranks_a_stale_row_copy() {
        let state = state_with(RunStateScriptedTracker {
            state:     "open",
            get_fails: false,
        })
        .await;
        // No claim at all: nothing to resolve through.
        let unclaimed = run_with(Some("denkhaus/work#12"));
        // No current work item and no claim: nothing to color.
        let itemless = run_with(None);
        let mut runs = [unclaimed, itemless];

        decorate_current_work_item_states(&state, &mut runs).await;

        for run in &runs {
            assert!(
                run.current_work_item_state.is_none(),
                "no false state for a run the ledger does not name"
            );
        }
    }

    /// work#2233: the row-copy join died — a LIVE claim whose item
    /// drifted from the row's stale copy re-anchors the decoration to
    /// the LEDGER's item (the association door's one policy), never
    /// the projection's stale echo.
    #[tokio::test]
    async fn a_live_claim_outranks_a_stale_row_copy() {
        let state = state_with(RunStateScriptedTracker {
            state:     "open",
            get_fails: false,
        })
        .await;
        // The row copy names item 13, the ledger's live claim names 12:
        // the ledger wins, the stale copy is refreshed.
        let drifted = run_with(Some("denkhaus/work#13"));
        grant_claim(&state, &drifted.id, "denkhaus/work#12").await;
        let mut runs = [drifted];

        decorate_current_work_item_states(&state, &mut runs).await;

        assert_eq!(
            runs[0].current_work_item.as_deref(),
            Some("denkhaus/work#12"),
            "the ledger's item is the decoration's key, not the stale copy"
        );
        let current = runs[0].current_work_item_state.as_ref().expect("decorated");
        assert!(matches!(
            current.state,
            Some(fabro_types::RunCurrentWorkItemLiveState::InProgress)
        ));
    }

    /// work#2233's board half: a LANDED claim restores the item the
    /// projection fold cleared at `WorkLanded` (work#1128) — the tile
    /// keeps its decoration while the deletion blocker still names the
    /// same association (pinned together in the deletion tests).
    #[tokio::test]
    async fn a_landed_claims_association_restores_the_cleared_row_copy() {
        let state = state_with(RunStateScriptedTracker {
            state:     "open",
            get_fails: false,
        })
        .await;
        let run = run_with(None);
        let claim_id = grant_claim(&state, &run.id, "denkhaus/work#12").await;
        fabro_work::WorkStore::new(state.db_pool.clone())
            .land(&claim_id, None)
            .await
            .expect("claim lands");
        let mut runs = [run];

        decorate_current_work_item_states(&state, &mut runs).await;

        assert_eq!(
            runs[0].current_work_item.as_deref(),
            Some("denkhaus/work#12"),
            "the landed claim restores the item the fold cleared"
        );
        let current = runs[0].current_work_item_state.as_ref().expect("decorated");
        // The item is open and the claim is landed (not live): open.
        assert!(matches!(
            current.state,
            Some(fabro_types::RunCurrentWorkItemLiveState::Open)
        ));
        assert!(!current.state_stale);
        assert_eq!(
            current.url.as_deref(),
            Some("https://tracker.example/denkhaus/work/issues/12")
        );
    }

    /// work#2058's server half: a RELEASED claim does not re-enter the
    /// decoration — the claimed-seed neutral fallback owns the released
    /// association, and this surface never colors it.
    #[tokio::test]
    async fn a_released_claims_association_stays_off_the_decoration() {
        let state = state_with(RunStateScriptedTracker {
            state:     "open",
            get_fails: false,
        })
        .await;
        let run = run_with(None);
        let claim_id = grant_claim(&state, &run.id, "denkhaus/work#12").await;
        fabro_work::WorkStore::new(state.db_pool.clone())
            .release(&claim_id, "run terminal")
            .await
            .expect("claim releases");
        let mut runs = [run];

        decorate_current_work_item_states(&state, &mut runs).await;

        assert_eq!(
            runs[0].current_work_item, None,
            "the released association does not restore the copy"
        );
        assert!(
            runs[0].current_work_item_state.is_none(),
            "the released claim's state is not this surface's to color"
        );
    }
}
