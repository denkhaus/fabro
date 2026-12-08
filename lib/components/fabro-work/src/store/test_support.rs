//! Test-only fixtures shared by the `store/` aggregate test modules: the
//! migrated database, the seeded project, and the claim/outbox setup
//! helpers every aggregate's tests start from.

use chrono::{Duration, Utc};
use sqlx::Connection as _;
use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection};

use super::{GrantOutcome, GrantRequest, TransferRequest, WorkClaim, WorkProject, WorkStore};

#[cfg(test)]
impl WorkStore {
    /// Test-only: the store's pool, so a fixture can seat the view
    /// store over the same database.
    pub(super) fn clone_pool_for_test(&self) -> sqlx::SqlitePool {
        self.pool.clone()
    }
}

pub(super) fn project() -> WorkProject {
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

pub(super) async fn store() -> (tempfile::TempDir, WorkStore) {
    let directory = tempfile::tempdir().unwrap();
    let database = fabro_db::Database::connect(directory.path().join("fabro.sqlite3"))
        .await
        .unwrap();
    database.migrate().await.unwrap();
    let store = WorkStore::new(database.clone_pool());
    store.upsert_project(&project()).await.unwrap();
    (directory, store)
}

pub(super) fn request(item: &str, run_id: fabro_types::RunId) -> GrantRequest {
    GrantRequest {
        project_id: "fabro".to_string(),
        item_key: item.to_string(),
        run_id,
        lane: "loop".to_string(),
    }
}

pub(super) fn transfer_request(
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

pub(super) fn millis(at: chrono::DateTime<Utc>) -> chrono::DateTime<Utc> {
    chrono::DateTime::from_timestamp_millis(at.timestamp_millis()).expect("a valid instant")
}

/// The granted live claim of one item, panicking when absent.
pub(super) async fn live_claim(
    store: &WorkStore,
    item: &str,
    run_id: fabro_types::RunId,
) -> WorkClaim {
    match store.grant(&request(item, run_id)).await.unwrap() {
        GrantOutcome::Granted(claim) => claim,
        other => panic!("expected a grant for {item}, got {other:?}"),
    }
}

/// A projected claim with one due outbox job, the shape every
/// marker test starts from.
pub(super) async fn claim_with_due_job(store: &WorkStore, item: &str) -> (WorkClaim, String) {
    let claim = live_claim(store, item, fabro_types::RunId::new()).await;
    let due = store
        .due(Utc::now() + Duration::seconds(1), 10)
        .await
        .unwrap();
    assert_eq!(due.len(), 1, "the grant enqueued one projection job");
    (claim, due[0].id.clone())
}

/// A foreign connection with its own short busy budget, opened on the
/// store's database file.
pub(super) async fn foreign_connection(path: &std::path::Path) -> SqliteConnection {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .busy_timeout(std::time::Duration::from_millis(150));
    SqliteConnection::connect_with(&options)
        .await
        .expect("foreign connection opens")
}

/// A second project in the fixture store, so a deletion can prove it
/// leaves its neighbours alone.
pub(super) async fn seed_neighbour(store: &WorkStore) {
    let mut neighbour = project();
    neighbour.project_id = "neighbour".to_string();
    store.upsert_project(&neighbour).await.unwrap();
}

/// A claim that reached a terminal state (granted, then released)
/// on `item`, with the released row left in the ledger as history.
pub(super) async fn released_claim(store: &WorkStore, item: &str, run_id: fabro_types::RunId) {
    let claim = live_claim(store, item, run_id).await;
    store
        .release(&claim.claim_id, "test history")
        .await
        .unwrap();
}

/// The one forge item the view fixture materializes.
pub(super) fn view_item() -> crate::WorkItem {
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
