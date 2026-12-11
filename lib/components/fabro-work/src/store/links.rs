//! The observation aggregate of [`WorkStore`]: work-item ↔
//! observation-record links (ADR-0038) and triage decisions (ADR-0044).

use chrono::{DateTime, Utc};
use fabro_types::RunId;
use serde::{Deserialize, Serialize};
use sqlx::Row as _;
use sqlx::sqlite::SqliteRow;

use super::claims::{WorkClaim, claim_from_row};
use super::{WorkStore, parse_run_id, timestamp_from_row};
use crate::{Error, Result};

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

impl WorkStore {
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

    /// The project's DISTINCT linked item keys (denkhaus/work#2130):
    /// the reconciler's stale-mirror refresh set — every item a run's
    /// deletion verdict can read through a link, deduplicated at the
    /// link edge. Ordered deterministically.
    pub async fn distinct_linked_items(&self, project_id: &str) -> Result<Vec<String>> {
        let rows: Vec<(String,)> = sqlx::query_as(
            r"
SELECT DISTINCT item_key
FROM work_observation_links
WHERE project_id = ?
ORDER BY item_key
",
        )
        .bind(project_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|(item_key,)| item_key).collect())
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
             label_projected_at_ms, label_cleared_at_ms, merge_stall_escalated_at_ms \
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

#[cfg(test)]
mod tests {
    use crate::store::test_support::*;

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
}
