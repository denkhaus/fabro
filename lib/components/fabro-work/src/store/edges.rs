//! The native Blocked-By dependency edges (denkhaus/work#1682,
//! ADR-0059): the `work_item_edges` side table — assignment state
//! fabro owns, the forge never sees. While the blocking item is open,
//! the blocked item is not claimable (the pool skips it, the grant
//! door refuses it; the close door stays free). Cycles are refused at
//! creation, so the graph is a DAG by construction; the refresh door
//! backfills exact Blocked-By: body trailers idempotently.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::Row as _;

use super::WorkStore;
use crate::{Error, Result};

/// One Blocked-By dependency edge (denkhaus/work#1682): while the
/// blocking item is open, the blocked item is not claimable (the
/// claim pool skips it, the grant door refuses it). Enforcement is
/// hard on CLAIM only — the close door stays free (operator decision
/// 2026-12-07; ADR-0038's closure radius already governs closure).
/// Like the operator lock, the edge is assignment state in fabro's
/// database — the forge never sees it. A closed blocker makes the
/// edge inert; it is never auto-removed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkItemEdge {
    pub project_id:   String,
    pub blocked_key:  String,
    /// The item that blocks `blocked_key` — the dependency, not the
    /// dependent.
    pub blocking_key: String,
    pub created_at:   DateTime<Utc>,
}

/// The outcome of adding one dependency edge: a fresh edge, or the
/// edge already existed (idempotent re-add, the unlink posture).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddEdgeOutcome {
    Added,
    Duplicate,
}

impl WorkStore {
    /// Add one Blocked-By edge (denkhaus/work#1682): `blocked_key` is
    /// not claimable while `blocking_key` is open (the pool skips it,
    /// the grant door refuses it); the close door stays free. The
    /// refresh door backfills these edges from exact Blocked-By: body
    /// trailers, idempotently. Refused when the edge would close a
    /// dependency cycle (the store walks the project's edge set first,
    /// so the graph stays a DAG) or when it names an item as its own
    /// blocker. The blocked item's live claims are untouched: the edge
    /// governs FUTURE grants, not a claim a run already holds.
    pub async fn add_edge(
        &self,
        project_id: &str,
        blocked_key: &str,
        blocking_key: &str,
    ) -> Result<AddEdgeOutcome> {
        if self.project(project_id).await?.is_none() {
            return Err(Error::WorkProjectNotFound(project_id.to_string()));
        }
        if blocked_key == blocking_key {
            return Err(Error::WorkItemEdgeSelfLoop {
                item_key: blocked_key.to_string(),
            });
        }
        // Cycle gate: adding blocked → blocking closes a cycle exactly
        // when `blocking_key` is already (transitively) blocked by
        // `blocked_key` — a walk from the new blocker down the
        // blocked-by edges. Parent pointers rebuild the chain for the
        // refusal message.
        let edges = self.edges(project_id).await?;
        let mut blockers_of: HashMap<&str, Vec<&str>> = HashMap::new();
        for edge in &edges {
            blockers_of
                .entry(edge.blocked_key.as_str())
                .or_default()
                .push(edge.blocking_key.as_str());
        }
        let mut parent: HashMap<&str, &str> = HashMap::new();
        parent.insert(blocking_key, blocking_key);
        let mut queue = vec![blocking_key];
        while let Some(current) = queue.pop() {
            for &next in blockers_of.get(current).into_iter().flatten() {
                if parent.contains_key(next) {
                    continue;
                }
                parent.insert(next, current);
                if next == blocked_key {
                    // The chain reads from the new blocker down to the
                    // blocked item (A blocked-by B blocked-by … blocked-by
                    // C), so the walk's reversed steps are re-ordered
                    // before joining.
                    let mut chain = vec![blocking_key.to_string()];
                    let mut walked = Vec::new();
                    let mut step = blocked_key;
                    while step != blocking_key {
                        walked.push(step.to_string());
                        step = parent[step];
                    }
                    walked.reverse();
                    chain.extend(walked);
                    return Err(Error::WorkItemEdgeCycle {
                        blocked_key:  blocked_key.to_string(),
                        blocking_key: blocking_key.to_string(),
                        chain:        chain.join(" blocked-by "),
                    });
                }
                queue.push(next);
            }
        }
        let result = sqlx::query(
            r"
INSERT INTO work_item_edges (project_id, blocked_key, blocking_key, created_at_ms)
VALUES (?, ?, ?, ?)
ON CONFLICT (project_id, blocked_key, blocking_key) DO NOTHING
",
        )
        .bind(project_id)
        .bind(blocked_key)
        .bind(blocking_key)
        .bind(Utc::now().timestamp_millis())
        .execute(&self.pool)
        .await?;
        Ok(if result.rows_affected() > 0 {
            AddEdgeOutcome::Added
        } else {
            AddEdgeOutcome::Duplicate
        })
    }

    /// Remove one Blocked-By edge (denkhaus/work#1682). Removing an
    /// absent edge is `false`, not an error — the unlock/unlink posture.
    pub async fn remove_edge(
        &self,
        project_id: &str,
        blocked_key: &str,
        blocking_key: &str,
    ) -> Result<bool> {
        let result = sqlx::query(
            "DELETE FROM work_item_edges WHERE project_id = ? AND blocked_key = ? AND \
             blocking_key = ?",
        )
        .bind(project_id)
        .bind(blocked_key)
        .bind(blocking_key)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Every dependency edge of a project, ordered by blocked key then
    /// blocking key — the show/list overlays and the enforcement doors
    /// (claim pool, grant, close) all read this one set.
    pub async fn edges(&self, project_id: &str) -> Result<Vec<WorkItemEdge>> {
        let rows = sqlx::query(
            r"
SELECT project_id, blocked_key, blocking_key, created_at_ms
FROM work_item_edges
WHERE project_id = ?
ORDER BY blocked_key, blocking_key
",
        )
        .bind(project_id)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| {
                let created_at_ms = row.try_get::<i64, _>("created_at_ms")?;
                Ok(WorkItemEdge {
                    project_id:   row.try_get::<String, _>("project_id")?,
                    blocked_key:  row.try_get::<String, _>("blocked_key")?,
                    blocking_key: row.try_get::<String, _>("blocking_key")?,
                    created_at:   DateTime::from_timestamp_millis(created_at_ms).ok_or(
                        Error::InvalidStoredTimestamp {
                            record: "work item edge",
                            field:  "created_at_ms",
                            value:  created_at_ms,
                        },
                    )?,
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::GrantOutcome;
    use crate::store::test_support::*;

    /// THE DEPENDENCY-EDGE DOOR (denkhaus/work#1682): adding, reading
    /// back, idempotent re-add, and removal — the edge is assignment
    /// state the forge never sees.
    #[tokio::test]
    async fn edges_add_read_back_idempotently_and_remove() {
        let (_directory, store) = store().await;
        assert_eq!(
            store
                .add_edge("fabro", "denkhaus/work#2", "denkhaus/work#1")
                .await
                .unwrap(),
            AddEdgeOutcome::Added,
            "the first add wins"
        );
        assert_eq!(
            store
                .add_edge("fabro", "denkhaus/work#2", "denkhaus/work#1")
                .await
                .unwrap(),
            AddEdgeOutcome::Duplicate,
            "a re-add of the same edge is idempotent"
        );
        store
            .add_edge("fabro", "denkhaus/work#3", "denkhaus/work#1")
            .await
            .unwrap();
        let edges = store.edges("fabro").await.unwrap();
        assert_eq!(
            edges
                .iter()
                .map(|edge| (edge.blocked_key.as_str(), edge.blocking_key.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("denkhaus/work#2", "denkhaus/work#1"),
                ("denkhaus/work#3", "denkhaus/work#1"),
            ],
            "edges read back ordered by blocked key then blocking key"
        );
        assert!(
            edges[0].created_at <= chrono::Utc::now(),
            "an edge carries its creation time"
        );
        assert!(
            store
                .remove_edge("fabro", "denkhaus/work#2", "denkhaus/work#1")
                .await
                .unwrap(),
            "removing an existing edge reports true"
        );
        assert!(
            !store
                .remove_edge("fabro", "denkhaus/work#2", "denkhaus/work#1")
                .await
                .unwrap(),
            "removing an absent edge reports false, never errors"
        );
        assert_eq!(
            store.edges("fabro").await.unwrap().len(),
            1,
            "only the untouched edge remains"
        );
    }

    /// The edge set stays a DAG by construction: a self-edge and any
    /// cycle-closing edge are refused, and the refusal names the chain
    /// that closes the cycle.
    #[tokio::test]
    async fn edge_cycles_and_self_edges_are_refused_with_the_chain() {
        let (_directory, store) = store().await;
        let error = store
            .add_edge("fabro", "denkhaus/work#1", "denkhaus/work#1")
            .await
            .unwrap_err();
        assert!(
            matches!(error, Error::WorkItemEdgeSelfLoop { ref item_key } if item_key == "denkhaus/work#1"),
            "an item cannot block itself: {error}"
        );
        store
            .add_edge("fabro", "denkhaus/work#1", "denkhaus/work#2")
            .await
            .unwrap();
        let error = store
            .add_edge("fabro", "denkhaus/work#2", "denkhaus/work#1")
            .await
            .unwrap_err();
        assert!(
            matches!(error, Error::WorkItemEdgeCycle { ref chain, .. } if chain == "denkhaus/work#1 blocked-by denkhaus/work#2"),
            "the direct cycle is refused naming its chain: {error}"
        );
        // Transitive: A blocked-by B, B blocked-by C — closing with C
        // blocked-by A is refused with the walked chain.
        store
            .add_edge("fabro", "denkhaus/work#2", "denkhaus/work#3")
            .await
            .unwrap();
        let error = store
            .add_edge("fabro", "denkhaus/work#3", "denkhaus/work#1")
            .await
            .unwrap_err();
        assert!(
            matches!(error, Error::WorkItemEdgeCycle { ref chain, .. } if chain == "denkhaus/work#1 blocked-by denkhaus/work#2 blocked-by denkhaus/work#3"),
            "the transitive cycle is refused with the walked chain: {error}"
        );
    }

    /// An edge rides BESIDE a claim (the lock refuses one; the edge
    /// governs future grants and the close door, not the claim a run
    /// already holds), and the whole edge set dies with the project.
    #[tokio::test]
    async fn an_edge_rides_beside_claims_and_dies_with_the_project() {
        let (_directory, store) = store().await;
        let run = fabro_types::RunId::new();
        let GrantOutcome::Granted(claim) =
            store.grant(&request("denkhaus/work#1", run)).await.unwrap()
        else {
            panic!("grant must win");
        };
        store
            .add_edge("fabro", "denkhaus/work#1", "denkhaus/work#9")
            .await
            .expect("an edge lands on a claimed item — it governs future grants");
        assert_eq!(
            store.grant(&request("denkhaus/work#1", run)).await.unwrap(),
            GrantOutcome::AlreadyHeld(claim.clone()),
            "the store grant door is edge-blind: open-blocker enforcement is the \
             server door's layer (it alone can read item state)"
        );
        store.release(&claim.claim_id, "test").await.unwrap();
        let deletion = store.delete_project("fabro").await.unwrap();
        assert!(deletion.is_some(), "the project deletes once claimless");
        store.upsert_project(&project()).await.unwrap();
        assert!(
            store.edges("fabro").await.unwrap().is_empty(),
            "the project deletion removed every edge"
        );
    }
}
