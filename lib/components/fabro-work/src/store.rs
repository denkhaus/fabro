//! The work store facade (ADR-0032): the [`WorkStore`] struct and the
//! helpers every aggregate shares. The write model itself lives in the
//! `store/` submodules, one file per aggregate:
//!
//! * [`projects`] — the project registry (`work_projects`).
//! * [`edges`] — the native Blocked-By dependency edges (`work_item_edges`).
//! * [`claims`] — the claim ledger, lifecycle, events, run/item locks.
//! * [`links`] — observation links and triage decisions.
//! * [`outbox`] — the projection outbox and the claim label markers.
//!
//! Forge-agnostic by construction: the store knows providers only as the
//! `tracker_provider` id string on a project plus a provider-stable
//! `item_key`. Which forge serves an item is the tracker port's business
//! (`crate::tracker`); this store owns assignment: a non-terminal claim is
//! unique per `(project, item)` and per run, so two runs can never both own
//! the same item, no matter which clone they read. The claim transaction
//! commits first; the tracker projection is a durable outbox job that
//! retries.

mod claims;
mod edges;
mod filed;
mod links;
mod outbox;
mod projects;
#[cfg(test)]
mod test_support;

use chrono::{DateTime, Utc};
pub use claims::{
    AWAITING_MERGE_ESCALATION_AFTER, ClaimState, DEFAULT_CLAIM_LABEL_PREFIX, GrantOutcome,
    GrantRequest, RunItemAssociation, TransferOutcome, TransferRefusal, TransferRequest, WorkClaim,
    WorkClaimEvent,
};
pub use edges::{AddEdgeOutcome, WorkItemEdge};
use fabro_types::RunId;
pub use filed::RunFiledItem;
pub use links::{LinkOutcome, ObservationDecision, ObservationLink};
pub use outbox::{ProjectionMarker, WorkOutboxEntry};
pub use projects::{ProjectDeletion, WorkProject};
use sqlx::sqlite::SqliteRow;
use sqlx::{Row as _, SqlitePool};

use crate::{Error, Result};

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
}

fn parse_run_id(value: &str) -> Result<RunId> {
    value
        .parse()
        .map_err(|err| Error::Other(format!("stored claim has an invalid run id: {err}")))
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
