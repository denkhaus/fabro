//! The work store: project registry, claim ledger, transition events and
//! the projection outbox (ADR-0032).
//!
//! Forge-agnostic by construction: the store knows providers only as the
//! `tracker_provider` id string on a project plus a provider-stable
//! `item_key`. Which forge serves an item is the tracker port's business
//! (`crate::tracker`); this store owns assignment: a non-terminal claim is
//! unique per `(project, item)` and per run, so two runs can never both own
//! the same item, no matter which clone they read. The claim transaction
//! commits first; the tracker projection is a durable outbox job that
//! retries.

use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, Utc};
use fabro_types::RunId;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::sqlite::SqliteRow;
use sqlx::{Row as _, SqlitePool};

use crate::{Error, Result};

/// A project's tracker configuration. `project_id` is the run's logical
/// The claim-label prefix a project gets when its definition omits one. The
/// settings materializer, the API upsert, and the migration default all read
/// this one constant, so a project never lands with an empty prefix.
pub const DEFAULT_CLAIM_LABEL_PREFIX: &str = "fabro:run:";

/// project (not a repository name); the same tracker repository may serve
/// many projects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkProject {
    pub project_id:               String,
    pub display_name:             String,
    pub tracker_provider:         String,
    pub tracker_repo:             String,
    /// The code repository this project's runs work on (ADR-0032 phase 3:
    /// run-target project resolution). `None` keeps the project
    /// explicit-only — runs of such a project must name it.
    pub target_repo:              Option<String>,
    pub project_label:            String,
    pub lane_labels:              BTreeMap<String, String>,
    pub claim_label_prefix:       String,
    pub claim_comment_enabled:    bool,
    /// How many `awaiting_merge` claims (open run PRs) a lane tolerates
    /// before the next grant is refused (fabro-4580; 0 = fire only when
    /// drained).
    pub backpressure_open_pr_cap: i64,
}

/// The claim lifecycle. `AwaitingMerge` still holds the item: a pending
/// pull request is not available for a new run.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    strum::Display,
    strum::EnumString,
    strum::IntoStaticStr,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum ClaimState {
    Granted,
    Active,
    AwaitingMerge,
    Landed,
    Released,
}

impl ClaimState {
    /// Whether the state is terminal (the item is free again).
    #[must_use]
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Landed | Self::Released)
    }

    /// Whether the state still holds the work item.
    #[must_use]
    pub fn holds_item(self) -> bool {
        !self.is_terminal()
    }

    /// The state's canonical wire/database spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        self.into()
    }

    fn from_db(value: &str) -> Result<Self> {
        value
            .parse()
            .map_err(|_| Error::InvalidClaimState(value.to_string()))
    }
}

/// One claim record. `item_key` is the provider's stable work-item identity
/// (for GitHub: `owner/repo#number`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkClaim {
    pub claim_id:           String,
    pub project_id:         String,
    pub item_key:           String,
    pub run_id:             RunId,
    pub lane:               String,
    pub state:              ClaimState,
    pub granted_at:         DateTime<Utc>,
    pub updated_at:         DateTime<Utc>,
    pub released_at:        Option<DateTime<Utc>>,
    pub release_reason:     Option<String>,
    pub pr_url:             Option<String>,
    /// When the forge last proved the run-id label ON the item
    /// (denkhaus/work#1857). `None` until the outbox, a write-through
    /// door or the reconciler's healing sweep projected the claim.
    pub label_projected_at: Option<DateTime<Utc>>,
    /// When the forge last proved the label OFF the item and its object
    /// deleted. Exclusive with `label_projected_at`: writing one marker
    /// clears the other.
    pub label_cleared_at:   Option<DateTime<Utc>>,
}

/// One transition of a claim. `seq` starts at 1 per claim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkClaimEvent {
    pub claim_id:   String,
    pub seq:        i64,
    pub at:         DateTime<Utc>,
    pub from_state: Option<ClaimState>,
    pub to_state:   ClaimState,
    pub reason:     Option<String>,
    pub run_id:     RunId,
}

/// A grant request. The caller has already selected a candidate from the
/// tracker; the ledger is the arbiter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantRequest {
    pub project_id: String,
    pub item_key:   String,
    pub run_id:     RunId,
    pub lane:       String,
}

/// The result of a grant attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrantOutcome {
    /// The claim was created.
    Granted(WorkClaim),
    /// This run already holds this item (idempotent repeat of the same
    /// grant). The returned claim is the existing live claim.
    AlreadyHeld(WorkClaim),
    /// Another run holds the item, or this run already holds another item.
    /// The returned claim is the conflicting live claim.
    Conflict(WorkClaim),
}

/// A claim transfer request (denkhaus/work#1357): move the item's claim
/// from one run to another in ONE store operation — the release of the
/// source's claim and the grant to the successor commit together or not
/// at all, so no window exists in which a concurrent run can snatch the
/// item between the two writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferRequest {
    pub project_id: String,
    pub item_key:   String,
    /// The run whose live claim the transfer moves. When it no longer
    /// holds the item's claim, the transfer refuses.
    pub from_run:   RunId,
    /// The run that receives the claim.
    pub to_run:     RunId,
    /// The lane the successor's claim carries (the source's lane).
    pub lane:       String,
}

/// The result of a transfer attempt. A refusal is clean: nothing moved,
/// no claim was released, and the caller keeps its lane-fallback
/// degradation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferOutcome {
    /// The claim moved in one transaction. The returned claim is the
    /// successor's new live claim; the source's claim is released.
    Transferred(WorkClaim),
    /// Nothing moved. See [`TransferRefusal`] for why.
    Refused(TransferRefusal),
}

/// Why a transfer refused — the caller's degradation input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferRefusal {
    /// No live claim for the item exists: the source no longer holds it
    /// (released, landed, or never granted). Nothing was moved.
    SourceDoesNotHold,
    /// The item's live claim belongs to a run other than the source —
    /// a concurrent run snatched it. The returned claim is the live one.
    HeldByOther(WorkClaim),
    /// The successor already holds a live claim on another item (a run
    /// holds at most one). The returned claim is that live claim.
    SuccessorHoldsAnother(WorkClaim),
}

/// A pending tracker projection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkOutboxEntry {
    pub id:              String,
    pub idempotency_key: String,
    pub kind:            String,
    pub payload:         Value,
    pub attempts:        i64,
    pub next_attempt_at: DateTime<Utc>,
    pub created_at:      DateTime<Utc>,
    pub completed_at:    Option<DateTime<Utc>>,
    pub last_error:      Option<String>,
}

/// The forge fact an applied projection job proved
/// ([`WorkStore::complete`], denkhaus/work#1857): which claim marker the
/// job's completion writes onto the claim row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectionMarker {
    /// The run-id label is on the item.
    LabelProjected,
    /// The label is off the item and its object deleted.
    LabelCleared,
}

/// A work-item ↔ observation-record link (ADR-0038): the chain's link
/// edge. The pair `(run_id, seq)` is exactly the observation record's
/// append-only identity; the link lives only in fabro's database — the
/// platform owns both ends, the tracker keeps items, no GitHub mirror.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservationLink {
    pub project_id: String,
    pub item_key:   String,
    pub run_id:     RunId,
    pub seq:        u64,
    pub linked_at:  DateTime<Utc>,
}

/// One triage decision on one observation record (ADR-0044): what the
/// triager judged (`no_filing` today) and the durable reason, keyed to
/// the record's append-only (run, seq) identity. A work-item link
/// outranks it wherever both exist — a later filing overrides.
#[derive(Debug, Clone)]
pub struct ObservationDecision {
    pub run_id:     RunId,
    pub seq:        u64,
    pub decision:   String,
    pub reason:     String,
    pub decided_at: DateTime<Utc>,
    pub by_run:     Option<RunId>,
}

/// The outcome of linking an observation to a work item: filing dedupes
/// at the link — an already-linked pair is reported, never re-linked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkOutcome {
    Linked,
    AlreadyLinked,
}

/// What [`WorkStore::delete_project`] removed: the claim rows (terminal
/// history) and the observation links, each named by the record's
/// `(run, seq)` identity so the caller can re-derive its triage state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectDeletion {
    pub claims: usize,
    pub links:  Vec<(RunId, u64)>,
}

/// SQLite-backed project registry, claim ledger and projection outbox.
pub struct WorkStore {
    pool: SqlitePool,
}

impl std::fmt::Debug for WorkStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkStore").finish_non_exhaustive()
    }
}

impl WorkStore {
    #[must_use]
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// Begin a write transaction that holds the SQLite write lock from the
    /// start (`BEGIN IMMEDIATE`).
    ///
    /// A deferred transaction that reads before it writes fails its write
    /// upgrade with `SQLITE_BUSY` the moment another connection commits in
    /// between (the fabro-9166 production incident: run-store event batches
    /// commit on the same file while a work-store write is in flight), and
    /// `busy_timeout` does not apply to that failure. Taking the write lock
    /// at begin turns that race into a wait the timeout can cover — the
    /// same posture the run store already uses for its batches.
    async fn begin_write(&self) -> Result<sqlx::Transaction<'static, sqlx::Sqlite>> {
        Ok(self.pool.begin_with("BEGIN IMMEDIATE").await?)
    }

    /// Create or update a project's tracker configuration.
    pub async fn upsert_project(&self, project: &WorkProject) -> Result<()> {
        let lane_labels = serde_json::to_string(&project.lane_labels)?;
        let now = Utc::now().timestamp_millis();
        sqlx::query(
            r"
INSERT INTO work_projects (
    project_id, display_name, tracker_provider, tracker_repo, target_repo,
    project_label, lane_labels_json, claim_label_prefix,
    claim_comment_enabled, backpressure_open_pr_cap, created_at_ms,
    updated_at_ms
) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
ON CONFLICT(project_id) DO UPDATE SET
    display_name = excluded.display_name,
    tracker_provider = excluded.tracker_provider,
    tracker_repo = excluded.tracker_repo,
    target_repo = excluded.target_repo,
    project_label = excluded.project_label,
    lane_labels_json = excluded.lane_labels_json,
    claim_label_prefix = excluded.claim_label_prefix,
    claim_comment_enabled = excluded.claim_comment_enabled,
    backpressure_open_pr_cap = excluded.backpressure_open_pr_cap,
    updated_at_ms = excluded.updated_at_ms
",
        )
        .bind(&project.project_id)
        .bind(&project.display_name)
        .bind(&project.tracker_provider)
        .bind(&project.tracker_repo)
        .bind(&project.target_repo)
        .bind(&project.project_label)
        .bind(lane_labels)
        .bind(&project.claim_label_prefix)
        .bind(i64::from(project.claim_comment_enabled))
        .bind(project.backpressure_open_pr_cap)
        .bind(now)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Delete a work project and everything scoped to it
    /// (denkhaus/work#1832): the project record, the materialized read
    /// view (`work_item_views`, `work_item_universe`), the operator
    /// locks, the observation links, and the claim ledger's rows for the
    /// project — terminal history included — with their events and
    /// pending outbox entries. `None` when no such project exists.
    ///
    /// Fail-closed on live claims: while any claim of the project still
    /// holds an item (`granted`, `active`, `awaiting_merge`) the door
    /// refuses with the live count and NOTHING moves. The check runs
    /// INSIDE the `BEGIN IMMEDIATE` transaction, so a grant racing the
    /// deletion serializes on the write lock — the deletion can never
    /// commit over a claim it did not see.
    ///
    /// Why the terminal rows go too: a claim row has no meaning without
    /// its project (the key is `(project, item)`), and a project-less
    /// ledger would keep answering reads that scope by run — a run's
    /// closure radius, its released-item skip set — with items no door
    /// can resolve any more. The runs' own `work.claimed`/`work.released`
    /// platform records stay: they are the run history's audit, not the
    /// ledger. Observation triage decisions are keyed on the observation
    /// alone (no project scope) and stay as well.
    ///
    /// The returned links name the observations whose materialized triage
    /// state depended on a deleted link — the caller re-derives them.
    pub async fn delete_project(&self, project_id: &str) -> Result<Option<ProjectDeletion>> {
        let mut tx = self.begin_write().await?;
        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM work_projects WHERE project_id = ?)")
                .bind(project_id)
                .fetch_one(&mut *tx)
                .await?;
        if !exists {
            tx.rollback().await.ok();
            return Ok(None);
        }
        let live: i64 = sqlx::query_scalar(
            r"
SELECT COUNT(*)
FROM work_claims
WHERE project_id = ? AND state IN ('granted', 'active', 'awaiting_merge')
",
        )
        .bind(project_id)
        .fetch_one(&mut *tx)
        .await?;
        if live > 0 {
            tx.rollback().await.ok();
            return Err(Error::WorkProjectHasLiveClaims {
                project_id: project_id.to_string(),
                count:      usize::try_from(live).unwrap_or(usize::MAX),
            });
        }
        let link_rows = sqlx::query(
            r"
SELECT run_id, seq
FROM work_observation_links
WHERE project_id = ?
ORDER BY run_id, seq
",
        )
        .bind(project_id)
        .fetch_all(&mut *tx)
        .await?;
        let links = link_rows
            .iter()
            .map(|row| {
                let run_id = parse_run_id(&row.try_get::<String, _>("run_id")?)?;
                let seq = u64::try_from(row.try_get::<i64, _>("seq")?)
                    .map_err(|err| Error::InvalidStoredObservationSeq(err.to_string()))?;
                Ok((run_id, seq))
            })
            .collect::<Result<Vec<_>>>()?;

        // Children before parents: the work tables declare foreign keys.
        sqlx::query("DELETE FROM work_item_views WHERE project_id = ?")
            .bind(project_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM work_item_universe WHERE project_id = ?")
            .bind(project_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            r"
DELETE FROM work_outbox
WHERE completed_at_ms IS NULL
  AND json_extract(payload_json, '$.claim_id') IN (
      SELECT claim_id FROM work_claims WHERE project_id = ?
  )
",
        )
        .bind(project_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "DELETE FROM work_claim_events WHERE claim_id IN (SELECT claim_id FROM work_claims \
             WHERE project_id = ?)",
        )
        .bind(project_id)
        .execute(&mut *tx)
        .await?;
        let claims = sqlx::query("DELETE FROM work_claims WHERE project_id = ?")
            .bind(project_id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        sqlx::query("DELETE FROM work_item_locks WHERE project_id = ?")
            .bind(project_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM work_observation_links WHERE project_id = ?")
            .bind(project_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM work_projects WHERE project_id = ?")
            .bind(project_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Some(ProjectDeletion {
            claims: usize::try_from(claims).unwrap_or(usize::MAX),
            links,
        }))
    }

    /// Read one project.
    pub async fn project(&self, project_id: &str) -> Result<Option<WorkProject>> {
        let row = sqlx::query(
            r"
SELECT project_id, display_name, tracker_provider, tracker_repo,
       target_repo, project_label, lane_labels_json, claim_label_prefix,
       claim_comment_enabled, backpressure_open_pr_cap
FROM work_projects
WHERE project_id = ?
",
        )
        .bind(project_id)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(project_from_row).transpose()
    }

    /// The project whose `target_repo` names the given code repository
    /// (run-target resolution, ADR-0032 phase 3). First match wins; the
    /// deployment contract is one project per target repo.
    pub async fn project_for_target(&self, target_repo: &str) -> Result<Option<WorkProject>> {
        let row = sqlx::query(
            r"
SELECT project_id, display_name, tracker_provider, tracker_repo,
       target_repo, project_label, lane_labels_json, claim_label_prefix,
       claim_comment_enabled, backpressure_open_pr_cap
FROM work_projects
WHERE target_repo = ?
ORDER BY project_id
LIMIT 1
",
        )
        .bind(target_repo)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(project_from_row).transpose()
    }

    /// Read every configured project, ordered by id.
    pub async fn projects(&self) -> Result<Vec<WorkProject>> {
        let rows = sqlx::query(
            r"
SELECT project_id, display_name, tracker_provider, tracker_repo,
       target_repo, project_label, lane_labels_json, claim_label_prefix,
       claim_comment_enabled, backpressure_open_pr_cap
FROM work_projects
ORDER BY project_id
",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(project_from_row).collect()
    }

    /// Atomically grant one work item to one run.
    ///
    /// The unique indexes are the mutex: a concurrent grant for the same item
    /// or for a run that already holds another item loses and returns the
    /// live conflicting claim.
    ///
    /// The operator lock door (work#1420): a locked item is not grantable,
    /// regardless of lane. The refusal is a lock check before the insert,
    /// not a fifth unique index — the lock table is a side table, so the
    /// check-then-insert window is milliseconds wide and the pool filter
    /// (the caller's `locked_items` read) is the second, wider net. An
    /// idempotent repeat by the run that already holds the item is NOT a
    /// new claim: the lock blocks claiming, never an already-claimed run,
    /// so that arm classifies first.
    pub async fn grant(&self, request: &GrantRequest) -> Result<GrantOutcome> {
        if self.project(&request.project_id).await?.is_none() {
            return Err(Error::WorkProjectNotFound(request.project_id.clone()));
        }
        if self
            .item_lock(&request.project_id, &request.item_key)
            .await?
            .is_some()
        {
            if let Some(claim) = self
                .active_claim_for_item(&request.project_id, &request.item_key)
                .await?
            {
                if claim.run_id == request.run_id {
                    return Ok(GrantOutcome::AlreadyHeld(claim));
                }
            }
            return Err(Error::WorkItemLocked(request.item_key.clone()));
        }

        let claim_id = uuid::Uuid::new_v4().to_string();
        let now = Utc::now();
        let now_ms = now.timestamp_millis();
        let mut tx = self.begin_write().await?;
        let inserted = sqlx::query(
            r"
INSERT INTO work_claims (
    claim_id, project_id, item_key, run_id, lane, state,
    granted_at_ms, updated_at_ms
) VALUES (?, ?, ?, ?, ?, 'granted', ?, ?)
",
        )
        .bind(&claim_id)
        .bind(&request.project_id)
        .bind(&request.item_key)
        .bind(request.run_id.to_string())
        .bind(&request.lane)
        .bind(now_ms)
        .bind(now_ms)
        .execute(&mut *tx)
        .await;

        match inserted {
            Ok(_) => {
                self.append_event_in_tx(
                    &mut tx,
                    &claim_id,
                    &request.run_id,
                    None,
                    ClaimState::Granted,
                    None,
                    now,
                )
                .await?;
                self.enqueue_in_tx(
                    &mut tx,
                    "claim.projected",
                    serde_json::json!({
                        "claim_id": claim_id,
                        "project_id": request.project_id,
                        "item_key": request.item_key,
                        "run_id": request.run_id.to_string(),
                    }),
                    format!("claim-projected:{claim_id}:granted"),
                    now,
                )
                .await?;
                tx.commit().await?;
                let claim = self
                    .claim(&claim_id)
                    .await?
                    .ok_or_else(|| Error::WorkClaimNotFound(claim_id.clone()))?;
                Ok(GrantOutcome::Granted(claim))
            }
            Err(err) if is_unique_violation(&err) => {
                tx.rollback().await.ok();
                self.classify_grant_conflict(request).await
            }
            Err(err) => Err(err.into()),
        }
    }

    /// Atomically transfer one item's claim between runs
    /// (denkhaus/work#1357): the source's live claim is released and the
    /// successor's claim is granted in ONE transaction — the pair commits
    /// together or not at all, closing the snatch window the retry-on-
    /// latest handoff previously carried (release commits, a concurrent
    /// develop run takes the item, the grant conflicts).
    ///
    /// Refusal is clean and total: when the source no longer holds the
    /// item's live claim ([`TransferRefusal::SourceDoesNotHold`]), when
    /// another run holds it (`HeldByOther`), or when the successor
    /// already works another item (`SuccessorHoldsAnother`), NOTHING
    /// moved — the source's claim, if any, stays live, and the caller
    /// keeps its lane-fallback degradation for exactly that case.
    ///
    /// Every precondition is read INSIDE the `BEGIN IMMEDIATE`
    /// transaction, so the write lock serializes this against every
    /// concurrent grant on the same connection pool: the read cannot
    /// observe a state a racing commit changes afterwards. The item-lock
    /// door (`work#1420`) cannot apply here — a locked item never
    /// carries a live claim, and a transfer requires one.
    pub async fn transfer(&self, request: &TransferRequest) -> Result<TransferOutcome> {
        if self.project(&request.project_id).await?.is_none() {
            return Err(Error::WorkProjectNotFound(request.project_id.clone()));
        }

        let now = Utc::now();
        let now_ms = now.timestamp_millis();
        let claim_id = uuid::Uuid::new_v4().to_string();
        let reason = format!("claim transferred to successor run {}", request.to_run);
        let mut tx = self.begin_write().await?;

        // The item's live claim, read under the write lock: whatever
        // holds it must be the source, or nothing moves.
        let live = sqlx::query(
            r"
SELECT claim_id, project_id, item_key, run_id, lane, state,
       granted_at_ms, updated_at_ms, released_at_ms, release_reason, pr_url,
       label_projected_at_ms, label_cleared_at_ms
FROM work_claims
WHERE project_id = ? AND item_key = ?
  AND state IN ('granted', 'active', 'awaiting_merge')
",
        )
        .bind(&request.project_id)
        .bind(&request.item_key)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(live_row) = live else {
            tx.rollback().await.ok();
            return Ok(TransferOutcome::Refused(TransferRefusal::SourceDoesNotHold));
        };
        let live = claim_from_row(&live_row)?;
        if live.run_id != request.from_run {
            tx.rollback().await.ok();
            return Ok(TransferOutcome::Refused(TransferRefusal::HeldByOther(live)));
        }

        // A run holds at most one item: a busy successor refuses the
        // transfer, exactly as the grant door would refuse the grant.
        let successor_live = sqlx::query(
            r"
SELECT claim_id, project_id, item_key, run_id, lane, state,
       granted_at_ms, updated_at_ms, released_at_ms, release_reason, pr_url,
       label_projected_at_ms, label_cleared_at_ms
FROM work_claims
WHERE run_id = ? AND state IN ('granted', 'active', 'awaiting_merge')
",
        )
        .bind(request.to_run.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(successor_row) = successor_live {
            let successor = claim_from_row(&successor_row)?;
            tx.rollback().await.ok();
            return Ok(TransferOutcome::Refused(
                TransferRefusal::SuccessorHoldsAnother(successor),
            ));
        }

        // Release the source's claim inside the same transaction: this
        // write and the successor's insert below commit together.
        let from_state = live.state;
        sqlx::query(
            r"
UPDATE work_claims
SET state = 'released',
    updated_at_ms = ?,
    released_at_ms = ?,
    release_reason = ?
WHERE claim_id = ?
",
        )
        .bind(now_ms)
        .bind(now_ms)
        .bind(&reason)
        .bind(&live.claim_id)
        .execute(&mut *tx)
        .await?;
        self.append_event_in_tx(
            &mut tx,
            &live.claim_id,
            &request.from_run,
            Some(from_state),
            ClaimState::Released,
            Some(&reason),
            now,
        )
        .await?;
        self.enqueue_in_tx(
            &mut tx,
            "claim.projected",
            serde_json::json!({
                "claim_id": live.claim_id,
                "run_id": request.from_run.to_string(),
                "state": ClaimState::Released.as_str(),
            }),
            format!("claim-projected:{}:released", live.claim_id),
            now,
        )
        .await?;

        // Grant the successor the same item, same transaction.
        sqlx::query(
            r"
INSERT INTO work_claims (
    claim_id, project_id, item_key, run_id, lane, state,
    granted_at_ms, updated_at_ms
) VALUES (?, ?, ?, ?, ?, 'granted', ?, ?)
",
        )
        .bind(&claim_id)
        .bind(&request.project_id)
        .bind(&request.item_key)
        .bind(request.to_run.to_string())
        .bind(&request.lane)
        .bind(now_ms)
        .bind(now_ms)
        .execute(&mut *tx)
        .await?;
        self.append_event_in_tx(
            &mut tx,
            &claim_id,
            &request.to_run,
            None,
            ClaimState::Granted,
            None,
            now,
        )
        .await?;
        self.enqueue_in_tx(
            &mut tx,
            "claim.projected",
            serde_json::json!({
                "claim_id": claim_id,
                "project_id": request.project_id,
                "item_key": request.item_key,
                "run_id": request.to_run.to_string(),
            }),
            format!("claim-projected:{claim_id}:granted"),
            now,
        )
        .await?;

        // A unique-violation here would mean a live claim appeared for
        // the item or the successor between the reads above and these
        // writes — impossible under the held write lock; surface it as
        // an error rather than silently degrading.
        tx.commit().await?;
        let claim = self
            .claim(&claim_id)
            .await?
            .ok_or_else(|| Error::WorkClaimNotFound(claim_id.clone()))?;
        Ok(TransferOutcome::Transferred(claim))
    }

    /// Move a claim to `to_state`.
    pub async fn transition(
        &self,
        claim_id: &str,
        to_state: ClaimState,
        reason: Option<&str>,
        pr_url: Option<&str>,
    ) -> Result<WorkClaim> {
        let now = Utc::now();
        let now_ms = now.timestamp_millis();
        let mut tx = self.begin_write().await?;
        let current = sqlx::query("SELECT state, run_id FROM work_claims WHERE claim_id = ?")
            .bind(claim_id)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(current) = current else {
            tx.rollback().await.ok();
            return Err(Error::WorkClaimNotFound(claim_id.to_string()));
        };
        let from_state = ClaimState::from_db(current.try_get::<String, _>("state")?.as_str())?;
        let run_id = parse_run_id(&current.try_get::<String, _>("run_id")?)?;
        if !can_transition(from_state, to_state) {
            tx.rollback().await.ok();
            return Err(Error::InvalidClaimTransition {
                from: from_state,
                to:   to_state,
            });
        }

        let released_at_ms = to_state.is_terminal().then_some(now_ms);
        sqlx::query(
            r"
UPDATE work_claims
SET state = ?,
    updated_at_ms = ?,
    released_at_ms = COALESCE(?, released_at_ms),
    release_reason = COALESCE(?, release_reason),
    pr_url = COALESCE(?, pr_url)
WHERE claim_id = ?
",
        )
        .bind(to_state.as_str())
        .bind(now_ms)
        .bind(released_at_ms)
        .bind(reason)
        .bind(pr_url)
        .bind(claim_id)
        .execute(&mut *tx)
        .await?;
        self.append_event_in_tx(
            &mut tx,
            claim_id,
            &run_id,
            Some(from_state),
            to_state,
            reason,
            now,
        )
        .await?;
        self.enqueue_in_tx(
            &mut tx,
            "claim.projected",
            serde_json::json!({
                "claim_id": claim_id,
                "run_id": run_id.to_string(),
                "state": to_state.as_str(),
            }),
            format!("claim-projected:{claim_id}:{}", to_state.as_str()),
            now,
        )
        .await?;
        tx.commit().await?;
        self.claim(claim_id)
            .await?
            .ok_or_else(|| Error::WorkClaimNotFound(claim_id.to_string()))
    }

    /// Mark the run as started (granted -> active).
    pub async fn activate(&self, claim_id: &str) -> Result<WorkClaim> {
        self.transition(claim_id, ClaimState::Active, None, None)
            .await
    }

    /// The run ended with an open pull request.
    pub async fn await_merge(&self, claim_id: &str, pr_url: &str) -> Result<WorkClaim> {
        self.transition(claim_id, ClaimState::AwaitingMerge, None, Some(pr_url))
            .await
    }

    /// The linked pull request merged.
    pub async fn land(&self, claim_id: &str, pr_url: Option<&str>) -> Result<WorkClaim> {
        self.transition(claim_id, ClaimState::Landed, None, pr_url)
            .await
    }

    /// Release the item back to the queue.
    pub async fn release(&self, claim_id: &str, reason: &str) -> Result<WorkClaim> {
        self.transition(claim_id, ClaimState::Released, Some(reason), None)
            .await
    }

    /// Read one claim.
    pub async fn claim(&self, claim_id: &str) -> Result<Option<WorkClaim>> {
        let row = sqlx::query(CLAIM_SELECT)
            .bind(claim_id)
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(claim_from_row).transpose()
    }

    /// The item's latest landed claim that carries a pull-request URL —
    /// the merged signal (denkhaus/work#1298): an item whose closure
    /// rode a merged PR (the ADR-0040 happy path: the PR merged, then
    /// the closing pass closed the item) colors `merged`, distinct
    /// from a plain close.
    pub async fn landed_claim_with_pr_for_item(
        &self,
        project_id: &str,
        item_key: &str,
    ) -> Result<Option<WorkClaim>> {
        let row = sqlx::query(
            r"
SELECT claim_id, project_id, item_key, run_id, lane, state,
       granted_at_ms, updated_at_ms, released_at_ms, release_reason, pr_url,
       label_projected_at_ms, label_cleared_at_ms
FROM work_claims
WHERE project_id = ? AND item_key = ?
  AND state = 'landed'
  AND pr_url IS NOT NULL
ORDER BY updated_at_ms DESC
LIMIT 1
",
        )
        .bind(project_id)
        .bind(item_key)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(claim_from_row).transpose()
    }

    /// The live claim for one item, if any.
    pub async fn active_claim_for_item(
        &self,
        project_id: &str,
        item_key: &str,
    ) -> Result<Option<WorkClaim>> {
        let row = sqlx::query(
            r"
SELECT claim_id, project_id, item_key, run_id, lane, state,
       granted_at_ms, updated_at_ms, released_at_ms, release_reason, pr_url,
       label_projected_at_ms, label_cleared_at_ms
FROM work_claims
WHERE project_id = ? AND item_key = ?
  AND state IN ('granted', 'active', 'awaiting_merge')
",
        )
        .bind(project_id)
        .bind(item_key)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(claim_from_row).transpose()
    }

    /// The live claim for one run, if any.
    pub async fn active_claim_for_run(&self, run_id: &RunId) -> Result<Option<WorkClaim>> {
        let row = sqlx::query(
            r"
SELECT claim_id, project_id, item_key, run_id, lane, state,
       granted_at_ms, updated_at_ms, released_at_ms, release_reason, pr_url,
       label_projected_at_ms, label_cleared_at_ms
FROM work_claims
WHERE run_id = ? AND state IN ('granted', 'active', 'awaiting_merge')
",
        )
        .bind(run_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(claim_from_row).transpose()
    }

    /// The live claims of several runs in one read (ADR-0057): the
    /// deletion indicator's page gatherer replaces one query per run
    /// with this. Same states as [`Self::active_claim_for_run`]; a run
    /// without a live claim has no entry, and a run with several claim
    /// rows (never today, but the schema allows it) contributes each.
    pub async fn active_claims_for_runs(&self, run_ids: &[RunId]) -> Result<Vec<WorkClaim>> {
        if run_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
            r"
SELECT claim_id, project_id, item_key, run_id, lane, state,
       granted_at_ms, updated_at_ms, released_at_ms, release_reason, pr_url,
       label_projected_at_ms, label_cleared_at_ms
FROM work_claims
WHERE state IN ('granted', 'active', 'awaiting_merge') AND run_id IN (",
        );
        let mut separated = query.separated(", ");
        for run_id in run_ids {
            separated.push_bind(run_id.to_string());
        }
        separated.push_unseparated(") ORDER BY run_id, claim_id");
        let rows = query.build().fetch_all(&self.pool).await?;
        rows.iter().map(claim_from_row).collect()
    }

    /// The latest claim of each run, live or terminal — the run →
    /// work-item edge the adjudication queue's decoration reads
    /// (ADR-0039 stage D part 2). A released claim still names the work
    /// item the run worked; a re-claim supersedes the earlier item. One
    /// claim per run that ever claimed; runs without claims resolve to
    /// nothing. Fixed query per run (the `linked_items_for_observations`
    /// precedent): the caller passes a queue page, bounded small.
    pub async fn latest_claims_of_runs(&self, run_ids: &[RunId]) -> Result<Vec<WorkClaim>> {
        let mut latest = Vec::new();
        for run_id in run_ids {
            let row = sqlx::query(
                r"
SELECT claim_id, project_id, item_key, run_id, lane, state,
       granted_at_ms, updated_at_ms, released_at_ms, release_reason, pr_url,
       label_projected_at_ms, label_cleared_at_ms
FROM work_claims
WHERE run_id = ?
ORDER BY granted_at_ms DESC, claim_id DESC
LIMIT 1
",
            )
            .bind(run_id.to_string())
            .fetch_optional(&self.pool)
            .await?;
            if let Some(row) = row {
                latest.push(claim_from_row(&row)?);
            }
        }
        Ok(latest)
    }

    /// Every claim of one item, oldest first — the acceptance fold's
    /// input rows (denkhaus/work#1555): the item-level fold reads the
    /// whole history (a landed claim from an earlier lap, a live
    /// claim's verdicts), not just the live row the other reads serve.
    pub async fn claims_for_item(
        &self,
        project_id: &str,
        item_key: &str,
    ) -> Result<Vec<WorkClaim>> {
        let rows = sqlx::query(
            r"
SELECT claim_id, project_id, item_key, run_id, lane, state,
       granted_at_ms, updated_at_ms, released_at_ms, release_reason, pr_url,
       label_projected_at_ms, label_cleared_at_ms
FROM work_claims
WHERE project_id = ? AND item_key = ?
ORDER BY granted_at_ms, claim_id
",
        )
        .bind(project_id)
        .bind(item_key)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(claim_from_row).collect()
    }

    /// The project's live claims of one lane (assignment backpressure and
    /// lane-queue views).
    pub async fn active_claims_of_lane(
        &self,
        project_id: &str,
        lane: &str,
    ) -> Result<Vec<WorkClaim>> {
        Ok(self
            .active_claims(project_id)
            .await?
            .into_iter()
            .filter(|claim| claim.lane == lane)
            .collect())
    }

    /// Every live claim of a project.
    pub async fn active_claims(&self, project_id: &str) -> Result<Vec<WorkClaim>> {
        let rows = sqlx::query(
            r"
SELECT claim_id, project_id, item_key, run_id, lane, state,
       granted_at_ms, updated_at_ms, released_at_ms, release_reason, pr_url,
       label_projected_at_ms, label_cleared_at_ms
FROM work_claims
WHERE project_id = ? AND state IN ('granted', 'active', 'awaiting_merge')
ORDER BY granted_at_ms
",
        )
        .bind(project_id)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(claim_from_row).collect()
    }

    /// Every claim the run released — the misroute skip set for lane-head
    /// selection (denkhaus/work#1179, run-lifetime scope per
    /// denkhaus/work#1186): a run that released an item (misroute, stale
    /// basis, planner skip) is never re-granted it for the rest of the
    /// run's lifetime, so the lane head advances past items that run
    /// already declined and a run that declined every open lane item
    /// gets an empty claim instead of cycling. The skip is scoped to the
    /// releasing run only; other runs stay free to claim the item.
    pub async fn released_claims_of_run(&self, run_id: &RunId) -> Result<Vec<WorkClaim>> {
        let rows = sqlx::query(
            r"
SELECT claim_id, project_id, item_key, run_id, lane, state,
       granted_at_ms, updated_at_ms, released_at_ms, release_reason, pr_url,
       label_projected_at_ms, label_cleared_at_ms
FROM work_claims
WHERE run_id = ? AND state = 'released'
ORDER BY released_at_ms
",
        )
        .bind(run_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(claim_from_row).collect()
    }

    /// The durable stale-basis verdicts of a project (denkhaus/work#1377):
    /// per item, the LATEST release whose reason names a stale basis. A
    /// run that verified an item's basis already landed exits stale-basis
    /// and releases with that verdict; the claim pool must not re-offer
    /// the item to the NEXT run — the per-run skip (#1186) deliberately
    /// does not protect other runs, so without this set every
    /// landed-but-open item burns one full run per lap until the human
    /// triage closes it (observed on work#1363, 2026-11-16). The reason
    // vocabulary is matched case/space tolerant ("stale basis", the
    // planner prompt's words); the pin holds it.
    pub async fn stale_basis_verdicts(
        &self,
        project_id: &str,
    ) -> Result<HashMap<String, DateTime<Utc>>> {
        let rows = sqlx::query(
            r"
SELECT item_key, MAX(released_at_ms) AS released_at_ms
FROM work_claims
WHERE project_id = ?
  AND state = 'released'
  AND release_reason IS NOT NULL
  AND LOWER(REPLACE(release_reason, ' ', '')) = 'stalebasis'
GROUP BY item_key
",
        )
        .bind(project_id)
        .fetch_all(&self.pool)
        .await?;
        let mut verdicts = HashMap::new();
        for row in rows {
            let item_key: String = row.try_get("item_key")?;
            let released_at_ms: i64 = row.try_get("released_at_ms")?;
            let Some(released_at) = DateTime::from_timestamp_millis(released_at_ms) else {
                continue;
            };
            verdicts.insert(item_key, released_at);
        }
        Ok(verdicts)
    }

    /// Place the operator lock on one item (denkhaus/work#1420): a locked
    /// item is not grantable by the claim pool or the grant door,
    /// regardless of lane. The lock lives only here — the lane is never
    /// touched. Refused while the item carries a live claim: the lock is
    /// for items no run owns (a claimed item is already protected by the
    /// ledger's uniqueness), and the refusal names the live claim so the
    /// operator knows whose run stands in the way. Re-locking a locked
    /// item keeps the first lock (idempotent).
    pub async fn lock_item(&self, project_id: &str, item_key: &str) -> Result<()> {
        if self.project(project_id).await?.is_none() {
            return Err(Error::WorkProjectNotFound(project_id.to_string()));
        }
        if let Some(claim) = self.active_claim_for_item(project_id, item_key).await? {
            return Err(Error::WorkClaimConflict(format!(
                "item {item_key} holds a live claim ({}, run {}) — release it before locking",
                claim.claim_id, claim.run_id
            )));
        }
        sqlx::query(
            r"
INSERT INTO work_item_locks (project_id, item_key, locked_at_ms)
VALUES (?, ?, ?)
ON CONFLICT (project_id, item_key) DO NOTHING
",
        )
        .bind(project_id)
        .bind(item_key)
        .bind(Utc::now().timestamp_millis())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Lift the operator lock (denkhaus/work#1420): the item becomes
    /// grantable again, lane untouched. Unlocking an unlocked item is
    /// `false`, not an error — the caller's verdict, the unlink posture.
    pub async fn unlock_item(&self, project_id: &str, item_key: &str) -> Result<bool> {
        let result =
            sqlx::query("DELETE FROM work_item_locks WHERE project_id = ? AND item_key = ?")
                .bind(project_id)
                .bind(item_key)
                .execute(&self.pool)
                .await?;
        Ok(result.rows_affected() > 0)
    }

    /// The item's operator lock, if any — the lock's placement time. The
    /// grant door's refusal check; the lock badge's single-item read.
    pub async fn item_lock(
        &self,
        project_id: &str,
        item_key: &str,
    ) -> Result<Option<DateTime<Utc>>> {
        let locked_at_ms: Option<i64> = sqlx::query_scalar(
            "SELECT locked_at_ms FROM work_item_locks WHERE project_id = ? AND item_key = ?",
        )
        .bind(project_id)
        .bind(item_key)
        .fetch_optional(&self.pool)
        .await?;
        locked_at_ms
            .map(|value| {
                DateTime::from_timestamp_millis(value).ok_or(Error::InvalidStoredTimestamp {
                    record: "work item lock",
                    field: "locked_at_ms",
                    value,
                })
            })
            .transpose()
    }

    /// Every operator-locked item of a project, ordered by key — the
    /// claim pool's exclusion set (denkhaus/work#1420) and the lock
    /// badge's list overlay. One fixed query; the pool reads it once per
    /// claim_next.
    pub async fn locked_items(&self, project_id: &str) -> Result<Vec<String>> {
        let rows = sqlx::query(
            "SELECT item_key FROM work_item_locks WHERE project_id = ? ORDER BY item_key",
        )
        .bind(project_id)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| Ok(row.try_get::<String, _>("item_key")?))
            .collect()
    }

    /// The transition history of one claim, oldest first.
    pub async fn events(&self, claim_id: &str) -> Result<Vec<WorkClaimEvent>> {
        let rows = sqlx::query(
            r"
SELECT claim_id, seq, at_ms, from_state, to_state, reason, run_id
FROM work_claim_events
WHERE claim_id = ?
ORDER BY seq
",
        )
        .bind(claim_id)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(event_from_row).collect()
    }

    /// Link one work item to one observation record (ADR-0038). The pair
    /// `(run_id, seq)` is the record's append-only identity. Idempotent:
    /// linking an already-linked pair reports
    /// [`LinkOutcome::AlreadyLinked`] — filing dedupes at the link, an
    /// existing item is linked, never recreated.
    pub async fn link_observation(
        &self,
        project_id: &str,
        item_key: &str,
        run_id: &RunId,
        seq: u64,
    ) -> Result<LinkOutcome> {
        let result = sqlx::query(
            r"
INSERT INTO work_observation_links (project_id, item_key, run_id, seq, linked_at_ms)
VALUES (?, ?, ?, ?, ?)
ON CONFLICT (project_id, item_key, run_id, seq) DO NOTHING
",
        )
        .bind(project_id)
        .bind(item_key)
        .bind(run_id.to_string())
        .bind(seq_to_i64(seq)?)
        .bind(Utc::now().timestamp_millis())
        .execute(&self.pool)
        .await?;
        Ok(if result.rows_affected() == 0 {
            LinkOutcome::AlreadyLinked
        } else {
            LinkOutcome::Linked
        })
    }

    /// Remove one observation link. Returns whether a row was deleted —
    /// unlinking an absent link is the caller's verdict, not an error.
    pub async fn unlink_observation(
        &self,
        project_id: &str,
        item_key: &str,
        run_id: &RunId,
        seq: u64,
    ) -> Result<bool> {
        let result =
            sqlx::query("DELETE FROM work_observation_links WHERE project_id = ? AND item_key = ? AND run_id = ? AND seq = ?")
                .bind(project_id)
                .bind(item_key)
                .bind(run_id.to_string())
                .bind(seq_to_i64(seq)?)
                .execute(&self.pool)
                .await?;
        Ok(result.rows_affected() > 0)
    }

    /// The links of one run's observations — the run detail view's
    /// observations table column (denkhaus/work#1098). The reverse join
    /// over the `run_id` index; `run_id` is globally unique, so no
    /// project scoping is needed. Ordered deterministically (item, seq).
    pub async fn linked_items_for_run(&self, run_id: &RunId) -> Result<Vec<ObservationLink>> {
        let rows = sqlx::query(
            r"
SELECT project_id, item_key, run_id, seq, linked_at_ms
FROM work_observation_links
WHERE run_id = ?
ORDER BY item_key, seq
",
        )
        .bind(run_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(link_from_row).collect()
    }

    /// The live claims (granted, active or awaiting merge) on any of the
    /// given items, one read (ADR-0057): the delete door asks which of a
    /// run's DIRECTLY linked items are being worked, by any run. Pairs
    /// are (project_id, item_key).
    pub async fn live_claims_for_items(
        &self,
        items: &[(String, String)],
    ) -> Result<Vec<WorkClaim>> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
            "SELECT claim_id, project_id, item_key, run_id, lane, state, \
             granted_at_ms, updated_at_ms, released_at_ms, release_reason, pr_url, \
             label_projected_at_ms, label_cleared_at_ms \
             FROM work_claims WHERE state IN ('granted', 'active', 'awaiting_merge') AND (",
        );
        for (index, (project_id, item_key)) in items.iter().enumerate() {
            if index > 0 {
                query.push(" OR ");
            }
            query.push("(project_id = ");
            query.push_bind(project_id.clone());
            query.push(" AND item_key = ");
            query.push_bind(item_key.clone());
            query.push(")");
        }
        query.push(")");
        let rows = query.build().fetch_all(&self.pool).await?;
        rows.iter().map(claim_from_row).collect()
    }

    /// Remove every observation link and every triage decision that
    /// names one of the run's records (ADR-0057): the chain state dies
    /// with the records. Claim rows are NOT touched here — they stay as
    /// released history. Returns the number of link and decision rows
    /// removed.
    pub async fn delete_observation_chain_state_for_run(
        &self,
        run_id: &RunId,
    ) -> Result<(u64, u64)> {
        let links = sqlx::query("DELETE FROM work_observation_links WHERE run_id = ?")
            .bind(run_id.to_string())
            .execute(&self.pool)
            .await?
            .rows_affected();
        let decisions = sqlx::query("DELETE FROM observation_triage_decisions WHERE run_id = ?")
            .bind(run_id.to_string())
            .execute(&self.pool)
            .await?
            .rows_affected();
        Ok((links, decisions))
    }

    /// Every run that ever claimed `item_key` in the project, live or
    /// terminal, ordered by first grant. The claim store is the radius's
    /// authority for item → runs: `WorkClaimed` records are audit, and a
    /// failed record append must not shrink a closure radius.
    pub async fn runs_for_item(&self, project_id: &str, item_key: &str) -> Result<Vec<RunId>> {
        let rows = sqlx::query(
            r"
SELECT run_id, MIN(granted_at_ms) AS first_ms
FROM work_claims
WHERE project_id = ? AND item_key = ?
GROUP BY run_id
ORDER BY first_ms
",
        )
        .bind(project_id)
        .bind(item_key)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| parse_run_id(&row.try_get::<String, _>("run_id")?))
            .collect()
    }

    /// Record one triage decision on an observation record (ADR-0044):
    /// the keyed row the feed's derivation reads beside the links.
    /// Upsert — the latest decision on a record wins (a re-triage
    /// replaces the earlier call); a work-item link outranks the
    /// decision wherever both exist. Returns the row as stored.
    pub async fn decide_observation(
        &self,
        run_id: &RunId,
        seq: u64,
        decision: &str,
        reason: &str,
        by_run: Option<&RunId>,
    ) -> Result<ObservationDecision> {
        let decided_at = Utc::now();
        sqlx::query(
            r"
INSERT INTO observation_triage_decisions (run_id, seq, decision, reason, decided_at_ms, by_run)
VALUES (?, ?, ?, ?, ?, ?)
ON CONFLICT (run_id, seq) DO UPDATE SET
    decision = excluded.decision,
    reason = excluded.reason,
    decided_at_ms = excluded.decided_at_ms,
    by_run = excluded.by_run
",
        )
        .bind(run_id.to_string())
        .bind(seq_to_i64(seq)?)
        .bind(decision)
        .bind(reason)
        .bind(decided_at.timestamp_millis())
        .bind(by_run.map(RunId::to_string))
        .execute(&self.pool)
        .await?;
        Ok(ObservationDecision {
            run_id: *run_id,
            seq,
            decision: decision.to_string(),
            reason: reason.to_string(),
            decided_at,
            by_run: by_run.copied(),
        })
    }

    /// One run's triage decisions, beside its link rows — the feed
    /// derivation's decision half. `run_id` is globally unique, so no
    /// project scoping is needed. Ordered deterministically (seq).
    pub async fn decisions_for_run(&self, run_id: &RunId) -> Result<Vec<ObservationDecision>> {
        let rows = sqlx::query(
            r"
SELECT run_id, seq, decision, reason, decided_at_ms, by_run
FROM observation_triage_decisions
WHERE run_id = ?
ORDER BY seq
",
        )
        .bind(run_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| {
                let decided_at = timestamp_from_row(row, "observation decision", "decided_at_ms")?;
                Ok(ObservationDecision {
                    run_id: parse_run_id(&row.try_get::<String, _>("run_id")?)?,
                    seq: u64::try_from(row.try_get::<i64, _>("seq")?)
                        .map_err(|err| Error::InvalidStoredObservationSeq(err.to_string()))?,
                    decision: row.try_get::<String, _>("decision")?,
                    reason: row.try_get::<String, _>("reason")?,
                    decided_at,
                    by_run: row
                        .try_get::<Option<String>, _>("by_run")?
                        .map(|raw| parse_run_id(&raw))
                        .transpose()?,
                })
            })
            .collect()
    }

    /// Several runs' triage decisions in one read, ordered by run then
    /// seq (ADR-0057): the deletion indicator's page gatherer replaces
    /// one query per run with this.
    pub async fn decisions_for_runs(&self, run_ids: &[RunId]) -> Result<Vec<ObservationDecision>> {
        if run_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
            r"
SELECT run_id, seq, decision, reason, decided_at_ms, by_run
FROM observation_triage_decisions
WHERE run_id IN (",
        );
        let mut separated = query.separated(", ");
        for run_id in run_ids {
            separated.push_bind(run_id.to_string());
        }
        separated.push_unseparated(") ORDER BY run_id, seq");
        let rows = query.build().fetch_all(&self.pool).await?;
        rows.iter()
            .map(|row| {
                let decided_at = timestamp_from_row(row, "observation decision", "decided_at_ms")?;
                Ok(ObservationDecision {
                    run_id: parse_run_id(&row.try_get::<String, _>("run_id")?)?,
                    seq: u64::try_from(row.try_get::<i64, _>("seq")?)
                        .map_err(|err| Error::InvalidStoredObservationSeq(err.to_string()))?,
                    decision: row.try_get::<String, _>("decision")?,
                    reason: row.try_get::<String, _>("reason")?,
                    decided_at,
                    by_run: row
                        .try_get::<Option<String>, _>("by_run")?
                        .map(|raw| parse_run_id(&raw))
                        .transpose()?,
                })
            })
            .collect()
    }

    /// The linked `(run, seq)` observation pairs of several runs in one
    /// read: a pair is linked when any work item in any project carries
    /// it. The run list's observation counts read this once per page to
    /// derive each run's untriaged share (ADR-0038).
    pub async fn linked_observations_for_runs(
        &self,
        run_ids: &[RunId],
    ) -> Result<Vec<ObservationLink>> {
        if run_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
            "SELECT project_id, item_key, run_id, seq, linked_at_ms FROM work_observation_links \
             WHERE run_id IN (",
        );
        let mut separated = query.separated(", ");
        for run_id in run_ids {
            separated.push_bind(run_id.to_string());
        }
        separated.push_unseparated(") ORDER BY run_id, seq");
        let rows = query.build().fetch_all(&self.pool).await?;
        rows.iter().map(link_from_row).collect()
    }

    /// The links of any of `observations` in the project — the radius
    /// traversal's observation → items edge; the run-end hook's filing
    /// dedupe walks the same lookup. Ordered deterministically (item,
    /// run, seq).
    pub async fn linked_items_for_observations(
        &self,
        project_id: &str,
        observations: &[(RunId, u64)],
    ) -> Result<Vec<ObservationLink>> {
        let mut links = Vec::new();
        if observations.is_empty() {
            return Ok(links);
        }
        // One fixed-query lookup per (run, seq) pair: the pair set is an
        // item's runs' observations — a small set — and a fixed SQL
        // string keeps the sqlx 0.9 injection-audit surface untouched.
        for (run_id, seq) in observations {
            let rows = sqlx::query(
                r"
SELECT project_id, item_key, run_id, seq, linked_at_ms
FROM work_observation_links
WHERE project_id = ? AND run_id = ? AND seq = ?
",
            )
            .bind(project_id)
            .bind(run_id.to_string())
            .bind(seq_to_i64(*seq)?)
            .fetch_all(&self.pool)
            .await?;
            links.extend(rows.iter().map(link_from_row).collect::<Result<Vec<_>>>()?);
        }
        links.sort_unstable_by(|a, b| {
            (a.item_key.clone(), a.run_id.to_string(), a.seq).cmp(&(
                b.item_key.clone(),
                b.run_id.to_string(),
                b.seq,
            ))
        });
        links.dedup_by(|a, b| a.item_key == b.item_key && a.run_id == b.run_id && a.seq == b.seq);
        Ok(links)
    }

    /// Release live claims whose run is not in `live_runs` and whose last
    /// update is older than `cutoff`. Used by the startup reconciler for
    /// claims whose run record is gone (the 30-minute orphan grace).
    pub async fn release_orphans(
        &self,
        project_id: &str,
        live_runs: &[RunId],
        cutoff: DateTime<Utc>,
        reason: &str,
    ) -> Result<Vec<WorkClaim>> {
        let live: std::collections::HashSet<String> =
            live_runs.iter().map(ToString::to_string).collect();
        let claims = self.active_claims(project_id).await?;
        let mut released = Vec::new();
        for claim in claims {
            if live.contains(&claim.run_id.to_string()) || claim.updated_at >= cutoff {
                continue;
            }
            released.push(self.release(&claim.claim_id, reason).await?);
        }
        Ok(released)
    }

    /// Enqueue a projection job. Re-enqueuing the same idempotency key is a
    /// no-op (the first job remains authoritative).
    pub async fn enqueue(&self, kind: &str, payload: Value, idempotency_key: &str) -> Result<()> {
        let mut tx = self.begin_write().await?;
        self.enqueue_in_tx(
            &mut tx,
            kind,
            payload,
            idempotency_key.to_string(),
            Utc::now(),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Pending projection jobs due at `now`, oldest first.
    pub async fn due(&self, now: DateTime<Utc>, limit: u32) -> Result<Vec<WorkOutboxEntry>> {
        let rows = sqlx::query(
            r"
SELECT id, idempotency_key, kind, payload_json, attempts,
       next_attempt_at_ms, created_at_ms, completed_at_ms, last_error
FROM work_outbox
WHERE completed_at_ms IS NULL AND next_attempt_at_ms <= ?
ORDER BY next_attempt_at_ms, id
LIMIT ?
",
        )
        .bind(now.timestamp_millis())
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(outbox_from_row).collect()
    }

    /// Mark a projection job complete.
    ///
    /// With `marker`, the forge fact the job proved is written onto the
    /// claim row IN THE SAME TRANSACTION as the completion
    /// (denkhaus/work#1857): a completed job always leaves its marker,
    /// or neither write lands. A job whose claim row is gone (or whose
    /// payload names none) completes without a marker. `None` completes a
    /// job that proved no claim fact.
    pub async fn complete(&self, id: &str, marker: Option<ProjectionMarker>) -> Result<()> {
        let now_ms = Utc::now().timestamp_millis();
        let mut tx = self.begin_write().await?;
        let result = sqlx::query(
            "UPDATE work_outbox SET completed_at_ms = ? WHERE id = ? AND completed_at_ms IS NULL",
        )
        .bind(now_ms)
        .bind(id)
        .execute(&mut *tx)
        .await?;
        if result.rows_affected() == 0 {
            tx.rollback().await.ok();
            return Err(Error::WorkOutboxEntryNotFound(id.to_string()));
        }
        if let Some(marker) = marker {
            let payload_json: Option<String> =
                sqlx::query_scalar("SELECT payload_json FROM work_outbox WHERE id = ?")
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await?;
            let claim_id = payload_json
                .and_then(|payload| serde_json::from_str::<Value>(&payload).ok())
                .and_then(|payload| {
                    payload
                        .get("claim_id")
                        .and_then(Value::as_str)
                        .filter(|claim_id| !claim_id.is_empty())
                        .map(str::to_string)
                });
            if let Some(claim_id) = claim_id {
                let statement = match marker {
                    ProjectionMarker::LabelProjected => MARK_PROJECTED,
                    ProjectionMarker::LabelCleared => MARK_CLEARED,
                };
                // A claim row that is gone has nothing to carry the
                // marker: label GC owns its forge side.
                sqlx::query(statement)
                    .bind(now_ms)
                    .bind(claim_id)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }

    /// Record that the forge proved the claim's run-id label ON the item
    /// (denkhaus/work#1857). Write-through doors call this right after a
    /// successful projection; a missing row is an error, never a silent
    /// skip — a marker left unset would turn the reconciler's healing
    /// sweep back into a per-pass forge caller.
    pub async fn mark_label_projected(&self, claim_id: &str, at: DateTime<Utc>) -> Result<()> {
        let result = sqlx::query(MARK_PROJECTED)
            .bind(at.timestamp_millis())
            .bind(claim_id)
            .execute(&self.pool)
            .await?;
        if result.rows_affected() == 0 {
            return Err(Error::WorkClaimNotFound(claim_id.to_string()));
        }
        Ok(())
    }

    /// Record that the forge proved the claim's label OFF the item and
    /// its object deleted (denkhaus/work#1857). The clear marker is what
    /// keeps the reconciler's awaiting-merge arm off the forge, and what
    /// makes a label collection due.
    pub async fn mark_label_cleared(&self, claim_id: &str, at: DateTime<Utc>) -> Result<()> {
        let result = sqlx::query(MARK_CLEARED)
            .bind(at.timestamp_millis())
            .bind(claim_id)
            .execute(&self.pool)
            .await?;
        if result.rows_affected() == 0 {
            return Err(Error::WorkClaimNotFound(claim_id.to_string()));
        }
        Ok(())
    }

    /// The newest clear marker of a project's claims: the durable fact
    /// that a label came off an item since some collection ran.
    pub async fn latest_label_cleared(&self, project_id: &str) -> Result<Option<DateTime<Utc>>> {
        let newest: Option<i64> = sqlx::query_scalar(
            "SELECT MAX(label_cleared_at_ms) FROM work_claims WHERE project_id = ?",
        )
        .bind(project_id)
        .fetch_one(&self.pool)
        .await?;
        newest
            .map(|value| {
                DateTime::from_timestamp_millis(value).ok_or(Error::InvalidStoredTimestamp {
                    record: "work claim",
                    field: "label_cleared_at_ms",
                    value,
                })
            })
            .transpose()
    }

    /// Record a failed attempt and schedule the next one.
    pub async fn fail(&self, id: &str, error: &str, next_attempt_at: DateTime<Utc>) -> Result<()> {
        let result = sqlx::query(
            r"
UPDATE work_outbox
SET attempts = attempts + 1,
    next_attempt_at_ms = ?,
    last_error = ?
WHERE id = ? AND completed_at_ms IS NULL
",
        )
        .bind(next_attempt_at.timestamp_millis())
        .bind(error)
        .bind(id)
        .execute(&self.pool)
        .await?;
        if result.rows_affected() == 0 {
            return Err(Error::WorkOutboxEntryNotFound(id.to_string()));
        }
        Ok(())
    }

    /// Read one outbox job (tests and operators).
    pub async fn outbox_entry(&self, id: &str) -> Result<Option<WorkOutboxEntry>> {
        let row = sqlx::query(
            r"
SELECT id, idempotency_key, kind, payload_json, attempts,
       next_attempt_at_ms, created_at_ms, completed_at_ms, last_error
FROM work_outbox
WHERE id = ?
",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(outbox_from_row).transpose()
    }

    /// Release every live claim held by `run_id` (run terminal, cancel,
    /// duplicate close, external close).
    pub async fn release_run(&self, run_id: &RunId, reason: &str) -> Result<Vec<WorkClaim>> {
        let claims = self.active_claims_for_run(run_id).await?;
        let mut released = Vec::new();
        for claim in claims {
            released.push(self.release(&claim.claim_id, reason).await?);
        }
        Ok(released)
    }

    async fn active_claims_for_run(&self, run_id: &RunId) -> Result<Vec<WorkClaim>> {
        let rows = sqlx::query(
            r"
SELECT claim_id, project_id, item_key, run_id, lane, state,
       granted_at_ms, updated_at_ms, released_at_ms, release_reason, pr_url,
       label_projected_at_ms, label_cleared_at_ms
FROM work_claims
WHERE run_id = ? AND state IN ('granted', 'active', 'awaiting_merge')
",
        )
        .bind(run_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(claim_from_row).collect()
    }

    async fn classify_grant_conflict(&self, request: &GrantRequest) -> Result<GrantOutcome> {
        if let Some(claim) = self
            .active_claim_for_item(&request.project_id, &request.item_key)
            .await?
        {
            if claim.run_id == request.run_id {
                return Ok(GrantOutcome::AlreadyHeld(claim));
            }
            return Ok(GrantOutcome::Conflict(claim));
        }
        if let Some(claim) = self.active_claim_for_run(&request.run_id).await? {
            return Ok(GrantOutcome::Conflict(claim));
        }
        Err(Error::WorkClaimConflict(format!(
            "grant for {} on {} lost the unique index but no live claim is visible",
            request.run_id, request.item_key
        )))
    }

    async fn append_event_in_tx(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        claim_id: &str,
        run_id: &RunId,
        from_state: Option<ClaimState>,
        to_state: ClaimState,
        reason: Option<&str>,
        at: DateTime<Utc>,
    ) -> Result<()> {
        let next_seq: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(seq), 0) + 1 FROM work_claim_events WHERE claim_id = ?",
        )
        .bind(claim_id)
        .fetch_one(&mut **tx)
        .await?;
        sqlx::query(
            r"
INSERT INTO work_claim_events (claim_id, seq, at_ms, from_state, to_state, reason, run_id)
VALUES (?, ?, ?, ?, ?, ?, ?)
",
        )
        .bind(claim_id)
        .bind(next_seq)
        .bind(at.timestamp_millis())
        .bind(from_state.map(ClaimState::as_str))
        .bind(to_state.as_str())
        .bind(reason)
        .bind(run_id.to_string())
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    async fn enqueue_in_tx(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        kind: &str,
        payload: Value,
        idempotency_key: String,
        now: DateTime<Utc>,
    ) -> Result<()> {
        sqlx::query(
            r"
INSERT INTO work_outbox (
    id, idempotency_key, kind, payload_json, attempts,
    next_attempt_at_ms, created_at_ms
) VALUES (?, ?, ?, ?, 0, ?, ?)
ON CONFLICT(idempotency_key) DO NOTHING
",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(idempotency_key)
        .bind(kind)
        .bind(serde_json::to_string(&payload)?)
        .bind(now.timestamp_millis())
        .bind(now.timestamp_millis())
        .execute(&mut **tx)
        .await?;
        Ok(())
    }
}

const CLAIM_SELECT: &str = r"
SELECT claim_id, project_id, item_key, run_id, lane, state,
       granted_at_ms, updated_at_ms, released_at_ms, release_reason, pr_url,
       label_projected_at_ms, label_cleared_at_ms
FROM work_claims
WHERE claim_id = ?
";

/// The markers are exclusive: proving one unproves the other.
const MARK_PROJECTED: &str = "UPDATE work_claims SET label_projected_at_ms = ?, label_cleared_at_ms = NULL \
     WHERE claim_id = ?";
const MARK_CLEARED: &str = "UPDATE work_claims SET label_cleared_at_ms = ?, label_projected_at_ms = NULL \
     WHERE claim_id = ?";

fn can_transition(from: ClaimState, to: ClaimState) -> bool {
    matches!(
        (from, to),
        (
            ClaimState::Granted,
            ClaimState::Active
                | ClaimState::AwaitingMerge
                | ClaimState::Landed
                | ClaimState::Released
        ) | (
            ClaimState::Active,
            ClaimState::AwaitingMerge | ClaimState::Landed | ClaimState::Released,
        ) | (
            ClaimState::AwaitingMerge,
            ClaimState::Landed | ClaimState::Released
        )
    )
}

fn is_unique_violation(err: &sqlx::Error) -> bool {
    matches!(err, sqlx::Error::Database(db) if db.is_unique_violation())
}

fn parse_run_id(value: &str) -> Result<RunId> {
    value
        .parse()
        .map_err(|err| Error::Other(format!("stored claim has an invalid run id: {err}")))
}

fn project_from_row(row: &SqliteRow) -> Result<WorkProject> {
    let lane_labels_json: String = row.try_get("lane_labels_json")?;
    Ok(WorkProject {
        project_id:               row.try_get("project_id")?,
        display_name:             row.try_get("display_name")?,
        tracker_provider:         row.try_get("tracker_provider")?,
        tracker_repo:             row.try_get("tracker_repo")?,
        target_repo:              row.try_get("target_repo")?,
        project_label:            row.try_get("project_label")?,
        lane_labels:              serde_json::from_str(&lane_labels_json)?,
        claim_label_prefix:       row.try_get("claim_label_prefix")?,
        claim_comment_enabled:    row.try_get::<i64, _>("claim_comment_enabled")? != 0,
        backpressure_open_pr_cap: row.try_get("backpressure_open_pr_cap")?,
    })
}

fn claim_from_row(row: &SqliteRow) -> Result<WorkClaim> {
    Ok(WorkClaim {
        claim_id:           row.try_get("claim_id")?,
        project_id:         row.try_get("project_id")?,
        item_key:           row.try_get("item_key")?,
        run_id:             parse_run_id(&row.try_get::<String, _>("run_id")?)?,
        lane:               row.try_get("lane")?,
        state:              ClaimState::from_db(row.try_get::<String, _>("state")?.as_str())?,
        granted_at:         timestamp_from_row(row, "work claim", "granted_at_ms")?,
        updated_at:         timestamp_from_row(row, "work claim", "updated_at_ms")?,
        released_at:        optional_timestamp(row, "released_at_ms")?,
        release_reason:     row.try_get("release_reason")?,
        pr_url:             row.try_get("pr_url")?,
        label_projected_at: optional_timestamp(row, "label_projected_at_ms")?,
        label_cleared_at:   optional_timestamp(row, "label_cleared_at_ms")?,
    })
}

fn event_from_row(row: &SqliteRow) -> Result<WorkClaimEvent> {
    Ok(WorkClaimEvent {
        claim_id:   row.try_get("claim_id")?,
        seq:        row.try_get("seq")?,
        at:         timestamp_from_row(row, "work claim event", "at_ms")?,
        from_state: row
            .try_get::<Option<String>, _>("from_state")?
            .map(|value| ClaimState::from_db(&value))
            .transpose()?,
        to_state:   ClaimState::from_db(row.try_get::<String, _>("to_state")?.as_str())?,
        reason:     row.try_get("reason")?,
        run_id:     parse_run_id(&row.try_get::<String, _>("run_id")?)?,
    })
}

fn link_from_row(row: &SqliteRow) -> Result<ObservationLink> {
    Ok(ObservationLink {
        project_id: row.try_get("project_id")?,
        item_key:   row.try_get("item_key")?,
        run_id:     parse_run_id(&row.try_get::<String, _>("run_id")?)?,
        seq:        u64::try_from(row.try_get::<i64, _>("seq")?)
            .map_err(|err| Error::InvalidStoredObservationSeq(err.to_string()))?,
        linked_at:  timestamp_from_row(row, "observation link", "linked_at_ms")?,
    })
}

/// SQLite stores integers as `i64`; observation seqs are `u64`. The
/// bound direction is infallible in practice (seqs count a run's
/// records), but a negative or oversized value fails loudly instead of
/// wrapping.
fn seq_to_i64(seq: u64) -> Result<i64> {
    i64::try_from(seq).map_err(|_| Error::InvalidStoredObservationSeq(seq.to_string()))
}

fn outbox_from_row(row: &SqliteRow) -> Result<WorkOutboxEntry> {
    Ok(WorkOutboxEntry {
        id:              row.try_get("id")?,
        idempotency_key: row.try_get("idempotency_key")?,
        kind:            row.try_get("kind")?,
        payload:         serde_json::from_str(&row.try_get::<String, _>("payload_json")?)?,
        attempts:        row.try_get("attempts")?,
        next_attempt_at: timestamp_from_row(row, "work outbox", "next_attempt_at_ms")?,
        created_at:      timestamp_from_row(row, "work outbox", "created_at_ms")?,
        completed_at:    optional_timestamp(row, "completed_at_ms")?,
        last_error:      row.try_get("last_error")?,
    })
}

fn optional_timestamp(row: &SqliteRow, field: &'static str) -> Result<Option<DateTime<Utc>>> {
    let Some(value) = row.try_get::<Option<i64>, _>(field)? else {
        return Ok(None);
    };
    DateTime::from_timestamp_millis(value)
        .map(Some)
        .ok_or(Error::InvalidStoredTimestamp {
            record: "work record",
            field,
            value,
        })
}

fn timestamp_from_row(
    row: &SqliteRow,
    record: &'static str,
    field: &'static str,
) -> Result<DateTime<Utc>> {
    let value: i64 = row.try_get(field)?;
    DateTime::from_timestamp_millis(value).ok_or(Error::InvalidStoredTimestamp {
        record,
        field,
        value,
    })
}

#[cfg(test)]
impl WorkStore {
    /// Test-only: the store's pool, so a fixture can seat the view
    /// store over the same database.
    fn clone_pool_for_test(&self) -> sqlx::SqlitePool {
        self.pool.clone()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use chrono::{Duration, Utc};
    use sqlx::Connection as _;
    use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection};
    use tokio::task::JoinSet;

    use super::{
        ClaimState, GrantOutcome, GrantRequest, ProjectDeletion, ProjectionMarker, TransferOutcome,
        TransferRefusal, TransferRequest, WorkClaim, WorkProject, WorkStore,
    };
    use crate::Error;

    fn project() -> WorkProject {
        WorkProject {
            project_id:               "fabro".to_string(),
            display_name:             "Fabro".to_string(),
            tracker_provider:         "github".to_string(),
            tracker_repo:             "denkhaus/work".to_string(),
            target_repo:              Some("denkhaus/fabro".to_string()),
            project_label:            "project:fabro".to_string(),
            lane_labels:              [("loop".to_string(), "lane:loop".to_string())]
                .into_iter()
                .collect(),
            claim_label_prefix:       "fabro:run:".to_string(),
            claim_comment_enabled:    false,
            backpressure_open_pr_cap: 0,
        }
    }

    async fn store() -> (tempfile::TempDir, WorkStore) {
        let directory = tempfile::tempdir().unwrap();
        let database = fabro_db::Database::connect(directory.path().join("fabro.sqlite3"))
            .await
            .unwrap();
        database.migrate().await.unwrap();
        let store = WorkStore::new(database.clone_pool());
        store.upsert_project(&project()).await.unwrap();
        (directory, store)
    }

    fn request(item: &str, run_id: fabro_types::RunId) -> GrantRequest {
        GrantRequest {
            project_id: "fabro".to_string(),
            item_key: item.to_string(),
            run_id,
            lane: "loop".to_string(),
        }
    }

    fn transfer_request(
        item: &str,
        from_run: fabro_types::RunId,
        to_run: fabro_types::RunId,
    ) -> TransferRequest {
        TransferRequest {
            project_id: "fabro".to_string(),
            item_key: item.to_string(),
            from_run,
            to_run,
            lane: "loop".to_string(),
        }
    }

    /// The granted live claim of one item, panicking when absent.
    /// An instant truncated to the markers' millisecond precision.
    fn millis(at: chrono::DateTime<Utc>) -> chrono::DateTime<Utc> {
        chrono::DateTime::from_timestamp_millis(at.timestamp_millis()).expect("a valid instant")
    }

    async fn live_claim(store: &WorkStore, item: &str, run_id: fabro_types::RunId) -> WorkClaim {
        match store.grant(&request(item, run_id)).await.unwrap() {
            GrantOutcome::Granted(claim) => claim,
            other => panic!("expected a grant for {item}, got {other:?}"),
        }
    }

    /// The atomic handoff's happy path (denkhaus/work#1357): the source's
    /// claim and the successor's grant land in one store operation — the
    /// successor holds the item, the source's claim is terminal, and the
    /// event ledger records both halves.
    #[tokio::test]
    async fn transfer_moves_the_claim_in_one_step() {
        let (_directory, store) = store().await;
        let source = fabro_types::RunId::new();
        let successor = fabro_types::RunId::new();
        let claim = live_claim(&store, "denkhaus/work#1", source).await;

        let moved = match store
            .transfer(&transfer_request("denkhaus/work#1", source, successor))
            .await
            .unwrap()
        {
            TransferOutcome::Transferred(claim) => claim,
            refusal @ TransferOutcome::Refused(_) => panic!("expected a transfer, got {refusal:?}"),
        };

        assert_eq!(moved.run_id, successor);
        assert_eq!(moved.state, ClaimState::Granted);
        assert_eq!(
            store
                .active_claim_for_item("fabro", "denkhaus/work#1")
                .await
                .unwrap(),
            Some(moved.clone()),
            "the successor holds the item's live claim"
        );
        assert!(
            store.active_claim_for_run(&source).await.unwrap().is_none(),
            "the source no longer holds the item"
        );
        let released = store.claim(&claim.claim_id).await.unwrap().unwrap();
        assert_eq!(released.state, ClaimState::Released);
        assert_eq!(
            released.release_reason.as_deref(),
            Some(format!("claim transferred to successor run {successor}").as_str()),
            "the release reason names the successor"
        );
        let events = store.events(&claim.claim_id).await.unwrap();
        assert_eq!(events.last().unwrap().to_state, ClaimState::Released);
        let successor_events = store.events(&moved.claim_id).await.unwrap();
        assert_eq!(successor_events.len(), 1);
        assert_eq!(successor_events[0].to_state, ClaimState::Granted);
        assert_eq!(successor_events[0].run_id, successor);
    }

    /// The refusal arm the item body names first: a source that no
    /// longer holds the claim (parked, failed, landed) refuses the
    /// transfer — nothing moves, no new claim row appears, the caller's
    /// fallback owns the free item.
    #[tokio::test]
    async fn transfer_refuses_when_the_source_no_longer_holds_the_claim() {
        let (_directory, store) = store().await;
        let source = fabro_types::RunId::new();
        let successor = fabro_types::RunId::new();
        let claim = live_claim(&store, "denkhaus/work#1", source).await;
        store.release(&claim.claim_id, "parked").await.unwrap();

        let outcome = store
            .transfer(&transfer_request("denkhaus/work#1", source, successor))
            .await
            .unwrap();
        assert_eq!(
            outcome,
            TransferOutcome::Refused(TransferRefusal::SourceDoesNotHold)
        );
        assert_eq!(
            store
                .claims_for_item("fabro", "denkhaus/work#1")
                .await
                .unwrap()
                .len(),
            1,
            "the refused transfer wrote no claim rows"
        );
        assert!(
            store
                .active_claim_for_run(&successor)
                .await
                .unwrap()
                .is_none(),
            "the successor holds nothing after a refusal"
        );
    }

    /// The snatch arm: the item's live claim belongs to another run —
    /// the transfer refuses and that run's claim stays untouched.
    #[tokio::test]
    async fn transfer_refuses_when_another_run_holds_the_item() {
        let (_directory, store) = store().await;
        let source = fabro_types::RunId::new();
        let successor = fabro_types::RunId::new();
        let snatcher = fabro_types::RunId::new();
        let snatched = live_claim(&store, "denkhaus/work#1", snatcher).await;

        let outcome = store
            .transfer(&transfer_request("denkhaus/work#1", source, successor))
            .await
            .unwrap();
        assert_eq!(
            outcome,
            TransferOutcome::Refused(TransferRefusal::HeldByOther(snatched.clone()))
        );
        assert_eq!(
            store
                .active_claim_for_item("fabro", "denkhaus/work#1")
                .await
                .unwrap(),
            Some(snatched),
            "the snatcher's claim is untouched"
        );
    }

    /// A run holds at most one item: a successor already working another
    /// item refuses the transfer, mirroring the grant door.
    #[tokio::test]
    async fn transfer_refuses_when_the_successor_works_another_item() {
        let (_directory, store) = store().await;
        let source = fabro_types::RunId::new();
        let successor = fabro_types::RunId::new();
        let source_claim = live_claim(&store, "denkhaus/work#1", source).await;
        let other = live_claim(&store, "denkhaus/work#2", successor).await;

        let outcome = store
            .transfer(&transfer_request("denkhaus/work#1", source, successor))
            .await
            .unwrap();
        assert_eq!(
            outcome,
            TransferOutcome::Refused(TransferRefusal::SuccessorHoldsAnother(other))
        );
        assert_eq!(
            store
                .active_claim_for_item("fabro", "denkhaus/work#1")
                .await
                .unwrap(),
            Some(source_claim),
            "the source's claim survives the refusal — nothing was released"
        );
    }

    /// The closes-when pin (denkhaus/work#1357): with the source's claim
    /// live and concurrent grant attempts in flight, the transfer either
    /// completes (the successor holds the item, the source does not) or
    /// refuses — the release-without-grant state never appears: whenever
    /// the source's claim is terminal, some run holds the item's live
    /// claim.
    #[tokio::test]
    async fn transfer_never_leaves_the_item_released_without_a_grant() {
        let (_directory, store) = store().await;
        let store = Arc::new(store);
        let source = fabro_types::RunId::new();
        let successor = fabro_types::RunId::new();
        let claim = live_claim(&store, "denkhaus/work#1", source).await;

        let mut tasks = JoinSet::new();
        for _ in 0..16 {
            let store = Arc::clone(&store);
            let run_id = fabro_types::RunId::new();
            // Every task reports whether IT completed the handoff's
            // grant half; only the transfer task can.
            tasks.spawn(async move {
                store
                    .grant(&request("denkhaus/work#1", run_id))
                    .await
                    .unwrap();
                false
            });
        }
        {
            let store = Arc::clone(&store);
            let request = transfer_request("denkhaus/work#1", source, successor);
            tasks.spawn(async move {
                matches!(
                    store.transfer(&request).await.unwrap(),
                    TransferOutcome::Transferred(_)
                )
            });
        }

        let mut transferred = false;
        while let Some(result) = tasks.join_next().await {
            if result.unwrap() {
                transferred = true;
            }
        }

        // The state the item body forbids: the source's claim released
        // and no run holding the item. A completed transfer releases the
        // source and grants the successor in the same commit; a refused
        // one releases nothing.
        let source_claim = store.claim(&claim.claim_id).await.unwrap().unwrap();
        let holder = store
            .active_claim_for_item("fabro", "denkhaus/work#1")
            .await
            .unwrap();
        if source_claim.state.is_terminal() {
            assert!(
                holder.is_some(),
                "the source's claim is terminal but no run holds the item — the \
                 release-without-grant window"
            );
            assert_ne!(
                holder.unwrap().run_id,
                source,
                "a terminal source claim means the transfer completed for the successor"
            );
        } else if transferred {
            // A transfer that completed cannot leave the source live.
            panic!("the transfer reported completion but the source claim is live");
        } else {
            assert!(
                holder.is_some(),
                "a refused transfer must leave the item claimed"
            );
        }
    }

    #[tokio::test]
    async fn project_round_trips_and_updates() {
        let (_directory, store) = store().await;
        assert_eq!(store.project("fabro").await.unwrap(), Some(project()));
        assert_eq!(store.projects().await.unwrap(), vec![project()]);

        let mut updated = project();
        updated.display_name = "Fabro (updated)".to_string();
        updated.claim_comment_enabled = true;
        store.upsert_project(&updated).await.unwrap();
        assert_eq!(store.project("fabro").await.unwrap(), Some(updated));
    }

    #[tokio::test]
    async fn project_for_target_resolves_the_bound_project() {
        let (_directory, store) = store().await;
        assert_eq!(
            store.project_for_target("denkhaus/fabro").await.unwrap(),
            Some(project()),
            "the project bound to the target repository resolves"
        );
        assert_eq!(
            store.project_for_target("denkhaus/other").await.unwrap(),
            None,
            "an unbound repository resolves to nothing"
        );

        let mut explicit_only = project();
        explicit_only.project_id = "explicit".to_string();
        explicit_only.target_repo = None;
        store.upsert_project(&explicit_only).await.unwrap();
        assert_eq!(
            store.project_for_target("denkhaus/unbound").await.unwrap(),
            None,
            "a project without target_repo stays explicit-only"
        );
    }

    #[tokio::test]
    async fn grant_is_atomic_across_store_instances() {
        let (_directory, store) = store().await;
        let store = Arc::new(store);
        let mut tasks = JoinSet::new();
        for _ in 0..16 {
            let store = Arc::clone(&store);
            let run_id = fabro_types::RunId::new();
            tasks.spawn(async move {
                store
                    .grant(&request("denkhaus/work#1", run_id))
                    .await
                    .unwrap()
            });
        }

        let mut granted = 0;
        let mut conflicts = 0;
        while let Some(result) = tasks.join_next().await {
            match result.unwrap() {
                GrantOutcome::Granted(_) => granted += 1,
                GrantOutcome::Conflict(_) => conflicts += 1,
                GrantOutcome::AlreadyHeld(_) => unreachable!("distinct runs"),
            }
        }
        assert_eq!(granted, 1);
        assert_eq!(conflicts, 15);
    }

    /// The run → work-item edge for the adjudication queue's decoration
    /// (ADR-0039 stage D part 2): the LATEST claim of each run over the
    /// WHOLE history — a released claim still names the work item the run
    /// worked, and a re-claim after a release supersedes the earlier
    /// item. Runs without claims resolve to nothing.
    #[tokio::test]
    async fn latest_claims_of_runs_cover_released_and_re_claimed_history() {
        let (_directory, store) = store().await;
        let run_a = fabro_types::RunId::new();
        let run_b = fabro_types::RunId::new();
        let run_c = fabro_types::RunId::new();

        // run A: item 1 granted then released, then item 3 granted (live).
        let first = match store
            .grant(&request("denkhaus/work#1", run_a))
            .await
            .unwrap()
        {
            GrantOutcome::Granted(claim) => claim,
            other => panic!("expected a grant, got {other:?}"),
        };
        store
            .release(&first.claim_id, "test release")
            .await
            .unwrap();
        store
            .grant(&request("denkhaus/work#3", run_a))
            .await
            .unwrap();

        // run B: item 2 granted then released — terminal, still names the item.
        let second = match store
            .grant(&request("denkhaus/work#2", run_b))
            .await
            .unwrap()
        {
            GrantOutcome::Granted(claim) => claim,
            other => panic!("expected a grant, got {other:?}"),
        };
        store
            .release(&second.claim_id, "test release")
            .await
            .unwrap();

        let latest = store
            .latest_claims_of_runs(&[run_a, run_b, run_c])
            .await
            .unwrap();
        let item_of = |run: &fabro_types::RunId| {
            latest
                .iter()
                .find(|claim| claim.run_id == *run)
                .map(|claim| claim.item_key.clone())
        };
        assert_eq!(
            item_of(&run_a),
            Some("denkhaus/work#3".to_string()),
            "the re-claim supersedes the released earlier item"
        );
        assert_eq!(
            item_of(&run_b),
            Some("denkhaus/work#2".to_string()),
            "a released claim still names the work item the run worked"
        );
        assert_eq!(
            item_of(&run_c),
            None,
            "a run without claims resolves to no work item"
        );
        assert_eq!(latest.len(), 2, "one claim per run that ever claimed");
    }

    #[tokio::test]
    async fn same_run_regrant_is_idempotent() {
        let (_directory, store) = store().await;
        let run_id = fabro_types::RunId::new();
        let first = store
            .grant(&request("denkhaus/work#1", run_id))
            .await
            .unwrap();
        let GrantOutcome::Granted(first) = first else {
            panic!("first grant must win");
        };

        let second = store
            .grant(&request("denkhaus/work#1", run_id))
            .await
            .unwrap();
        assert_eq!(second, GrantOutcome::AlreadyHeld(first));
    }

    #[tokio::test]
    async fn one_run_cannot_hold_two_items() {
        let (_directory, store) = store().await;
        let run_id = fabro_types::RunId::new();
        let first = store
            .grant(&request("denkhaus/work#1", run_id))
            .await
            .unwrap();
        let GrantOutcome::Granted(first) = first else {
            panic!("first grant must win");
        };

        let second = store
            .grant(&request("denkhaus/work#2", run_id))
            .await
            .unwrap();
        assert_eq!(second, GrantOutcome::Conflict(first));
    }

    #[tokio::test]
    async fn awaiting_merge_holds_the_item_until_landed_or_released() {
        let (_directory, store) = store().await;
        let first_run = fabro_types::RunId::new();
        let GrantOutcome::Granted(claim) = store
            .grant(&request("denkhaus/work#1", first_run))
            .await
            .unwrap()
        else {
            panic!("first grant must win");
        };
        store.activate(&claim.claim_id).await.unwrap();
        store
            .await_merge(&claim.claim_id, "https://github.com/denkhaus/fabro/pull/1")
            .await
            .unwrap();

        let second_run = fabro_types::RunId::new();
        assert!(matches!(
            store
                .grant(&request("denkhaus/work#1", second_run))
                .await
                .unwrap(),
            GrantOutcome::Conflict(_)
        ));

        store.land(&claim.claim_id, None).await.unwrap();
        assert!(matches!(
            store
                .grant(&request("denkhaus/work#1", second_run))
                .await
                .unwrap(),
            GrantOutcome::Granted(_)
        ));
    }

    #[tokio::test]
    async fn release_frees_the_item_and_records_the_reason() {
        let (_directory, store) = store().await;
        let first_run = fabro_types::RunId::new();
        let GrantOutcome::Granted(claim) = store
            .grant(&request("denkhaus/work#1", first_run))
            .await
            .unwrap()
        else {
            panic!("first grant must win");
        };
        let released = store
            .release(&claim.claim_id, "planner skipped")
            .await
            .unwrap();
        assert_eq!(released.state, ClaimState::Released);
        assert_eq!(released.release_reason.as_deref(), Some("planner skipped"));
        assert!(released.released_at.is_some());

        let second_run = fabro_types::RunId::new();
        assert!(matches!(
            store
                .grant(&request("denkhaus/work#1", second_run))
                .await
                .unwrap(),
            GrantOutcome::Granted(_)
        ));
    }

    #[tokio::test]
    async fn released_claims_of_run_skip_set_is_scoped_and_lifetime_long() {
        let directory = tempfile::tempdir().unwrap();
        let database = fabro_db::Database::connect(directory.path().join("fabro.sqlite3"))
            .await
            .unwrap();
        database.migrate().await.unwrap();
        let store = WorkStore::new(database.clone_pool());
        store.upsert_project(&project()).await.unwrap();

        let run_id = fabro_types::RunId::new();
        let other_run = fabro_types::RunId::new();
        let GrantOutcome::Granted(claim) = store
            .grant(&request("denkhaus/work#1", run_id))
            .await
            .unwrap()
        else {
            panic!("first grant must win");
        };
        let GrantOutcome::Granted(other_claim) = store
            .grant(&request("denkhaus/work#2", other_run))
            .await
            .unwrap()
        else {
            panic!("second grant must win");
        };
        store.release(&claim.claim_id, "misroute").await.unwrap();
        store
            .release(&other_claim.claim_id, "misroute")
            .await
            .unwrap();

        // The skip set covers the run's own released item, never another
        // run's release (denkhaus/work#1179 scope).
        let keys = store
            .released_claims_of_run(&run_id)
            .await
            .unwrap()
            .into_iter()
            .map(|released| released.item_key)
            .collect::<Vec<_>>();
        assert_eq!(keys, vec!["denkhaus/work#1".to_string()]);

        // The skip is run-lifetime long, not windowed (denkhaus/work#1186):
        // a release aged past any recency window still skips, so a run
        // that outlives the old one-hour window cannot be re-served an
        // item it already declined.
        let aged_ms = (Utc::now() - Duration::hours(3)).timestamp_millis();
        sqlx::query("UPDATE work_claims SET released_at_ms = ? WHERE claim_id = ?")
            .bind(aged_ms)
            .bind(&claim.claim_id)
            .execute(&database.clone_pool())
            .await
            .unwrap();
        let keys = store
            .released_claims_of_run(&run_id)
            .await
            .unwrap()
            .into_iter()
            .map(|released| released.item_key)
            .collect::<Vec<_>>();
        assert_eq!(
            keys,
            vec!["denkhaus/work#1".to_string()],
            "an aged release still names its item in the skip set"
        );
    }

    /// The stale-basis verdict query's vocabulary (denkhaus/work#1377):
    /// "stale basis" matches case- and space-tolerantly — the planner
    /// prompt's exact words; misroute and planner-skip releases are
    /// never verdicts, and the LATEST stale release per item wins.
    #[tokio::test]
    async fn stale_basis_verdicts_match_the_vocabulary_and_keep_the_latest() {
        async fn grant_and_release(
            store: &WorkStore,
            item: &str,
            reason: &str,
        ) -> crate::WorkClaim {
            let run = fabro_types::RunId::new();
            let GrantOutcome::Granted(claim) = store.grant(&request(item, run)).await.unwrap()
            else {
                panic!("grant must win");
            };
            store.release(&claim.claim_id, reason).await.unwrap()
        }

        let directory = tempfile::tempdir().unwrap();
        let database = fabro_db::Database::connect(directory.path().join("fabro.sqlite3"))
            .await
            .unwrap();
        database.migrate().await.unwrap();
        let store = WorkStore::new(database.clone_pool());
        store.upsert_project(&project()).await.unwrap();

        // A misroute and a planner-skip release are never verdicts.
        grant_and_release(&store, "denkhaus/work#1", "misroute").await;
        grant_and_release(&store, "denkhaus/work#2", "planner skipped").await;
        let verdicts = store.stale_basis_verdicts("fabro").await.unwrap();
        assert!(
            verdicts.is_empty(),
            "non-stale releases file no verdict: {verdicts:?}"
        );

        // The vocabulary, case- and space-tolerant.
        grant_and_release(&store, "denkhaus/work#1", "stale basis").await;
        grant_and_release(&store, "denkhaus/work#2", "Stale  Basis").await;
        let verdicts = store.stale_basis_verdicts("fabro").await.unwrap();
        assert_eq!(verdicts.len(), 2, "both verdicts filed: {verdicts:?}");
        assert!(verdicts.contains_key("denkhaus/work#1"));
        assert!(verdicts.contains_key("denkhaus/work#2"));

        // A second stale release of the SAME item: the latest wins.
        let first_verdict = verdicts["denkhaus/work#1"];
        grant_and_release(&store, "denkhaus/work#1", "stale basis").await;
        let verdicts = store.stale_basis_verdicts("fabro").await.unwrap();
        assert!(
            verdicts["denkhaus/work#1"] > first_verdict,
            "the latest stale release is the verdict"
        );
    }

    /// THE OPERATOR LOCK DOOR (denkhaus/work#1420): a locked item is not
    /// grantable — regardless of lane — until an operator unlocks it. No
    /// TTL: the lock survives laps indefinitely.
    #[tokio::test]
    async fn a_locked_item_is_refused_by_grant_until_unlocked() {
        let (_directory, store) = store().await;
        let run = fabro_types::RunId::new();
        store.lock_item("fabro", "denkhaus/work#1").await.unwrap();
        assert_eq!(
            store.locked_items("fabro").await.unwrap(),
            vec!["denkhaus/work#1".to_string()],
            "the locked set names exactly the locked item"
        );
        let error = store
            .grant(&request("denkhaus/work#1", run))
            .await
            .unwrap_err();
        assert!(
            matches!(error, Error::WorkItemLocked(ref key) if key == "denkhaus/work#1"),
            "the grant door refuses the locked item: {error}"
        );

        // An unlocked item in the same project grants normally: the door
        // is per item, never a project-wide stop. A second run does the
        // granting — one run holds one claim, so `run` stays free for
        // the unlock re-grant below.
        let other_run = fabro_types::RunId::new();
        store
            .grant(&request("denkhaus/work#2", other_run))
            .await
            .unwrap();

        store.unlock_item("fabro", "denkhaus/work#1").await.unwrap();
        assert!(
            store.locked_items("fabro").await.unwrap().is_empty(),
            "the unlock lifts the lock"
        );
        let GrantOutcome::Granted(claim) =
            store.grant(&request("denkhaus/work#1", run)).await.unwrap()
        else {
            panic!("the unlocked item grants again");
        };
        assert_eq!(claim.item_key, "denkhaus/work#1");
    }

    /// The lock refuses to land on a claimed item — naming the live
    /// claim — and the holding run's grant repeat stays `AlreadyHeld`
    /// (work#1420: the lock never changes an already-claimed run).
    #[tokio::test]
    async fn a_lock_refuses_a_claimed_item_and_held_grants_stay_alreadyheld() {
        let (_directory, store) = store().await;
        let run = fabro_types::RunId::new();
        let GrantOutcome::Granted(claim) =
            store.grant(&request("denkhaus/work#1", run)).await.unwrap()
        else {
            panic!("grant must win");
        };
        // A lock refuses to land on a claimed item at all.
        let error = store
            .lock_item("fabro", "denkhaus/work#1")
            .await
            .unwrap_err();
        assert!(
            matches!(error, Error::WorkClaimConflict(ref message)
                if message.contains(&claim.claim_id) && message.contains("live claim")),
            "the lock refusal names the live claim: {error}"
        );

        // And the holding run's own grant repeat stays `AlreadyHeld` —
        // the lock door never converts an already-held grant into a
        // refusal, so a lock landing mid-run changes nothing for the
        // run that holds the item.
        store.lock_item("fabro", "denkhaus/work#9").await.unwrap();
        let outcome = store.grant(&request("denkhaus/work#1", run)).await.unwrap();
        assert!(
            matches!(outcome, GrantOutcome::AlreadyHeld(_)),
            "an already-held grant is untouched by the lock door: {outcome:?}"
        );
    }

    /// Re-locking keeps the first lock; unlocking an unlocked item is
    /// `false` — the caller's verdict, not an error (the unlink posture).
    #[tokio::test]
    async fn relock_keeps_the_first_and_unlock_reports_the_absent_row() {
        let (_directory, store) = store().await;
        store.lock_item("fabro", "denkhaus/work#1").await.unwrap();
        let first = store.item_lock("fabro", "denkhaus/work#1").await.unwrap();
        store.lock_item("fabro", "denkhaus/work#1").await.unwrap();
        assert_eq!(
            store.item_lock("fabro", "denkhaus/work#1").await.unwrap(),
            first,
            "a re-lock keeps the first lock"
        );
        assert!(
            !store.unlock_item("fabro", "denkhaus/work#2").await.unwrap(),
            "unlocking an unlocked item reports false"
        );
        assert!(
            store
                .item_lock("fabro", "denkhaus/work#2")
                .await
                .unwrap()
                .is_none(),
            "an unlocked item carries no lock"
        );
    }

    /// A lock is scoped to its project: the same item key in another
    /// project stays grantable (the key is only unique per project).
    #[tokio::test]
    async fn a_lock_is_scoped_to_its_project() {
        let (_directory, store) = store().await;
        let mut other = project();
        other.project_id = "other".to_string();
        other.target_repo = None;
        store.upsert_project(&other).await.unwrap();
        store.lock_item("fabro", "denkhaus/work#1").await.unwrap();
        assert!(
            store
                .item_lock("other", "denkhaus/work#1")
                .await
                .unwrap()
                .is_none(),
            "the other project's same-key item is unlocked"
        );
        let run = fabro_types::RunId::new();
        let outcome = store
            .grant(&GrantRequest {
                project_id: "other".to_string(),
                item_key:   "denkhaus/work#1".to_string(),
                run_id:     run,
                lane:       "loop".to_string(),
            })
            .await
            .unwrap();
        assert!(
            matches!(outcome, GrantOutcome::Granted(_)),
            "the other project's item grants: {outcome:?}"
        );
    }

    /// The merged signal's read (denkhaus/work#1298): the item's LATEST
    /// landed claim carrying a pull-request URL is the merged verdict.
    /// A landed claim without a PR URL and a released claim never match
    /// — a plain close stays a plain close.
    #[tokio::test]
    async fn landed_claim_with_pr_keeps_the_latest_and_skips_prless_and_released() {
        async fn grant_activate_await_and_land(
            store: &WorkStore,
            item: &str,
            pr_url: Option<&str>,
        ) -> crate::WorkClaim {
            let run = fabro_types::RunId::new();
            let GrantOutcome::Granted(claim) = store.grant(&request(item, run)).await.unwrap()
            else {
                panic!("grant must win");
            };
            store.activate(&claim.claim_id).await.unwrap();
            if let Some(pr_url) = pr_url {
                store.await_merge(&claim.claim_id, pr_url).await.unwrap();
            }
            store.land(&claim.claim_id, pr_url).await.unwrap()
        }

        let (_directory, store) = store().await;

        // A landed claim WITHOUT a PR URL is no merged signal.
        grant_activate_await_and_land(&store, "denkhaus/work#1", None).await;
        assert_eq!(
            store
                .landed_claim_with_pr_for_item("fabro", "denkhaus/work#1")
                .await
                .unwrap(),
            None,
            "a landed claim without a PR URL is a plain close, never merged"
        );

        // A released claim is no merged signal — even one that carried a
        // PR URL before the release took the item back (the transition
        // keeps the pr_url column; the landed-state filter excludes it).
        let released = {
            let run = fabro_types::RunId::new();
            let GrantOutcome::Granted(claim) =
                store.grant(&request("denkhaus/work#2", run)).await.unwrap()
            else {
                panic!("grant must win");
            };
            store.activate(&claim.claim_id).await.unwrap();
            store
                .await_merge(&claim.claim_id, "https://github.com/denkhaus/fabro/pull/7")
                .await
                .unwrap();
            store.release(&claim.claim_id, "stale basis").await.unwrap()
        };
        assert!(
            released.pr_url.is_some(),
            "fixture check: the release keeps the pr_url column"
        );
        assert_eq!(
            store
                .landed_claim_with_pr_for_item("fabro", "denkhaus/work#2")
                .await
                .unwrap(),
            None,
            "a released claim is no merged signal, whatever its PR column says"
        );

        // A landed claim WITH a PR URL is the merged signal, and the
        // LATEST landed claim wins when an item lands more than once.
        grant_activate_await_and_land(
            &store,
            "denkhaus/work#2",
            Some("https://github.com/denkhaus/fabro/pull/8"),
        )
        .await;
        let latest = store
            .landed_claim_with_pr_for_item("fabro", "denkhaus/work#2")
            .await
            .unwrap()
            .expect("the landed PR claim is the merged signal");
        assert_eq!(
            latest.pr_url.as_deref(),
            Some("https://github.com/denkhaus/fabro/pull/8"),
            "the landed claim's PR URL is the merged signal"
        );
        grant_activate_await_and_land(
            &store,
            "denkhaus/work#2",
            Some("https://github.com/denkhaus/fabro/pull/9"),
        )
        .await;
        let latest = store
            .landed_claim_with_pr_for_item("fabro", "denkhaus/work#2")
            .await
            .unwrap()
            .expect("the latest landed PR claim wins");
        assert_eq!(
            latest.pr_url.as_deref(),
            Some("https://github.com/denkhaus/fabro/pull/9"),
            "the latest landed claim is the merged signal"
        );
    }

    #[tokio::test]
    async fn events_record_every_transition() {
        let (_directory, store) = store().await;
        let run_id = fabro_types::RunId::new();
        let GrantOutcome::Granted(claim) = store
            .grant(&request("denkhaus/work#1", run_id))
            .await
            .unwrap()
        else {
            panic!("first grant must win");
        };
        store.activate(&claim.claim_id).await.unwrap();
        store
            .await_merge(&claim.claim_id, "https://github.com/denkhaus/fabro/pull/1")
            .await
            .unwrap();
        store.land(&claim.claim_id, None).await.unwrap();

        let events = store.events(&claim.claim_id).await.unwrap();
        assert_eq!(events.len(), 4);
        assert_eq!(events[0].from_state, None);
        assert_eq!(events[0].to_state, ClaimState::Granted);
        assert_eq!(events[1].from_state, Some(ClaimState::Granted));
        assert_eq!(events[1].to_state, ClaimState::Active);
        assert_eq!(events[2].to_state, ClaimState::AwaitingMerge);
        assert_eq!(events[3].to_state, ClaimState::Landed);
        assert!(events.iter().all(|event| event.run_id == run_id));
    }

    #[tokio::test]
    async fn a_never_activated_claim_can_move_to_awaiting_merge() {
        // denkhaus/work#2055: the reconciler's terminal arm settles a
        // GRANTED claim whose run completed with a pull request — the
        // resumed-completion shape, where the claim never activated
        // (the run parked before its first use). The transition is the
        // heal; the pre-fix state machine rejected it and the claim
        // stayed granted past the run's exit.
        let (_directory, store) = store().await;
        let run_id = fabro_types::RunId::new();
        let GrantOutcome::Granted(claim) = store
            .grant(&request("denkhaus/work#1", run_id))
            .await
            .unwrap()
        else {
            panic!("first grant must win");
        };
        let settled = store
            .await_merge(&claim.claim_id, "https://github.com/denkhaus/fabro/pull/1")
            .await
            .unwrap();
        assert_eq!(settled.state, ClaimState::AwaitingMerge);
        assert_eq!(
            settled.pr_url.as_deref(),
            Some("https://github.com/denkhaus/fabro/pull/1")
        );
    }

    #[tokio::test]
    async fn invalid_transition_is_rejected() {
        let (_directory, store) = store().await;
        let run_id = fabro_types::RunId::new();
        let GrantOutcome::Granted(claim) = store
            .grant(&request("denkhaus/work#1", run_id))
            .await
            .unwrap()
        else {
            panic!("first grant must win");
        };
        // A terminal state never yields the claim back to the pool.
        store.release(&claim.claim_id, "test").await.unwrap();
        let error = store
            .await_merge(&claim.claim_id, "https://github.com/denkhaus/fabro/pull/1")
            .await
            .unwrap_err();
        assert!(matches!(error, Error::InvalidClaimTransition {
            from: ClaimState::Released,
            to:   ClaimState::AwaitingMerge,
        }));
    }

    #[tokio::test]
    async fn grant_requires_a_configured_project() {
        let (_directory, store) = store().await;
        let error = store
            .grant(&GrantRequest {
                project_id: "missing".to_string(),
                item_key:   "denkhaus/work#1".to_string(),
                run_id:     fabro_types::RunId::new(),
                lane:       "loop".to_string(),
            })
            .await
            .unwrap_err();
        assert!(matches!(error, Error::WorkProjectNotFound(project) if project == "missing"));
    }

    #[tokio::test]
    async fn release_run_frees_every_claim_of_the_run() {
        let (_directory, store) = store().await;
        let run_id = fabro_types::RunId::new();
        let GrantOutcome::Granted(claim) = store
            .grant(&request("denkhaus/work#1", run_id))
            .await
            .unwrap()
        else {
            panic!("first grant must win");
        };
        let released = store.release_run(&run_id, "run failed").await.unwrap();
        assert_eq!(released.len(), 1);
        assert_eq!(released[0].claim_id, claim.claim_id);
        assert!(store.active_claim_for_run(&run_id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn observation_links_are_idempotent_and_reverse_joinable() {
        let (_directory, store) = store().await;
        let run_id = fabro_types::RunId::new();
        let other_run = fabro_types::RunId::new();

        assert_eq!(
            store
                .link_observation("fabro", "denkhaus/work#7", &run_id, 3)
                .await
                .unwrap(),
            super::LinkOutcome::Linked
        );
        assert_eq!(
            store
                .link_observation("fabro", "denkhaus/work#7", &run_id, 3)
                .await
                .unwrap(),
            super::LinkOutcome::AlreadyLinked,
            "filing dedupes at the link: an already-linked pair never creates a second row"
        );
        store
            .link_observation("fabro", "denkhaus/work#8", &run_id, 5)
            .await
            .unwrap();
        store
            .link_observation("fabro", "denkhaus/work#8", &other_run, 1)
            .await
            .unwrap();

        let links = store
            .linked_items_for_observations("fabro", &[(run_id, 3), (run_id, 5), (other_run, 1)])
            .await
            .unwrap();
        let keys: Vec<(&str, fabro_types::RunId, u64)> = links
            .iter()
            .map(|link| (link.item_key.as_str(), link.run_id, link.seq))
            .collect();
        // Expected content from the fixture, ordered by the query's
        // documented rule (item, run, seq) — derived, not minted: two
        // same-millisecond ULIDs otherwise flip the expected order on a
        // coin flip (the pre-existing flake this replace fixed).
        let mut expected = vec![
            ("denkhaus/work#7", run_id, 3u64),
            ("denkhaus/work#8", other_run, 1),
            ("denkhaus/work#8", run_id, 5),
        ];
        expected.sort();
        assert_eq!(
            keys, expected,
            "the reverse join returns exactly the linked pairs, ordered deterministically"
        );
        assert!(
            store
                .linked_items_for_observations("fabro", &[(run_id, 99)])
                .await
                .unwrap()
                .is_empty(),
            "an unlinked observation resolves to no items"
        );
        assert!(
            store
                .linked_items_for_observations("fabro", &[])
                .await
                .unwrap()
                .is_empty(),
            "an empty observation set is a no-op, not an error"
        );

        // The per-run reverse join (the run detail observations table's
        // linked-item column, denkhaus/work#1098): exactly this run's
        // links, never another run's, ordered by (item, seq).
        let run_links = store.linked_items_for_run(&run_id).await.unwrap();
        let run_keys: Vec<(&str, u64)> = run_links
            .iter()
            .map(|link| (link.item_key.as_str(), link.seq))
            .collect();
        assert_eq!(
            run_keys,
            vec![("denkhaus/work#7", 3), ("denkhaus/work#8", 5)],
            "the per-run join returns only this run's links, ordered deterministically"
        );
        assert!(
            store
                .linked_items_for_run(&fabro_types::RunId::new())
                .await
                .unwrap()
                .is_empty(),
            "a run without links resolves to no items"
        );

        assert!(
            store
                .unlink_observation("fabro", "denkhaus/work#7", &run_id, 3)
                .await
                .unwrap(),
            "unlinking an existing link reports true"
        );
        assert!(
            !store
                .unlink_observation("fabro", "denkhaus/work#7", &run_id, 3)
                .await
                .unwrap(),
            "unlinking an absent link reports false, not an error"
        );
    }

    #[tokio::test]
    async fn runs_for_item_covers_the_whole_claim_history() {
        let (_directory, store) = store().await;
        let first_run = fabro_types::RunId::new();
        let second_run = fabro_types::RunId::new();
        let GrantOutcome::Granted(first) = store
            .grant(&request("denkhaus/work#1", first_run))
            .await
            .unwrap()
        else {
            panic!("first grant must win");
        };
        store.release(&first.claim_id, "run failed").await.unwrap();
        let GrantOutcome::Granted(_) = store
            .grant(&request("denkhaus/work#1", second_run))
            .await
            .unwrap()
        else {
            panic!("second grant must win after the release");
        };

        assert_eq!(
            store
                .runs_for_item("fabro", "denkhaus/work#1")
                .await
                .unwrap(),
            vec![first_run, second_run],
            "the radius resolves runs over the claim HISTORY: the released claim counts beside the live one"
        );
        assert!(
            store
                .runs_for_item("fabro", "denkhaus/work#404")
                .await
                .unwrap()
                .is_empty(),
            "an item nobody ever claimed resolves to no runs"
        );
    }

    #[tokio::test]
    async fn claims_for_item_covers_the_whole_history_oldest_first() {
        let (_directory, store) = store().await;
        let first_run = fabro_types::RunId::new();
        let second_run = fabro_types::RunId::new();
        let GrantOutcome::Granted(first) = store
            .grant(&request("denkhaus/work#1", first_run))
            .await
            .unwrap()
        else {
            panic!("first grant must win");
        };
        store.release(&first.claim_id, "run failed").await.unwrap();
        let GrantOutcome::Granted(second) = store
            .grant(&request("denkhaus/work#1", second_run))
            .await
            .unwrap()
        else {
            panic!("second grant must win after the release");
        };
        store.activate(&second.claim_id).await.unwrap();

        let claims = store
            .claims_for_item("fabro", "denkhaus/work#1")
            .await
            .unwrap();
        let run_ids: Vec<_> = claims.iter().map(|claim| claim.run_id).collect();
        assert_eq!(
            run_ids,
            vec![first_run, second_run],
            "the fold's input rows are the WHOLE history, oldest first: the released lap \
             beside the live one"
        );
        assert_eq!(claims[0].state, ClaimState::Released);
        assert_eq!(claims[1].state, ClaimState::Active);
        assert!(
            store
                .claims_for_item("fabro", "denkhaus/work#404")
                .await
                .unwrap()
                .is_empty(),
            "an item nobody ever claimed has no fold rows"
        );
    }

    #[tokio::test]
    async fn release_orphans_keeps_live_runs_and_releases_the_rest() {
        let (_directory, store) = store().await;
        let stale_run = fabro_types::RunId::new();
        let live_run = fabro_types::RunId::new();
        let stale = store
            .grant(&request("denkhaus/work#1", stale_run))
            .await
            .unwrap();
        let live = store
            .grant(&request("denkhaus/work#2", live_run))
            .await
            .unwrap();
        let (GrantOutcome::Granted(stale), GrantOutcome::Granted(live)) = (stale, live) else {
            panic!("both grants must win");
        };

        let released = store
            .release_orphans(
                "fabro",
                &[live_run],
                chrono::Utc::now() + Duration::seconds(1),
                "orphan",
            )
            .await
            .unwrap();
        assert_eq!(released.len(), 1);
        assert_eq!(released[0].claim_id, stale.claim_id);
        assert_eq!(
            store.claim(&live.claim_id).await.unwrap().unwrap().state,
            ClaimState::Granted
        );
    }

    #[tokio::test]
    async fn outbox_is_idempotent_and_retries() {
        let (_directory, store) = store().await;
        let now = chrono::Utc::now();
        store
            .enqueue("claim.projected", serde_json::json!({"a": 1}), "key")
            .await
            .unwrap();
        store
            .enqueue("claim.projected", serde_json::json!({"a": 2}), "key")
            .await
            .unwrap();
        let due = store.due(now + Duration::seconds(1), 10).await.unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].payload, serde_json::json!({"a": 1}));

        store
            .fail(&due[0].id, "github down", now + Duration::seconds(5))
            .await
            .unwrap();
        let entry = store.outbox_entry(&due[0].id).await.unwrap().unwrap();
        assert_eq!(entry.attempts, 1);
        assert_eq!(entry.last_error.as_deref(), Some("github down"));
        assert!(
            store
                .due(now + Duration::seconds(2), 10)
                .await
                .unwrap()
                .is_empty()
        );

        store.complete(&due[0].id, None).await.unwrap();
        assert!(
            store
                .due(now + Duration::seconds(10), 10)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(matches!(
            store.complete(&due[0].id, None).await.unwrap_err(),
            Error::WorkOutboxEntryNotFound(_)
        ));
    }

    /// A projected claim with one due outbox job, the shape every
    /// marker test starts from.
    async fn claim_with_due_job(store: &WorkStore, item: &str) -> (WorkClaim, String) {
        let claim = live_claim(store, item, fabro_types::RunId::new()).await;
        let due = store
            .due(Utc::now() + Duration::seconds(1), 10)
            .await
            .unwrap();
        assert_eq!(due.len(), 1, "the grant enqueued one projection job");
        (claim, due[0].id.clone())
    }

    /// denkhaus/work#1857: completing a projection job writes the claim's
    /// marker in the SAME transaction, and the markers are exclusive.
    #[tokio::test]
    async fn completing_a_projection_job_marks_the_claim_in_the_same_transaction() {
        let (_directory, store) = store().await;
        let (claim, job) = claim_with_due_job(&store, "denkhaus/work#1857p").await;
        assert_eq!(
            claim.label_projected_at, None,
            "a fresh claim carries no marker"
        );

        // The markers are millisecond columns: compare at that precision.
        let before = millis(Utc::now());
        store
            .complete(&job, Some(ProjectionMarker::LabelProjected))
            .await
            .unwrap();
        let marked = store.claim(&claim.claim_id).await.unwrap().unwrap();
        let projected_at = marked
            .label_projected_at
            .expect("the job's completion wrote the marker");
        assert!(
            projected_at >= before,
            "the marker is the completion instant"
        );
        assert_eq!(marked.label_cleared_at, None);
        assert!(
            store
                .outbox_entry(&job)
                .await
                .unwrap()
                .unwrap()
                .completed_at
                .is_some(),
            "the job completed"
        );

        // The clear marker replaces the projection marker.
        store
            .mark_label_cleared(&claim.claim_id, before + Duration::seconds(1))
            .await
            .unwrap();
        let cleared = store.claim(&claim.claim_id).await.unwrap().unwrap();
        assert_eq!(
            cleared.label_cleared_at,
            Some(before + Duration::seconds(1))
        );
        assert_eq!(
            cleared.label_projected_at, None,
            "the markers are exclusive"
        );

        // ...and a projection clears the clear marker again.
        store
            .mark_label_projected(&claim.claim_id, before + Duration::seconds(2))
            .await
            .unwrap();
        let reprojected = store.claim(&claim.claim_id).await.unwrap().unwrap();
        assert_eq!(reprojected.label_cleared_at, None);
        assert_eq!(
            reprojected.label_projected_at,
            Some(before + Duration::seconds(2))
        );
    }

    /// A completed job without a marker (an unknown kind, a gone claim
    /// row) leaves the claim's markers untouched; a marker for a claim
    /// row that is gone completes the job without failing.
    #[tokio::test]
    async fn a_job_without_a_marker_or_a_claim_completes_without_writing_one() {
        let (_directory, store) = store().await;
        let (claim, job) = claim_with_due_job(&store, "denkhaus/work#1857q").await;
        store.complete(&job, None).await.unwrap();
        let untouched = store.claim(&claim.claim_id).await.unwrap().unwrap();
        assert_eq!(untouched.label_projected_at, None);
        assert_eq!(untouched.label_cleared_at, None);

        store
            .enqueue(
                "claim.projected",
                serde_json::json!({"claim_id": "gone-claim"}),
                "claim-projected:gone",
            )
            .await
            .unwrap();
        let orphan = store
            .due(Utc::now() + Duration::seconds(1), 10)
            .await
            .unwrap()[0]
            .id
            .clone();
        store
            .complete(&orphan, Some(ProjectionMarker::LabelCleared))
            .await
            .unwrap();
        assert!(
            store
                .outbox_entry(&orphan)
                .await
                .unwrap()
                .unwrap()
                .completed_at
                .is_some(),
            "a gone claim row never blocks the completion"
        );
    }

    /// A marker for a claim row that does not exist is an error, never a
    /// silent skip (denkhaus/work#1857): a write-through door must learn
    /// that its marker did not land.
    #[tokio::test]
    async fn marking_a_missing_claim_fails_instead_of_skipping() {
        let (_directory, store) = store().await;
        let now = Utc::now();
        assert!(matches!(
            store
                .mark_label_projected("missing", now)
                .await
                .unwrap_err(),
            Error::WorkClaimNotFound(_)
        ));
        assert!(matches!(
            store.mark_label_cleared("missing", now).await.unwrap_err(),
            Error::WorkClaimNotFound(_)
        ));
    }

    /// The clear-marker read the reconciler's label GC schedules on: the
    /// newest clear of the project's claims, `None` before any.
    #[tokio::test]
    async fn the_latest_clear_of_a_project_is_none_until_a_clear_is_recorded() {
        let (_directory, store) = store().await;
        assert_eq!(store.latest_label_cleared("fabro").await.unwrap(), None);

        let first = live_claim(&store, "denkhaus/work#1857r", fabro_types::RunId::new()).await;
        let at = millis(Utc::now() - Duration::minutes(5));
        store.mark_label_cleared(&first.claim_id, at).await.unwrap();
        assert_eq!(store.latest_label_cleared("fabro").await.unwrap(), Some(at));

        let second = live_claim(&store, "denkhaus/work#1857s", fabro_types::RunId::new()).await;
        let later = at + Duration::minutes(1);
        store
            .mark_label_cleared(&second.claim_id, later)
            .await
            .unwrap();
        assert_eq!(
            store.latest_label_cleared("fabro").await.unwrap(),
            Some(later)
        );
        assert_eq!(
            store.latest_label_cleared("other-project").await.unwrap(),
            None,
            "the read is scoped to the project"
        );
    }

    /// A foreign connection with its own short busy budget, opened on the
    /// store's database file.
    async fn foreign_connection(path: &std::path::Path) -> SqliteConnection {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .busy_timeout(std::time::Duration::from_millis(150));
        SqliteConnection::connect_with(&options)
            .await
            .expect("foreign connection opens")
    }

    /// fabro-9166, mechanism level: under WAL a deferred transaction whose
    /// read snapshot a foreign commit invalidates fails its write upgrade
    /// with `SQLITE_BUSY` immediately — `busy_timeout` never applies. This
    /// is the exact failure the production release path hit while run-store
    /// batches committed on the same file.
    #[tokio::test]
    async fn deferred_read_then_foreign_commit_breaks_the_write_upgrade() {
        let (directory, store) = store().await;
        let run_id = fabro_types::RunId::new();
        assert!(matches!(
            store.grant(&request("item-1", run_id)).await,
            Ok(GrantOutcome::Granted(_))
        ));
        // Close the store's connections and WAIT for them: a bare `drop`
        // closes the pool on a background task, and the last close
        // checkpoints and tears down the WAL — a foreign reader taking its
        // first read in that window gets an immediate `database is locked`
        // that no busy timeout covers (7 of 20 alone runs on a loaded host).
        store.pool.close().await;
        drop(store);
        let path = directory.path().join("fabro.sqlite3");

        let mut reader = foreign_connection(&path).await;
        let mut writer = foreign_connection(&path).await;

        // The deferred transaction takes a read snapshot.
        let mut reader_tx = reader.begin().await.expect("deferred begin");
        let _: (i64,) = sqlx::query_as("SELECT count(*) FROM work_claims")
            .fetch_one(&mut *reader_tx)
            .await
            .expect("read inside deferred tx");

        // A foreign commit advances the WAL past that snapshot.
        sqlx::query("UPDATE work_projects SET display_name = 'foreign write'")
            .execute(&mut writer)
            .await
            .expect("foreign commit");

        // The read-then-write upgrade must fail: the snapshot is stale.
        let upgrade = sqlx::query("UPDATE work_claims SET updated_at_ms = updated_at_ms")
            .execute(&mut *reader_tx)
            .await;
        assert!(
            upgrade.is_err(),
            "the stale-snapshot write upgrade is exactly the failure the \
             store must avoid by beginning write transactions IMMEDIATE"
        );
    }

    /// fabro-9166, fix level: an open store write transaction excludes
    /// foreign writers from BEGIN, not just from its first write. Mutation
    /// proof: with a deferred begin the probe write succeeds while the
    /// store transaction is between its read and write, and this
    /// assertion fails.
    #[tokio::test]
    async fn write_transactions_exclude_foreign_writers_from_begin() {
        let (directory, store) = store().await;
        let run_id = fabro_types::RunId::new();
        assert!(matches!(
            store.grant(&request("item-1", run_id)).await,
            Ok(GrantOutcome::Granted(_))
        ));

        let mut tx = store.begin_write().await.expect("write tx begins");
        let _: (i64,) = sqlx::query_as("SELECT count(*) FROM work_claims")
            .fetch_one(&mut *tx)
            .await
            .expect("read inside write tx");

        let path = directory.path().join("fabro.sqlite3");
        let mut probe = foreign_connection(&path).await;
        let blocked = sqlx::query("UPDATE work_projects SET display_name = 'probe write'")
            .execute(&mut probe)
            .await;
        assert!(
            blocked.is_err(),
            "an open store write transaction must hold the write lock — a \
             foreign writer slipping in front of its first write is the \
             stale-snapshot window"
        );
        tx.commit().await.expect("commit");

        // With the transaction committed the foreign writer proceeds.
        sqlx::query("UPDATE work_projects SET display_name = 'after commit'")
            .execute(&mut probe)
            .await
            .expect("foreign write after commit");
    }

    /// A second project in the fixture store, so a deletion can prove it
    /// leaves its neighbours alone.
    async fn seed_neighbour(store: &WorkStore) {
        let mut neighbour = project();
        neighbour.project_id = "neighbour".to_string();
        store.upsert_project(&neighbour).await.unwrap();
    }

    /// A claim that reached a terminal state (granted, then released)
    /// on `item`, with the released row left in the ledger as history.
    async fn released_claim(store: &WorkStore, item: &str, run_id: fabro_types::RunId) {
        let claim = live_claim(store, item, run_id).await;
        store
            .release(&claim.claim_id, "test history")
            .await
            .unwrap();
    }

    /// The one forge item the view fixture materializes.
    fn view_item() -> crate::WorkItem {
        crate::WorkItem {
            item_key:   "denkhaus/work#1".to_string(),
            title:      "Item".to_string(),
            body:       String::new(),
            state:      "open".to_string(),
            labels:     vec![],
            priority:   2,
            url:        "https://github.com/denkhaus/work/issues/1".to_string(),
            updated_at: None,
            created_at: None,
            closed_at:  None,
        }
    }

    /// The delete door refuses, fail-closed, while any claim still holds
    /// an item: granted and awaiting_merge alike. Nothing moves when it
    /// refuses — the record and the claim stay as they were.
    #[tokio::test]
    async fn delete_project_refuses_while_a_claim_is_live() {
        let (_directory, store) = store().await;
        let live = fabro_types::RunId::new();
        let live = live_claim(&store, "denkhaus/work#1", live).await;
        released_claim(&store, "denkhaus/work#2", fabro_types::RunId::new()).await;

        let error = store
            .delete_project("fabro")
            .await
            .expect_err("a live claim refuses the deletion");
        assert!(
            matches!(
                &error,
                Error::WorkProjectHasLiveClaims {
                    project_id,
                    count: 1
                } if project_id == "fabro"
            ),
            "the refusal names the project and the live count — the released row is history,              not a hold: {error:?}"
        );
        assert!(store.project("fabro").await.unwrap().is_some());
        assert_eq!(
            store.active_claims("fabro").await.unwrap(),
            vec![live.clone()],
            "the live claim is untouched"
        );

        // The other holding state: a claim waiting on a pull request
        // still holds its item, so it refuses the deletion too.
        store.release(&live.claim_id, "test").await.unwrap();
        let merged = live_claim(&store, "denkhaus/work#1", fabro_types::RunId::new()).await;
        store.activate(&merged.claim_id).await.unwrap();
        store
            .await_merge(&merged.claim_id, "https://github.com/denkhaus/fabro/pull/1")
            .await
            .unwrap();
        assert!(
            matches!(
                store.delete_project("fabro").await,
                Err(Error::WorkProjectHasLiveClaims { count: 1, .. })
            ),
            "awaiting_merge holds the item like granted does"
        );
    }

    /// The delete door removes the project record, every project-scoped
    /// table, and the terminal claim history — and nothing of a
    /// neighbouring project. A second call finds nothing to delete.
    #[tokio::test]
    async fn delete_project_removes_the_record_its_view_and_its_history() {
        let (_directory, store) = store().await;
        let views = crate::WorkItemViewStore::new(store.clone_pool_for_test());
        seed_neighbour(&store).await;
        let history_run = fabro_types::RunId::new();
        released_claim(&store, "denkhaus/work#1", history_run).await;
        let history = store
            .claims_for_item("fabro", "denkhaus/work#1")
            .await
            .unwrap()
            .remove(0);
        store.lock_item("fabro", "denkhaus/work#3").await.unwrap();
        store
            .link_observation("fabro", "denkhaus/work#1", &history_run, 4)
            .await
            .unwrap();
        views.put("fabro", &view_item()).await.unwrap();
        views
            .record_universe("fabro", &["denkhaus/work#1".to_string()])
            .await
            .unwrap();
        store
            .grant(&GrantRequest {
                project_id: "neighbour".to_string(),
                item_key:   "denkhaus/work#9".to_string(),
                run_id:     fabro_types::RunId::new(),
                lane:       "loop".to_string(),
            })
            .await
            .unwrap();
        assert!(
            store
                .due(Utc::now(), 100)
                .await
                .unwrap()
                .iter()
                .any(|entry| entry.payload["claim_id"] == history.claim_id),
            "the fixture leaves a pending outbox entry behind for the history claim"
        );

        let deletion = store
            .delete_project("fabro")
            .await
            .expect("no live claim: the deletion succeeds")
            .expect("the project exists");

        assert_eq!(
            deletion,
            ProjectDeletion {
                claims: 1,
                links:  vec![(history_run, 4)],
            },
            "the deletion reports what it removed"
        );
        assert!(store.project("fabro").await.unwrap().is_none());
        assert!(store.project("neighbour").await.unwrap().is_some());
        assert!(
            store.claim(&history.claim_id).await.unwrap().is_none(),
            "the terminal claim history goes with the project"
        );
        assert!(store.events(&history.claim_id).await.unwrap().is_empty());
        assert!(
            store
                .item_lock("fabro", "denkhaus/work#3")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .linked_items_for_run(&history_run)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            views
                .get("fabro", "denkhaus/work#1")
                .await
                .unwrap()
                .is_none()
        );
        assert!(views.universe("fabro").await.unwrap().is_empty());
        assert!(
            store
                .due(Utc::now(), 100)
                .await
                .unwrap()
                .iter()
                .all(|entry| entry.payload["claim_id"] != history.claim_id),
            "the deleted claims' pending outbox entries go too"
        );
        assert_eq!(
            store.active_claims("neighbour").await.unwrap().len(),
            1,
            "the neighbouring project's ledger stands"
        );
        assert_eq!(
            store.delete_project("fabro").await.unwrap(),
            None,
            "a second deletion finds nothing"
        );
    }
}
