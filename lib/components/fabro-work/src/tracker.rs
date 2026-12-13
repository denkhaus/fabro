//! The tracker port: work-item content lives in a forge, assignment lives in
//! the work store (ADR-0032).
//!
//! The port is deliberately forge-agnostic — no GitHub, Forgejo or vendor
//! vocabulary in its surface. An adapter maps the port onto one forge:
//! `fabro-github` ships the GitHub adapter, a Forgejo adapter can be added
//! later without touching this port or the store. `item_key` is an opaque
//! provider-stable identity (GitHub and Forgejo both spell it
//! `owner/repo#number`); `project_claim` projects a claim in whatever way the
//! forge shows "a run is working on this item" (a run-id label for both
//! GitHub and Forgejo).

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use fabro_types::SortDirection;
use serde::{Deserialize, Serialize};

/// The routing truth for out-of-repo and deploy-conditioned demand
/// (denkhaus/work#2154): the free-form topic label that marks an item as
/// the operator's queue — an item carries it UNLANED, served by no
/// gear. The filing door derives it on create-through-`labels`; the
/// run re-lane door (the misroute fix, operator decision 2026-12-12)
/// adds it on the move. Docs and prompts name the same label
/// (docs/agents/triage-labels.md).
pub const OPS_TOPIC_LABEL: &str = "ops";

/// One work item as its forge sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkItem {
    /// Opaque provider-stable identity (GitHub/Forgejo: `owner/repo#number`).
    pub item_key:   String,
    pub title:      String,
    pub body:       String,
    pub state:      String,
    pub labels:     Vec<String>,
    pub priority:   i64,
    pub url:        String,
    pub updated_at: Option<DateTime<Utc>>,
    /// When the forge recorded the item's creation — the census reads
    /// (friction-score) age statistics off it (work#1476). `None` when
    /// the forge names no creation time.
    pub created_at: Option<DateTime<Utc>>,
    /// When the forge closed the item — `None` while it is open. The
    /// census's close-window counts read off it (work#1476).
    pub closed_at:  Option<DateTime<Utc>>,
}

/// A work item to file in the project's forge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkItemDraft {
    pub title:  String,
    pub body:   String,
    pub labels: Vec<String>,
}

/// One comment on a work item, as its forge sees it — the answer
/// channel for parked runs (ADR-0039 stage D part 2): the adjudicator
/// parks with a question, the operator answers on the work item, and
/// the next pass reads the answer here. Chronological order, oldest
/// first (the forges' own order).
///
/// The shared-carrier rule (AGENTS.md, API type ownership): the type
/// lives in `fabro-types` (the product vocabulary), `fabro-api` reuses
/// it through `with_replacement`, and this port re-exports it so the
/// `fabro_work::WorkItemComment` path stays stable.
pub use fabro_types::WorkItemComment;

/// Which states a listing enumerates. The default is OPEN — every
/// pre-#1476 caller's behavior, unchanged; the census enumerates ALL
/// (work#1476). Providers that cannot filter by state ignore the field
/// (the `page` precedent).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, strum::Display)]
#[strum(serialize_all = "lowercase")]
pub enum WorkItemStateFilter {
    #[default]
    Open,
    Closed,
    All,
}

/// The column a work-item listing sorts by (denkhaus/work#1853): the
/// runs list's `RunSummarySort` pattern — one column enum per list, the
/// shared `SortDirection` beside it. The materialized view is the list
/// that honors it (before paging, over the whole project); a forge
/// adapter that cannot sort ignores it, like `page`.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    serde::Deserialize,
    strum::Display,
    strum::EnumString,
    strum::VariantArray,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum WorkItemSort {
    /// When the item was filed: the tracker's creation date, or the
    /// `Original-Created` trailer of an item migrated from the retired
    /// seeds tracker.
    Filed,
    Updated,
    Priority,
    Title,
    State,
    Key,
}

impl WorkItemSort {
    /// The teaching list an unknown sort value is refused with: every
    /// column, formatted from the variants.
    #[must_use]
    pub fn teaching_list() -> String {
        use strum::VariantArray as _;

        Self::VARIANTS
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(" | ")
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkItemFilter {
    pub lane:      Option<String>,
    pub limit:     usize,
    /// Plain-keyword text search over title and body, INCLUDING closed
    /// items (ADR-0032 phase 3: the pre-create duplicate check needs the
    /// closed half). When set, the provider searches instead of listing
    /// open items and relevance replaces the priority ordering; the
    /// state filter does not apply (the search spans states).
    pub query:     Option<String>,
    /// Raw tracker label name (e.g. `prio:p0`), filtered in addition to
    /// the project (and lane) labels in both list and search modes —
    /// the label census seam (denkhaus/work#1001).
    pub label:     Option<String>,
    /// Priority name (canonical values `p0`-`p3`), filtered as the
    /// `prio:<priority>` label beside the project (and lane) labels in
    /// both list and search modes — the same label mechanism the lane
    /// and raw-label filters ride (denkhaus/work#1665).
    pub priority:  Option<String>,
    /// 1-based results page; `limit` is the page size. Providers that
    /// cannot page ignore it (denkhaus/work#1001).
    pub page:      usize,
    /// Which states the listing enumerates; the default (OPEN) is every
    /// pre-#1476 caller's behavior (work#1476).
    pub state:     WorkItemStateFilter,
    /// The column to sort by before paging; `None` keeps the port's
    /// list order `(priority, updated_at)`. Honored by the materialized
    /// view; forge adapters ignore it (denkhaus/work#1853).
    pub sort:      Option<WorkItemSort>,
    /// Which way `sort` runs; reads only with a `sort`. The default is
    /// the shared type's (`Desc`) — the work-items door names `Asc`
    /// when the caller gives no direction, its pre-#1853 meaning.
    pub direction: SortDirection,
}

/// A paged list read that also names the TOTAL the filter matches —
/// the pager's truthful count (denkhaus/work#1296), independent of
/// paging. `total` is `None` only when the provider has no counting
/// read; the surface then falls back to a page-window estimate.
#[derive(Debug, Clone)]
pub struct WorkItemPage {
    pub items:           Vec<WorkItem>,
    pub total:           Option<u64>,
    /// The honesty line of a list served from the materialized view
    /// (denkhaus/work#1853): the fetch time of the OLDEST row of the
    /// project's view — a foreign edit older than this is already in,
    /// a younger one is not. `None` when the provider serves no view.
    pub view_fetched_at: Option<DateTime<Utc>>,
}

/// The forge-agnostic tracker port. Implemented per forge; the work store
/// and the server never name a forge.
#[async_trait]
pub trait TrackerProvider: Send + Sync {
    /// The listing (which states: `filter.state`) when `filter.query`
    /// is absent; a title+body text search including closed items when
    /// it is set (the state filter does not apply to the search). One
    /// method because both are the same read surface for callers —
    /// the filter, not the call site, picks the mode.
    async fn list(
        &self,
        project: &crate::WorkProject,
        filter: WorkItemFilter,
    ) -> anyhow::Result<Vec<WorkItem>>;

    /// The counting form of [`Self::list`] (denkhaus/work#1296): the
    /// items of the requested page BESIDE the exact number of items the
    /// filter matches. The default carries `list`'s items with an
    /// unknown total, so providers without a counting read keep
    /// compiling; the GitHub adapter answers exactly on both arms (the
    /// search API's `total_count`).
    async fn list_with_total(
        &self,
        project: &crate::WorkProject,
        filter: WorkItemFilter,
    ) -> anyhow::Result<WorkItemPage> {
        let items = self.list(project, filter).await?;
        Ok(WorkItemPage {
            items,
            total: None,
            view_fetched_at: None,
        })
    }

    async fn get(
        &self,
        project: &crate::WorkProject,
        item_key: &str,
    ) -> anyhow::Result<Option<WorkItem>>;

    /// The LIVE state of one item: the forge's answer, never a read
    /// view in front of it (denkhaus/work#2153). A door that GRANTS on
    /// the answer asks this, not [`Self::get`] — a cache-first read
    /// serves a row a foreign close (a pull request's close keyword)
    /// left saying open, and the claim pool handed a closed item on
    /// exactly that row. The default is [`Self::get`]: a provider
    /// without a view is already live. A provider that overrides it
    /// moves its view with what the forge answered, so a foreign close
    /// is learned once, not per read.
    async fn get_live(
        &self,
        project: &crate::WorkProject,
        item_key: &str,
    ) -> anyhow::Result<Option<WorkItem>> {
        self.get(project, item_key).await
    }

    async fn create(
        &self,
        project: &crate::WorkProject,
        draft: WorkItemDraft,
    ) -> anyhow::Result<WorkItem>;

    /// Edit an item's title and/or body in place (spec corrections must
    /// reach every later reader — reviewers, implementers, humans in the
    /// tracker; fabro-4c81's mandate under the new tracker). At least one
    /// of title/body must carry a new value; providers return the updated
    /// item.
    async fn update(
        &self,
        project: &crate::WorkProject,
        item_key: &str,
        title: Option<&str>,
        body: Option<&str>,
    ) -> anyhow::Result<WorkItem>;

    /// Move an item to a lane, or clear its lane (denkhaus/work#1065):
    /// the tranche model makes lane moves a routine session operation.
    /// `lane` is the lane NAME the project declares (the caller maps it
    /// to the label); `None` removes every lane label. Providers return
    /// the updated item.
    async fn set_lane(
        &self,
        project: &crate::WorkProject,
        item_key: &str,
        lane: Option<&str>,
    ) -> anyhow::Result<WorkItem> {
        let _ = (project, item_key, lane);
        anyhow::bail!("this tracker provider does not support lane assignment")
    }

    /// Set an item's priority after creation (denkhaus/work#1414):
    /// the door carries the 0-4 validation the create door's
    /// `priority` parameter enforces, so changing a priority never
    /// requires raw tracker-label surgery. `priority` is the 0-4
    /// digit; providers swap the `prio:pN` label family (exactly one
    /// stays on the item) and return the updated item.
    async fn set_priority(
        &self,
        project: &crate::WorkProject,
        item_key: &str,
        priority: u8,
    ) -> anyhow::Result<WorkItem> {
        let _ = (project, item_key, priority);
        anyhow::bail!("this tracker provider does not support priority assignment")
    }

    /// Add free-form topic labels to an item in place (denkhaus/work#2154):
    /// the run re-lane door's second half — after the lane labels come
    /// off, the `ops` topic label goes on. Labels already present stay
    /// untouched (adding is idempotent per label). Providers return the
    /// updated item.
    async fn add_labels(
        &self,
        project: &crate::WorkProject,
        item_key: &str,
        labels: &[String],
    ) -> anyhow::Result<WorkItem> {
        let _ = (project, item_key, labels);
        anyhow::bail!("this tracker provider does not support adding labels")
    }

    async fn close(
        &self,
        project: &crate::WorkProject,
        item_key: &str,
        reason: &str,
    ) -> anyhow::Result<()>;

    async fn comment(
        &self,
        project: &crate::WorkProject,
        item_key: &str,
        body: &str,
    ) -> anyhow::Result<()>;

    /// The item's comments, oldest first (ADR-0039 stage D part 2): the
    /// READ half of the comment door — the answer channel a parked run's
    /// question travels back on. Default refuses, so a provider without
    /// a read side keeps compiling; the GitHub adapter serves it.
    async fn list_comments(
        &self,
        project: &crate::WorkProject,
        item_key: &str,
    ) -> anyhow::Result<Vec<WorkItemComment>> {
        let _ = (project, item_key);
        anyhow::bail!("this tracker provider does not support reading comments")
    }

    /// Project the claim in the forge (the run-id label on GitHub and
    /// Forgejo). Best called after the claim committed in the store: the
    /// store is the authority, the forge projection is eventual.
    async fn project_claim(
        &self,
        project: &crate::WorkProject,
        item_key: &str,
        run_id: &str,
    ) -> anyhow::Result<()>;

    /// Remove the claim projection and clean up its forge resource.
    async fn clear_claim(
        &self,
        project: &crate::WorkProject,
        item_key: &str,
        run_id: &str,
    ) -> anyhow::Result<()>;

    /// Delete claim projections nothing references (label GC). Returns the
    /// number removed; providers without a collectable projection no-op.
    async fn gc_claim_labels(&self, project: &crate::WorkProject) -> anyhow::Result<u64> {
        let _ = project;
        Ok(0)
    }
}

/// A provider for projects without a forge: no items, no writes. The claim
/// ledger still works; the planner simply has nothing to claim.
pub struct NullTracker;

#[async_trait]
impl TrackerProvider for NullTracker {
    async fn list(
        &self,
        _project: &crate::WorkProject,
        _filter: WorkItemFilter,
    ) -> anyhow::Result<Vec<WorkItem>> {
        Ok(Vec::new())
    }

    /// A project without a forge has exactly zero items — the count is
    /// exact, not unknown (denkhaus/work#1296).
    async fn list_with_total(
        &self,
        project: &crate::WorkProject,
        filter: WorkItemFilter,
    ) -> anyhow::Result<WorkItemPage> {
        let _ = (project, filter);
        Ok(WorkItemPage {
            items:           Vec::new(),
            total:           Some(0),
            view_fetched_at: None,
        })
    }

    async fn get(
        &self,
        _project: &crate::WorkProject,
        _item_key: &str,
    ) -> anyhow::Result<Option<WorkItem>> {
        Ok(None)
    }

    async fn create(
        &self,
        _project: &crate::WorkProject,
        _draft: WorkItemDraft,
    ) -> anyhow::Result<WorkItem> {
        anyhow::bail!("this project has no tracker provider")
    }

    async fn update(
        &self,
        _project: &crate::WorkProject,
        _item_key: &str,
        _title: Option<&str>,
        _body: Option<&str>,
    ) -> anyhow::Result<WorkItem> {
        anyhow::bail!("this project has no tracker provider")
    }

    async fn close(
        &self,
        _project: &crate::WorkProject,
        _item_key: &str,
        _reason: &str,
    ) -> anyhow::Result<()> {
        anyhow::bail!("this project has no tracker provider")
    }

    async fn comment(
        &self,
        _project: &crate::WorkProject,
        _item_key: &str,
        _body: &str,
    ) -> anyhow::Result<()> {
        anyhow::bail!("this project has no tracker provider")
    }

    async fn project_claim(
        &self,
        _project: &crate::WorkProject,
        _item_key: &str,
        _run_id: &str,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn clear_claim(
        &self,
        _project: &crate::WorkProject,
        _item_key: &str,
        _run_id: &str,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}
