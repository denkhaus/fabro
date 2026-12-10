//! The bench-roundtrip filings aggregate of [`WorkStore`]
//! (denkhaus/work#2023): the registry of work items a bench-originated
//! run filed through the worker create door, and the sweep state that
//! guarantees their cleanup.
//!
//! The workbench proof-ensure drives its probe roundtrip
//! (create → show → update → close) against the production tracker, so
//! an aborted probe leaves an open item behind in the production forge
//! (the live debris class: an open roundtrip item whose twin had to be
//! closed by hand). The create door records one row here for every item
//! a bench-labeled run files; the work reconciler's sweep closes the
//! item once the run is terminal — pass or fail — and marks the row
//! swept. Rows are bench-only by construction: a production run's
//! filings never reach this table.

use chrono::{DateTime, Utc};
use fabro_types::RunId;
use sqlx::Row as _;
use sqlx::sqlite::SqliteRow;

use super::{WorkStore, parse_run_id, timestamp_from_row};
use crate::Result;

/// One bench-roundtrip filing awaiting its sweep: the item a
/// bench-originated run filed, keyed by the run that filed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunFiledItem {
    pub project_id: String,
    pub item_key:   String,
    pub run_id:     RunId,
    pub filed_at:   DateTime<Utc>,
}

impl WorkStore {
    /// Record one bench-roundtrip filing (denkhaus/work#2023). Idempotent:
    /// the `(project, item, run)` triple dedupes at the row — a retried
    /// create door never doubles a filing. The row stays unswept until
    /// [`Self::mark_run_filed_swept`] settles it.
    pub async fn record_run_filed_item(
        &self,
        project_id: &str,
        item_key: &str,
        run_id: &RunId,
    ) -> Result<()> {
        sqlx::query(
            r"
INSERT INTO work_run_filed_items (project_id, item_key, run_id, filed_at_ms)
VALUES (?, ?, ?, ?)
ON CONFLICT (project_id, item_key, run_id) DO NOTHING
",
        )
        .bind(project_id)
        .bind(item_key)
        .bind(run_id.to_string())
        .bind(Utc::now().timestamp_millis())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// The project's unswept bench-roundtrip filings, ordered by filing
    /// time then item key (a deterministic sweep order; same-millisecond
    /// ULIDs never flip it).
    pub async fn unswept_run_filed_items(&self, project_id: &str) -> Result<Vec<RunFiledItem>> {
        let rows = sqlx::query(
            r"
SELECT project_id, item_key, run_id, filed_at_ms
FROM work_run_filed_items
WHERE project_id = ? AND swept_at_ms IS NULL
ORDER BY filed_at_ms, item_key
",
        )
        .bind(project_id)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(filed_item_from_row).collect()
    }

    /// Mark one filing swept: the sweep closed the item (or found it
    /// already closed, or dismissed a row whose run turned out not to be
    /// bench-originated). Idempotent — sweeping a swept row is a no-op.
    pub async fn mark_run_filed_swept(
        &self,
        project_id: &str,
        item_key: &str,
        run_id: &RunId,
        at: DateTime<Utc>,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE work_run_filed_items SET swept_at_ms = ? \
             WHERE project_id = ? AND item_key = ? AND run_id = ?",
        )
        .bind(at.timestamp_millis())
        .bind(project_id)
        .bind(item_key)
        .bind(run_id.to_string())
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

fn filed_item_from_row(row: &SqliteRow) -> Result<RunFiledItem> {
    let run_id: String = row.try_get("run_id")?;
    Ok(RunFiledItem {
        project_id: row.try_get("project_id")?,
        item_key:   row.try_get("item_key")?,
        run_id:     parse_run_id(&run_id)?,
        filed_at:   timestamp_from_row(row, "bench-roundtrip filing", "filed_at_ms")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::test_support::*;

    /// THE BENCH-ROUNDTRIP REGISTRY DOOR (denkhaus/work#2023): record,
    /// idempotent re-record, unswept read-back, sweep marking — the
    /// filing rows are sweep state the forge never sees.
    #[tokio::test]
    async fn run_filed_items_record_idempotently_and_sweep() {
        let (_directory, store) = store().await;
        let run_id = fabro_types::RunId::new();

        store
            .record_run_filed_item("fabro", "denkhaus/work#2017", &run_id)
            .await
            .unwrap();
        store
            .record_run_filed_item("fabro", "denkhaus/work#2017", &run_id)
            .await
            .unwrap();
        store
            .record_run_filed_item("fabro", "denkhaus/work#2013", &run_id)
            .await
            .unwrap();

        let unswept = store.unswept_run_filed_items("fabro").await.unwrap();
        let mut keys: Vec<String> = unswept.iter().map(|row| row.item_key.clone()).collect();
        keys.sort();
        assert_eq!(
            keys,
            vec![
                "denkhaus/work#2013".to_string(),
                "denkhaus/work#2017".to_string()
            ],
            "the re-record deduped at the row: exactly the two filings remain"
        );
        assert_eq!(unswept[0].run_id, run_id);
        assert!(unswept[0].filed_at <= Utc::now());

        let at = Utc::now();
        store
            .mark_run_filed_swept("fabro", "denkhaus/work#2017", &run_id, at)
            .await
            .unwrap();
        store
            .mark_run_filed_swept("fabro", "denkhaus/work#2017", &run_id, at)
            .await
            .unwrap();
        let unswept = store.unswept_run_filed_items("fabro").await.unwrap();
        assert_eq!(
            unswept
                .iter()
                .map(|row| row.item_key.as_str())
                .collect::<Vec<_>>(),
            vec!["denkhaus/work#2013"],
            "a swept row leaves the worklist, and re-sweeping is a no-op"
        );

        // Another project's filings never leak into the worklist.
        let mut other = project();
        other.project_id = "other".to_string();
        store.upsert_project(&other).await.unwrap();
        store
            .record_run_filed_item("other", "denkhaus/work#9", &run_id)
            .await
            .unwrap();
        assert_eq!(
            store.unswept_run_filed_items("fabro").await.unwrap().len(),
            1,
            "the worklist is scoped to its project"
        );
    }
}
