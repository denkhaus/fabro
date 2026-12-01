//! The delete door enforces deletion blockers on every path
//! (denkhaus/work#1843, ADR-0057). Each pin names one blocker, one door,
//! or one row family; the fixtures seed run rows and chain state through
//! the stores, never through a hand-written runtime file.

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Body;
use chrono::Utc;
use fabro_store::platform_records::ObservationTriageState;
use fabro_types::{PullRequestState, RunId, RunStatus};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use super::handler::deletion::{
    DeletionBlocker, DeletionFacts, PullRequestFact, deletion_blockers_of,
    evaluate_deletion_blockers,
};
use super::tests::test_app_state_with_isolated_storage;
use super::*;

const PROJECT: &str = "fabro";
const ITEM: &str = "denkhaus/work#1";

fn terminal_projection(run_id: RunId) -> fabro_types::RunProjection {
    let mut projection = fabro_types::RunProjection::new(
        "deletable fixture".to_string(),
        fabro_types::RunSpec {
            run_id,
            settings: fabro_types::WorkflowSettings::default(),
            graph: fabro_types::RunGraph::new("fixture"),
            graph_source: None,
            workflow_slug: None,
            workflow_version_id: None,
            target: None,
            automation: None,
            source_directory: None,
            labels: HashMap::default(),
            provenance: fabro_types::test_support::test_run_provenance(),
            definition_blob: None,
            spec_blob: None,
            git: None,
            fork_source_ref: None,
            admission: fabro_types::PetriAdmission::default(),
        },
        Utc::now(),
    );
    projection.status = RunStatus::Succeeded {
        reason: fabro_types::SuccessReason::Completed,
    };
    projection
}

/// Seeds a terminal run row (and its scratch dir) and returns its id.
async fn seed_run(state: &AppState, mutate: impl FnOnce(&mut fabro_types::RunProjection)) -> RunId {
    let run_id = RunId::new();
    let mut projection = terminal_projection(run_id);
    mutate(&mut projection);
    let pool = state.stores.run_summaries.pool();
    let mut tx = pool.begin().await.expect("seed tx");
    fabro_store::RunSummaryStore::write_petri_run_row_on_connection(&mut tx, &run_id, &projection)
        .await
        .expect("seed run row");
    tx.commit().await.expect("seed commit");
    let root = fabro_config::Storage::new(state.server_storage_dir())
        .run_scratch(&run_id)
        .root()
        .to_path_buf();
    tokio::fs::create_dir_all(&root).await.expect("scratch dir");
    run_id
}

async fn seed_project(state: &AppState) {
    state
        .work_store()
        .upsert_project(&fabro_work::WorkProject {
            project_id:               PROJECT.to_owned(),
            display_name:             "Fabro".to_owned(),
            tracker_provider:         "github".to_owned(),
            tracker_repo:             "denkhaus/work".to_owned(),
            target_repo:              None,
            project_label:            "project:fabro".to_owned(),
            lane_labels:              std::collections::BTreeMap::new(),
            claim_label_prefix:       "fabro:run:".to_owned(),
            claim_comment_enabled:    false,
            backpressure_open_pr_cap: 0,
        })
        .await
        .expect("seed project");
}

async fn seed_observation(state: &AppState, run_id: &RunId) -> u64 {
    state
        .stores
        .run_summaries
        .platform_records()
        .append(
            run_id,
            &fabro_store::platform_records::PlatformRecord::ObservationRecorded(
                fabro_store::platform_records::ObservationRecordedRecord {
                    category:  fabro_types::ObservationCategory::Painpoint,
                    text:      "seeded observation".to_string(),
                    execution: 0,
                    firing:    1,
                },
            ),
            None,
        )
        .await
        .expect("seed observation")
        .seq
}

async fn seed_link(state: &AppState, run_id: &RunId, seq: u64, item: &str) {
    state
        .work_store()
        .link_observation(PROJECT, item, run_id, seq)
        .await
        .expect("seed link");
}

/// A settled record: a link to a closed item whose state the
/// materialized view holds.
async fn seed_closed_item(state: &AppState, item: &str) {
    state
        .stores
        .work_item_views
        .put(PROJECT, &fabro_work::WorkItem {
            item_key:   item.to_string(),
            title:      "closed item".to_string(),
            body:       String::new(),
            state:      "closed".to_string(),
            labels:     Vec::new(),
            priority:   0,
            url:        format!("https://github.com/{item}"),
            updated_at: None,
            created_at: None,
            closed_at:  Some(Utc::now()),
        })
        .await
        .expect("seed item view");
}

async fn seed_open_item(state: &AppState, item: &str) {
    state
        .stores
        .work_item_views
        .put(PROJECT, &fabro_work::WorkItem {
            item_key:   item.to_string(),
            title:      "open item".to_string(),
            body:       String::new(),
            state:      "open".to_string(),
            labels:     Vec::new(),
            priority:   0,
            url:        format!("https://github.com/{item}"),
            updated_at: None,
            created_at: None,
            closed_at:  None,
        })
        .await
        .expect("seed item view");
}

/// The link door's re-derivation: a linked record materializes `filed`
/// until its items close (the write doors do this on every link).
async fn settle_record(state: &AppState, run_id: &RunId, seq: u64) {
    state
        .stores
        .run_summaries
        .platform_records()
        .materialize_observation_triage(
            run_id,
            seq,
            fabro_store::platform_records::ObservationTriageState::Filed,
        )
        .await
        .expect("materialize filed");
}

async fn seed_claim(state: &AppState, run_id: &RunId, item: &str) -> String {
    let outcome = state
        .work_store()
        .grant(&fabro_work::GrantRequest {
            project_id: PROJECT.to_string(),
            item_key:   item.to_string(),
            run_id:     *run_id,
            lane:       "build".to_string(),
        })
        .await
        .expect("seed claim");
    match outcome {
        fabro_work::GrantOutcome::Granted(claim) | fabro_work::GrantOutcome::AlreadyHeld(claim) => {
            claim.claim_id
        }
        fabro_work::GrantOutcome::Conflict(_) => panic!("the fixture item must be free"),
    }
}

async fn seed_released_claim(state: &AppState, run_id: &RunId, item: &str) -> String {
    let claim_id = seed_claim(state, run_id, item).await;
    state
        .work_store()
        .release(&claim_id, "run terminal")
        .await
        .expect("release the claim");
    claim_id
}

async fn run_exists(state: &AppState, run_id: &RunId) -> bool {
    state
        .stores
        .run_summaries
        .get(run_id, Utc::now())
        .await
        .expect("run read")
        .is_some()
}

async fn delete(
    app: &axum::Router,
    run_id: &RunId,
    force: bool,
) -> (axum::http::StatusCode, Value) {
    let query = if force { "?force=true" } else { "" };
    let request = axum::http::Request::builder()
        .method("DELETE")
        .uri(api(&format!("/runs/{run_id}{query}")))
        .body(Body::empty())
        .expect("request");
    let response = app.clone().oneshot(request).await.expect("response");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, body)
}

async fn batch_delete(app: &axum::Router, run_id: &RunId, force: bool) -> Value {
    let request = axum::http::Request::builder()
        .method("POST")
        .uri(api("/runs/delete"))
        .header("content-type", "application/json")
        .body(Body::from(
            json!({ "run_ids": [run_id.to_string()], "force": force }).to_string(),
        ))
        .expect("request");
    let response = app.clone().oneshot(request).await.expect("response");
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    serde_json::from_slice(&bytes).expect("batch json")
}

fn blockers(body: &Value) -> Vec<String> {
    body["errors"][0]["meta"]["deletion_blockers"]
        .as_array()
        .expect("the refusal names its blockers in meta.deletion_blockers")
        .iter()
        .map(|code| code.as_str().expect("a code").to_string())
        .collect()
}

//
// The pure evaluator.
//

#[test]
fn a_settled_terminal_run_without_a_pull_request_is_deletable() {
    assert!(evaluate_deletion_blockers(&DeletionFacts::settled()).is_empty());
}

#[test]
fn each_of_the_nine_blockers_is_named_alone() {
    let run_active = DeletionFacts {
        run_active: true,
        ..DeletionFacts::settled()
    };
    assert_eq!(evaluate_deletion_blockers(&run_active), vec![
        DeletionBlocker::RunActive
    ]);

    let human = DeletionFacts {
        human_needed: true,
        ..DeletionFacts::settled()
    };
    assert_eq!(evaluate_deletion_blockers(&human), vec![
        DeletionBlocker::HumanNeeded
    ]);

    let claim = DeletionFacts {
        live_claim: true,
        ..DeletionFacts::settled()
    };
    assert_eq!(evaluate_deletion_blockers(&claim), vec![
        DeletionBlocker::LiveClaim
    ]);

    let untriaged = DeletionFacts {
        observations: vec![ObservationTriageState::Untriaged],
        ..DeletionFacts::settled()
    };
    assert_eq!(evaluate_deletion_blockers(&untriaged), vec![
        DeletionBlocker::UntriagedObservations
    ]);

    let blocked = DeletionFacts {
        observations: vec![ObservationTriageState::FilingBlocked],
        ..DeletionFacts::settled()
    };
    assert_eq!(evaluate_deletion_blockers(&blocked), vec![
        DeletionBlocker::FilingBlocked
    ]);

    let open = DeletionFacts {
        open_linked_items: 1,
        ..DeletionFacts::settled()
    };
    assert_eq!(evaluate_deletion_blockers(&open), vec![
        DeletionBlocker::OpenLinkedItems
    ]);

    let working = DeletionFacts {
        in_progress_linked_items: 1,
        ..DeletionFacts::settled()
    };
    assert_eq!(evaluate_deletion_blockers(&working), vec![
        DeletionBlocker::InProgressLinkedItems
    ]);

    let pr_open = DeletionFacts {
        pull_request: PullRequestFact::Observed(PullRequestState::Open),
        ..DeletionFacts::settled()
    };
    assert_eq!(evaluate_deletion_blockers(&pr_open), vec![
        DeletionBlocker::PrOpen
    ]);

    let published = DeletionFacts {
        branch_published: true,
        ..DeletionFacts::settled()
    };
    assert_eq!(evaluate_deletion_blockers(&published), vec![
        DeletionBlocker::PublishWithoutPr
    ]);
}

#[test]
fn the_codes_have_their_wire_spelling() {
    assert_eq!(DeletionBlocker::RunActive.to_string(), "run_active");
    assert_eq!(DeletionBlocker::HumanNeeded.to_string(), "human_needed");
    assert_eq!(DeletionBlocker::LiveClaim.to_string(), "live_claim");
    assert_eq!(
        DeletionBlocker::UntriagedObservations.to_string(),
        "untriaged_observations"
    );
    assert_eq!(DeletionBlocker::FilingBlocked.to_string(), "filing_blocked");
    assert_eq!(
        DeletionBlocker::OpenLinkedItems.to_string(),
        "open_linked_items"
    );
    assert_eq!(
        DeletionBlocker::InProgressLinkedItems.to_string(),
        "in_progress_linked_items"
    );
    assert_eq!(DeletionBlocker::PrOpen.to_string(), "pr_open");
    assert_eq!(
        DeletionBlocker::PublishWithoutPr.to_string(),
        "publish_without_pr"
    );
    assert_eq!(<DeletionBlocker as strum::VariantArray>::VARIANTS.len(), 9);
}

#[test]
fn settled_records_pass_and_settled_ones_do_not() {
    for settled in [
        ObservationTriageState::Closed,
        ObservationTriageState::Reviewed,
        ObservationTriageState::Filed,
    ] {
        let facts = DeletionFacts {
            observations: vec![settled],
            ..DeletionFacts::settled()
        };
        assert!(
            evaluate_deletion_blockers(&facts).is_empty(),
            "{settled:?} is settled"
        );
    }
    for unsettled in [
        ObservationTriageState::Untriaged,
        ObservationTriageState::FilingBlocked,
    ] {
        let facts = DeletionFacts {
            observations: vec![unsettled],
            ..DeletionFacts::settled()
        };
        assert!(!evaluate_deletion_blockers(&facts).is_empty());
    }
    // The in_progress triage state is the ITEM's state, named by its own
    // blocker; the record itself is settled.
    let in_progress = DeletionFacts {
        observations: vec![ObservationTriageState::InProgress],
        in_progress_linked_items: 1,
        ..DeletionFacts::settled()
    };
    assert_eq!(evaluate_deletion_blockers(&in_progress), vec![
        DeletionBlocker::InProgressLinkedItems
    ]);
}

#[test]
fn a_pull_request_with_an_unknown_state_counts_as_open() {
    let unknown = DeletionFacts {
        pull_request: PullRequestFact::Unknown,
        ..DeletionFacts::settled()
    };
    assert_eq!(evaluate_deletion_blockers(&unknown), vec![
        DeletionBlocker::PrOpen
    ]);
    let merged = DeletionFacts {
        pull_request: PullRequestFact::Observed(PullRequestState::Merged),
        ..DeletionFacts::settled()
    };
    assert!(evaluate_deletion_blockers(&merged).is_empty());
    let closed = DeletionFacts {
        pull_request: PullRequestFact::Observed(PullRequestState::Closed),
        ..DeletionFacts::settled()
    };
    assert!(evaluate_deletion_blockers(&closed).is_empty());
    let open = DeletionFacts {
        pull_request: PullRequestFact::Observed(PullRequestState::Open),
        ..DeletionFacts::settled()
    };
    assert_eq!(evaluate_deletion_blockers(&open), vec![
        DeletionBlocker::PrOpen
    ]);
}

#[test]
fn publishing_a_branch_without_a_pull_request_blocks() {
    let published = DeletionFacts {
        branch_published: true,
        ..DeletionFacts::settled()
    };
    assert_eq!(evaluate_deletion_blockers(&published), vec![
        DeletionBlocker::PublishWithoutPr
    ]);
    // The same run WITH a merged pull request passes.
    let published_with_pr = DeletionFacts {
        branch_published: true,
        pull_request: PullRequestFact::Observed(PullRequestState::Merged),
        ..DeletionFacts::settled()
    };
    assert!(evaluate_deletion_blockers(&published_with_pr).is_empty());
    // A failed pull request creation without a pull request blocks too.
    let failed_creation = DeletionFacts {
        pull_request_creation_failed: true,
        ..DeletionFacts::settled()
    };
    assert_eq!(evaluate_deletion_blockers(&failed_creation), vec![
        DeletionBlocker::PublishWithoutPr
    ]);
}

#[test]
fn the_blockers_are_reported_in_a_fixed_order() {
    let everything = DeletionFacts {
        run_active:                   true,
        human_needed:                 true,
        live_claim:                   true,
        observations:                 vec![
            ObservationTriageState::Untriaged,
            ObservationTriageState::FilingBlocked,
        ],
        open_linked_items:            1,
        in_progress_linked_items:     1,
        pull_request:                 PullRequestFact::Observed(PullRequestState::Open),
        branch_published:             true,
        pull_request_creation_failed: false,
    };
    // An open pull request and a publish-without-pr are exclusive: the
    // run HAS a pull request, so the publish condition does not apply.
    assert_eq!(evaluate_deletion_blockers(&everything), vec![
        DeletionBlocker::RunActive,
        DeletionBlocker::HumanNeeded,
        DeletionBlocker::LiveClaim,
        DeletionBlocker::UntriagedObservations,
        DeletionBlocker::FilingBlocked,
        DeletionBlocker::OpenLinkedItems,
        DeletionBlocker::InProgressLinkedItems,
        DeletionBlocker::PrOpen,
    ]);
    let published = DeletionFacts {
        pull_request: PullRequestFact::None,
        ..everything
    };
    assert_eq!(evaluate_deletion_blockers(&published), vec![
        DeletionBlocker::RunActive,
        DeletionBlocker::HumanNeeded,
        DeletionBlocker::LiveClaim,
        DeletionBlocker::UntriagedObservations,
        DeletionBlocker::FilingBlocked,
        DeletionBlocker::OpenLinkedItems,
        DeletionBlocker::InProgressLinkedItems,
        DeletionBlocker::PublishWithoutPr,
    ]);
}

//
// The gatherer over the stores.
//

/// A settled run: every observation linked to a closed item the
/// materialized view knows.
async fn seed_settled_run(state: &AppState) -> RunId {
    seed_project(state).await;
    let run_id = seed_run(state, |_| {}).await;
    let seq = seed_observation(state, &run_id).await;
    seed_closed_item(state, ITEM).await;
    seed_link(state, &run_id, seq, ITEM).await;
    state
        .stores
        .run_summaries
        .platform_records()
        .materialize_observation_triage(
            &run_id,
            seq,
            fabro_store::platform_records::ObservationTriageState::Closed,
        )
        .await
        .expect("materialize closed");
    run_id
}

#[tokio::test]
async fn the_gatherer_names_a_settled_run_deletable() {
    let state = test_app_state_with_isolated_storage();
    let run_id = seed_settled_run(&state).await;

    assert_eq!(
        deletion_blockers_of(&state, &run_id)
            .await
            .expect("the gatherer reads the run"),
        Vec::new()
    );
}

#[tokio::test]
async fn the_gatherer_reads_the_triage_state_from_the_materialized_state() {
    let state = test_app_state_with_isolated_storage();
    let run_id = seed_run(&state, |_| {}).await;
    seed_observation(&state, &run_id).await;

    assert_eq!(
        deletion_blockers_of(&state, &run_id)
            .await
            .expect("the gatherer reads the run"),
        vec![DeletionBlocker::UntriagedObservations]
    );
}

#[tokio::test]
async fn the_gatherer_counts_a_live_claim() {
    let state = test_app_state_with_isolated_storage();
    seed_project(&state).await;
    let run_id = seed_run(&state, |_| {}).await;
    seed_claim(&state, &run_id, ITEM).await;

    assert_eq!(
        deletion_blockers_of(&state, &run_id)
            .await
            .expect("the gatherer reads the run"),
        vec![DeletionBlocker::LiveClaim]
    );
}

//
// The three doors refuse the same blockers.
//

fn app(state: &Arc<AppState>) -> axum::Router {
    crate::test_support::build_test_router(Arc::clone(state))
}

fn refused_codes(body: &Value) -> Vec<String> {
    assert_eq!(
        body["errors"][0]["code"].as_str(),
        Some("run_not_deletable"),
        "the refusal carries its code: {body}"
    );
    blockers(body)
}

/// One blocked run per door: the single door refuses with the code in
/// `meta.deletion_blockers`, the batch door reports `conflict` with the
/// same entry, the prune plan leaves the run out, and the run survives.
async fn assert_every_door_refuses(
    state: &Arc<AppState>,
    run_id: &RunId,
    expected: DeletionBlocker,
) {
    assert_eq!(
        deletion_blockers_of(state, run_id)
            .await
            .expect("the gatherer reads the run"),
        vec![expected],
        "the gatherer names the blocker"
    );
    let router = app(state);
    for force in [false, true] {
        let (status, body) = delete(&router, run_id, force).await;
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "single door, force={force}: {body}"
        );
        assert_eq!(
            refused_codes(&body),
            vec![expected.to_string()],
            "force={force}"
        );
    }
    for force in [false, true] {
        let body = batch_delete(&router, run_id, force).await;
        let item = &body["results"][0];
        assert_eq!(item["ok"], false, "batch door, force={force}: {item}");
        assert_eq!(item["outcome"], "conflict", "force={force}: {item}");
        assert_eq!(item["error"]["code"], "run_not_deletable", "{item}");
        assert_eq!(
            item["error"]["meta"]["deletion_blockers"],
            json!([expected.to_string()]),
            "force={force}: {item}"
        );
    }

    // The manual prune has no archive gate and no age floor of its own:
    // an operator asking for every terminal run gets the plan the door
    // allows, and the door itself refuses what it did not plan.
    let plan = super::handler::system::plan_prune(state, &fabro_api::types::PruneRunsRequest {
        before:        None,
        dry_run:       false,
        labels:        HashMap::new(),
        older_than:    None,
        orphans:       false,
        workflow:      None,
        archived_only: false,
    })
    .await
    .expect("the prune plan builds");
    assert!(
        !plan.run_ids.contains(run_id),
        "the manual prune leaves a blocked run out of the plan: {:?}",
        plan.run_ids
    );
    assert!(
        run_exists(state, run_id).await,
        "the blocked run survives every door"
    );
}

#[tokio::test]
async fn an_active_run_is_refused_as_run_active_on_every_door() {
    let state = test_app_state_with_isolated_storage();
    let run_id = seed_run(&state, |projection| {
        projection.status = RunStatus::Running;
    })
    .await;
    assert_every_door_refuses(&state, &run_id, DeletionBlocker::RunActive).await;
}

#[tokio::test]
async fn a_human_needed_run_is_refused_on_every_door() {
    let state = test_app_state_with_isolated_storage();
    let run_id = seed_run(&state, |projection| {
        projection.status = RunStatus::HumanNeeded;
    })
    .await;
    assert_every_door_refuses(&state, &run_id, DeletionBlocker::HumanNeeded).await;
}

#[tokio::test]
async fn a_live_claim_refuses_the_delete_on_every_door() {
    let state = test_app_state_with_isolated_storage();
    seed_project(&state).await;
    let run_id = seed_run(&state, |_| {}).await;
    seed_claim(&state, &run_id, ITEM).await;
    assert_every_door_refuses(&state, &run_id, DeletionBlocker::LiveClaim).await;
}

#[tokio::test]
async fn an_untriaged_observation_refuses_the_delete_on_every_door() {
    let state = test_app_state_with_isolated_storage();
    let run_id = seed_run(&state, |_| {}).await;
    seed_observation(&state, &run_id).await;
    assert_every_door_refuses(&state, &run_id, DeletionBlocker::UntriagedObservations).await;
}

#[tokio::test]
async fn a_filing_blocked_observation_refuses_the_delete_on_every_door() {
    let state = test_app_state_with_isolated_storage();
    let run_id = seed_run(&state, |_| {}).await;
    let seq = seed_observation(&state, &run_id).await;
    state
        .work_store()
        .decide_observation(&run_id, seq, "filing_blocked", "filing failed", None)
        .await
        .expect("seed decision");
    state
        .stores
        .run_summaries
        .platform_records()
        .materialize_observation_triage(
            &run_id,
            seq,
            fabro_store::platform_records::ObservationTriageState::FilingBlocked,
        )
        .await
        .expect("materialize filing_blocked");
    assert_every_door_refuses(&state, &run_id, DeletionBlocker::FilingBlocked).await;
}

#[tokio::test]
async fn an_open_linked_item_refuses_the_delete_on_every_door() {
    let state = test_app_state_with_isolated_storage();
    seed_project(&state).await;
    let run_id = seed_run(&state, |_| {}).await;
    let seq = seed_observation(&state, &run_id).await;
    seed_open_item(&state, ITEM).await;
    seed_link(&state, &run_id, seq, ITEM).await;
    settle_record(&state, &run_id, seq).await;
    assert_every_door_refuses(&state, &run_id, DeletionBlocker::OpenLinkedItems).await;
}

#[tokio::test]
async fn an_in_progress_linked_item_refuses_the_delete_on_every_door() {
    let state = test_app_state_with_isolated_storage();
    seed_project(&state).await;
    let run_id = seed_run(&state, |_| {}).await;
    let seq = seed_observation(&state, &run_id).await;
    seed_link(&state, &run_id, seq, ITEM).await;
    settle_record(&state, &run_id, seq).await;
    // The item is worked by ANOTHER run's live claim.
    let worker_run = RunId::new();
    state
        .work_store()
        .grant(&fabro_work::GrantRequest {
            project_id: PROJECT.to_string(),
            item_key:   ITEM.to_string(),
            run_id:     worker_run,
            lane:       "build".to_string(),
        })
        .await
        .expect("another run works the item");
    assert_every_door_refuses(&state, &run_id, DeletionBlocker::InProgressLinkedItems).await;
}

#[tokio::test]
async fn an_open_pull_request_refuses_the_delete_on_every_door() {
    let state = test_app_state_with_isolated_storage();
    let run_id = seed_run(&state, |projection| {
        projection.pull_request = Some(fabro_types::PullRequestLink {
            owner:  "denkhaus".to_string(),
            repo:   "fabro".to_string(),
            number: 7,
            state:  Some(PullRequestState::Open),
        });
    })
    .await;
    assert_every_door_refuses(&state, &run_id, DeletionBlocker::PrOpen).await;
}

#[tokio::test]
async fn a_published_branch_without_a_pull_request_refuses_on_every_door() {
    let state = test_app_state_with_isolated_storage();
    let run_id = seed_run(&state, |_| {}).await;
    state
        .stores
        .run_summaries
        .platform_records()
        .append(
            &run_id,
            &fabro_store::platform_records::PlatformRecord::RunBranchPublished(
                fabro_store::platform_records::RunBranchPublishedRecord {
                    run_branch: "fabro/run/x".to_string(),
                    head_sha:   "abc123".to_string(),
                    outcome:    fabro_store::platform_records::RunBranchPublishOutcome::Published,
                },
            ),
            None,
        )
        .await
        .expect("seed publish record");
    assert_every_door_refuses(&state, &run_id, DeletionBlocker::PublishWithoutPr).await;
}

//
// Deleting a deletable run.
//

#[tokio::test]
async fn an_unarchived_deletable_run_is_deleted() {
    let state = test_app_state_with_isolated_storage();
    let run_id = seed_settled_run(&state).await;
    let (status, _) = delete(&app(&state), &run_id, false).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(!run_exists(&state, &run_id).await);
}

#[tokio::test]
async fn an_archived_deletable_run_is_deleted_without_unarchiving() {
    let state = test_app_state_with_isolated_storage();
    seed_project(&state).await;
    let run_id = seed_run(&state, |projection| {
        projection.archived_at = Some(Utc::now());
    })
    .await;
    let seq = seed_observation(&state, &run_id).await;
    seed_closed_item(&state, ITEM).await;
    seed_link(&state, &run_id, seq, ITEM).await;
    settle_record(&state, &run_id, seq).await;
    let (status, body) = delete(&app(&state), &run_id, false).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert!(!run_exists(&state, &run_id).await);
}

#[tokio::test]
async fn deleting_removes_the_chain_state_and_keeps_claims_and_the_tombstone() {
    let state = test_app_state_with_isolated_storage();
    let run_id = seed_settled_run(&state).await;
    let seq = state
        .work_store()
        .linked_items_for_run(&run_id)
        .await
        .expect("links")[0]
        .seq;
    state
        .work_store()
        .decide_observation(
            &run_id,
            seq,
            "no_filing",
            "a decision beside the link",
            None,
        )
        .await
        .expect("seed decision");
    let claim_id = seed_released_claim(&state, &run_id, ITEM).await;
    let pool = state.stores.run_summaries.pool();

    let (status, body) = delete(&app(&state), &run_id, false).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    assert!(
        state
            .work_store()
            .linked_items_for_run(&run_id)
            .await
            .expect("links")
            .is_empty(),
        "no link row names the run's records"
    );
    assert!(
        state
            .work_store()
            .decisions_for_run(&run_id)
            .await
            .expect("decisions")
            .is_empty(),
        "no decision row names the run's records"
    );
    let triage_rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM observation_triage_state WHERE run_id = ?")
            .bind(run_id.to_string())
            .fetch_one(&pool)
            .await
            .expect("triage state count");
    assert_eq!(
        triage_rows, 0,
        "no triage-state row names the run's records"
    );

    let claim = state
        .work_store()
        .claim(&claim_id)
        .await
        .expect("claim read")
        .expect("the claim row stays");
    assert_eq!(claim.state, fabro_work::ClaimState::Released);

    let tombstones: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM run_tombstones WHERE run_id = ?")
            .bind(run_id.to_string())
            .fetch_one(&pool)
            .await
            .expect("tombstone count");
    assert_eq!(tombstones, 1, "the run tombstone stays");
}

fn api(path: &str) -> String {
    format!("/api/v1{path}")
}
