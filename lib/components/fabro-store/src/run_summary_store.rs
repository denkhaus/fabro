//! The `runs` row: the summary the run list, the board and the scheduler
//! read, written by a Petri run's projector from its projection, beside
//! the platform records and the projection tables over the same pool.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::str::FromStr as _;
use std::sync::{Arc, LazyLock, PoisonError, RwLock};

use chrono::{DateTime, Utc};
use fabro_types::{
    OrchestrationField, OrchestrationVerdict, PullRequestState, Run, RunId, RunSize, RunStatus,
    RunStatusKind, RunTiming, timing,
};
use sqlx::query::Query;
use sqlx::sqlite::{SqliteArguments, SqliteConnection, SqliteRow};
use sqlx::{QueryBuilder, Row as _, Sqlite, SqlitePool};
use strum::VariantArray as _;

use crate::platform_records::{PlatformRecordHook, PlatformRecordStore};
use crate::run_summary::{build_summary, projected_usage};
use crate::{Error, Result, RunProjection};

/// The `runs` row of a Petri run, written by its projector: every column the
/// list views and the scheduler read.
const UPSERT_PETRI_RUN_SQL: &str = r"
INSERT INTO runs (
    id, created_at_ms, started_at_ms, last_event_at_ms, completed_at_ms,
    status, archived_at_ms, parent_id, title, workflow_slug, workflow_name,
    repository_name, automation_id, diff_additions, diff_deletions,
    total_usd_micros, summary_json
)
SELECT ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?
WHERE NOT EXISTS (SELECT 1 FROM run_tombstones WHERE run_tombstones.run_id = ?)
ON CONFLICT(id) DO UPDATE SET
    created_at_ms = excluded.created_at_ms,
    started_at_ms = excluded.started_at_ms,
    last_event_at_ms = excluded.last_event_at_ms,
    completed_at_ms = excluded.completed_at_ms,
    status = excluded.status,
    archived_at_ms = excluded.archived_at_ms,
    parent_id = excluded.parent_id,
    title = excluded.title,
    workflow_slug = excluded.workflow_slug,
    workflow_name = excluded.workflow_name,
    repository_name = excluded.repository_name,
    automation_id = excluded.automation_id,
    diff_additions = excluded.diff_additions,
    diff_deletions = excluded.diff_deletions,
    total_usd_micros = excluded.total_usd_micros,
    summary_json = excluded.summary_json
WHERE NOT EXISTS (SELECT 1 FROM run_tombstones WHERE run_tombstones.run_id = runs.id)
";

const SELECT_RUN_SUMMARIES_SQL: &str = r"
SELECT runs.id, runs.summary_json,
       (SELECT COUNT(*) FROM runs AS child WHERE child.parent_id = runs.id) AS children_count
FROM runs";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunSummarySort {
    #[default]
    CreatedAt,
    UpdatedAt,
    Status,
    Elapsed,
    #[serde(rename = "repo")]
    Repository,
    Title,
    Workflow,
    Changes,
    Size,
}

/// The direction of a runs-list sort: the shared list-sort direction
/// (denkhaus/work#1853 lifted it to `fabro-types`), re-exported under
/// the name the runs list always used.
pub use fabro_types::SortDirection as RunSummarySortDirection;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunSummaryVisibility {
    All,
    Default {
        include_archived: bool,
    },
    Selected {
        statuses: Vec<RunStatusKind>,
        archived: bool,
    },
}

impl Default for RunSummaryVisibility {
    fn default() -> Self {
        Self::Default {
            include_archived: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunSummaryListQuery {
    pub parent_id:          Option<RunId>,
    pub automation_id:      Option<String>,
    pub visibility:         RunSummaryVisibility,
    /// denkhaus/work#227: only runs still in flight
    /// ([`fabro_types::RunStatusKind::IN_FLIGHT_KINDS`]).
    pub in_flight:          bool,
    /// denkhaus/work#227: exact `owner/repository` match on the run's
    /// durable repository ref; a run recorded without a repository never
    /// matches.
    pub repository:         Option<String>,
    /// denkhaus/work#227: match the run's recorded pull request outcome;
    /// a run with no pull request, or whose link carries no recorded
    /// outcome, never matches.
    pub pull_request_state: Option<PullRequestState>,
    pub sort:               RunSummarySort,
    pub direction:          RunSummarySortDirection,
    pub limit:              u32,
    pub offset:             u32,
}

impl Default for RunSummaryListQuery {
    fn default() -> Self {
        Self {
            parent_id:          None,
            automation_id:      None,
            visibility:         RunSummaryVisibility::default(),
            in_flight:          false,
            repository:         None,
            pull_request_state: None,
            sort:               RunSummarySort::default(),
            direction:          RunSummarySortDirection::default(),
            limit:              100,
            offset:             0,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RunSummaryPage {
    pub data:     Vec<Run>,
    pub total:    u64,
    pub has_more: bool,
}

#[derive(Clone)]
pub struct RunSummaryStore {
    pool:          SqlitePool,
    /// Called after a platform record of a run is committed: the
    /// projector's wake-up.
    platform_hook: Arc<RwLock<Option<PlatformRecordHook>>>,
}

impl std::fmt::Debug for RunSummaryStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunSummaryStore").finish_non_exhaustive()
    }
}

impl RunSummaryStore {
    #[must_use]
    pub fn new(pool: SqlitePool) -> Self {
        Self {
            pool,
            platform_hook: Arc::new(RwLock::new(None)),
        }
    }

    /// The pool this store's tables live in: the `runs` row, the platform
    /// records and the Petri projection tables. The server's one database;
    /// a test fixture's own.
    #[must_use]
    pub fn pool(&self) -> SqlitePool {
        self.pool.clone()
    }

    /// The platform records over the same pool.
    #[must_use]
    pub fn platform_records(&self) -> PlatformRecordStore {
        PlatformRecordStore::new(self.pool.clone())
    }

    /// Install the wake-up called after a platform record of a run is
    /// committed.
    pub fn set_platform_record_hook(&self, hook: PlatformRecordHook) {
        *self
            .platform_hook
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(hook);
    }

    /// Wake the run's projector: a platform record was committed for the run.
    pub fn notify_platform_record(&self, run_id: RunId) {
        let hook = self
            .platform_hook
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(hook) = hook {
            hook(run_id);
        }
    }

    /// The stored projection of a run, as the run's projector last
    /// committed it, or `None` when no view pass has run for it yet.
    pub async fn load_petri_projection(
        &self,
        run_id: &RunId,
    ) -> Result<Option<Arc<RunProjection>>> {
        let json: Option<String> =
            sqlx::query_scalar("SELECT projection_json FROM petri_projection WHERE run_id = ?")
                .bind(run_id.to_string())
                .fetch_optional(&self.pool)
                .await?;
        json.map(|json| Ok(Arc::new(serde_json::from_str(&json)?)))
            .transpose()
    }

    /// Write the `runs` row of a run from its projection, on a connection
    /// the caller holds a transaction on: the columns the list views and
    /// the scheduler read, and the summary JSON.
    pub async fn write_petri_run_row_on_connection(
        connection: &mut SqliteConnection,
        run_id: &RunId,
        projection: &RunProjection,
    ) -> Result<()> {
        let record = PreparedRunSummary::from_projection(run_id, projection);
        // The tombstone guard's parameter: one bind AFTER the row columns,
        // in the positional order the SELECT declares them.
        bind_run_columns(
            sqlx::query(UPSERT_PETRI_RUN_SQL).bind(run_id.to_string()),
            &record,
        )?
        .bind(run_id.to_string())
        .execute(connection)
        .await?;
        Ok(())
    }

    /// Whether a run with `run_id` is stored.
    pub async fn contains(&self, run_id: &RunId) -> Result<bool> {
        Ok(
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM runs WHERE id = ?)")
                .bind(run_id.to_string())
                .fetch_one(&self.pool)
                .await?,
        )
    }

    pub(crate) async fn delete_canonical(&self, run_id: &RunId) -> Result<()> {
        // Reserve the write lock up front: a deferred transaction upgraded
        // while another writer is active can fail at once, bypassing the
        // configured busy timeout, so concurrent deletes wait normally.
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        // The tombstone rides the delete's own transaction: once the row
        // is gone, the projector's upsert can never re-insert it
        // (fabro-d616: a late projection pass resurrected a deleted run
        // as a removing ghost and starved the loop lane for 10h).
        sqlx::query(
            "INSERT INTO run_tombstones (run_id, deleted_at_ms) VALUES (?, ?) \
             ON CONFLICT(run_id) DO UPDATE SET deleted_at_ms = excluded.deleted_at_ms",
        )
        .bind(run_id.to_string())
        .bind(Utc::now().timestamp_millis())
        .execute(&mut *transaction)
        .await?;
        sqlx::query("DELETE FROM runs WHERE id = ?")
            .bind(run_id.to_string())
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        Ok(())
    }

    /// Runs stuck in `removing` whose last event predates `cutoff_ms` —
    /// the removal reaper's candidates (fabro-d616 arm b): a delete that
    /// crashed or errored mid-flight leaves exactly this row behind.
    pub async fn stuck_removing_run_ids(&self, cutoff_ms: i64) -> Result<Vec<RunId>> {
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM runs WHERE status = 'removing' AND last_event_at_ms < ?",
        )
        .bind(cutoff_ms)
        .fetch_all(&self.pool)
        .await?;
        ids.into_iter().map(parse_stored_run_id).collect()
    }

    /// `running` runs whose last event falls in `[older_than_ms,
    /// younger_than_ms)` — the stall watchdog's crossing window
    /// (fabro-d4f2): a run warns once as its silence crosses the threshold,
    /// not on every tick.
    pub async fn stalled_running_run_ids(
        &self,
        older_than_ms: i64,
        younger_than_ms: i64,
    ) -> Result<Vec<RunId>> {
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM runs \
             WHERE status = 'running' AND last_event_at_ms >= ? AND last_event_at_ms < ?",
        )
        .bind(older_than_ms)
        .bind(younger_than_ms)
        .fetch_all(&self.pool)
        .await?;
        ids.into_iter().map(parse_stored_run_id).collect()
    }

    /// Owner-parked runs (work#1345) whose park age sits in the crossing
    /// window `[older_than, younger_than)`: the owner-park watchdog arm's
    /// candidates, aged parks surfacing once as they cross the threshold.
    /// The `runs` row's status column carries only the kind (`blocked`),
    /// so the owner-pending reason and its `status_updated_at` age are
    /// read from the stored projection JSON; the RFC 3339 timestamp is
    /// compared in Rust, not SQL.
    pub async fn owner_parked_run_ids_aged_between(
        &self,
        older_than: DateTime<Utc>,
        younger_than: DateTime<Utc>,
    ) -> Result<Vec<RunId>> {
        let rows: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT run_id, json_extract(projection_json, '$.status_updated_at') \
             FROM petri_projection \
             WHERE json_extract(projection_json, '$.status.kind') = 'blocked' \
             AND json_extract(projection_json, '$.status.blocked_reason') = 'owner_pending'",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut ids = Vec::new();
        for (run_id, parked_at) in rows {
            let Some(parked_at) = parked_at
                .as_deref()
                .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
                .map(|at| at.with_timezone(&Utc))
            else {
                continue;
            };
            if parked_at >= older_than && parked_at < younger_than {
                if let Ok(id) = parse_stored_run_id(run_id) {
                    ids.push(id);
                }
            }
        }
        Ok(ids)
    }

    /// Runs whose folded view refused a lifecycle transition out of an
    /// immutable status (denkhaus/work#1194), with the refusal sitting in
    /// the crossing window `[older_than, younger_than)`: the divergence
    /// watchdog arm's candidates, a divergence surfacing once as it
    /// crosses the threshold. The refusal lives on the fold JSON
    /// (`status_refused`), the same place the projector writes it when a
    /// stream record asks a frozen run for another verdict.
    pub async fn status_divergences_aged_between(
        &self,
        older_than: DateTime<Utc>,
        younger_than: DateTime<Utc>,
    ) -> Result<Vec<StatusDivergence>> {
        type RefusalRow = (String, Option<i64>, Option<String>, Option<String>);
        let rows: Vec<RefusalRow> = sqlx::query_as(
            "SELECT run_id, \
             json_extract(fold_json, '$.status_refused.at'), \
             json_extract(fold_json, '$.status_refused.from.kind'), \
             json_extract(fold_json, '$.status_refused.to.kind') \
             FROM petri_projection \
             WHERE json_extract(fold_json, '$.status_refused.at') IS NOT NULL",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut divergences = Vec::new();
        for (run_id, refused_at_ms, from_kind, to_kind) in rows {
            let Some(refused_at_ms) = refused_at_ms else {
                continue;
            };
            let Some(refused_at) = DateTime::from_timestamp_millis(refused_at_ms) else {
                continue;
            };
            if refused_at >= older_than && refused_at < younger_than {
                if let Ok(id) = parse_stored_run_id(run_id) {
                    divergences.push(StatusDivergence {
                        run_id: id,
                        from_kind: from_kind.unwrap_or_else(|| "unknown".to_string()),
                        to_kind: to_kind.unwrap_or_else(|| "unknown".to_string()),
                        refused_at_ms,
                    });
                }
            }
        }
        Ok(divergences)
    }

    pub async fn get(&self, run_id: &RunId, now: DateTime<Utc>) -> Result<Option<Run>> {
        let mut query = QueryBuilder::<Sqlite>::new(SELECT_RUN_SUMMARIES_SQL);
        query
            .push(" WHERE runs.id = ")
            .push_bind(run_id.to_string());
        let row = query.build().fetch_optional(&self.pool).await?;
        row.map(|row| decode_run_row(&row, now)).transpose()
    }

    /// The archived subset of `run_ids` (work#1372, Option B): the feed's
    /// read-time archive rule keys on these — one read for a page's
    /// distinct runs, never one read per row. The caller owns the
    /// degradation posture when the read fails.
    pub async fn archived_runs_among(&self, run_ids: &[RunId]) -> Result<HashSet<RunId>> {
        let mut archived = HashSet::with_capacity(run_ids.len());
        if run_ids.is_empty() {
            return Ok(archived);
        }
        let mut query = QueryBuilder::<Sqlite>::new(
            "SELECT id FROM runs WHERE archived_at_ms IS NOT NULL AND id IN (",
        );
        let mut separated = query.separated(", ");
        for run_id in run_ids {
            separated.push_bind(run_id.to_string());
        }
        separated.push_unseparated(")");
        let rows = query.build().fetch_all(&self.pool).await?;
        for row in rows {
            let raw: String = row.try_get("id")?;
            if let Ok(run_id) = RunId::from_str(&raw) {
                archived.insert(run_id);
            }
        }
        Ok(archived)
    }

    /// Every current run row, without the bounded HTTP-list visibility or
    /// pagination semantics.
    pub async fn list_all(&self, now: DateTime<Utc>) -> Result<Vec<Run>> {
        let mut query = QueryBuilder::<Sqlite>::new(SELECT_RUN_SUMMARIES_SQL);
        push_order(
            &mut query,
            RunSummarySort::CreatedAt,
            RunSummarySortDirection::Desc,
            now,
        );
        let rows = query.build().fetch_all(&self.pool).await?;
        decode_run_rows(&rows, now)
    }

    /// Every current run row whose durable status matches one of `statuses`.
    pub async fn list_by_statuses(
        &self,
        statuses: &[RunStatusKind],
        now: DateTime<Utc>,
    ) -> Result<Vec<Run>> {
        if statuses.is_empty() {
            return Ok(Vec::new());
        }
        let mut query = QueryBuilder::<Sqlite>::new(SELECT_RUN_SUMMARIES_SQL);
        query.push(" WHERE status IN (");
        let mut separated = query.separated(", ");
        for status in statuses {
            separated.push_bind(status.to_string());
        }
        separated.push_unseparated(")");
        push_order(
            &mut query,
            RunSummarySort::CreatedAt,
            RunSummarySortDirection::Desc,
            now,
        );
        let rows = query.build().fetch_all(&self.pool).await?;
        decode_run_rows(&rows, now)
    }

    /// The newest run that may anchor a run-less Ask-Fabro conversation
    /// (work#1521): not archived, not terminal, newest by creation. The
    /// predicate's one home is [`fabro_types::RunLifecycle::is_anchorable`];
    /// this SQL mirrors it over the `runs` row's status column and
    /// archived overlay, and
    /// `newest_anchorable_run_matches_the_lifecycle_predicate` pins the two
    /// together so they cannot drift.
    pub async fn newest_anchorable_run(&self, now: DateTime<Utc>) -> Result<Option<Run>> {
        let mut query = QueryBuilder::<Sqlite>::new(SELECT_RUN_SUMMARIES_SQL);
        query.push(format!(
            " WHERE archived_at_ms IS NULL AND status NOT IN ({list})",
            list = TERMINAL_STATUS_LIST_SQL.as_str()
        ));
        push_order(
            &mut query,
            RunSummarySort::CreatedAt,
            RunSummarySortDirection::Desc,
            now,
        );
        query.push(" LIMIT 1");
        let row = query.build().fetch_optional(&self.pool).await?;
        row.map(|row| decode_run_row(&row, now)).transpose()
    }

    /// Terminal runs of one automation, newest first. The automation
    /// breaker replays these chronologically to count consecutive
    /// same-signature failures (fabro-3d97, fork).
    ///
    /// Quota parks (fabro-e566, fork) end `blocked` with a conclusion
    /// (completed_at set): they are terminal and stay visible to the
    /// breaker/gate window — the breaker skips them through
    /// `is_quota_park`, never counting them. A human-input block has no
    /// conclusion and stays a live run.
    pub async fn list_terminal_for_automation(
        &self,
        automation_id: &str,
        limit: u32,
        now: DateTime<Utc>,
    ) -> Result<Vec<Run>> {
        let mut query = QueryBuilder::<Sqlite>::new(SELECT_RUN_SUMMARIES_SQL);
        query
            .push(" WHERE automation_id = ")
            .push_bind(automation_id.to_string())
            .push(format!(
                " AND (status IN ({list}) OR (status = 'blocked' AND completed_at_ms IS NOT NULL))",
                list = TERMINAL_STATUS_LIST_SQL.as_str()
            ));
        push_order(
            &mut query,
            RunSummarySort::CreatedAt,
            RunSummarySortDirection::Desc,
            now,
        );
        query.push(" LIMIT ").push_bind(i64::from(limit));
        let rows = query.build().fetch_all(&self.pool).await?;
        decode_run_rows(&rows, now)
    }

    /// The adjudication queue (ADR-0039 stage D, denkhaus/work#1107):
    /// terminal runs carrying no settled verdict on `field` yet — the
    /// anti-join of the runs row's terminal statuses against the runs
    /// the field has settled. An ARCHIVED run never queues
    /// (denkhaus/work#1321): the archive is the operator's removal from
    /// circulation — no gear may sweep, packet, or park an archived run
    /// again. A run leaves the queue the moment its LATEST verdict on
    /// the field is `enabled`, `refused`, or `verified` — a `parked`
    /// latest verdict keeps the run queued (an open escalation re-enters
    /// every pass until resolved, stage D part 2). The optional
    /// `workflow` filter narrows the worklist to one workflow's runs.
    /// Newest first. No cursor, no queue table: repetition is gap-safe.
    ///
    /// The optional `requirement` (work#1126) names another field's
    /// required latest verdict: when set, only runs whose LATEST
    /// verdict on the NAMED other field IS that verdict list — the
    /// merger's worklist is the `closable` anti-join restricted to
    /// `merge = enabled`.
    ///
    /// The `admit` set (denkhaus/work#2115): run ids the caller
    /// re-admits DESPITE a settled verdict — the merge queue's
    /// pool-arm. A terminal run whose claim released (the pool fold
    /// `no_claim_open_item`) while its pull request stayed open is
    /// anchored by that PR: it re-enters the merge queue so the
    /// adjudicator can verdict it against the PR it now carries (the
    /// PR-creation race — a verdict written between
    /// `pull_request.requested` and `pull_request.created` — starved
    /// PR #921 outside every door). The caller owns the pool-arm
    /// predicate (claim state and item folds live in the work store,
    /// not here); an empty set keeps the queue's plain anti-join
    /// semantics byte-for-byte.
    ///
    /// The join lives in SQL over the materialized
    /// `run_orchestration_verdicts` table (denkhaus/work#2125): the
    /// settled, required, and merge-enabled sets are subqueries the
    /// index answers, never id lists bound out of a verdict fold the
    /// assembly module already read — this method stays a THIN read
    /// (terminal runs, workflow filter, join shapes, order, limit).
    ///
    /// FINISHED PARKS REACH THE MERGE QUEUE (denkhaus/work#2155): the
    /// plain merge sweep — `field == Merge`, no other-field requirement
    /// — also admits the runs standing in the blocked column on a
    /// finished park (`RunStatus::is_finished_park`: parked, soft_stop,
    /// owner_pending — the worker concluded, the park pins the claim).
    /// Before this arm a parked develop run was invisible to every
    /// gear: not terminal, so outside the status set, and nothing else
    /// listed it (production on 2026-12-11: 69 parked develop runs, 15
    /// of them pinning a claim, while the worklist read 0). Every
    /// other shape is unchanged: the `closable` field and any read
    /// with a requirement (the merger's worklist) keep the plain
    /// terminal set. An active block and a quota park stay out —
    /// their worker is in flight.
    pub async fn adjudication_queue(
        &self,
        field: OrchestrationField,
        requirement: Option<(OrchestrationField, OrchestrationVerdict)>,
        workflow: Option<&str>,
        limit: u32,
        now: DateTime<Utc>,
        admit: &[RunId],
    ) -> Result<Vec<Run>> {
        let mut query = QueryBuilder::<Sqlite>::new(SELECT_RUN_SUMMARIES_SQL);
        push_queue_status_set(&mut query, field, requirement.is_none());
        if let Some(workflow) = workflow {
            query.push(" AND workflow_slug = ").push_bind(workflow);
        }
        // The other-field requirement (work#1126): the runs whose LATEST
        // verdict on the OTHER field IS the required one — the IN half of
        // the merger's worklist. An empty required set is the subquery's
        // own empty answer (no run anywhere carries the required verdict
        // yet).
        if let Some((other_field, required_verdict)) = requirement {
            push_verdict_membership(&mut query, other_field, required_verdict);
        }
        // The settled anti-join, with the pool re-admission arm
        // (denkhaus/work#2115): an admitted run stays queued even with a
        // settled verdict — the PR anchors the chain post-exit, so a
        // verdict written in the PR-creation race (between
        // `pull_request.requested` and `pull_request.created`) is
        // re-judged against the PR the run now carries. An empty admit
        // set keeps the plain NOT IN shape; an empty settled set needs no
        // arm at all (nothing excludes anyone — the subquery answers
        // empty on its own).
        push_verdict_exclusion(&mut query, field, admit);
        // WORK#1485'S PR-PRESENCE EXCLUSION IS REVERSED (work#2167): the
        // closable queues list merge-enabled runs regardless of any
        // stored PR copy — fold or summary. The queue-build filter
        // starved TWICE on live runs: the work#2054 run (2026-12-11, the
        // summary-only predicate ejected a fold-carried PR) and the
        // work#1414 run (2026-12-12 — the run carried an OPEN pull
        // request and BOTH stored copies lacked the number, so even the
        // fold-first repair still hid a merge-enabled run from its last
        // worklist while its `awaiting_merge` claim held the lane). THE
        // MERGE DOOR IS THE SOLE AUTHORITY for PR-less packets: it reads
        // the settled fold at merge time and answers
        // `merge_no_pull_request` (409) for a genuinely PR-less packet,
        // and the merger parks such a packet mechanically before the
        // door (its malformed arm) — deterministic, safe, and the queue
        // no longer hides anything from the door. A queue-side PR filter
        // can only ever be wrong twice: once for a PR that arrives
        // later, once for a stored copy that lies.
        push_order(
            &mut query,
            RunSummarySort::CreatedAt,
            RunSummarySortDirection::Desc,
            now,
        );
        query.push(" LIMIT ").push_bind(i64::from(limit));
        let rows = query.build().fetch_all(&self.pool).await?;
        decode_run_rows(&rows, now)
    }

    /// The verdict-filtered queue (ADR-0039 stage E): exactly the runs
    /// whose LATEST verdict on the field is the named one. The closing
    /// pass reads `closable = enabled` — runs the merger merged and
    /// enabled, whose work items may now close. Shares the terminal and
    /// workflow-filter semantics of the anti-join queue — INCLUDING the
    /// finished-park admission of the plain merge field
    /// (denkhaus/work#2155): a parked run the adjudicator settled
    /// `merge = verified` must list here, or the closing pass's retry
    /// sweep and its work#2144 admission pre-check (the live claim run
    /// must be on a satisfying worklist) never reach the close; parked and
    /// pending runs never match a settled verdict. The work#1485
    /// PR-presence exclusion is REVERSED here too (work#2167 — the
    /// work#1414 starvation: a merge-enabled run with an open PR whose
    /// BOTH stored copies lacked the number stayed off this worklist):
    /// the list carries merge-enabled runs regardless of any stored PR
    /// copy, and the close path's own guards govern what closes. An
    /// ARCHIVED run never lists (denkhaus/work#1321): the archive removes the
    /// run from circulation on every worklist. The join lives in SQL
    /// over `run_orchestration_verdicts` (denkhaus/work#2125) — the
    /// matching set is a subquery, never a bound id list.
    pub async fn verdict_queue(
        &self,
        field: OrchestrationField,
        verdict: OrchestrationVerdict,
        workflow: Option<&str>,
        limit: u32,
        now: DateTime<Utc>,
    ) -> Result<Vec<Run>> {
        // The same join the anti-join reads, flipped from NOT IN to IN
        // (stage E's closing-pass worklist).
        let mut query = QueryBuilder::<Sqlite>::new(SELECT_RUN_SUMMARIES_SQL);
        // A verdict-filtered read carries no other-field requirement,
        // so the field alone decides the park admission.
        push_queue_status_set(&mut query, field, true);
        if let Some(workflow) = workflow {
            query.push(" AND workflow_slug = ").push_bind(workflow);
        }
        push_verdict_membership(&mut query, field, verdict);
        push_order(
            &mut query,
            RunSummarySort::CreatedAt,
            RunSummarySortDirection::Desc,
            now,
        );
        query.push(" LIMIT ").push_bind(i64::from(limit));
        let rows = query.build().fetch_all(&self.pool).await?;
        decode_run_rows(&rows, now)
    }

    /// The resumable parks (denkhaus/work#2329): every unarchived run
    /// standing in a park the run-resolve door settles — the statuses
    /// [`RunStatus::is_resumable_park`] admits (`blocked(parked)`,
    /// `blocked(soft_stop)`, `blocked(quota_rate_limit)`). The reason set
    /// is bound from [`RunStatus::RESUMABLE_PARK_REASONS`], the slice the
    /// predicate itself matches, so this list and the door cannot drift.
    /// An optional `workflow` narrows to one workflow's runs. A park is
    /// listed whatever verdicts it carries: the 2026-12-16 backlog sat on
    /// `merge=refused` parks no verdict-filtered queue reads.
    pub async fn resumable_parks(
        &self,
        workflow: Option<&str>,
        limit: u32,
        now: DateTime<Utc>,
    ) -> Result<Vec<Run>> {
        let mut query = QueryBuilder::<Sqlite>::new(SELECT_RUN_SUMMARIES_SQL);
        query.push(
            " WHERE status = 'blocked' AND json_extract(runs.summary_json, \
             '$.lifecycle.status.blocked_reason') IN (",
        );
        let mut separated = query.separated(", ");
        for reason in RunStatus::RESUMABLE_PARK_REASONS {
            separated.push_bind(reason.to_string());
        }
        query.push(") AND archived_at_ms IS NULL");
        if let Some(workflow) = workflow {
            query.push(" AND workflow_slug = ").push_bind(workflow);
        }
        push_order(
            &mut query,
            RunSummarySort::CreatedAt,
            RunSummarySortDirection::Desc,
            now,
        );
        query.push(" LIMIT ").push_bind(i64::from(limit));
        let rows = query.build().fetch_all(&self.pool).await?;
        decode_run_rows(&rows, now)
    }

    /// The newest non-terminal run of an automation (including children of
    /// its runs), for overlap-policy skip logging (fabro-09ea, fork).
    ///
    /// `removing` never counts (fabro-d616): a run being deleted never
    /// comes back, and a removal wedged mid-cleanup must not starve the
    /// lane's scheduled fires — the 2026-10-19 incident kept the loop
    /// automation skipped for 10+ hours on a ghost row.
    pub async fn active_run_for_automation(&self, automation_id: &str) -> Result<Option<RunId>> {
        // QueryBuilder (the store's sanctioned dynamic path): the terminal
        // set derives from the enum slice, never a hand-typed list.
        let mut query = QueryBuilder::<Sqlite>::new("SELECT id FROM runs WHERE status NOT IN (");
        let mut separated = query.separated(", ");
        for kind in TERMINAL_STATUS_KINDS {
            separated.push_bind(kind.to_string());
        }
        separated.push("'removing')");
        query
            .push(" AND NOT (status = 'blocked' AND completed_at_ms IS NOT NULL)")
            .push(" AND (automation_id = ")
            .push_bind(automation_id.to_string())
            .push(" OR parent_id IN (SELECT id FROM runs WHERE automation_id = ")
            .push_bind(automation_id.to_string())
            .push(")) ORDER BY created_at_ms DESC LIMIT 1");
        let stored: Option<String> = query
            .build_query_scalar()
            .fetch_optional(&self.pool)
            .await?;
        stored.map(parse_stored_run_id).transpose()
    }

    /// Run ids whose latest pull request creation request has no later
    /// record that resolves it. A newer request supersedes the old one;
    /// `created`, `linked` and `unlinked` resolve any pending request;
    /// `failed` resolves only the request whose creation id it names.
    /// Callers still read each candidate's projection to confirm, so this
    /// must never omit a genuinely pending run, but it keeps the set
    /// bounded by in-flight requests rather than by every run that ever
    /// asked for a pull request.
    pub async fn list_pull_request_creation_candidate_run_ids(&self) -> Result<Vec<RunId>> {
        sqlx::query_scalar::<_, String>(
            "SELECT DISTINCT requested.run_id FROM platform_records AS requested \
             WHERE requested.kind = 'pull_request.requested' \
               AND NOT EXISTS ( \
                 SELECT 1 FROM platform_records AS later \
                 WHERE later.run_id = requested.run_id \
                   AND later.seq > requested.seq \
                   AND ( \
                     later.kind IN ( \
                       'pull_request.requested', \
                       'pull_request.created', \
                       'pull_request.linked', \
                       'pull_request.unlinked' \
                     ) \
                     OR ( \
                       later.kind = 'pull_request.failed' \
                       AND json_extract(later.record_json, '$.creation_id') \
                         = json_extract(requested.record_json, '$.creation_id') \
                     ) \
                   ) \
               )",
        )
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(parse_stored_run_id)
        .collect()
    }

    /// The runs whose branch publish is still owed (fabro-ac40) beside
    /// each run's completion instant: runs that finished successfully
    /// against a repository and carry no `run.branch_published` record
    /// yet. Any outcome record — published, skipped, failed — settles the
    /// debt, so the set stays bounded by unfinished publishes;
    /// `completed_after_ms` bounds the backlog a server adopts at boot
    /// (runs that finished before the cutoff are left alone). The
    /// completion instant is the liveness signal's settle age
    /// (denkhaus/work#2313): the same query answers the scan and the
    /// owed-publish alarm, one source of truth.
    pub async fn list_run_publish_candidates(
        &self,
        completed_after_ms: i64,
        limit: u32,
    ) -> Result<Vec<(RunId, i64)>> {
        let limit = i64::from(limit);
        sqlx::query(
            "SELECT runs.id, runs.completed_at_ms FROM runs \
             WHERE runs.status = 'succeeded' \
               AND runs.completed_at_ms IS NOT NULL \
               AND runs.completed_at_ms >= ? \
               AND json_extract(runs.summary_json, '$.repository.origin_url') IS NOT NULL \
               AND NOT EXISTS ( \
                 SELECT 1 FROM platform_records AS published \
                 WHERE published.run_id = runs.id \
                   AND published.kind = 'run.branch_published' \
               ) \
             ORDER BY runs.completed_at_ms DESC, runs.id DESC \
             LIMIT ?",
        )
        .bind(completed_after_ms)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(|row| {
            let id: String = row.try_get(0)?;
            let completed_at_ms: i64 = row.try_get(1)?;
            Ok((parse_stored_run_id(id)?, completed_at_ms))
        })
        .collect()
    }

    /// Run ids whose branch publish is stranded (denkhaus/work#1952):
    /// succeeded runs whose LATEST `run.branch_published` outcome is a
    /// terminal failure (the first drive gave up on them), plus runs the
    /// publish sweep's breaker parked — the latest `run.lifecycle`
    /// record is the sweep's own flip (`source: PUBLISH_SWEEP_SOURCE`),
    /// and those are the low-cadence retry set. Archived runs are
    /// excluded: the operator archived them deliberately. The set is
    /// bounded by `limit` and ordered newest first.
    pub async fn list_run_publish_stranded_run_ids(
        &self,
        limit: u32,
        sweep_source: &str,
    ) -> Result<Vec<RunId>> {
        let limit = i64::from(limit);
        sqlx::query_scalar::<_, String>(
            "SELECT runs.id FROM runs \
             WHERE runs.archived_at_ms IS NULL \
               AND ( \
                 ( \
                   runs.status = 'succeeded' \
                   AND runs.completed_at_ms IS NOT NULL \
                   AND EXISTS ( \
                     SELECT 1 FROM platform_records AS published \
                     WHERE published.run_id = runs.id \
                       AND published.kind = 'run.branch_published' \
                       AND json_extract(published.record_json, '$.outcome.outcome') = 'failed' \
                       AND published.seq = ( \
                         SELECT MAX(latest.seq) FROM platform_records AS latest \
                         WHERE latest.run_id = runs.id \
                           AND latest.kind = 'run.branch_published' \
                       ) \
                     ) \
                   ) \
                 OR ( \
                   runs.status = 'blocked' \
                   AND EXISTS ( \
                     SELECT 1 FROM platform_records AS flipped \
                     WHERE flipped.run_id = runs.id \
                       AND flipped.kind = 'run.lifecycle' \
                       AND json_extract(flipped.record_json, '$.source') = ?2 \
                       AND json_extract(flipped.record_json, '$.status.kind') = 'blocked' \
                       AND json_extract(flipped.record_json, '$.status.blocked_reason') \
                         = 'parked' \
                       AND flipped.seq = ( \
                         SELECT MAX(latest.seq) FROM platform_records AS latest \
                         WHERE latest.run_id = runs.id \
                           AND latest.kind = 'run.lifecycle' \
                       ) \
                     ) \
                   ) \
                 ) \
               ORDER BY runs.completed_at_ms DESC, runs.id DESC \
               LIMIT ?1",
        )
        .bind(limit)
        .bind(sweep_source)
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(parse_stored_run_id)
        .collect()
    }

    /// Identity fields for every stored run, for selector resolution without
    /// decoding full summaries.
    pub async fn list_identities(&self) -> Result<Vec<RunSummaryIdentity>> {
        let rows = sqlx::query(
            r"
SELECT id, workflow_slug,
       json_extract(summary_json, '$.workflow.name') AS workflow_name,
       json_extract(summary_json, '$.repository.origin_url') AS repository_origin_url
FROM runs",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| {
                let stored_id: String = row.try_get("id")?;
                let id = parse_stored_run_id(stored_id)?;
                Ok(RunSummaryIdentity {
                    id,
                    workflow_slug: row.try_get("workflow_slug")?,
                    workflow_name: row.try_get("workflow_name")?,
                    repository_origin_url: row.try_get("repository_origin_url")?,
                })
            })
            .collect()
    }

    pub async fn list(
        &self,
        query: &RunSummaryListQuery,
        now: DateTime<Utc>,
    ) -> Result<RunSummaryPage> {
        let mut transaction = self.pool.begin().await?;

        let mut count_query = QueryBuilder::<Sqlite>::new("SELECT COUNT(*) FROM runs");
        push_filters(&mut count_query, query);
        let total: i64 = count_query
            .build_query_scalar()
            .fetch_one(&mut *transaction)
            .await?;

        let mut rows_query = QueryBuilder::<Sqlite>::new(SELECT_RUN_SUMMARIES_SQL);
        push_filters(&mut rows_query, query);
        push_order(&mut rows_query, query.sort, query.direction, now);
        rows_query.push(" LIMIT ").push_bind(i64::from(query.limit));
        rows_query
            .push(" OFFSET ")
            .push_bind(i64::from(query.offset));
        let rows = rows_query.build().fetch_all(&mut *transaction).await?;
        transaction.commit().await?;

        let data = decode_run_rows(&rows, now)?;
        let total = u64::try_from(total).expect("COUNT(*) is non-negative");
        let consumed = u64::from(query.offset).saturating_add(data.len() as u64);
        Ok(RunSummaryPage {
            data,
            total,
            has_more: consumed < total,
        })
    }
}

/// Identity fields of a stored run summary, cheap to list for selector
/// resolution.
#[derive(Debug, Clone)]
pub struct RunSummaryIdentity {
    pub id:                    RunId,
    pub workflow_slug:         Option<String>,
    pub workflow_name:         Option<String>,
    pub repository_origin_url: Option<String>,
}

/// One folded refusal of a lifecycle transition (denkhaus/work#1194): the
/// stream's tail carries a terminal verdict the frozen summary does not.
/// What the divergence watchdog arm warns about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusDivergence {
    pub run_id:        RunId,
    /// The frozen status kind the summary keeps.
    pub from_kind:     String,
    /// The refused record's status kind the stream carries.
    pub to_kind:       String,
    /// When the refused record was recorded, in epoch milliseconds.
    pub refused_at_ms: i64,
}

#[derive(Debug)]
struct PreparedRunSummary {
    run:              Run,
    workflow_name:    Option<String>,
    repository_name:  Option<String>,
    total_usd_micros: Option<i64>,
}

impl PreparedRunSummary {
    fn from_projection(run_id: &RunId, projection: &RunProjection) -> Self {
        let mut run = build_summary(projection, run_id);
        if run.timing.is_none() {
            let at = run
                .timestamps
                .last_event_at
                .unwrap_or(run.timestamps.created_at);
            run.timing = projection.live_run_timing(at);
        }
        let usage = projected_usage(projection);
        let workflow_name = run.workflow.display_name().map(str::to_string);
        let repository_name = run
            .repository
            .as_ref()
            .map(|repository| repository.name.clone());

        Self {
            run,
            workflow_name,
            repository_name,
            total_usd_micros: usage.cost.map(|cost| column_count(cost.usd_micros)),
        }
    }
}

/// A usage count as the SQLite read model stores it: the columns are signed,
/// so a count past `i64::MAX` saturates rather than wrapping negative.
fn column_count(count: u64) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX)
}

/// Binds the `runs` columns after `id`, in the positional order the upsert
/// declares them (`created_at_ms` through `summary_json`).
fn bind_run_columns<'q>(
    query: Query<'q, Sqlite, SqliteArguments>,
    record: &'q PreparedRunSummary,
) -> Result<Query<'q, Sqlite, SqliteArguments>> {
    let run = &record.run;
    let diff = run.diff.unwrap_or_default();
    let summary_json = serde_json::to_string(run)?;
    Ok(query
        .bind(run.timestamps.created_at.timestamp_millis())
        .bind(
            run.timestamps
                .started_at
                .map(|value| value.timestamp_millis()),
        )
        .bind(
            run.timestamps
                .last_event_at
                .unwrap_or(run.timestamps.created_at)
                .timestamp_millis(),
        )
        .bind(
            run.timestamps
                .completed_at
                .map(|value| value.timestamp_millis()),
        )
        .bind(run.lifecycle.status.kind().to_string())
        .bind(
            run.lifecycle
                .archived_at
                .map(|value| value.timestamp_millis()),
        )
        .bind(run.parent_id.map(|value| value.to_string()))
        .bind(&run.title)
        .bind(&run.workflow.slug)
        .bind(&record.workflow_name)
        .bind(&record.repository_name)
        .bind(run.automation.as_ref().map(|automation| &automation.id))
        .bind(diff.additions)
        .bind(diff.deletions)
        .bind(record.total_usd_micros)
        .bind(summary_json))
}

fn push_filters(builder: &mut QueryBuilder<Sqlite>, query: &RunSummaryListQuery) {
    builder.push(" WHERE 1 = 1");
    if let Some(parent_id) = query.parent_id {
        builder
            .push(" AND parent_id = ")
            .push_bind(parent_id.to_string());
    }
    if let Some(automation_id) = &query.automation_id {
        builder
            .push(" AND automation_id = ")
            .push_bind(automation_id.clone());
    }
    // denkhaus/work#227: the in-flight slice derives from the enum's own
    // slice, never a hand-typed list — the store's sanctioned dynamic path.
    if query.in_flight {
        builder.push(" AND status IN (");
        let mut separated = builder.separated(", ");
        for kind in RunStatusKind::IN_FLIGHT_KINDS {
            separated.push_bind(kind.to_string());
        }
        separated.push_unseparated(")");
    }
    if let Some(repository) = &query.repository {
        builder
            .push(" AND repository_name = ")
            .push_bind(repository.clone());
    }
    if let Some(state) = query.pull_request_state {
        // The recorded outcome lives in the summary JSON (the link is
        // absent, or carries no recorded outcome, on every non-matching
        // row — json_extract answers NULL there and NULL never equals).
        builder
            .push(" AND json_extract(summary_json, '$.pull_request.state') = ")
            .push_bind(state.to_string());
    }

    match &query.visibility {
        RunSummaryVisibility::All => {}
        RunSummaryVisibility::Default { include_archived } => {
            // Archiving hides a run whatever its status (ADR-0057,
            // decision 6): the default listing carries no archived row,
            // a needs-human park included. The park keeps its status; it
            // is reached through the archive overlay.
            let not_removing = format!("status <> '{}'", RunStatusKind::Removing);
            if *include_archived {
                builder.push(format!(
                    " AND (archived_at_ms IS NOT NULL OR {not_removing})"
                ));
            } else {
                builder.push(format!(" AND (archived_at_ms IS NULL AND {not_removing})"));
            }
        }
        RunSummaryVisibility::Selected { statuses, archived } => {
            builder.push(" AND (");
            let mut has_condition = false;
            if *archived {
                builder.push("archived_at_ms IS NOT NULL");
                has_condition = true;
            }
            if !statuses.is_empty() {
                if has_condition {
                    builder.push(" OR ");
                }
                // The archive overlay guard holds for every status alike
                // (ADR-0057, decision 6): a needs-human park is hidden
                // by the archive like any other run.
                builder.push("(archived_at_ms IS NULL AND status IN (");
                let mut separated = builder.separated(", ");
                for status in statuses {
                    separated.push_bind(status.to_string());
                }
                separated.push_unseparated("))");
                has_condition = true;
            }
            if !has_condition {
                builder.push("0");
            }
            builder.push(")");
        }
    }
}

/// The terminal status kinds as SQL bind-free literals, derived from one
/// enum-anchored slice (the [`STATUS_RANK_CASE_SQL`] precedent): the
/// terminal set can never drift from the taxonomy. Pinned by
/// `terminal_set_covers_exactly_the_terminal_statuses` below.
static TERMINAL_STATUS_LIST_SQL: LazyLock<String> = LazyLock::new(|| {
    TERMINAL_STATUS_KINDS
        .iter()
        .map(|kind| format!("'{kind}'"))
        .collect::<Vec<_>>()
        .join(", ")
});

/// The terminal kinds of [`fabro_types::RunStatusKind`], one source for
/// every terminal-set SQL fragment in this store — derived from
/// [`fabro_types::RunStatusKind::TERMINAL_KINDS`]
/// (denkhaus/work#2115), never a second hand-typed list.
const TERMINAL_STATUS_KINDS: [RunStatusKind; 4] = fabro_types::RunStatusKind::TERMINAL_KINDS;

/// Status sort rank derived from [`RunStatusKind::board_rank`], so the SQL
/// order and the board column order share one source. Archived runs rank 8,
/// matching the `archived` board column (the decision column at 5 shifted
/// the outcome columns, #1072).
static STATUS_RANK_CASE_SQL: LazyLock<String> = LazyLock::new(|| {
    let mut case = String::from("CASE WHEN archived_at_ms IS NOT NULL THEN 8");
    for kind in RunStatusKind::VARIANTS {
        let _ = write!(case, " WHEN status = '{kind}' THEN {}", kind.board_rank());
    }
    case.push_str(" ELSE 9 END");
    case
});

/// Size sort rank derived from [`RunSize::BUCKET_MAX_USD_MICROS`], so the SQL
/// order and the displayed size buckets share one source.
static SIZE_RANK_CASE_SQL: LazyLock<String> = LazyLock::new(|| {
    let mut case = String::from("CASE");
    for (rank, (_, max_usd_micros)) in RunSize::BUCKET_MAX_USD_MICROS.iter().enumerate() {
        let _ = write!(
            case,
            " WHEN COALESCE(total_usd_micros, 0) <= {max_usd_micros} THEN {rank}"
        );
    }
    let _ = write!(case, " ELSE {} END", RunSize::BUCKET_MAX_USD_MICROS.len());
    case
});

// WORK#1485'S PR-PRESENCE EXCLUSION IS REVERSED (work#2167). This
// helper — and the closable-queue filtering it served on the anti-join
// queue AND the settled-verdict queue — is DELETED. The history stays
// as the warning the next queue-build filter must read first:
//
// The invariant (denkhaus/work#1485): a `merge = enabled` run on the
// closable queue must carry a pull request, so the merger was never
// handed an unmergeable packet — the merge door would answer
// `merge_no_pull_request` and leave the packet parkable only. The
// exclusion lived in the SQL over TWO stored PR copies: the fold first
// (denkhaus/work#2167's fold-first repair, PR #960), the summary copy
// beside it for runs without a fold row (the shared builder landed
// with denkhaus/work#1972).
//
// It starved TWICE on live runs anyway. 2026-12-11 (the work#2054 run,
// PR #936): the PR was created post-exit, the fold carried it, the
// summary copy stayed null — the summary-trusting predicate ejected the
// enabled run from its LAST worklist, the live `awaiting_merge` claim
// blocked the whole develop lane, and only the operator's manual merge
// ended it. The fold-first repair (PR #960) answered that shape. The
// very next day (the work#1414 run, 01M9KKMM8V39WRRFTD705PMT3C): the
// run was terminal, merge=enabled (the dispose door itself answered
// `verdict_settled` on the re-mark), its claim in `awaiting_merge`, its
// PR OPEN — and it listed on NO worklist, because BOTH stored copies
// lacked the number for a run that carried the PR live. The class
// survived the source swap: any stored copy can lack the number, so
// filtering on stored copies can always starve.
//
// The second-opinion review's recommendation (2026-12-12, operator
// approved) ends the class: the MERGE DOOR is the sole authority. It
// reads the settled fold at merge time and answers
// `merge_no_pull_request` (409) for a genuinely PR-less packet; the
// merger's own malformed arm parks a PR-less entry mechanically before
// the door. The queue lists; the door refuses; the packet parks —
// deterministic, safe, and nothing is ever hidden from the door again.
// A queue-side PR filter can only ever be wrong twice: once for a PR
// that arrives later, once for a stored copy that lies.

// The queue builders' status set (denkhaus/work#2155): the terminal
/// kinds, plus — on the plain merge sweep only — the blocked runs whose
/// park is a FINISHED park (`RunStatus::FINISHED_PARK_REASONS`, read
// off the stored summary's status). The terminal list stays the
// enum-derived literal; the park reasons are bound values derived from
// the same slice [`RunStatus::is_finished_park`] matches, so the SQL
// set and the predicate cannot drift. `admit_parks` is the caller's
// plain-sweep arm: false keeps the terminal set byte-for-byte.
fn push_queue_status_set(
    builder: &mut QueryBuilder<Sqlite>,
    field: OrchestrationField,
    admit_parks: bool,
) {
    builder.push(format!(
        " WHERE (status IN ({list})",
        list = TERMINAL_STATUS_LIST_SQL.as_str()
    ));
    if field == OrchestrationField::Merge && admit_parks {
        builder.push(
            " OR (status = 'blocked' AND json_extract(runs.summary_json, \
             '$.lifecycle.status.blocked_reason') IN (",
        );
        let mut separated = builder.separated(", ");
        for reason in RunStatus::FINISHED_PARK_REASONS {
            separated.push_bind(reason.to_string());
        }
        builder.push("))");
    }
    builder.push(") AND archived_at_ms IS NULL");
}

/// The settled anti-join's membership half (denkhaus/work#2125): the
/// runs whose LATEST verdict on the field IS the named one, as a
/// subquery over the materialized `run_orchestration_verdicts` table —
/// the join never leaves SQL, so no caller binds a run-id list read out
/// of a verdict fold it already holds. The closing-pass worklist (stage
/// E) and the other-field requirement (work#1126) share this shape.
fn push_verdict_membership(
    builder: &mut QueryBuilder<Sqlite>,
    field: OrchestrationField,
    verdict: OrchestrationVerdict,
) {
    builder.push(" AND runs.id IN (SELECT run_id FROM run_orchestration_verdicts WHERE field = ");
    builder.push_bind(field.to_string());
    builder.push(" AND verdict = ");
    builder.push_bind(verdict.to_string());
    builder.push(")");
}

/// The settled anti-join (denkhaus/work#2125): a run whose LATEST
/// verdict on the field is settled (`enabled`, `refused`, or
/// `verified`) leaves the adjudication queue. `admit`
/// (denkhaus/work#2115) ORs the pool re-admission ids back in around
/// the NOT IN — an admitted run stays queued despite its settled
/// verdict. The settled set is a subquery over the materialized
/// `run_orchestration_verdicts` table, never a bound id list.
fn push_verdict_exclusion(
    builder: &mut QueryBuilder<Sqlite>,
    field: OrchestrationField,
    admit: &[RunId],
) {
    builder.push(" AND (runs.id NOT IN (SELECT run_id FROM run_orchestration_verdicts WHERE                   field = ");
    builder.push_bind(field.to_string());
    builder.push(" AND verdict IN (");
    let mut separated = builder.separated(", ");
    for settled in [
        OrchestrationVerdict::Enabled,
        OrchestrationVerdict::Refused,
        OrchestrationVerdict::Verified,
    ] {
        separated.push_bind(settled.to_string());
    }
    builder.push("))");
    if !admit.is_empty() {
        builder.push(" OR runs.id IN (");
        let mut separated = builder.separated(", ");
        for run_id in admit {
            separated.push_bind(run_id.to_string());
        }
        builder.push(")");
    }
    builder.push(")");
}

fn push_order(
    builder: &mut QueryBuilder<Sqlite>,
    sort: RunSummarySort,
    direction: RunSummarySortDirection,
    now: DateTime<Utc>,
) {
    builder.push(" ORDER BY ");
    match sort {
        RunSummarySort::CreatedAt => builder.push("created_at_ms"),
        RunSummarySort::UpdatedAt => builder.push("last_event_at_ms"),
        RunSummarySort::Status => builder.push(STATUS_RANK_CASE_SQL.as_str()),
        RunSummarySort::Elapsed => builder
            .push("(COALESCE(completed_at_ms, ")
            .push_bind(now.timestamp_millis())
            .push(") - COALESCE(started_at_ms, created_at_ms))"),
        RunSummarySort::Repository => builder.push("COALESCE(repository_name, '') COLLATE NOCASE"),
        RunSummarySort::Title => builder.push("TRIM(title) COLLATE NOCASE"),
        RunSummarySort::Workflow => builder.push("COALESCE(workflow_name, '') COLLATE NOCASE"),
        RunSummarySort::Changes => builder.push("(diff_additions + diff_deletions)"),
        RunSummarySort::Size => builder.push(SIZE_RANK_CASE_SQL.as_str()),
    };
    match direction {
        RunSummarySortDirection::Asc => builder.push(" ASC"),
        RunSummarySortDirection::Desc => builder.push(" DESC"),
    };
    builder.push(", id DESC");
}

fn parse_stored_run_id(stored_id: String) -> Result<RunId> {
    stored_id
        .parse::<RunId>()
        .map_err(|_| Error::RunSummaryMismatch {
            run_id: stored_id,
            field:  "id",
        })
}

fn decode_run_row(row: &SqliteRow, now: DateTime<Utc>) -> Result<Run> {
    let stored_id: String = row.try_get("id")?;
    let summary_json: String = row.try_get("summary_json")?;
    let children_count: i64 = row.try_get("children_count")?;
    let mut run: Run = serde_json::from_str(&summary_json)?;
    if stored_id != run.id.to_string() {
        return Err(Error::RunSummaryMismatch {
            run_id: stored_id,
            field:  "id",
        });
    }
    run.children_count = u64::try_from(children_count).map_err(|_| Error::RunSummaryMismatch {
        run_id: run.id.to_string(),
        field:  "children_count",
    })?;
    overlay_live_wall_time(&mut run, now);
    Ok(run)
}

fn decode_run_rows(rows: &[SqliteRow], now: DateTime<Utc>) -> Result<Vec<Run>> {
    rows.iter().map(|row| decode_run_row(row, now)).collect()
}

fn overlay_live_wall_time(run: &mut Run, now: DateTime<Utc>) {
    if run.timestamps.completed_at.is_some() {
        return;
    }
    let Some(started_at) = run.timestamps.started_at else {
        return;
    };
    let wall_time_ms = timing::elapsed_ms(started_at, now);
    run.timing = Some(
        run.timing
            .unwrap_or_else(|| RunTiming::wall_only(wall_time_ms))
            .with_wall_time(wall_time_ms),
    );
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::time::Duration;

    use chrono::{DateTime, Utc};
    use fabro_types::{
        AutomationRef, BlockedReason, Conclusion, DiffSummary, DirtyStatus, FailureReason,
        GitContext, PendingReason, PetriAdmission, PullRequestCreationId, PullRequestLink,
        PullRequestState, RunDiff, RunGraph, RunId, RunProjection, RunSize, RunSpec, RunStatus,
        RunStatusKind, RunTiming, StageOutcome, SuccessReason, WorkflowSettings, test_support,
    };
    use lithos_llm::types::{Cost, CostSource, TokenCounts, Usage};
    use strum::VariantArray as _;
    use tokio::time;
    use ulid::Ulid;

    use super::{
        RunSummaryListQuery, RunSummarySort, RunSummarySortDirection, RunSummaryStore,
        RunSummaryVisibility, TERMINAL_STATUS_KINDS,
    };
    use crate::platform_records::{
        PlatformRecord, PlatformRecordKind, PullRequestCreatedRecord, PullRequestFailedRecord,
        PullRequestRequestedRecord, RunBranchPublishOutcome, RunBranchPublishedRecord,
        RunLifecycleKind, RunLifecycleRecord,
    };
    use crate::test_support as store_test_support;

    fn dt(value: &str) -> DateTime<Utc> {
        value.parse().unwrap()
    }

    /// The derived terminal SQL set covers EXACTLY the terminal statuses:
    /// every kind in the slice is terminal and every terminal kind is in
    /// the slice — the taxonomy and the SQL cannot drift apart (#1072's
    /// review fold).
    #[test]
    fn terminal_set_covers_exactly_the_terminal_statuses() {
        for kind in RunStatusKind::VARIANTS {
            let terminal = sample_status(*kind).is_terminal();
            let in_slice = TERMINAL_STATUS_KINDS.contains(kind);
            assert_eq!(
                terminal, in_slice,
                "kind {kind}: terminal={terminal} in-slice={in_slice}"
            );
        }
    }

    fn run_id(timestamp_ms: u64, random: u128) -> RunId {
        RunId::from(Ulid::from_parts(timestamp_ms, random))
    }

    fn projection(run_id: RunId, title: &str, created_at: DateTime<Utc>) -> RunProjection {
        RunProjection::new(
            title.to_string(),
            RunSpec {
                run_id,
                settings: WorkflowSettings::default(),
                graph: RunGraph::new("test"),
                graph_source: None,
                workflow_slug: Some("test-workflow".to_string()),
                workflow_version_id: None,
                target: None,
                automation: None,
                source_directory: None,
                labels: HashMap::new(),
                provenance: test_support::test_run_provenance(),
                definition_blob: None,
                spec_blob: None,
                git: None,
                fork_source_ref: None,
                admission: PetriAdmission::default(),
            },
            created_at,
        )
    }

    async fn store() -> (tempfile::TempDir, RunSummaryStore) {
        store_test_support::sqlite_run_summary_store().await
    }

    /// Seed a petri_projection row whose fold carries the work#1194
    /// refusal marker at `refused_at` — the way the projector leaves a
    /// refused lifecycle transition on the fold state.
    async fn seed_status_refusal(store: &RunSummaryStore, run_id: &RunId, refused_at_ms: i64) {
        let fold_json = format!(
            r#"{{"status_refused":{{"from":{{"kind":"human_needed"}},"to":{{"kind":"succeeded","reason":"completed"}},"at":{refused_at_ms}}}}}"#,
        );
        let mut tx = store.pool.begin().await.unwrap();
        sqlx::query(
            "INSERT INTO petri_projection (run_id, projection_json, fold_json, \
             positions_json, stream_seq, updated_at_ms) VALUES (?, '{}', ?, '{}', 0, 0) \
             ON CONFLICT(run_id) DO UPDATE SET fold_json = excluded.fold_json",
        )
        .bind(run_id.to_string())
        .bind(&fold_json)
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    /// denkhaus/work#1194: the divergence query finds a folded refusal in
    /// its crossing window, names both sides, and skips refusals outside
    /// the window.
    #[tokio::test]
    async fn status_divergences_are_found_in_their_crossing_window() {
        let (_dir, store) = store().await;
        let crossing = RunId::new();
        let fresh = RunId::new();
        let ancient = RunId::new();
        let now = Utc::now();
        seed_status_refusal(
            &store,
            &crossing,
            (now - chrono::Duration::minutes(35)).timestamp_millis(),
        )
        .await;
        seed_status_refusal(
            &store,
            &fresh,
            (now - chrono::Duration::minutes(5)).timestamp_millis(),
        )
        .await;
        seed_status_refusal(
            &store,
            &ancient,
            (now - chrono::Duration::hours(2)).timestamp_millis(),
        )
        .await;

        let divergences = store
            .status_divergences_aged_between(
                now - chrono::Duration::minutes(45),
                now - chrono::Duration::minutes(30),
            )
            .await
            .unwrap();

        assert_eq!(
            divergences.len(),
            1,
            "only the crossing refusal is selected"
        );
        let divergence = &divergences[0];
        assert_eq!(divergence.run_id, crossing);
        assert_eq!(divergence.from_kind, "human_needed");
        assert_eq!(divergence.to_kind, "succeeded");
    }

    /// Write the run's row as its projector does.
    async fn write(store: &RunSummaryStore, projection: &RunProjection) {
        let mut transaction = store.pool.begin().await.unwrap();
        RunSummaryStore::write_petri_run_row_on_connection(
            &mut transaction,
            &projection.spec.run_id,
            projection,
        )
        .await
        .unwrap();
        transaction.commit().await.unwrap();
    }

    fn sample_status(kind: RunStatusKind) -> RunStatus {
        match kind {
            RunStatusKind::Submitted => RunStatus::Submitted,
            RunStatusKind::Pending => RunStatus::Pending {
                reason: PendingReason::ApprovalRequired,
            },
            RunStatusKind::Runnable => RunStatus::Runnable,
            RunStatusKind::Starting => RunStatus::Starting,
            RunStatusKind::Running => RunStatus::Running,
            RunStatusKind::Blocked => RunStatus::Blocked {
                blocked_reason: BlockedReason::HumanInputRequired,
            },
            RunStatusKind::Paused => RunStatus::Paused { prior_block: None },
            RunStatusKind::Removing => RunStatus::Removing,
            RunStatusKind::Succeeded => RunStatus::Succeeded {
                reason: SuccessReason::Completed,
            },
            RunStatusKind::HumanNeeded => RunStatus::HumanNeeded,
            RunStatusKind::Failed => RunStatus::Failed {
                reason: FailureReason::WorkflowError,
            },
            RunStatusKind::Dead => RunStatus::Dead,
        }
    }

    /// denkhaus/work#227: the in-flight, repository and pull-request-state
    /// filters apply SERVER-SIDE, before pagination — the develop planner's
    /// IN-FLIGHT EXCLUSION step reads exactly its slice off the listing
    /// instead of pulling an unfiltered inventory and post-filtering it.
    /// Each filter pins its own semantics: `removing` never counts as in
    /// flight, a foreign repo never comes back, and a pull request with no
    /// recorded outcome matches no state.
    #[tokio::test]
    async fn in_flight_repository_and_pull_request_state_filter_before_pagination() {
        async fn seeded(
            store: &RunSummaryStore,
            seed: u64,
            title: &str,
            created_at: DateTime<Utc>,
            origin: &str,
            pull_request: Option<PullRequestLink>,
            status: RunStatus,
        ) -> RunId {
            let mut projection = projection(run_id(seed, u128::from(seed)), title, created_at);
            projection.status = status;
            projection.spec.git = Some(GitContext {
                origin_url: origin.to_string(),
                branch:     "main".to_string(),
                sha:        None,
                dirty:      DirtyStatus::Clean,
            });
            projection.pull_request = pull_request;
            let id = projection.spec.run_id;
            write(store, &projection).await;
            id
        }

        let (_dir, store) = store().await;
        let created_at = dt("2026-12-01T12:00:00Z");
        let seeds = "https://github.com/denkhaus/seeds.git";
        let fabro = "https://github.com/denkhaus/fabro.git";
        let open_pr = |number: u64, state: Option<PullRequestState>| {
            Some(PullRequestLink {
                owner: "denkhaus".to_string(),
                repo: "seeds".to_string(),
                number,
                state,
                merge_commit_sha: None,
            })
        };

        let matched = seeded(
            &store,
            1,
            "the in-flight slice",
            created_at,
            seeds,
            open_pr(53, Some(PullRequestState::Open)),
            RunStatus::Running,
        )
        .await;
        let succeeded = seeded(
            &store,
            2,
            "already succeeded",
            created_at,
            seeds,
            open_pr(53, Some(PullRequestState::Open)),
            RunStatus::Succeeded {
                reason: SuccessReason::Completed,
            },
        )
        .await;
        let removing = seeded(
            &store,
            3,
            "removing ghost",
            created_at,
            seeds,
            open_pr(53, Some(PullRequestState::Open)),
            RunStatus::Removing,
        )
        .await;
        let foreign = seeded(
            &store,
            4,
            "foreign repo",
            created_at,
            fabro,
            open_pr(787, Some(PullRequestState::Open)),
            RunStatus::Running,
        )
        .await;
        let merged = seeded(
            &store,
            5,
            "pr already merged",
            created_at,
            seeds,
            open_pr(52, Some(PullRequestState::Merged)),
            RunStatus::Running,
        )
        .await;
        let unobserved = seeded(
            &store,
            6,
            "pr outcome unobserved",
            created_at,
            seeds,
            open_pr(51, None),
            RunStatus::Running,
        )
        .await;
        let prless = seeded(
            &store,
            7,
            "no pull request",
            created_at,
            seeds,
            None,
            RunStatus::Running,
        )
        .await;

        let listed = |store: &RunSummaryStore, query: RunSummaryListQuery| {
            let store = store.clone();
            async move {
                store
                    .list(&query, created_at)
                    .await
                    .unwrap()
                    .data
                    .into_iter()
                    .map(|run| run.id)
                    .collect::<Vec<_>>()
            }
        };

        // The develop planner's slice: in flight, this repo, PR open.
        let slice = listed(&store, RunSummaryListQuery {
            in_flight: true,
            repository: Some("denkhaus/seeds".to_string()),
            pull_request_state: Some(PullRequestState::Open),
            ..RunSummaryListQuery::default()
        })
        .await;
        assert_eq!(slice, vec![matched]);

        // repository alone: the repo's runs the default overlay shows
        // (the removing ghost stays hidden there), the foreign repo's
        // never.
        let repository = listed(&store, RunSummaryListQuery {
            repository: Some("denkhaus/seeds".to_string()),
            ..RunSummaryListQuery::default()
        })
        .await;
        assert_eq!(repository.len(), 5);
        assert!(!repository.contains(&foreign));
        assert!(!repository.contains(&removing));

        // The repository filter matches the removing row too, through the
        // removing column's own visibility.
        let removing_by_repo = listed(&store, RunSummaryListQuery {
            repository: Some("denkhaus/seeds".to_string()),
            visibility: RunSummaryVisibility::Selected {
                statuses: vec![RunStatusKind::Removing],
                archived: false,
            },
            ..RunSummaryListQuery::default()
        })
        .await;
        assert_eq!(removing_by_repo, vec![removing]);

        // in_flight alone: every non-terminal run the overlay shows, the
        // succeeded verdict gone.
        let mut in_flight = listed(&store, RunSummaryListQuery {
            in_flight: true,
            ..RunSummaryListQuery::default()
        })
        .await;
        in_flight.sort();
        let mut in_flight_expected = [matched, foreign, merged, unobserved, prless];
        in_flight_expected.sort();
        assert_eq!(in_flight, in_flight_expected);

        // `removing` NEVER counts as in flight, terminal neither — pinned
        // through the one visibility that shows those rows at all.
        for status in [RunStatusKind::Removing, RunStatusKind::Succeeded] {
            let in_flight_of = listed(&store, RunSummaryListQuery {
                in_flight: true,
                visibility: RunSummaryVisibility::Selected {
                    statuses: vec![status],
                    archived: false,
                },
                ..RunSummaryListQuery::default()
            })
            .await;
            assert!(
                in_flight_of.is_empty(),
                "status {status} must never answer in_flight"
            );
        }

        // pull_request_state alone: exactly the runs whose recorded outcome
        // is open — merged and outcome-unobserved links answer nothing, a
        // run without a pull request neither.
        let mut open = listed(&store, RunSummaryListQuery {
            pull_request_state: Some(PullRequestState::Open),
            ..RunSummaryListQuery::default()
        })
        .await;
        open.sort();
        let mut open_expected = [matched, succeeded, foreign];
        open_expected.sort();
        assert_eq!(open, open_expected);
        for id in [merged, unobserved, prless] {
            assert!(!open.contains(&id), "id {id} must not answer open");
        }
    }

    /// fabro-d616: `removing` never counts as an overlap reason — a run
    /// being deleted never comes back, and a removal wedged mid-cleanup
    /// must not starve the automation's scheduled fires (incident
    /// 2026-10-19: the loop lane skipped silently for 10+ hours on a
    /// removing ghost).
    #[tokio::test]
    async fn a_removing_run_never_blocks_the_overlap_check() {
        let (_dir, store) = store().await;
        let automation = AutomationRef {
            id:              "loop-fabro".to_string(),
            name:            Some("loop@fabro".to_string()),
            workflow_source: None,
            trigger_id:      None,
        };
        let ghost = {
            let mut p = projection(run_id(1, 1), "removing ghost", dt("2026-10-19T08:30:00Z"));
            p.status = RunStatus::Removing;
            p.spec.automation = Some(automation.clone());
            p
        };
        write(&store, &ghost).await;
        assert!(
            store
                .active_run_for_automation("loop-fabro")
                .await
                .unwrap()
                .is_none(),
            "a removing run must not read as active for the overlap skip"
        );

        let live = {
            let mut p = projection(run_id(2, 2), "running pass", dt("2026-10-19T09:00:00Z"));
            p.status = RunStatus::Running;
            p.spec.automation = Some(automation);
            p
        };
        write(&store, &live).await;
        assert_eq!(
            store.active_run_for_automation("loop-fabro").await.unwrap(),
            Some(live.spec.run_id),
            "a running run still reads as active"
        );
    }

    /// The adjudication queue (ADR-0039 stage D, denkhaus/work#1107):
    /// the anti-join of TERMINAL runs against the field's verdicts. A
    /// run leaves the queue the moment its latest verdict on the field
    /// settles it (`enabled` or `refused` — a `parked` latest verdict
    /// keeps it queued, see the part-2 pin below); the OTHER field's
    /// verdicts do not free it; non-terminal runs never queue; an
    /// archived terminal run leaves the queue too (denkhaus/work#1321:
    /// the archive is the operator's removal from circulation, not
    /// bookkeeping).
    #[tokio::test]
    async fn adjudication_queue_joins_terminal_runs_against_the_field_verdicts() {
        use fabro_types::{OrchestrationField, OrchestrationVerdict};

        use crate::platform_records::{PlatformRecord, RunOrchestrationRecord};

        let (_directory, store) = store().await;
        let base = dt("2026-11-01T12:00:00Z");
        let mut succeeded = projection(run_id(1, 1), "succeeded run", base);
        succeeded.status = sample_status(RunStatusKind::Succeeded);
        let mut failed = projection(
            run_id(2, 2),
            "failed run",
            base + chrono::Duration::seconds(10),
        );
        failed.status = sample_status(RunStatusKind::Failed);
        let mut running = projection(
            run_id(3, 3),
            "running run",
            base + chrono::Duration::seconds(20),
        );
        running.status = sample_status(RunStatusKind::Running);
        write(&store, &succeeded).await;
        write(&store, &failed).await;
        write(&store, &running).await;

        // merge = refused on the SUCCEEDED run, written by another run.
        store
            .platform_records()
            .append(
                &succeeded.spec.run_id,
                &PlatformRecord::RunOrchestration(RunOrchestrationRecord {
                    field:   OrchestrationField::Merge,
                    verdict: OrchestrationVerdict::Refused,
                    by_run:  None,
                }),
                None,
            )
            .await
            .unwrap();

        let now = dt("2026-11-01T13:00:00Z");
        let merge_queue = store
            .adjudication_queue(OrchestrationField::Merge, None, None, 50, now, &[])
            .await
            .expect("the merge queue reads");
        assert_eq!(
            merge_queue.iter().map(|run| run.id).collect::<Vec<_>>(),
            vec![failed.spec.run_id],
            "the verdicted run left the merge queue; the running run never queued"
        );

        // The merge verdict does not free the closable field.
        let closable_queue = store
            .adjudication_queue(OrchestrationField::Closable, None, None, 50, now, &[])
            .await
            .expect("the closable queue reads");
        let mut closable_ids = closable_queue.iter().map(|run| run.id).collect::<Vec<_>>();
        closable_ids.sort();
        let mut want = vec![succeeded.spec.run_id, failed.spec.run_id];
        want.sort();
        assert_eq!(
            closable_ids, want,
            "both terminal runs stay queued on the verdict-free field"
        );

        // An archived terminal run leaves the queue (work#1321): the
        // operator's archive removes the run from circulation.
        sqlx::query("UPDATE runs SET archived_at_ms = ? WHERE id = ?")
            .bind(now.timestamp_millis())
            .bind(failed.spec.run_id.to_string())
            .execute(&store.pool())
            .await
            .unwrap();
        let archived_queue = store
            .adjudication_queue(OrchestrationField::Merge, None, None, 50, now, &[])
            .await
            .expect("the queue reads after archiving");
        assert!(
            archived_queue.is_empty(),
            "the archive removes the run from the worklist — the operator's \
             out-of-circulation decision holds for every gear"
        );
    }

    /// The pool re-admission arm (denkhaus/work#2115): an admitted run
    /// id stays in the queue DESPITE its settled verdict — the merge
    /// queue's answer to the PR-creation race (a verdict written between
    /// `pull_request.requested` and `pull_request.created` settles the
    /// run out of the anti-join while its PR is still open). The caller
    /// owns the pool predicate; an empty admit set keeps the plain
    /// anti-join. An admitted id that carries NO settled verdict
    /// changes nothing (it was queued anyway).
    #[tokio::test]
    async fn the_admit_set_re_includes_settled_runs_in_the_queue() {
        use fabro_types::{OrchestrationField, OrchestrationVerdict};

        use crate::platform_records::{PlatformRecord, RunOrchestrationRecord};

        let (_directory, store) = store().await;
        let base = dt("2026-12-10T00:15:00Z");
        let mut starved = projection(run_id(12, 1), "starved pool run with an open PR", base);
        starved.status = sample_status(RunStatusKind::Succeeded);
        starved.spec.workflow_slug = Some("develop".to_string());
        starved.pull_request = Some(PullRequestLink {
            owner:            "denkhaus".to_string(),
            repo:             "fabro".to_string(),
            number:           921,
            state:            Some(PullRequestState::Open),
            merge_commit_sha: None,
        });
        let mut pending = projection(
            run_id(13, 2),
            "plain unadjudicated run",
            base + chrono::Duration::seconds(10),
        );
        pending.status = sample_status(RunStatusKind::Succeeded);
        pending.spec.workflow_slug = Some("develop".to_string());
        write(&store, &starved).await;
        write(&store, &pending).await;
        // The refusal that settled the starved run out of the queue —
        // written in the PR-creation race (the PR #921 shape).
        store
            .platform_records()
            .append(
                &starved.spec.run_id,
                &PlatformRecord::RunOrchestration(RunOrchestrationRecord {
                    field:   OrchestrationField::Merge,
                    verdict: OrchestrationVerdict::Refused,
                    by_run:  None,
                }),
                None,
            )
            .await
            .unwrap();

        let now = dt("2026-12-10T00:30:00Z");
        let plain = store
            .adjudication_queue(OrchestrationField::Merge, None, None, 50, now, &[])
            .await
            .expect("the plain anti-join reads");
        assert_eq!(
            plain.iter().map(|run| run.id).collect::<Vec<_>>(),
            vec![pending.spec.run_id],
            "the settled starved run is outside the plain anti-join"
        );

        let readmitted = store
            .adjudication_queue(
                OrchestrationField::Merge,
                None,
                Some("develop"),
                50,
                now,
                std::slice::from_ref(&starved.spec.run_id),
            )
            .await
            .expect("the re-admitting read works");
        let mut ids = readmitted.iter().map(|run| run.id).collect::<Vec<_>>();
        ids.sort();
        let mut want = vec![pending.spec.run_id, starved.spec.run_id];
        want.sort();
        assert_eq!(
            ids, want,
            "the admitted pool run queues beside the pending one — the PR anchors it"
        );
    }

    /// The verdict-filtered queue (stage E, denkhaus/work#1107): the join
    /// flips — exactly the runs whose latest verdict on the field IS the
    /// named value list. Parked and never-verdicted runs never match;
    /// the workflow filter narrows like the anti-join; a verdict on
    /// ANOTHER field never leaks in; an archived run never lists
    /// (work#1321 — the archive removes a run from every worklist).
    #[tokio::test]
    async fn verdict_queue_lists_exactly_the_runs_settled_on_the_named_verdict() {
        use fabro_types::{OrchestrationField, OrchestrationVerdict};

        use crate::platform_records::{PlatformRecord, RunOrchestrationRecord};

        let (_directory, store) = store().await;
        let base = dt("2026-11-02T12:00:00Z");
        let mut merged = projection(run_id(4, 1), "merged run", base);
        merged.status = sample_status(RunStatusKind::Succeeded);
        merged.spec.workflow_slug = Some("develop".to_string());
        // The fixture's merged run carries the pull request it was
        // merged through (the run's own evidence, not a worklist
        // precondition — work#2167 reversed the queue-side PR filter).
        merged.pull_request = Some(PullRequestLink {
            owner:            "denkhaus".to_string(),
            repo:             "fabro".to_string(),
            number:           7,
            state:            Some(PullRequestState::Merged),
            merge_commit_sha: None,
        });
        let mut parked = projection(run_id(5, 2), "conflict run", base);
        parked.status = sample_status(RunStatusKind::Succeeded);
        parked.spec.workflow_slug = Some("develop".to_string());
        let mut noise = projection(run_id(6, 3), "smoke run", base);
        noise.status = sample_status(RunStatusKind::Succeeded);
        noise.spec.workflow_slug = Some("smoke".to_string());
        let mut merged_smoke = projection(run_id(7, 4), "another workflow's merged run", base);
        merged_smoke.status = sample_status(RunStatusKind::Failed);
        merged_smoke.spec.workflow_slug = Some("solitaire".to_string());
        write(&store, &merged).await;
        write(&store, &parked).await;
        write(&store, &noise).await;
        write(&store, &merged_smoke).await;

        let mark = |field, verdict| {
            PlatformRecord::RunOrchestration(RunOrchestrationRecord {
                field,
                verdict,
                by_run: None,
            })
        };
        store
            .platform_records()
            .append(
                &merged.spec.run_id,
                &mark(OrchestrationField::Closable, OrchestrationVerdict::Enabled),
                None,
            )
            .await
            .unwrap();
        store
            .platform_records()
            .append(
                &parked.spec.run_id,
                &mark(OrchestrationField::Closable, OrchestrationVerdict::Parked),
                None,
            )
            .await
            .unwrap();
        store
            .platform_records()
            .append(
                &merged.spec.run_id,
                &mark(OrchestrationField::Merge, OrchestrationVerdict::Enabled),
                None,
            )
            .await
            .unwrap();
        store
            .platform_records()
            .append(
                &merged_smoke.spec.run_id,
                &mark(OrchestrationField::Closable, OrchestrationVerdict::Enabled),
                None,
            )
            .await
            .unwrap();

        let now = dt("2026-11-02T13:00:00Z");
        let closing = store
            .verdict_queue(
                OrchestrationField::Closable,
                OrchestrationVerdict::Enabled,
                Some("develop"),
                50,
                now,
            )
            .await
            .expect("the closing-pass queue reads");
        assert_eq!(
            closing.iter().map(|run| run.id).collect::<Vec<_>>(),
            vec![merged.spec.run_id],
            "exactly the closable-enabled develop run lists — parked, unverdicted, and \
             other-workflow runs stay out, and the merge verdict on the same run does not \
             leak into the closable filter"
        );

        // Archiving the merged run removes it from the closing pass's
        // worklist too (work#1321): no gear sweeps an archived run.
        sqlx::query("UPDATE runs SET archived_at_ms = ? WHERE id = ?")
            .bind(now.timestamp_millis())
            .bind(merged.spec.run_id.to_string())
            .execute(&store.pool())
            .await
            .unwrap();
        let archived_closing = store
            .verdict_queue(
                OrchestrationField::Closable,
                OrchestrationVerdict::Enabled,
                Some("develop"),
                50,
                now,
            )
            .await
            .expect("the closing-pass queue reads after archiving");
        assert!(
            archived_closing.is_empty(),
            "the archive removes a settled run from the closing pass's worklist"
        );
    }

    /// The parked-stays-queued semantics and the workflow filter (stage D
    /// part 2, denkhaus/work#1107): only `enabled` and `refused` free a
    /// run — a PARKED run (an open operator escalation) re-enters every
    /// pass until resolved — and the optional workflow filter narrows the
    /// worklist to the named workflow's runs (the adjudicator reads
    /// `develop`; smoke and sleeper noise stays out).
    #[tokio::test]
    async fn adjudication_queue_keeps_parked_runs_and_filters_by_workflow() {
        use fabro_types::{OrchestrationField, OrchestrationVerdict};

        use crate::platform_records::{PlatformRecord, RunOrchestrationRecord};

        let (_directory, store) = store().await;
        let base = dt("2026-11-02T12:00:00Z");
        let mut parked = projection(
            run_id(base.timestamp_millis().cast_unsigned(), 1),
            "parked run",
            base,
        );
        parked.status = sample_status(RunStatusKind::Succeeded);
        parked.spec.workflow_slug = Some("develop".to_string());
        let mut enabled = projection(
            run_id(base.timestamp_millis().cast_unsigned(), 2),
            "enabled run",
            base + chrono::Duration::seconds(10),
        );
        enabled.status = sample_status(RunStatusKind::Succeeded);
        enabled.spec.workflow_slug = Some("develop".to_string());
        let mut smoke = projection(
            run_id(base.timestamp_millis().cast_unsigned(), 3),
            "smoke run",
            base + chrono::Duration::seconds(20),
        );
        smoke.status = sample_status(RunStatusKind::Succeeded);
        smoke.spec.workflow_slug = Some("smoke".to_string());
        write(&store, &parked).await;
        write(&store, &enabled).await;
        write(&store, &smoke).await;

        store
            .platform_records()
            .append(
                &parked.spec.run_id,
                &PlatformRecord::RunOrchestration(RunOrchestrationRecord {
                    field:   OrchestrationField::Merge,
                    verdict: OrchestrationVerdict::Parked,
                    by_run:  None,
                }),
                None,
            )
            .await
            .unwrap();
        store
            .platform_records()
            .append(
                &enabled.spec.run_id,
                &PlatformRecord::RunOrchestration(RunOrchestrationRecord {
                    field:   OrchestrationField::Merge,
                    verdict: OrchestrationVerdict::Enabled,
                    by_run:  None,
                }),
                None,
            )
            .await
            .unwrap();

        let now = dt("2026-11-02T13:00:00Z");
        let queue = store
            .adjudication_queue(OrchestrationField::Merge, None, None, 50, now, &[])
            .await
            .expect("the unfiltered queue reads");
        assert_eq!(
            queue.iter().map(|run| run.id).collect::<Vec<_>>(),
            vec![smoke.spec.run_id, parked.spec.run_id],
            "parked stays queued (an open escalation re-enters every pass); \
             enabled frees; newest first"
        );

        let develop_queue = store
            .adjudication_queue(
                OrchestrationField::Merge,
                None,
                Some("develop"),
                50,
                now,
                &[],
            )
            .await
            .expect("the filtered queue reads");
        assert_eq!(
            develop_queue.iter().map(|run| run.id).collect::<Vec<_>>(),
            vec![parked.spec.run_id],
            "the workflow filter narrows the worklist to the named workflow's runs"
        );
    }

    /// The finished-park admission (denkhaus/work#2155): a blocked run
    /// on a finished park — `parked`, `soft_stop`, `owner_pending`, its
    /// worker concluded — LISTS on the plain merge sweep, the production
    /// shape of 2026-12-11 (69 parked develop runs, the worklist read
    /// 0). The admission is the status set's, never the claim's: a
    /// parked run holding a claim and one that never claimed both list
    /// (the fast path decides per shape; the claim lives in the work
    /// store, not here). An active block and a quota park stay out —
    /// their worker is in flight. An archived park leaves like every
    /// archived run (work#1321), and the workflow filter narrows it.
    #[tokio::test]
    async fn adjudication_queue_lists_finished_parks_on_the_plain_merge_sweep() {
        use fabro_types::{BlockedReason, OrchestrationField, RunStatus};

        let (_directory, store) = store().await;
        let base = dt("2026-12-10T22:20:00Z");
        let park = |reason: BlockedReason| RunStatus::Blocked {
            blocked_reason: reason,
        };
        let mut parked = projection(run_id(21, 1), "parked run holding a claim", base);
        parked.status = park(BlockedReason::Parked);
        parked.spec.workflow_slug = Some("develop".to_string());
        let mut soft_stopped = projection(
            run_id(22, 2),
            "soft-stopped run, no claim",
            base + chrono::Duration::seconds(10),
        );
        soft_stopped.status = park(BlockedReason::SoftStop);
        soft_stopped.spec.workflow_slug = Some("develop".to_string());
        let mut owner_pending = projection(
            run_id(23, 3),
            "owner-parked run, no claim",
            base + chrono::Duration::seconds(20),
        );
        owner_pending.status = park(BlockedReason::OwnerPending);
        owner_pending.spec.workflow_slug = Some("develop".to_string());
        let mut asking = projection(
            run_id(24, 4),
            "active block waiting for an answer",
            base + chrono::Duration::seconds(30),
        );
        asking.status = park(BlockedReason::HumanInputRequired);
        asking.spec.workflow_slug = Some("develop".to_string());
        let mut quota = projection(
            run_id(25, 5),
            "quota park, worker in flight",
            base + chrono::Duration::seconds(40),
        );
        quota.status = park(BlockedReason::QuotaRateLimit);
        quota.spec.workflow_slug = Some("develop".to_string());
        let mut parked_smoke = projection(
            run_id(26, 6),
            "another workflow's park",
            base + chrono::Duration::seconds(50),
        );
        parked_smoke.status = park(BlockedReason::Parked);
        parked_smoke.spec.workflow_slug = Some("smoke".to_string());
        let mut terminal = projection(
            run_id(27, 7),
            "an ordinary terminal run",
            base + chrono::Duration::seconds(60),
        );
        terminal.status = sample_status(RunStatusKind::Succeeded);
        terminal.spec.workflow_slug = Some("develop".to_string());
        for run in [
            &parked,
            &soft_stopped,
            &owner_pending,
            &asking,
            &quota,
            &parked_smoke,
            &terminal,
        ] {
            write(&store, run).await;
        }

        let now = dt("2026-12-11T20:00:00Z");
        let ids = |runs: Vec<fabro_types::Run>| {
            let mut ids = runs
                .iter()
                .map(|run| run.id.to_string())
                .collect::<Vec<_>>();
            ids.sort();
            ids
        };
        let develop = store
            .adjudication_queue(
                OrchestrationField::Merge,
                None,
                Some("develop"),
                50,
                now,
                &[],
            )
            .await
            .expect("the plain merge sweep reads");
        let mut want = [
            terminal.spec.run_id,
            parked.spec.run_id,
            soft_stopped.spec.run_id,
            owner_pending.spec.run_id,
        ]
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
        want.sort_unstable();
        assert_eq!(
            ids(develop),
            want,
            "every finished park of the workflow lists beside the terminal run, claim or no \
             claim; the active block and the quota park (worker in flight) stay out"
        );

        // The unfiltered sweep admits the other workflow's park too —
        // the workflow filter is the only narrowing.
        let unfiltered = store
            .adjudication_queue(OrchestrationField::Merge, None, None, 50, now, &[])
            .await
            .expect("the unfiltered sweep reads");
        assert!(
            unfiltered
                .iter()
                .any(|run| run.id == parked_smoke.spec.run_id),
            "without a workflow filter every workflow's finished park lists"
        );

        // An archived park leaves the worklist like every archived run.
        sqlx::query("UPDATE runs SET archived_at_ms = ? WHERE id = ?")
            .bind(now.timestamp_millis())
            .bind(parked.spec.run_id.to_string())
            .execute(&store.pool())
            .await
            .unwrap();
        let archived = store
            .adjudication_queue(
                OrchestrationField::Merge,
                None,
                Some("develop"),
                50,
                now,
                &[],
            )
            .await
            .expect("the sweep reads after archiving");
        assert!(
            !archived.iter().any(|run| run.id == parked.spec.run_id),
            "the operator's archive removes a park from the worklist (work#1321)"
        );
    }

    /// The resumable-park worklist (denkhaus/work#2329): exactly the
    /// parks the run-resolve door settles, whatever verdict they carry.
    /// The active block (`human_input_required`), the owner park, and a
    /// terminal run stay out; an archived park leaves; the workflow
    /// filter narrows.
    #[tokio::test]
    async fn resumable_parks_list_exactly_the_resolve_doors_parks() {
        use fabro_types::{BlockedReason, RunStatus};

        let (_directory, store) = store().await;
        let base = dt("2026-12-16T08:00:00Z");
        let park = |reason: BlockedReason| RunStatus::Blocked {
            blocked_reason: reason,
        };
        let mut parked = projection(run_id(41, 1), "parked on a refused merge verdict", base);
        parked.status = park(BlockedReason::Parked);
        parked.spec.workflow_slug = Some("develop".to_string());
        let mut soft_stopped = projection(
            run_id(42, 2),
            "a soft-stopped lap of another gear",
            base + chrono::Duration::seconds(10),
        );
        soft_stopped.status = park(BlockedReason::SoftStop);
        soft_stopped.spec.workflow_slug = Some("smoke".to_string());
        let mut quota = projection(
            run_id(43, 3),
            "quota park",
            base + chrono::Duration::seconds(20),
        );
        quota.status = park(BlockedReason::QuotaRateLimit);
        quota.spec.workflow_slug = Some("develop".to_string());
        let mut asking = projection(
            run_id(44, 4),
            "active block waiting for an answer",
            base + chrono::Duration::seconds(30),
        );
        asking.status = park(BlockedReason::HumanInputRequired);
        asking.spec.workflow_slug = Some("develop".to_string());
        let mut owner_pending = projection(
            run_id(45, 5),
            "owner park",
            base + chrono::Duration::seconds(40),
        );
        owner_pending.status = park(BlockedReason::OwnerPending);
        owner_pending.spec.workflow_slug = Some("develop".to_string());
        let mut terminal = projection(
            run_id(46, 6),
            "a terminal run",
            base + chrono::Duration::seconds(50),
        );
        terminal.status = sample_status(RunStatusKind::Succeeded);
        terminal.spec.workflow_slug = Some("develop".to_string());
        for run in [
            &parked,
            &soft_stopped,
            &quota,
            &asking,
            &owner_pending,
            &terminal,
        ] {
            write(&store, run).await;
        }

        let now = dt("2026-12-16T09:00:00Z");
        let ids = |runs: Vec<fabro_types::Run>| {
            let mut ids = runs
                .iter()
                .map(|run| run.id.to_string())
                .collect::<Vec<_>>();
            ids.sort();
            ids
        };
        let develop = store
            .resumable_parks(Some("develop"), 50, now)
            .await
            .expect("the park worklist reads");
        let mut want = [parked.spec.run_id, quota.spec.run_id]
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        want.sort_unstable();
        assert_eq!(
            ids(develop),
            want,
            "parked and quota parks list; the active block, the owner park and the terminal \
             run stay out"
        );

        let every = store
            .resumable_parks(None, 50, now)
            .await
            .expect("the unfiltered park worklist reads");
        assert_eq!(
            every.len(),
            3,
            "without a workflow filter every gear's park lists: {:?}",
            ids(every)
        );

        sqlx::query("UPDATE runs SET archived_at_ms = ? WHERE id = ?")
            .bind(now.timestamp_millis())
            .bind(quota.spec.run_id.to_string())
            .execute(&store.pool())
            .await
            .unwrap();
        let after_archive = store
            .resumable_parks(None, 50, now)
            .await
            .expect("the park worklist reads after archiving");
        assert_eq!(
            after_archive.len(),
            2,
            "an archived park is out of circulation (work#1321)"
        );
    }

    /// The finished-park admission is the PLAIN merge sweep's alone
    /// (denkhaus/work#2155): the merger's worklist (`closable` with
    /// `requires = merge = enabled`), the plain `closable` anti-join,
    /// the closing pass's `closable = enabled` read, and the
    /// verdict-filtered `merge = enabled` read never list a parked run
    /// — a park is never handed to the merge door. The one verdict
    /// filter that DOES list it is `merge = verified`: the closing
    /// pass's second worklist, whose work#2144 admission pre-check
    /// needs the live claim run on a satisfying worklist before it
    /// closes the item.
    #[tokio::test]
    async fn finished_parks_stay_off_every_worklist_but_the_merge_verdict_filters() {
        use fabro_types::{BlockedReason, OrchestrationField, OrchestrationVerdict, RunStatus};

        use crate::platform_records::{PlatformRecord, RunOrchestrationRecord};

        let (_directory, store) = store().await;
        let base = dt("2026-12-10T22:20:00Z");
        let mut parked = projection(run_id(31, 1), "the verified park", base);
        parked.status = RunStatus::Blocked {
            blocked_reason: BlockedReason::Parked,
        };
        parked.spec.workflow_slug = Some("develop".to_string());
        write(&store, &parked).await;
        store
            .platform_records()
            .append(
                &parked.spec.run_id,
                &PlatformRecord::RunOrchestration(RunOrchestrationRecord {
                    field:   OrchestrationField::Merge,
                    verdict: OrchestrationVerdict::Verified,
                    by_run:  None,
                }),
                None,
            )
            .await
            .unwrap();

        let now = dt("2026-12-11T20:00:00Z");
        let merge_requires_closable = store
            .adjudication_queue(
                OrchestrationField::Merge,
                Some((OrchestrationField::Closable, OrchestrationVerdict::Enabled)),
                Some("develop"),
                50,
                now,
                &[],
            )
            .await
            .expect("the requirement-bearing merge read works");
        assert!(
            merge_requires_closable.is_empty(),
            "a requirement-bearing merge read keeps the terminal set"
        );
        let closable = store
            .adjudication_queue(
                OrchestrationField::Closable,
                None,
                Some("develop"),
                50,
                now,
                &[],
            )
            .await
            .expect("the plain closable anti-join reads");
        assert!(
            closable.is_empty(),
            "the plain closable anti-join keeps the terminal set"
        );
        let merger = store
            .adjudication_queue(
                OrchestrationField::Closable,
                Some((OrchestrationField::Merge, OrchestrationVerdict::Enabled)),
                Some("develop"),
                50,
                now,
                &[],
            )
            .await
            .expect("the merger's worklist reads");
        assert!(
            merger.is_empty(),
            "the merger's worklist never lists a park — a park is never handed to the merge door"
        );
        let closing = store
            .verdict_queue(
                OrchestrationField::Closable,
                OrchestrationVerdict::Enabled,
                Some("develop"),
                50,
                now,
            )
            .await
            .expect("the closing pass's first worklist reads");
        assert!(
            closing.is_empty(),
            "the closable = enabled read keeps the terminal set"
        );
        let merge_enabled = store
            .verdict_queue(
                OrchestrationField::Merge,
                OrchestrationVerdict::Enabled,
                Some("develop"),
                50,
                now,
            )
            .await
            .expect("the merge = enabled read works");
        assert!(
            merge_enabled.is_empty(),
            "the park's verified verdict matches no other filter"
        );
        let verified = store
            .verdict_queue(
                OrchestrationField::Merge,
                OrchestrationVerdict::Verified,
                Some("develop"),
                50,
                now,
            )
            .await
            .expect("the closing pass's second worklist reads");
        assert_eq!(
            verified.iter().map(|run| run.id).collect::<Vec<_>>(),
            vec![parked.spec.run_id],
            "a verified park lists on merge = verified — the closing pass reaches its close"
        );
    }

    /// The other-field requirement (work#1126): the merger's worklist is
    /// the `closable` anti-join INTERSECTED with `merge = enabled` — a
    /// merge:pending or merge:refused run must never reach the merge
    /// door, and a closable-settled run stays drained even when its
    /// merge verdict is enabled.
    #[tokio::test]
    async fn adjudication_queue_requirement_restricts_to_the_other_fields_verdict() {
        use fabro_types::{OrchestrationField, OrchestrationVerdict};

        use crate::platform_records::{PlatformRecord, RunOrchestrationRecord};

        let (_directory, store) = store().await;
        let base = dt("2026-11-04T12:00:00Z");
        // Four terminal develop runs: merge enabled, merge pending (no
        // record), merge refused, merge parked. Only the FIRST may ever
        // reach the merger worklist.
        let mut enabled_run = projection(run_id(10, 1), "merge enabled", base);
        let mut pending_run = projection(run_id(11, 2), "merge pending", base);
        let mut refused_run = projection(run_id(12, 3), "merge refused", base);
        let mut parked_run = projection(run_id(13, 4), "merge parked", base);
        // The merge-enabled fixture run carries its pull request (the
        // run's own evidence — the queue lists merge-enabled runs
        // regardless of stored PR copies now, work#2167).
        enabled_run.pull_request = Some(PullRequestLink {
            owner:            "denkhaus".to_string(),
            repo:             "fabro".to_string(),
            number:           10,
            state:            Some(PullRequestState::Open),
            merge_commit_sha: None,
        });
        for run in [
            &mut enabled_run,
            &mut pending_run,
            &mut refused_run,
            &mut parked_run,
        ] {
            run.status = sample_status(RunStatusKind::Succeeded);
            run.spec.workflow_slug = Some("develop".to_string());
            write(&store, run).await;
        }
        for (run, verdict) in [
            (&enabled_run, OrchestrationVerdict::Enabled),
            (&refused_run, OrchestrationVerdict::Refused),
            (&parked_run, OrchestrationVerdict::Parked),
        ] {
            store
                .platform_records()
                .append(
                    &run.spec.run_id,
                    &PlatformRecord::RunOrchestration(RunOrchestrationRecord {
                        field: OrchestrationField::Merge,
                        verdict,
                        by_run: None,
                    }),
                    None,
                )
                .await
                .unwrap();
        }
        // The enabled run already carries a settled closable verdict:
        // the merger processed it — the anti-join half keeps it drained.
        store
            .platform_records()
            .append(
                &enabled_run.spec.run_id,
                &PlatformRecord::RunOrchestration(RunOrchestrationRecord {
                    field:   OrchestrationField::Closable,
                    verdict: OrchestrationVerdict::Enabled,
                    by_run:  None,
                }),
                None,
            )
            .await
            .unwrap();

        let now = dt("2026-11-04T13:00:00Z");
        let requirement = Some((OrchestrationField::Merge, OrchestrationVerdict::Enabled));
        let merger_queue = store
            .adjudication_queue(
                OrchestrationField::Closable,
                requirement,
                Some("develop"),
                50,
                now,
                &[],
            )
            .await
            .expect("the merger worklist reads");
        assert!(
            merger_queue.is_empty(),
            "the merger worklist holds ONLY merge:enabled runs without a settled \
             closable verdict — the enabled run is closable-settled (drained), and \
             pending/refused/parked runs never reach the merge door; got {:?}",
            merger_queue.iter().map(|run| run.id).collect::<Vec<_>>()
        );

        // Drop every verdict on the enabled run, then re-write ONLY the
        // merge verdict: merge:enabled with an unsettled closable field
        // re-enters (a crash between merge and mark re-drives the run).
        // The materialized read model (work#1621) rides the journal, so
        // the simulation clears BOTH tables — a production writer never
        // deletes records, this seed only reconstructs the unset state.
        sqlx::query("DELETE FROM platform_records WHERE kind = ? AND run_id = ?")
            .bind(PlatformRecordKind::RunOrchestration.to_string())
            .bind(enabled_run.spec.run_id.to_string())
            .execute(&store.pool())
            .await
            .unwrap();
        sqlx::query("DELETE FROM run_orchestration_verdicts WHERE run_id = ?")
            .bind(enabled_run.spec.run_id.to_string())
            .execute(&store.pool())
            .await
            .unwrap();
        store
            .platform_records()
            .append(
                &enabled_run.spec.run_id,
                &PlatformRecord::RunOrchestration(RunOrchestrationRecord {
                    field:   OrchestrationField::Merge,
                    verdict: OrchestrationVerdict::Enabled,
                    by_run:  None,
                }),
                None,
            )
            .await
            .unwrap();
        let re_driven = store
            .adjudication_queue(
                OrchestrationField::Closable,
                requirement,
                Some("develop"),
                50,
                now,
                &[],
            )
            .await
            .expect("the re-read works");
        assert_eq!(
            re_driven.iter().map(|run| run.id).collect::<Vec<_>>(),
            vec![enabled_run.spec.run_id],
            "merge:enabled with an unsettled closable verdict re-enters the worklist"
        );
    }

    /// Seed a petri_projection row whose projection carries the pull
    /// request link — the way the projector's fold holds a PR the runs
    /// row's summary copy may predate (the post-exit PR race).
    /// denkhaus/work#2167 (the 2026-12-11 lane starvation, the work#2054
    /// run behind PR #936) — REVERSED (work#2167, the work#1414
    /// starvation, 2026-12-12): the PR-presence queue-build exclusion is
    /// GONE, and the strongest inclusion holds — a merge-enabled run
    /// whose PR is absent from BOTH stored sources (no fold row, no
    /// summary copy — exactly the work#1414 shape where both copies lack
    /// the number) STILL LISTS on the merger's worklist. The merge door
    /// is the sole authority: it reads the settled fold at merge time and
    /// answers `merge_no_pull_request` for a genuinely PR-less packet,
    /// which the merger parks deterministically.
    #[tokio::test]
    async fn closable_queue_keeps_an_enabled_run_whose_pr_copies_are_both_absent() {
        use fabro_types::{OrchestrationField, OrchestrationVerdict};

        use crate::platform_records::{PlatformRecord, RunOrchestrationRecord};

        let (_directory, store) = store().await;
        let base = dt("2026-12-11T00:37:00Z");
        // The starvation shape: terminal, merge = enabled, the PR
        // absent from the runs row AND from the fold — no stored copy
        // anywhere, the run the work#1485 invariant and the fold-first
        // repair both still excluded.
        let mut starved = projection(run_id(21, 1), "the starved run", base);
        starved.status = sample_status(RunStatusKind::Succeeded);
        starved.spec.workflow_slug = Some("develop".to_string());
        write(&store, &starved).await;
        store
            .platform_records()
            .append(
                &starved.spec.run_id,
                &PlatformRecord::RunOrchestration(RunOrchestrationRecord {
                    field:   OrchestrationField::Merge,
                    verdict: OrchestrationVerdict::Enabled,
                    by_run:  None,
                }),
                None,
            )
            .await
            .unwrap();

        let worklist = store
            .adjudication_queue(
                OrchestrationField::Closable,
                Some((OrchestrationField::Merge, OrchestrationVerdict::Enabled)),
                Some("develop"),
                10,
                dt("2026-12-11T06:23:00Z"),
                &[],
            )
            .await
            .expect("the merger worklist reads");

        assert_eq!(
            worklist.iter().map(|run| run.id).collect::<Vec<_>>(),
            vec![starved.spec.run_id],
            "the merge-enabled run lists even with BOTH stored PR copies absent — \
             the queue trusts the merge door, never stored PR copies (work#2167)"
        );
    }

    /// The work#1485 invariant REVERSED (work#2167, the work#1414
    /// starvation of 2026-12-12 — the second live starvation of the same
    /// predicate): the closable queues list merge-enabled runs
    /// REGARDLESS of any stored PR copy. A PR-less merge-enabled run
    /// (the run 01M7T9Q75D62… defect: a cancelled run whose merge
    /// verdict was written without a PR) now LISTS on the merger's
    /// worklist, the plain closable queue and the closing-pass worklist —
    /// the merge door is the sole authority for PR-less packets (it
    /// answers `merge_no_pull_request` off the settled fold), and the
    /// merger parks such a packet deterministically instead of the queue
    /// hiding it. The queue-build filtering pre-dated the fold-first
    /// repair and still starved: the work#1414 run carried an open PR
    /// and BOTH stored copies lacked the number. The merge field's own
    /// queue is untouched.
    #[tokio::test]
    async fn closable_queue_keeps_prless_merge_enabled_runs_for_the_merge_door() {
        use fabro_types::{OrchestrationField, OrchestrationVerdict};

        use crate::platform_records::{PlatformRecord, RunOrchestrationRecord};

        let (_directory, store) = store().await;
        let base = dt("2026-11-05T12:00:00Z");
        // The defect shape: a FAILED (cancelled) terminal run with
        // merge = enabled and NO pull request — two of them, one with an
        // unsettled closable field (the anti-join side) and one settled
        // closable = enabled (the closing-pass side).
        let mut prless_pending = projection(run_id(8, 1), "cancelled run without a PR", base);
        prless_pending.status = sample_status(RunStatusKind::Failed);
        let mut prless_settled = projection(run_id(11, 4), "cancelled settled run", base);
        prless_settled.status = sample_status(RunStatusKind::Failed);
        // The healthy shape: a terminal run with merge = enabled and an
        // open pull request.
        let mut with_pr = projection(run_id(9, 2), "merged run with a PR", base);
        with_pr.status = sample_status(RunStatusKind::Succeeded);
        with_pr.pull_request = Some(PullRequestLink {
            owner:            "denkhaus".to_string(),
            repo:             "fabro".to_string(),
            number:           4242,
            state:            Some(PullRequestState::Open),
            merge_commit_sha: None,
        });
        // The control: a PR-less run whose merge verdict is PARKED (an
        // open escalation) must keep queueing — the invariant excludes
        // only merge = enabled.
        let mut parked = projection(run_id(10, 3), "parked merge verdict run", base);
        parked.status = sample_status(RunStatusKind::Failed);
        write(&store, &prless_pending).await;
        write(&store, &prless_settled).await;
        write(&store, &with_pr).await;
        write(&store, &parked).await;

        let mark = |field, verdict| {
            PlatformRecord::RunOrchestration(RunOrchestrationRecord {
                field,
                verdict,
                by_run: None,
            })
        };
        for run in [&prless_pending, &prless_settled, &with_pr] {
            store
                .platform_records()
                .append(
                    &run.spec.run_id,
                    &mark(OrchestrationField::Merge, OrchestrationVerdict::Enabled),
                    None,
                )
                .await
                .unwrap();
        }
        store
            .platform_records()
            .append(
                &parked.spec.run_id,
                &mark(OrchestrationField::Merge, OrchestrationVerdict::Parked),
                None,
            )
            .await
            .unwrap();
        // A closable = enabled verdict on the settled PR-less run drives
        // the settled-verdict queue side of the invariant.
        store
            .platform_records()
            .append(
                &prless_settled.spec.run_id,
                &mark(OrchestrationField::Closable, OrchestrationVerdict::Enabled),
                None,
            )
            .await
            .unwrap();

        let now = dt("2026-11-05T13:00:00Z");
        // The merger's worklist (requires merge=enabled): the PR-less
        // run LISTS — the resolve pass is handed the packet, and the
        // merge door (or the merger's own mechanical park arm) is the
        // authority that refuses it.
        let merger_queue = store
            .adjudication_queue(
                OrchestrationField::Closable,
                Some((OrchestrationField::Merge, OrchestrationVerdict::Enabled)),
                None,
                50,
                now,
                &[],
            )
            .await
            .expect("the merger worklist reads");
        let mut merger_ids = merger_queue.iter().map(|run| run.id).collect::<Vec<_>>();
        merger_ids.sort();
        let mut merger_want = vec![with_pr.spec.run_id, prless_pending.spec.run_id];
        merger_want.sort();
        assert_eq!(
            merger_ids, merger_want,
            "the merger's worklist lists merge-enabled runs regardless of stored PR \
             copies — the door refuses the PR-less packet, never the queue"
        );

        // The plain closable anti-join (no requirement) keeps the
        // PR-less merge-enabled run too, beside the PR-carrying one and
        // the parked run.
        let closable_queue = store
            .adjudication_queue(OrchestrationField::Closable, None, None, 50, now, &[])
            .await
            .expect("the closable queue reads");
        let mut closable_ids = closable_queue.iter().map(|run| run.id).collect::<Vec<_>>();
        closable_ids.sort();
        let mut want = vec![
            with_pr.spec.run_id,
            parked.spec.run_id,
            prless_pending.spec.run_id,
        ];
        want.sort();
        assert_eq!(
            closable_ids, want,
            "the PR-less merge-enabled run keeps queueing on the plain closable \
             queue — the invariant is the merge door's, not the queue's"
        );

        // The settled-verdict queue (the closing pass) lists the PR-less
        // merge-enabled run as well — its closable verdict is settled
        // enabled, and the closing pass's own admission pre-check
        // (work#2144) governs what it closes.
        let closing = store
            .verdict_queue(
                OrchestrationField::Closable,
                OrchestrationVerdict::Enabled,
                None,
                50,
                now,
            )
            .await
            .expect("the closing-pass queue reads");
        assert_eq!(
            closing.iter().map(|run| run.id).collect::<Vec<_>>(),
            vec![prless_settled.spec.run_id],
            "the PR-less merge-enabled run lists on the closing-pass worklist — the \
             closing pass's own pre-check governs the close, not a queue-side PR filter"
        );

        // The merge field's own queue is untouched by the invariant: the
        // merge-enabled runs are settled on merge (they left that queue
        // already), the parked one stays.
        let merge_queue = store
            .adjudication_queue(OrchestrationField::Merge, None, None, 50, now, &[])
            .await
            .expect("the merge queue reads");
        assert_eq!(
            merge_queue.iter().map(|run| run.id).collect::<Vec<_>>(),
            vec![parked.spec.run_id],
            "the merge queue keeps its own semantics — the PR filter is the closable \
             queue's alone"
        );
    }

    #[tokio::test]
    async fn every_status_kind_writes_within_schema_check() {
        let (_directory, store) = store().await;
        let created_at = dt("2026-07-11T12:00:00Z");
        for (index, kind) in RunStatusKind::VARIANTS.iter().enumerate() {
            let id = run_id(
                created_at.timestamp_millis().cast_unsigned(),
                u128::try_from(index).unwrap() + 1,
            );
            let mut projected = projection(id, "status", created_at);
            projected.status = sample_status(*kind);
            write(&store, &projected).await;
        }
    }

    #[tokio::test]
    async fn a_rewrite_replaces_the_row_and_get_applies_children_count() {
        let (_directory, store) = store().await;
        let created_at = dt("2026-07-11T12:00:00Z");
        let parent_id = run_id(created_at.timestamp_millis().cast_unsigned(), 1);
        let child_id = run_id(created_at.timestamp_millis().cast_unsigned() + 1, 2);

        write(&store, &projection(parent_id, "parent", created_at)).await;
        let mut child = projection(child_id, "first title", created_at);
        child.parent_id = Some(parent_id);
        write(&store, &child).await;
        child.title = "new title".to_string();
        child.last_event_at = created_at + chrono::Duration::seconds(2);
        write(&store, &child).await;

        let parent = store.get(&parent_id, created_at).await.unwrap().unwrap();
        let child = store.get(&child_id, created_at).await.unwrap().unwrap();
        assert_eq!(parent.children_count, 1);
        assert_eq!(child.title, "new title");
        assert!(store.contains(&child_id).await.unwrap());
        assert!(!store.contains(&run_id(1, 99)).await.unwrap());
    }

    #[tokio::test]
    async fn list_filters_sorts_and_paginates_in_sqlite() {
        let (_directory, store) = store().await;
        let created_at = dt("2026-07-11T12:00:00Z");
        let first_id = run_id(created_at.timestamp_millis().cast_unsigned(), 1);
        let second_id = run_id(created_at.timestamp_millis().cast_unsigned() + 1, 2);
        let archived_id = run_id(created_at.timestamp_millis().cast_unsigned() + 2, 3);

        let mut first = projection(first_id, "bravo", created_at);
        first.spec.automation = Some(AutomationRef {
            id:              "nightly".to_string(),
            name:            None,
            trigger_id:      None,
            workflow_source: None,
        });
        let mut second = projection(second_id, "alpha", created_at);
        second.spec.automation = Some(AutomationRef {
            id:              "nightly".to_string(),
            name:            None,
            trigger_id:      None,
            workflow_source: None,
        });
        let mut archived = projection(archived_id, "charlie", created_at);
        archived.archived_at = Some(created_at);
        for projected in [first, second, archived] {
            write(&store, &projected).await;
        }

        let page = store
            .list(
                &RunSummaryListQuery {
                    automation_id: Some("nightly".to_string()),
                    sort: RunSummarySort::Title,
                    direction: RunSummarySortDirection::Asc,
                    limit: 1,
                    ..RunSummaryListQuery::default()
                },
                created_at,
            )
            .await
            .unwrap();
        assert_eq!(page.total, 2);
        assert!(page.has_more);
        assert_eq!(page.data[0].title, "alpha");

        let archived = store
            .list(
                &RunSummaryListQuery {
                    visibility: RunSummaryVisibility::Selected {
                        statuses: Vec::new(),
                        archived: true,
                    },
                    ..RunSummaryListQuery::default()
                },
                created_at,
            )
            .await
            .unwrap();
        assert_eq!(archived.data.len(), 1);
        assert_eq!(archived.data[0].id, archived_id);
    }

    /// The archived subset read (work#1372): the feed's read-time archive
    /// rule keys on it — one read answers a page's distinct runs, an
    /// unknown id reads as not archived, and the empty ask reads empty.
    #[tokio::test]
    async fn archived_runs_among_names_the_archived_subset() {
        let (_directory, store) = store().await;
        let created_at = dt("2026-07-11T12:00:00Z");
        let live_id = run_id(created_at.timestamp_millis().cast_unsigned(), 1);
        let dead_id = run_id(created_at.timestamp_millis().cast_unsigned() + 1, 2);
        let mut live = projection(live_id, "live", created_at);
        live.archived_at = None;
        let mut dead = projection(dead_id, "dead", created_at);
        dead.archived_at = Some(created_at);
        for projected in [live, dead] {
            write(&store, &projected).await;
        }
        let unknown = run_id(created_at.timestamp_millis().cast_unsigned() + 2, 3);

        let archived = store
            .archived_runs_among(&[live_id, dead_id, unknown])
            .await
            .unwrap();
        assert_eq!(
            archived,
            HashSet::from([dead_id]),
            "the archived run alone is named; an unknown id reads as not archived"
        );
        assert!(
            store.archived_runs_among(&[]).await.unwrap().is_empty(),
            "the empty ask reads empty"
        );
    }

    /// Archiving hides a run whatever its status (ADR-0057, decision
    /// 6, superseding the work#1508 exception of ADR-0045): the default
    /// listing and the Needs human column hide an archived park; the
    /// archive overlay is the only way to see it.
    #[tokio::test]
    async fn the_default_listing_and_the_needs_human_column_hide_archived_parks() {
        async fn listed(
            store: &RunSummaryStore,
            visibility: RunSummaryVisibility,
            now: DateTime<Utc>,
        ) -> Vec<RunId> {
            store
                .list(
                    &RunSummaryListQuery {
                        visibility,
                        ..RunSummaryListQuery::default()
                    },
                    now,
                )
                .await
                .unwrap()
                .data
                .into_iter()
                .map(|run| run.id)
                .collect()
        }

        let (_directory, store) = store().await;
        let created_at = dt("2026-07-11T12:00:00Z");
        let base = created_at.timestamp_millis().cast_unsigned();
        let live_park_id = run_id(base, 1);
        let archived_park_id = run_id(base + 1, 2);
        let archived_plain_id = run_id(base + 2, 3);

        let mut live_park = projection(live_park_id, "live park", created_at);
        live_park.status = RunStatus::HumanNeeded;
        let mut archived_park = projection(archived_park_id, "archived park", created_at);
        archived_park.status = RunStatus::HumanNeeded;
        archived_park.archived_at = Some(created_at);
        let mut archived_plain = projection(archived_plain_id, "archived plain", created_at);
        archived_plain.archived_at = Some(created_at);
        for projected in [live_park, archived_park, archived_plain] {
            write(&store, &projected).await;
        }

        // The default listing hides the archived park beside the plain
        // archived run.
        let default_ids = listed(
            &store,
            RunSummaryVisibility::Default {
                include_archived: false,
            },
            created_at,
        )
        .await;
        assert_eq!(default_ids, vec![live_park_id]);

        // The archive overlay answers every archived row, parks included.
        let overlay_ids = listed(
            &store,
            RunSummaryVisibility::Default {
                include_archived: true,
            },
            created_at,
        )
        .await;
        assert_eq!(overlay_ids, vec![
            archived_plain_id,
            archived_park_id,
            live_park_id
        ]);

        // The Needs human column hides the archived park too.
        let column_ids = listed(
            &store,
            RunSummaryVisibility::Selected {
                statuses: vec![RunStatusKind::HumanNeeded],
                archived: false,
            },
            created_at,
        )
        .await;
        assert_eq!(column_ids, vec![live_park_id]);

        // A non-park status selection keeps the overlay guard.
        let succeeded_ids = listed(
            &store,
            RunSummaryVisibility::Selected {
                statuses: vec![RunStatusKind::Succeeded],
                archived: false,
            },
            created_at,
        )
        .await;
        assert!(succeeded_ids.is_empty());

        // The archive-only selection still answers every archived row,
        // parks included.
        let archived_ids = listed(
            &store,
            RunSummaryVisibility::Selected {
                statuses: Vec::new(),
                archived: true,
            },
            created_at,
        )
        .await;
        assert_eq!(archived_ids, vec![archived_plain_id, archived_park_id]);
    }

    #[tokio::test]
    async fn list_all_is_unbounded_complete_and_newest_first() {
        let (_directory, store) = store().await;
        let created_at = dt("2026-07-11T12:00:00Z");
        let parent_id = run_id(created_at.timestamp_millis().cast_unsigned(), 1);
        let child_id = run_id(created_at.timestamp_millis().cast_unsigned() + 1, 2);
        let archived_id = run_id(created_at.timestamp_millis().cast_unsigned() + 2, 3);
        let removing_id = run_id(created_at.timestamp_millis().cast_unsigned() + 3, 4);
        let tied_low_id = run_id(created_at.timestamp_millis().cast_unsigned() + 4, 5);
        let tied_high_id = run_id(created_at.timestamp_millis().cast_unsigned() + 4, 6);

        let mut projections = vec![projection(parent_id, "parent", created_at)];
        let mut child = projection(
            child_id,
            "child",
            created_at + chrono::Duration::milliseconds(1),
        );
        child.parent_id = Some(parent_id);
        projections.push(child);
        let mut archived = projection(
            archived_id,
            "archived",
            created_at + chrono::Duration::milliseconds(2),
        );
        archived.archived_at = Some(created_at + chrono::Duration::milliseconds(2));
        projections.push(archived);
        let mut removing = projection(
            removing_id,
            "removing",
            created_at + chrono::Duration::milliseconds(3),
        );
        removing.status = RunStatus::Removing;
        projections.push(removing);
        projections.push(projection(
            tied_low_id,
            "tied-low",
            created_at + chrono::Duration::milliseconds(4),
        ));
        projections.push(projection(
            tied_high_id,
            "tied-high",
            created_at + chrono::Duration::milliseconds(4),
        ));
        for index in 0_u64..101 {
            let timestamp_ms = created_at.timestamp_millis().cast_unsigned() + 10 + index;
            projections.push(projection(
                run_id(timestamp_ms, u128::from(index) + 10),
                "bulk",
                DateTime::from_timestamp_millis(timestamp_ms.cast_signed()).unwrap(),
            ));
        }

        let mut expected_ids = Vec::new();
        for projected in projections {
            expected_ids.push(projected.spec.run_id);
            write(&store, &projected).await;
        }
        expected_ids.sort_by(|left, right| {
            right
                .created_at()
                .cmp(&left.created_at())
                .then_with(|| right.cmp(left))
        });

        let listed = store.list_all(created_at).await.unwrap();
        assert_eq!(listed.len(), 107);
        assert_eq!(
            listed.iter().map(|run| run.id).collect::<Vec<_>>(),
            expected_ids
        );
        assert!(listed.iter().any(|run| run.id == archived_id));
        assert!(listed.iter().any(|run| run.id == removing_id));
        assert_eq!(
            listed
                .iter()
                .find(|run| run.id == parent_id)
                .unwrap()
                .children_count,
            1
        );
        let tied = listed
            .iter()
            .filter(|run| run.id == tied_low_id || run.id == tied_high_id)
            .map(|run| run.id)
            .collect::<Vec<_>>();
        assert_eq!(tied, vec![tied_high_id, tied_low_id]);
    }

    #[tokio::test]
    async fn list_by_statuses_is_exact_and_empty_is_empty() {
        let (_directory, store) = store().await;
        let created_at = dt("2026-07-11T12:00:00Z");
        for (index, kind) in RunStatusKind::VARIANTS.iter().enumerate() {
            let id = run_id(
                created_at.timestamp_millis().cast_unsigned() + u64::try_from(index).unwrap(),
                u128::try_from(index).unwrap() + 1,
            );
            let mut projected = projection(id, &kind.to_string(), id.created_at());
            projected.status = sample_status(*kind);
            write(&store, &projected).await;
        }

        let startup_statuses = [
            RunStatusKind::Starting,
            RunStatusKind::Running,
            RunStatusKind::Blocked,
            RunStatusKind::Paused,
            RunStatusKind::Removing,
        ];
        let listed = store
            .list_by_statuses(&startup_statuses, created_at)
            .await
            .unwrap();
        assert_eq!(
            listed
                .iter()
                .map(|run| run.lifecycle.status.kind())
                .collect::<std::collections::HashSet<_>>(),
            startup_statuses.into_iter().collect()
        );
        assert_eq!(listed.len(), startup_statuses.len());
        assert!(
            store
                .list_by_statuses(&[], created_at)
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// The live-anchor SQL answers exactly what
    /// `RunLifecycle::is_anchorable` decides (work#1521): one run per
    /// status kind, half of them archived — the store query and the
    /// lifecycle predicate share one meaning, and the newest anchorable
    /// run wins.
    #[tokio::test]
    async fn newest_anchorable_run_matches_the_lifecycle_predicate() {
        let (_directory, store) = store().await;
        let created_at = dt("2026-11-28T12:00:00Z");
        let mut expected_newest = None;
        for (index, kind) in RunStatusKind::VARIANTS.iter().enumerate() {
            let id = run_id(
                created_at.timestamp_millis().cast_unsigned() + u64::try_from(index).unwrap(),
                u128::try_from(index).unwrap() + 1,
            );
            let mut projected = projection(id, &kind.to_string(), id.created_at());
            projected.status = sample_status(*kind);
            let archived = index % 2 == 0;
            if archived {
                projected.archived_at = Some(id.created_at());
            }
            let lifecycle = {
                let mut lifecycle = fabro_types::RunLifecycle::new(projected.status);
                lifecycle.archived = archived;
                lifecycle
            };
            if lifecycle.is_anchorable() {
                expected_newest = Some(id);
            }
            write(&store, &projected).await;
        }

        let answer = store.newest_anchorable_run(created_at).await.unwrap();
        assert_eq!(answer.as_ref().map(|run| run.id), expected_newest);
        assert!(answer.is_some_and(|run| run.lifecycle.is_anchorable()));
    }

    #[tokio::test]
    async fn pull_request_creation_candidates_are_the_runs_with_an_unresolved_request() {
        let (_directory, store) = store().await;
        let created_at = dt("2026-08-27T12:00:00Z");
        let pending_id = run_id(created_at.timestamp_millis().cast_unsigned(), 1);
        let created_id = run_id(created_at.timestamp_millis().cast_unsigned() + 1, 2);
        let failed_id = run_id(created_at.timestamp_millis().cast_unsigned() + 2, 3);
        let renewed_id = run_id(created_at.timestamp_millis().cast_unsigned() + 3, 4);
        let records = store.platform_records();
        let requested = |creation_id: PullRequestCreationId| {
            PlatformRecord::PullRequestRequested(PullRequestRequestedRecord {
                creation_id,
                model: "test-model".to_string(),
                force: false,
            })
        };
        let first = PullRequestCreationId::new();
        let second = PullRequestCreationId::new();

        // A request with nothing after it is pending.
        records
            .append(&pending_id, &requested(first), None)
            .await
            .unwrap();
        // A created pull request resolves the request before it.
        records
            .append(&created_id, &requested(first), None)
            .await
            .unwrap();
        records
            .append(
                &created_id,
                &PlatformRecord::PullRequestCreated(PullRequestCreatedRecord {
                    number:    7,
                    owner:     "acme".to_string(),
                    repo:      "widgets".to_string(),
                    html_url:  "https://github.com/acme/widgets/pull/7".to_string(),
                    head_sha:  None,
                    draft:     false,
                    operation: None,
                }),
                None,
            )
            .await
            .unwrap();
        // A failure resolves only the request it names.
        records
            .append(&failed_id, &requested(first), None)
            .await
            .unwrap();
        records
            .append(
                &failed_id,
                &PlatformRecord::PullRequestFailed(PullRequestFailedRecord {
                    creation_id: Some(second),
                    error:       "boom".to_string(),
                }),
                None,
            )
            .await
            .unwrap();
        // A newer request supersedes the old one and is itself pending.
        records
            .append(&renewed_id, &requested(first), None)
            .await
            .unwrap();
        records
            .append(&renewed_id, &requested(second), None)
            .await
            .unwrap();

        let mut candidates = store
            .list_pull_request_creation_candidate_run_ids()
            .await
            .unwrap();
        candidates.sort();
        let mut expected = vec![pending_id, failed_id, renewed_id];
        expected.sort();
        assert_eq!(candidates, expected);
    }

    #[tokio::test]
    async fn run_publish_candidates_are_unpublished_successful_repository_runs() {
        let (_directory, store) = store().await;
        let created_at = dt("2026-08-27T12:00:00Z");
        let cutoff = created_at.timestamp_millis();
        let owed_id = run_id(created_at.timestamp_millis().cast_unsigned(), 1);
        let settled_id = run_id(created_at.timestamp_millis().cast_unsigned() + 1, 2);
        let failed_run_id = run_id(created_at.timestamp_millis().cast_unsigned() + 2, 3);
        let no_repo_id = run_id(created_at.timestamp_millis().cast_unsigned() + 3, 4);
        let too_old_id = run_id(
            (created_at - chrono::Duration::hours(3))
                .timestamp_millis()
                .cast_unsigned(),
            5,
        );
        let records = store.platform_records();

        let succeeded_with_repo = |id: RunId, at: DateTime<Utc>| {
            let mut projected = projection(id, "green", at);
            projected.spec.git = Some(fabro_types::GitContext {
                origin_url: "https://github.com/acme/widgets.git".to_string(),
                branch:     "main".to_string(),
                sha:        None,
                dirty:      fabro_types::DirtyStatus::Clean,
            });
            projected.status = RunStatus::Succeeded {
                reason: SuccessReason::Completed,
            };
            projected.last_event_at = at;
            projected.conclusion = Some(Conclusion {
                timestamp:            at,
                status:               StageOutcome::Succeeded,
                timing:               RunTiming::wall_only(60_000),
                failure:              None,
                final_git_commit_sha: Some("abc123".to_string()),
                stages:               Vec::new(),
                usage:                None,
                total_retries:        0,
                diff:                 RunDiff {
                    patch:   None,
                    summary: Some(DiffSummary {
                        files_changed: 1,
                        additions:     2,
                        deletions:     0,
                    }),
                },
            });
            projected
        };

        // Owed: a green repository run without an outcome record.
        write(&store, &succeeded_with_repo(owed_id, created_at)).await;
        // Settled: the same shape, but an outcome record exists.
        write(&store, &succeeded_with_repo(settled_id, created_at)).await;
        records
            .append(
                &settled_id,
                &PlatformRecord::RunBranchPublished(RunBranchPublishedRecord {
                    run_branch: "fabro/run/x".to_string(),
                    head_sha:   "abc123".to_string(),
                    outcome:    RunBranchPublishOutcome::Skipped {
                        reason: "run_branch_push_disabled".to_string(),
                    },
                }),
                None,
            )
            .await
            .unwrap();
        // A failed run owes nothing even with a repository.
        let mut failed_run = succeeded_with_repo(failed_run_id, created_at);
        failed_run.status = RunStatus::Failed {
            reason: FailureReason::WorkflowError,
        };
        failed_run.conclusion = None;
        write(&store, &failed_run).await;
        // A green run without a repository cannot publish.
        let mut no_repo = projection(no_repo_id, "local", created_at);
        no_repo.status = RunStatus::Succeeded {
            reason: SuccessReason::Completed,
        };
        write(&store, &no_repo).await;
        // A green repository run finished before the cutoff is left alone.
        write(
            &store,
            &succeeded_with_repo(too_old_id, created_at - chrono::Duration::hours(3)),
        )
        .await;

        let candidates = store.list_run_publish_candidates(cutoff, 16).await.unwrap();
        // The owed run's completion instant rides beside its id: the
        // liveness signal's settle age (denkhaus/work#2313).
        assert_eq!(candidates, vec![(owed_id, cutoff)]);
    }

    /// The stranded set (denkhaus/work#1952): succeeded runs whose latest
    /// publish outcome failed, plus the sweep's own parked runs — and
    /// nothing else. A healed publish, a foreign park, an archived run
    /// and a failed run stay out.
    #[tokio::test]
    async fn stranded_publishes_are_failed_outcomes_and_the_sweeps_parked_runs() {
        let (_directory, store) = store().await;
        let created_at = dt("2026-12-05T12:00:00Z");
        let ms = created_at.timestamp_millis().cast_unsigned();
        let stranded_id = run_id(ms, 1);
        let healed_id = run_id(ms + 1, 2);
        let parked_id = run_id(ms + 2, 3);
        let foreign_park_id = run_id(ms + 3, 4);
        let archived_id = run_id(ms + 4, 5);
        let records = store.platform_records();

        let green = |id: RunId, at: DateTime<Utc>| {
            let mut projected = projection(id, "green", at);
            projected.spec.git = Some(fabro_types::GitContext {
                origin_url: "https://github.com/acme/widgets.git".to_string(),
                branch:     "main".to_string(),
                sha:        None,
                dirty:      fabro_types::DirtyStatus::Clean,
            });
            projected.status = RunStatus::Succeeded {
                reason: SuccessReason::Completed,
            };
            projected.last_event_at = at;
            projected.conclusion = Some(Conclusion {
                timestamp:            at,
                status:               StageOutcome::Succeeded,
                timing:               RunTiming::wall_only(60_000),
                failure:              None,
                final_git_commit_sha: Some("abc123".to_string()),
                stages:               Vec::new(),
                usage:                None,
                total_retries:        0,
                diff:                 RunDiff {
                    patch:   None,
                    summary: None,
                },
            });
            projected
        };
        let publish_flip = |source: &'static str| {
            let mut record = RunLifecycleRecord::new(RunLifecycleKind::Blocked);
            record.status = Some(RunStatus::Blocked {
                blocked_reason: BlockedReason::Parked,
            });
            record.reason = Some("git push failed (exit 1): the forge is unhappy".to_string());
            record.source = Some(source.to_string());
            PlatformRecord::RunLifecycle(record)
        };

        // Stranded: a succeeded run whose latest publish outcome failed.
        write(&store, &green(stranded_id, created_at)).await;
        records
            .append(
                &stranded_id,
                &PlatformRecord::RunBranchPublished(RunBranchPublishedRecord {
                    run_branch: "fabro/run/a".to_string(),
                    head_sha:   "abc123".to_string(),
                    outcome:    RunBranchPublishOutcome::Failed {
                        error: "git push failed (exit 1): the forge is unhappy".to_string(),
                    },
                }),
                None,
            )
            .await
            .unwrap();

        // Healed: the same shape, but a later successful publish settled
        // the debt — the latest outcome is no longer a failure.
        write(&store, &green(healed_id, created_at)).await;
        records
            .append(
                &healed_id,
                &PlatformRecord::RunBranchPublished(RunBranchPublishedRecord {
                    run_branch: "fabro/run/b".to_string(),
                    head_sha:   "abc123".to_string(),
                    outcome:    RunBranchPublishOutcome::Failed {
                        error: "git push failed (exit 1): the forge is unhappy".to_string(),
                    },
                }),
                None,
            )
            .await
            .unwrap();
        records
            .append(
                &healed_id,
                &PlatformRecord::RunBranchPublished(RunBranchPublishedRecord {
                    run_branch: "fabro/run/b".to_string(),
                    head_sha:   "abc123".to_string(),
                    outcome:    RunBranchPublishOutcome::Published,
                }),
                None,
            )
            .await
            .unwrap();

        // The sweep's parked run: blocked, latest lifecycle record is the
        // sweep's flip.
        let mut parked = green(parked_id, created_at);
        parked.status = RunStatus::Blocked {
            blocked_reason: BlockedReason::Parked,
        };
        write(&store, &parked).await;
        records
            .append(&parked_id, &publish_flip("publish_sweep"), None)
            .await
            .unwrap();

        // A foreign park is nobody's retry set: blocked, but the latest
        // lifecycle record carries another source.
        let mut foreign = green(foreign_park_id, created_at);
        foreign.status = RunStatus::Blocked {
            blocked_reason: BlockedReason::Parked,
        };
        write(&store, &foreign).await;
        records
            .append(&foreign_park_id, &publish_flip("owner_park"), None)
            .await
            .unwrap();

        // An archived strand stays archived.
        let mut archived = green(archived_id, created_at);
        archived.archived_at = Some(created_at);
        write(&store, &archived).await;
        records
            .append(
                &archived_id,
                &PlatformRecord::RunBranchPublished(RunBranchPublishedRecord {
                    run_branch: "fabro/run/e".to_string(),
                    head_sha:   "abc123".to_string(),
                    outcome:    RunBranchPublishOutcome::Failed {
                        error: "git push failed (exit 1): the forge is unhappy".to_string(),
                    },
                }),
                None,
            )
            .await
            .unwrap();

        let stranded = store
            .list_run_publish_stranded_run_ids(16, fabro_types::PUBLISH_SWEEP_SOURCE)
            .await
            .unwrap();
        assert_eq!(stranded, vec![parked_id, stranded_id]);
    }

    #[tokio::test]
    async fn projection_persists_usage_diff_and_derived_size() {
        let (_directory, store) = store().await;
        let created_at = dt("2026-07-11T12:00:00Z");
        let run_id = run_id(created_at.timestamp_millis().cast_unsigned(), 1);
        let mut projection = projection(run_id, "billed", created_at);
        projection.spec.automation = Some(AutomationRef {
            id:              "nightly".to_string(),
            name:            None,
            trigger_id:      None,
            workflow_source: None,
        });
        projection.status = RunStatus::Succeeded {
            reason: SuccessReason::Completed,
        };
        projection.last_event_at = created_at + chrono::Duration::minutes(1);
        projection.conclusion = Some(Conclusion {
            timestamp:            projection.last_event_at,
            status:               StageOutcome::Succeeded,
            timing:               RunTiming::wall_only(60_000),
            failure:              None,
            final_git_commit_sha: None,
            stages:               Vec::new(),
            usage:                Some(Usage {
                tokens: TokenCounts {
                    input:       100,
                    output:      20,
                    reasoning:   5,
                    cache_read:  10,
                    cache_write: 0,
                },
                cost:   Some(Cost {
                    usd_micros: 21_000_000,
                    source:     CostSource::Catalog,
                }),
            }),
            total_retries:        0,
            diff:                 RunDiff {
                patch:   None,
                summary: Some(DiffSummary {
                    files_changed: 2,
                    additions:     10,
                    deletions:     3,
                }),
            },
        });
        write(&store, &projection).await;

        let row = sqlx::query(
            "SELECT created_at_ms, last_event_at_ms, status, title, workflow_slug, \
             automation_id, total_usd_micros, diff_additions, diff_deletions \
             FROM runs WHERE id = ?",
        )
        .bind(run_id.to_string())
        .fetch_one(&store.pool)
        .await
        .unwrap();
        assert_eq!(
            sqlx::Row::get::<i64, _>(&row, "created_at_ms"),
            created_at.timestamp_millis()
        );
        assert_eq!(
            sqlx::Row::get::<i64, _>(&row, "last_event_at_ms"),
            (created_at + chrono::Duration::minutes(1)).timestamp_millis()
        );
        assert_eq!(sqlx::Row::get::<String, _>(&row, "status"), "succeeded");
        assert_eq!(sqlx::Row::get::<String, _>(&row, "title"), "billed");
        assert_eq!(
            sqlx::Row::get::<String, _>(&row, "workflow_slug"),
            "test-workflow"
        );
        assert_eq!(
            sqlx::Row::get::<String, _>(&row, "automation_id"),
            "nightly"
        );
        assert_eq!(
            sqlx::Row::get::<i64, _>(&row, "total_usd_micros"),
            21_000_000
        );
        assert_eq!(sqlx::Row::get::<i64, _>(&row, "diff_additions"), 10);
        assert_eq!(sqlx::Row::get::<i64, _>(&row, "diff_deletions"), 3);

        let run = store.get(&run_id, created_at).await.unwrap().unwrap();
        assert_eq!(run.size, RunSize::S);
    }

    #[tokio::test]
    async fn canonical_delete_waits_for_a_concurrent_writer() {
        let (_directory, store) = store().await;
        let created_at = dt("2026-08-27T12:00:00Z");
        let id = run_id(created_at.timestamp_millis().cast_unsigned(), 5);
        write(&store, &projection(id, "created", created_at)).await;

        let blocker = store.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let contender = store.clone();
        let delete = tokio::spawn(async move { contender.delete_canonical(&id).await });
        time::sleep(Duration::from_millis(25)).await;
        assert!(
            !delete.is_finished(),
            "delete should wait for the existing writer"
        );

        blocker.commit().await.unwrap();
        delete.await.unwrap().unwrap();
        assert!(!store.contains(&id).await.unwrap());
    }
}
