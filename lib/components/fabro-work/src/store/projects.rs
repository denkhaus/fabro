//! The project registry aggregate of [`WorkStore`]: upsert, read, and the
//! fail-closed delete door (denkhaus/work#1832).

use std::collections::BTreeMap;

use chrono::Utc;
use fabro_types::RunId;
use serde::{Deserialize, Serialize};
use sqlx::Row as _;
use sqlx::sqlite::SqliteRow;

use super::{WorkStore, parse_run_id};
use crate::{Error, Result};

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

/// What [`WorkStore::delete_project`] removed: the claim rows (terminal
/// history) and the observation links, each named by the record's
/// `(run, seq)` identity so the caller can re-derive its triage state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectDeletion {
    pub claims: usize,
    pub links:  Vec<(RunId, u64)>,
}

impl WorkStore {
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
        sqlx::query("DELETE FROM work_item_edges WHERE project_id = ?")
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

#[cfg(test)]
mod tests {
    use chrono::Utc;

    use super::*;
    use crate::store::test_support::*;
    use crate::{Error, GrantRequest};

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
