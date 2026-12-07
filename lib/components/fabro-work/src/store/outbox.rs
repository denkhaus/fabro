//! The outbox aggregate of [`WorkStore`]: the durable tracker-projection
//! jobs and the claim label markers their completion proves
//! (denkhaus/work#1857).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::Row as _;
use sqlx::sqlite::SqliteRow;

use super::{WorkStore, optional_timestamp, timestamp_from_row};
use crate::{Error, Result};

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

impl WorkStore {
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

    pub(super) async fn enqueue_in_tx(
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

/// The markers are exclusive: proving one unproves the other.
const MARK_PROJECTED: &str = "UPDATE work_claims SET label_projected_at_ms = ?, label_cleared_at_ms = NULL \
     WHERE claim_id = ?";
const MARK_CLEARED: &str = "UPDATE work_claims SET label_cleared_at_ms = ?, label_projected_at_ms = NULL \
     WHERE claim_id = ?";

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

#[cfg(test)]
mod tests {
    use chrono::{Duration, Utc};

    use super::*;
    use crate::Error;
    use crate::store::test_support::*;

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
}
