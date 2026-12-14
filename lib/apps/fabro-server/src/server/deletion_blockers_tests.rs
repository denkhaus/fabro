//! The delete door enforces deletion blockers on every path
//! (denkhaus/work#1843, ADR-0057). Each pin names one blocker, one door,
//! or one row family; the fixtures seed run rows and chain state through
//! the stores, never through a hand-written runtime file.

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Body;
use chrono::Utc;
use fabro_store::platform_records::ObservationState;
use fabro_types::{
    DeletionBlocker, DeletionBlockerDetail, DeletionBlockerItem, PullRequestState, RunId, RunStatus,
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use super::handler::deletion::{
    DeletionFacts, PullRequestFact, deletion_blockers_of, evaluate_deletion_blockers,
};
use super::handler::observation_triage::decorate_current_work_item_states;
use super::*;
use crate::test_support::{TestAppStateBuilder, test_app_state_with_isolated_storage};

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
            fabro_store::platform_records::ObservationState::Filed,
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

/// The ledger's LANDED claim: the run's merge completed (work#1128) —
/// a terminal claim state whose association the deletion gatherers
/// still read (work#2218: live or terminal, the latest claim names
/// the run's work).
async fn seed_landed_claim(state: &AppState, run_id: &RunId, item: &str) -> String {
    let claim_id = seed_claim(state, run_id, item).await;
    state
        .work_store()
        .land(&claim_id, None)
        .await
        .expect("land the claim");
    claim_id
}

/// The run-stream audit record of the claim (the ledger in
/// `fabro-work` is the authority; this is the stream's copy the
/// projection fold reads).
async fn seed_work_claimed_record(state: &AppState, run_id: &RunId, claim_id: &str, item: &str) {
    state
        .stores
        .run_summaries
        .platform_records()
        .append(
            run_id,
            &fabro_store::platform_records::PlatformRecord::WorkClaimed(
                fabro_store::platform_records::WorkClaimedRecord {
                    claim_id:   claim_id.to_string(),
                    project_id: PROJECT.to_string(),
                    item_key:   item.to_string(),
                    lane:       "build".to_string(),
                },
            ),
            None,
        )
        .await
        .expect("seed work claimed record");
}

/// The run-stream audit record of the land: merge-complete (work#1128).
async fn seed_work_landed_record(state: &AppState, run_id: &RunId, claim_id: &str, item: &str) {
    state
        .stores
        .run_summaries
        .platform_records()
        .append(
            run_id,
            &fabro_store::platform_records::PlatformRecord::WorkLanded(
                fabro_store::platform_records::WorkLandedRecord {
                    claim_id:   claim_id.to_string(),
                    project_id: PROJECT.to_string(),
                    item_key:   item.to_string(),
                },
            ),
            None,
        )
        .await
        .expect("seed work landed record");
}

/// Rewrites the run row through the projection fold over the run's
/// platform records — the projector's own view pass (work#2218): the
/// record stream, never a hand-seeded row, decides derived columns
/// like `current_work_item` (WorkClaimed sets it, WorkLanded clears
/// it, work#1128).
async fn re_derive_run_row_through_the_fold(state: &AppState, run_id: &RunId) {
    let records = state
        .stores
        .run_summaries
        .platform_records()
        .read(run_id)
        .await
        .expect("the run's records read");
    let mut view = fabro_petri::projection::RunView::new();
    view.projection = Some(terminal_projection(*run_id));
    for record in &records {
        view.fold(&fabro_petri::projection::Item::Platform(record), record.seq);
    }
    let projection = view.projection.expect("the fold kept the projection");
    let pool = state.stores.run_summaries.pool();
    let mut tx = pool.begin().await.expect("fold tx");
    fabro_store::RunSummaryStore::write_petri_run_row_on_connection(&mut tx, run_id, &projection)
        .await
        .expect("rewrite the run row from the fold");
    tx.commit().await.expect("fold commit");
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
    expected: axum::http::StatusCode,
) -> Value {
    let query = if force { "?force=true" } else { "" };
    let request = axum::http::Request::builder()
        .method("DELETE")
        .uri(api(&format!("/runs/{run_id}{query}")))
        .body(Body::empty())
        .expect("request");
    let response = app.clone().oneshot(request).await.expect("response");
    if expected == axum::http::StatusCode::NO_CONTENT {
        fabro_test::assert_axum_status(response, expected, file!()).await;
        Value::Null
    } else {
        fabro_test::expect_axum_json(response, expected, file!()).await
    }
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

/// The refusal's meta carries each blocker as its wire detail
/// (work#2120): {code, meaning} (and `open_linked_items`' items); the
/// codes are what these assertions compare.
fn blockers(body: &Value) -> Vec<String> {
    body["errors"][0]["meta"]["deletion_blockers"]
        .as_array()
        .expect("the refusal names its blockers in meta.deletion_blockers")
        .iter()
        .map(|detail| {
            let code = detail["code"].as_str().expect("a code");
            assert!(
                detail["meaning"]
                    .as_str()
                    .is_some_and(|meaning| !meaning.is_empty()),
                "every blocker carries its server-rendered meaning"
            );
            code.to_string()
        })
        .collect()
}

/// One open linked item as the facts now carry it (work#2120): the
/// concrete evidence behind the open_linked_items blocker.
fn open_item(item_key: &str) -> fabro_types::DeletionBlockerItem {
    fabro_types::DeletionBlockerItem {
        item_key:   item_key.to_string(),
        item_state: "open".to_string(),
    }
}

//
// The pure evaluator.
//

#[test]
fn a_settled_terminal_run_without_a_pull_request_is_deletable() {
    assert!(evaluate_deletion_blockers(&DeletionFacts::settled()).is_empty());
}

#[test]
fn each_of_the_ten_blockers_is_named_alone() {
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
        observations: vec![ObservationState::Untriaged],
        ..DeletionFacts::settled()
    };
    assert_eq!(evaluate_deletion_blockers(&untriaged), vec![
        DeletionBlocker::UntriagedObservations
    ]);

    let blocked = DeletionFacts {
        observations: vec![ObservationState::FilingBlocked],
        ..DeletionFacts::settled()
    };
    assert_eq!(evaluate_deletion_blockers(&blocked), vec![
        DeletionBlocker::FilingBlocked
    ]);

    let open = DeletionFacts {
        open_linked_items: vec![open_item("denkhaus/work#1")],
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

    let current = DeletionFacts {
        open_current_work_item: true,
        ..DeletionFacts::settled()
    };
    assert_eq!(evaluate_deletion_blockers(&current), vec![
        DeletionBlocker::OpenCurrentWorkItem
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

/// The trust layer's mutation pin (ADR-0057): `state_stale` rides the
/// facts but is NOT an evaluator input — flipping it must leave the
/// verdict untouched, over blocker-less and blocked facts alike. If a
/// change ever makes the evaluator read the flag, this test goes red.
#[test]
fn the_state_stale_mark_never_moves_the_verdict() {
    let mut facts = DeletionFacts::settled();
    facts.state_stale = true;
    assert_eq!(
        evaluate_deletion_blockers(&facts),
        evaluate_deletion_blockers(&DeletionFacts::settled()),
        "stale-but-settled facts stay deletable: the mark is confidence, not a blocker"
    );

    let mut blocked = DeletionFacts {
        run_active: true,
        open_linked_items: vec![open_item("denkhaus/work#1"), open_item("denkhaus/work#2")],
        pull_request: PullRequestFact::Observed(PullRequestState::Open),
        ..DeletionFacts::settled()
    };
    assert_eq!(evaluate_deletion_blockers(&blocked), vec![
        DeletionBlocker::RunActive,
        DeletionBlocker::OpenLinkedItems,
        DeletionBlocker::PrOpen
    ]);
    blocked.state_stale = true;
    assert_eq!(
        evaluate_deletion_blockers(&blocked),
        vec![
            DeletionBlocker::RunActive,
            DeletionBlocker::OpenLinkedItems,
            DeletionBlocker::PrOpen
        ],
        "the same blocked verdict under the stale mark"
    );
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
    assert_eq!(
        DeletionBlocker::OpenCurrentWorkItem.to_string(),
        "open_current_work_item"
    );
    assert_eq!(DeletionBlocker::PrOpen.to_string(), "pr_open");
    assert_eq!(
        DeletionBlocker::PublishWithoutPr.to_string(),
        "publish_without_pr"
    );
    assert_eq!(<DeletionBlocker as strum::VariantArray>::VARIANTS.len(), 10);
}

#[test]
fn settled_records_pass_and_settled_ones_do_not() {
    for settled in [
        ObservationState::Closed,
        ObservationState::Reviewed,
        ObservationState::Filed,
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
    for unsettled in [ObservationState::Untriaged, ObservationState::FilingBlocked] {
        let facts = DeletionFacts {
            observations: vec![unsettled],
            ..DeletionFacts::settled()
        };
        assert!(!evaluate_deletion_blockers(&facts).is_empty());
    }
    // The in_progress triage state is the ITEM's state, named by its own
    // blocker; the record itself is settled.
    let in_progress = DeletionFacts {
        observations: vec![ObservationState::InProgress],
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
            ObservationState::Untriaged,
            ObservationState::FilingBlocked,
        ],
        open_linked_items:            vec![open_item(ITEM)],
        in_progress_linked_items:     1,
        open_current_work_item:       true,
        pull_request:                 PullRequestFact::Observed(PullRequestState::Open),
        branch_published:             true,
        pull_request_creation_failed: false,
        state_stale:                  false,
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
        DeletionBlocker::OpenCurrentWorkItem,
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
        DeletionBlocker::OpenCurrentWorkItem,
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
            fabro_store::platform_records::ObservationState::Closed,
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
        vec![DeletionBlockerDetail::of(
            DeletionBlocker::UntriagedObservations
        )]
    );
}

#[tokio::test]
async fn the_gatherer_counts_a_live_claim() {
    let state = test_app_state_with_isolated_storage();
    seed_project(&state).await;
    // The claimed item's view says closed so the current-item arm
    // stays quiet (work#2218: a run's latest claim now also feeds the
    // association) and this pin isolates the live claim alone.
    seed_closed_item(&state, ITEM).await;
    let run_id = seed_run(&state, |_| {}).await;
    seed_claim(&state, &run_id, ITEM).await;

    assert_eq!(
        deletion_blockers_of(&state, &run_id)
            .await
            .expect("the gatherer reads the run"),
        vec![DeletionBlockerDetail::of(DeletionBlocker::LiveClaim)]
    );
}

/// The restart pin (denkhaus/work#2130): a recorded blocked/parked run
/// survives the server-restart re-derivation untouched — the status,
/// the claim hold and the deletion blockers are all unchanged, and no
/// lifecycle record is written — so a deploy's container recreate
/// cannot re-fold the park to a terminal verdict and silently un-pin
/// the item the park holds.
#[tokio::test]
async fn a_recorded_park_survives_the_server_restart_re_derivation() {
    let state = test_app_state_with_isolated_storage();
    seed_project(&state).await;
    // The claimed item's view says closed so the current-item arm
    // stays quiet (work#2218) and the park's own blockers stand alone.
    seed_closed_item(&state, ITEM).await;
    let run_id = seed_run(&state, |projection| {
        // The fold's committed output: the run parks at
        // `blocked(parked)`, its worker concluded (work#2012's terminal
        // record carried the park's status).
        projection.status = RunStatus::Blocked {
            blocked_reason: fabro_types::BlockedReason::Parked,
        };
    })
    .await;
    let claim_id = seed_claim(&state, &run_id, ITEM).await;

    // Before the restart: the park pins the item — not deletable.
    assert_eq!(
        deletion_blockers_of(&state, &run_id)
            .await
            .expect("the gatherer reads the run"),
        vec![
            DeletionBlockerDetail::of(DeletionBlocker::RunActive),
            DeletionBlockerDetail::of(DeletionBlocker::LiveClaim),
        ],
        "the parked run stands under its blockers before the restart"
    );

    // The restart re-derivation — what the deploy's recreate runs.
    let reconciled = super::reconcile_incomplete_runs_on_startup(&state)
        .await
        .expect("the restart reconciles");
    assert_eq!(
        reconciled, 0,
        "a recorded park is neither resumed nor failed at restart"
    );

    // The park held: the status is unchanged …
    let summary = state
        .stores
        .run_summaries
        .get(&run_id, Utc::now())
        .await
        .expect("the summary row reads")
        .expect("the run row exists");
    assert_eq!(
        summary.lifecycle.status,
        RunStatus::Blocked {
            blocked_reason: fabro_types::BlockedReason::Parked,
        },
        "the recorded park status survives the restart"
    );
    // … no lifecycle record was written …
    let records = state
        .stores
        .run_summaries
        .platform_records()
        .read(&run_id)
        .await
        .expect("the records list");
    assert!(
        records.is_empty(),
        "the restart wrote no record: {records:?}"
    );
    // … the claim still holds the item …
    let claim = state
        .work_store()
        .claim(&claim_id)
        .await
        .expect("the claim reads")
        .expect("the claim exists");
    assert_eq!(claim.state, fabro_work::ClaimState::Granted);
    // … and the deletion blockers are exactly what they were.
    assert_eq!(
        deletion_blockers_of(&state, &run_id)
            .await
            .expect("the gatherer reads the run"),
        vec![
            DeletionBlockerDetail::of(DeletionBlocker::RunActive),
            DeletionBlockerDetail::of(DeletionBlocker::LiveClaim),
        ],
        "an operator UI cleanup after a deploy still cannot delete the parked run"
    );
}

/// Backdates a materialized view row's `fetched_at_ms` directly on the
/// shared pool — the mirror's own write is the fact the trust mark
/// reads, so the fixture moves that fact.
async fn backdate_item_view(state: &AppState, item: &str, fetched_at_ms: i64) {
    sqlx::query(
        "UPDATE work_item_views SET fetched_at_ms = ? WHERE project_id = ? AND item_key = ?",
    )
    .bind(fetched_at_ms)
    .bind(PROJECT)
    .bind(item)
    .execute(&state.db_pool)
    .await
    .expect("backdate the view row");
}

/// The trust mark's gatherer pin (work#1935 trust layer): a settled run
/// whose linked item's view row was fetched beyond the mirror-freshness
/// threshold derives the SAME (empty) verdict with
/// `state_stale == true`; a freshly fetched row stays `false`.
#[tokio::test]
async fn a_view_row_past_the_freshness_threshold_marks_the_verdict_stale() {
    let state = test_app_state_with_isolated_storage();
    let run_id = seed_settled_run(&state).await;

    let facts = super::handler::deletion::deletion_facts_of(&state, &run_id)
        .await
        .expect("the gatherer reads the run");
    assert!(!facts.state_stale, "a fresh view row is not state-stale");
    assert!(
        evaluate_deletion_blockers(&facts).is_empty(),
        "the settled run stays deletable"
    );

    backdate_item_view(
        &state,
        ITEM,
        Utc::now().timestamp_millis()
            - super::handler::deletion::LINKED_ITEM_STATE_STALE_AFTER_MS
            - 1_000,
    )
    .await;

    let stale = super::handler::deletion::deletion_facts_of(&state, &run_id)
        .await
        .expect("the gatherer reads the run");
    assert!(
        stale.state_stale,
        "the aged view row marks the verdict's input stale"
    );
    assert_eq!(
        evaluate_deletion_blockers(&stale),
        Vec::<DeletionBlocker>::new(),
        "the SAME verdict under the mark — the stale input moved nothing"
    );
}

#[test]
fn the_state_stale_threshold_has_a_fresh_side_and_an_absent_side() {
    use super::handler::deletion::{LINKED_ITEM_STATE_STALE_AFTER_MS, linked_state_stale};
    let now = 10_000_000_000i64;

    assert!(
        !linked_state_stale(None, now),
        "a row the view never saw is an honest absence, not a stale one"
    );
    assert!(
        !linked_state_stale(Some(now - LINKED_ITEM_STATE_STALE_AFTER_MS + 1), now),
        "just inside the threshold is fresh"
    );
    assert!(
        linked_state_stale(Some(now - LINKED_ITEM_STATE_STALE_AFTER_MS), now),
        "at the threshold the mark turns on"
    );
    assert!(
        linked_state_stale(Some(now - LINKED_ITEM_STATE_STALE_AFTER_MS - 60_000), now),
        "beyond the threshold is stale"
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
    expected_items: Vec<DeletionBlockerItem>,
) {
    // The wire detail (work#2120): open_linked_items is the one code
    // that names its concrete items; every other code carries none.
    let expected_detail = DeletionBlockerDetail {
        blocking_items: (!expected_items.is_empty()).then_some(expected_items),
        ..DeletionBlockerDetail::of(expected)
    };
    assert_eq!(
        deletion_blockers_of(state, run_id)
            .await
            .expect("the gatherer reads the run"),
        vec![expected_detail.clone()],
        "the gatherer names the blocker"
    );
    let router = app(state);
    for force in [false, true] {
        let body = delete(&router, run_id, force, StatusCode::CONFLICT).await;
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
            json!([expected_detail.clone()]),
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
    assert_every_door_refuses(&state, &run_id, DeletionBlocker::RunActive, Vec::new()).await;
}

#[tokio::test]
async fn a_human_needed_run_is_refused_on_every_door() {
    let state = test_app_state_with_isolated_storage();
    let run_id = seed_run(&state, |projection| {
        projection.status = RunStatus::HumanNeeded;
    })
    .await;
    assert_every_door_refuses(&state, &run_id, DeletionBlocker::HumanNeeded, Vec::new()).await;
}

#[tokio::test]
async fn a_live_claim_refuses_the_delete_on_every_door() {
    let state = test_app_state_with_isolated_storage();
    seed_project(&state).await;
    // The claimed item's view says closed so the current-item arm
    // stays quiet (work#2218) and the live claim stands alone.
    seed_closed_item(&state, ITEM).await;
    let run_id = seed_run(&state, |_| {}).await;
    seed_claim(&state, &run_id, ITEM).await;
    assert_every_door_refuses(&state, &run_id, DeletionBlocker::LiveClaim, Vec::new()).await;
}

/// work#2218: the live case — a SUCCEEDED run whose fold-driven
/// WorkClaimed → WorkLanded record chain cleared the row's
/// `current_work_item` (work#1128 — the shape production writes for
/// EVERY landed run), while the ledger's LANDED claim still names an
/// OPEN item. work#2055's fixture hand-seeded the row's
/// `current_work_item`, a state no fold ever writes for a landed run,
/// so it pinned the protection on an unreachable invariant; this
/// fixture drives the fold itself and the association reads the claim
/// ledger — NOT deletable, one bulk-delete away from destroying the
/// run's checkpoint chain.
#[tokio::test]
async fn an_open_current_work_item_refuses_the_delete_on_every_door() {
    let state = test_app_state_with_isolated_storage();
    seed_project(&state).await;
    seed_open_item(&state, ITEM).await;
    let run_id = seed_run(&state, |_| {}).await;
    let claim_id = seed_landed_claim(&state, &run_id, ITEM).await;
    seed_work_claimed_record(&state, &run_id, &claim_id, ITEM).await;
    seed_work_landed_record(&state, &run_id, &claim_id, ITEM).await;
    re_derive_run_row_through_the_fold(&state, &run_id).await;
    // Fixture self-check: the fold's output row carries NO
    // `current_work_item` — the ledger's claim is the only association
    // left, exactly the shape the live case showed on prod.
    let row = state
        .stores
        .run_summaries
        .get(&run_id, Utc::now())
        .await
        .expect("run row read")
        .expect("run row exists");
    assert_eq!(
        row.current_work_item, None,
        "the fold cleared the row copy at WorkLanded"
    );
    assert_every_door_refuses(
        &state,
        &run_id,
        DeletionBlocker::OpenCurrentWorkItem,
        Vec::new(),
    )
    .await;
}

/// The close arm of work#2218's closes-when: the SAME run, after its
/// item closes — the ledger still names the item, the view now says
/// closed — computes deletable. The blocker dissolves exactly when
/// the item's work is done.
#[tokio::test]
async fn the_same_run_becomes_deletable_once_the_item_closes() {
    let state = test_app_state_with_isolated_storage();
    seed_project(&state).await;
    seed_open_item(&state, ITEM).await;
    let run_id = seed_run(&state, |_| {}).await;
    let claim_id = seed_landed_claim(&state, &run_id, ITEM).await;
    seed_work_claimed_record(&state, &run_id, &claim_id, ITEM).await;
    seed_work_landed_record(&state, &run_id, &claim_id, ITEM).await;
    re_derive_run_row_through_the_fold(&state, &run_id).await;
    // While the item is open: the blocker stands.
    assert_eq!(
        deletion_blockers_of(&state, &run_id)
            .await
            .expect("the gatherer reads the run"),
        vec![DeletionBlockerDetail::of(
            DeletionBlocker::OpenCurrentWorkItem
        )],
        "the landed claim's open item blocks the delete"
    );
    // The item closes: the same run becomes deletable.
    seed_closed_item(&state, ITEM).await;
    assert_eq!(
        deletion_blockers_of(&state, &run_id)
            .await
            .expect("the gatherer reads the run"),
        Vec::new(),
        "the run becomes deletable once its item closes"
    );
}

/// The pinning tracker for the work#2233 both-surfaces test: answers
/// ONE open item for the fixture key, so the board decoration resolves
/// a live state through it.
struct OpenItemTracker;

#[async_trait::async_trait]
impl fabro_work::TrackerProvider for OpenItemTracker {
    async fn list(
        &self,
        _project: &fabro_work::WorkProject,
        _filter: fabro_work::WorkItemFilter,
    ) -> anyhow::Result<Vec<fabro_work::WorkItem>> {
        Ok(Vec::new())
    }

    async fn get(
        &self,
        _project: &fabro_work::WorkProject,
        item_key: &str,
    ) -> anyhow::Result<Option<fabro_work::WorkItem>> {
        Ok((item_key == ITEM).then(|| fabro_work::WorkItem {
            item_key:   item_key.to_owned(),
            title:      "Both-surfaces fixture item".to_owned(),
            body:       String::new(),
            state:      "open".to_owned(),
            labels:     Vec::new(),
            priority:   2,
            url:        format!("https://tracker.example/{ITEM}"),
            updated_at: None,
            created_at: None,
            closed_at:  None,
        }))
    }

    async fn create(
        &self,
        _project: &fabro_work::WorkProject,
        _draft: fabro_work::WorkItemDraft,
    ) -> anyhow::Result<fabro_work::WorkItem> {
        anyhow::bail!("not needed")
    }

    async fn update(
        &self,
        _project: &fabro_work::WorkProject,
        _item_key: &str,
        _title: Option<&str>,
        _body: Option<&str>,
    ) -> anyhow::Result<fabro_work::WorkItem> {
        anyhow::bail!("not needed")
    }

    async fn close(
        &self,
        _project: &fabro_work::WorkProject,
        _item_key: &str,
        _reason: &str,
    ) -> anyhow::Result<()> {
        anyhow::bail!("not needed")
    }

    async fn comment(
        &self,
        _project: &fabro_work::WorkProject,
        _item_key: &str,
        _body: &str,
    ) -> anyhow::Result<()> {
        anyhow::bail!("not needed")
    }

    async fn project_claim(
        &self,
        _project: &fabro_work::WorkProject,
        _item_key: &str,
        _run_id: &str,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn clear_claim(
        &self,
        _project: &fabro_work::WorkProject,
        _item_key: &str,
        _run_id: &str,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

/// work#2233's both-surfaces pin: ONE landed run — the fold cleared its
/// row's `current_work_item` (work#1128), the shape production writes
/// for EVERY landed run — keeps its board decoration (the ledger
/// association restores the item and resolves its live state) while the
/// delete door still refuses with `open_current_work_item` over the
/// SAME association. Two surfaces, one answer: the association door's
/// row-copy-vs-ledger policy, stated once, consumed by both.
#[tokio::test]
async fn a_landed_run_keeps_its_board_decoration_while_its_deletion_blocker_names_the_item() {
    let state = TestAppStateBuilder::new()
        .work_tracker(Arc::new(OpenItemTracker) as Arc<dyn fabro_work::TrackerProvider>)
        .build();
    seed_project(&state).await;
    seed_open_item(&state, ITEM).await;
    let run_id = seed_run(&state, |_| {}).await;
    let claim_id = seed_landed_claim(&state, &run_id, ITEM).await;
    seed_work_claimed_record(&state, &run_id, &claim_id, ITEM).await;
    seed_work_landed_record(&state, &run_id, &claim_id, ITEM).await;
    re_derive_run_row_through_the_fold(&state, &run_id).await;
    let run = state
        .stores
        .run_summaries
        .get(&run_id, Utc::now())
        .await
        .expect("run row read")
        .expect("run row exists");
    // Fixture self-check: the fold's output row carries NO
    // `current_work_item` — the ledger's claim is the only association
    // left.
    assert_eq!(
        run.current_work_item, None,
        "the fold cleared the row copy at WorkLanded"
    );

    // The board surface: the decoration restores the association.
    let mut page = [run];
    decorate_current_work_item_states(&state, &mut page).await;
    assert_eq!(
        page[0].current_work_item.as_deref(),
        Some(ITEM),
        "the landed claim restores the item the fold cleared"
    );
    let current = page[0]
        .current_work_item_state
        .as_ref()
        .expect("the landed run keeps its board decoration");
    // The item is open and the claim is landed (not live): open.
    assert!(matches!(
        current.state,
        Some(fabro_types::RunCurrentWorkItemLiveState::Open)
    ));
    assert!(!current.state_stale);
    assert_eq!(
        current.url.as_deref(),
        Some("https://tracker.example/denkhaus/work#1")
    );

    // The deletion surface: the same association still names the item
    // and blocks the delete.
    assert_eq!(
        deletion_blockers_of(&state, &run_id)
            .await
            .expect("the gatherer reads the run"),
        vec![DeletionBlockerDetail::of(
            DeletionBlocker::OpenCurrentWorkItem
        )],
        "the blocker still names the item the landed claim associates"
    );
}

#[tokio::test]
async fn an_untriaged_observation_refuses_the_delete_on_every_door() {
    let state = test_app_state_with_isolated_storage();
    let run_id = seed_run(&state, |_| {}).await;
    seed_observation(&state, &run_id).await;
    assert_every_door_refuses(
        &state,
        &run_id,
        DeletionBlocker::UntriagedObservations,
        Vec::new(),
    )
    .await;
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
            fabro_store::platform_records::ObservationState::FilingBlocked,
        )
        .await
        .expect("materialize filing_blocked");
    assert_every_door_refuses(&state, &run_id, DeletionBlocker::FilingBlocked, Vec::new()).await;
}

//
// The read-time archive rule at the delete door (work#1926, on
// work#1372's Option B): an archived run's observation records read
// the terminal `archived` state, materialized pre-archive states
// notwithstanding, so neither record blocker ever names an ARCHIVED
// run — the delete verdict agrees with the feed's archived rendering.
// The NON-archived reading stays pinned by the refusal tests above.
//

#[tokio::test]
async fn an_archived_run_with_materialized_untriaged_records_is_deletable() {
    let state = test_app_state_with_isolated_storage();
    let run_id = seed_run(&state, |projection| {
        projection.archived_at = Some(Utc::now());
    })
    .await;
    let seq = seed_observation(&state, &run_id).await;
    state
        .stores
        .run_summaries
        .platform_records()
        .materialize_observation_triage(
            &run_id,
            seq,
            fabro_store::platform_records::ObservationState::Untriaged,
        )
        .await
        .expect("materialize untriaged");
    // The archived state itself satisfies the observations blocker.
    assert_eq!(
        deletion_blockers_of(&state, &run_id)
            .await
            .expect("the gatherer reads the run"),
        Vec::new(),
        "an archived run's untriaged record no longer blocks the delete"
    );
    delete(&app(&state), &run_id, false, StatusCode::NO_CONTENT).await;
    assert!(!run_exists(&state, &run_id).await);
}

#[tokio::test]
async fn an_archived_run_with_materialized_filing_blocked_records_is_deletable() {
    let state = test_app_state_with_isolated_storage();
    let run_id = seed_run(&state, |projection| {
        projection.archived_at = Some(Utc::now());
    })
    .await;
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
            fabro_store::platform_records::ObservationState::FilingBlocked,
        )
        .await
        .expect("materialize filing_blocked");
    assert_eq!(
        deletion_blockers_of(&state, &run_id)
            .await
            .expect("the gatherer reads the run"),
        Vec::new(),
        "an archived run's filing-blocked record no longer blocks the delete"
    );
    // The batch door deletes it too (conflict-free).
    let body = batch_delete(&app(&state), &run_id, false).await;
    assert_eq!(
        body["results"][0]["ok"], true,
        "the batch door deletes: {body}"
    );
    assert!(!run_exists(&state, &run_id).await);
}

/// The page indicator reads the same rule as the door: one page, an
/// archived run with an untriaged record beside a NON-archived run with
/// the same record — only the archived row settles.
#[tokio::test]
async fn the_page_indicator_treats_an_archived_runs_records_as_settled() {
    let state = test_app_state_with_isolated_storage();
    let archived = seed_run(&state, |projection| {
        projection.archived_at = Some(Utc::now());
    })
    .await;
    seed_observation(&state, &archived).await;
    let live = seed_run(&state, |_| {}).await;
    seed_observation(&state, &live).await;
    let page: Vec<fabro_types::Run> = {
        let mut rows = Vec::new();
        for run_id in [&archived, &live] {
            rows.push(
                state
                    .stores
                    .run_summaries
                    .get(run_id, Utc::now())
                    .await
                    .expect("run row read")
                    .expect("run row exists"),
            );
        }
        rows
    };
    let page = handler::deletion::page_deletion(&state, &page)
        .await
        .expect("the page derivation reads");
    assert_eq!(
        page.blockers.get(&archived),
        Some(&Vec::new()),
        "the archived row's untriaged record no longer blocks"
    );
    assert_eq!(
        page.blockers.get(&live),
        Some(&vec![DeletionBlockerDetail::of(
            DeletionBlocker::UntriagedObservations
        )]),
        "the non-archived row keeps the untriaged blocker"
    );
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
    // The refusal names the item with the state the view carries.
    assert_every_door_refuses(&state, &run_id, DeletionBlocker::OpenLinkedItems, vec![
        DeletionBlockerItem {
            item_key:   ITEM.to_string(),
            item_state: "open".to_string(),
        },
    ])
    .await;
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
    assert_every_door_refuses(
        &state,
        &run_id,
        DeletionBlocker::InProgressLinkedItems,
        Vec::new(),
    )
    .await;
}

#[tokio::test]
async fn an_open_pull_request_refuses_the_delete_on_every_door() {
    let state = test_app_state_with_isolated_storage();
    let run_id = seed_run(&state, |projection| {
        projection.pull_request = Some(fabro_types::PullRequestLink {
            owner:            "denkhaus".to_string(),
            repo:             "fabro".to_string(),
            number:           7,
            state:            Some(PullRequestState::Open),
            merge_commit_sha: None,
        });
    })
    .await;
    assert_every_door_refuses(&state, &run_id, DeletionBlocker::PrOpen, Vec::new()).await;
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
    assert_every_door_refuses(
        &state,
        &run_id,
        DeletionBlocker::PublishWithoutPr,
        Vec::new(),
    )
    .await;
}

//
// Deleting a deletable run.
//

#[tokio::test]
async fn an_unarchived_deletable_run_is_deleted() {
    let state = test_app_state_with_isolated_storage();
    let run_id = seed_settled_run(&state).await;
    delete(&app(&state), &run_id, false, StatusCode::NO_CONTENT).await;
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
    delete(&app(&state), &run_id, false, StatusCode::NO_CONTENT).await;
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

    delete(&app(&state), &run_id, false, StatusCode::NO_CONTENT).await;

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

//
// The page indicator (denkhaus/work#1842): the run list's and the
// detail view's deletable fields, derived through the delete door's
// own evaluator over page-batched reads.
//

/// Each of the nine codes is produced by a test with its trigger —
/// here, through the PAGE gatherer: one page of runs, one trigger per
/// row, every row naming exactly its own code (ADR-0057 acceptance).
#[tokio::test]
async fn the_page_indicator_names_each_blocker_with_its_trigger() {
    let state = test_app_state_with_isolated_storage();
    seed_project(&state).await;

    // 1. run_active: the run is not terminal.
    let active = seed_run(&state, |projection| {
        projection.status = RunStatus::Running;
    })
    .await;
    // 2. human_needed: the run waits for an answer.
    let human = seed_run(&state, |projection| {
        projection.status = RunStatus::HumanNeeded;
    })
    .await;
    // 3. live_claim: the run holds a claim in state granted (the item's view says
    //    closed so the current-item arm stays quiet, work#2218).
    let claim_run = seed_run(&state, |_| {}).await;
    seed_closed_item(&state, "denkhaus/work#31").await;
    seed_claim(&state, &claim_run, "denkhaus/work#31").await;
    // 4. untriaged_observations: a record with no link and no decision.
    let untriaged = seed_run(&state, |_| {}).await;
    seed_observation(&state, &untriaged).await;
    // 5. filing_blocked: a record whose filing is blocked.
    let blocked = seed_run(&state, |_| {}).await;
    {
        let seq = seed_observation(&state, &blocked).await;
        state
            .work_store()
            .decide_observation(&blocked, seq, "filing_blocked", "filing failed", None)
            .await
            .expect("seed decision");
        state
            .stores
            .run_summaries
            .platform_records()
            .materialize_observation_triage(
                &blocked,
                seq,
                fabro_store::platform_records::ObservationState::FilingBlocked,
            )
            .await
            .expect("materialize filing_blocked");
    }
    // 6. open_linked_items: a directly linked item is open with no live claim.
    let open = seed_run(&state, |_| {}).await;
    {
        let seq = seed_observation(&state, &open).await;
        seed_open_item(&state, "denkhaus/work#61").await;
        seed_link(&state, &open, seq, "denkhaus/work#61").await;
        settle_record(&state, &open, seq).await;
    }
    // 7. in_progress_linked_items: a directly linked item is worked by a live claim
    //    (any run's).
    let working = seed_run(&state, |_| {}).await;
    {
        let seq = seed_observation(&state, &working).await;
        seed_link(&state, &working, seq, "denkhaus/work#71").await;
        settle_record(&state, &working, seq).await;
        let worker = RunId::new();
        state
            .work_store()
            .grant(&fabro_work::GrantRequest {
                project_id: PROJECT.to_string(),
                item_key:   "denkhaus/work#71".to_string(),
                run_id:     worker,
                lane:       "build".to_string(),
            })
            .await
            .expect("another run works the item");
    }
    // 8. open_current_work_item (work#2218): the run's own association — its
    //    ledger's latest claim, live or terminal — names an open item (the claim
    //    released; the fold cleared the row copy long ago).
    let current = seed_run(&state, |_| {}).await;
    seed_open_item(&state, "denkhaus/work#75").await;
    seed_released_claim(&state, &current, "denkhaus/work#75").await;
    // 9. pr_open: the run has a pull request that is not merged or closed.
    let pr = seed_run(&state, |projection| {
        projection.pull_request = Some(fabro_types::PullRequestLink {
            owner:            "denkhaus".to_string(),
            repo:             "fabro".to_string(),
            number:           81,
            state:            Some(PullRequestState::Open),
            merge_commit_sha: None,
        });
    })
    .await;
    // 10. publish_without_pr: the run published a branch and has no pull request.
    let published = seed_run(&state, |_| {}).await;
    state
        .stores
        .run_summaries
        .platform_records()
        .append(
            &published,
            &fabro_store::platform_records::PlatformRecord::RunBranchPublished(
                fabro_store::platform_records::RunBranchPublishedRecord {
                    run_branch: "fabro/run/published".to_string(),
                    head_sha:   "abc123".to_string(),
                    outcome:    fabro_store::platform_records::RunBranchPublishOutcome::Published,
                },
            ),
            None,
        )
        .await
        .expect("seed publish record");
    // The control: a settled run shows deletable with an empty list.
    let settled = seed_settled_run(&state).await;

    let page: Vec<fabro_types::Run> = {
        let summaries = &state.stores.run_summaries;
        let mut runs = Vec::new();
        for run_id in [
            &active, &human, &claim_run, &untriaged, &blocked, &open, &working, &current, &pr,
            &published, &settled,
        ] {
            runs.push(
                summaries
                    .get(run_id, Utc::now())
                    .await
                    .expect("run row read")
                    .expect("run row exists"),
            );
        }
        runs
    };
    let page = handler::deletion::page_deletion(&state, &page)
        .await
        .expect("the page derivation reads");

    let expected: Vec<(RunId, Vec<DeletionBlockerDetail>)> = vec![
        (active, vec![DeletionBlockerDetail::of(
            DeletionBlocker::RunActive,
        )]),
        (human, vec![DeletionBlockerDetail::of(
            DeletionBlocker::HumanNeeded,
        )]),
        (claim_run, vec![DeletionBlockerDetail::of(
            DeletionBlocker::LiveClaim,
        )]),
        (untriaged, vec![DeletionBlockerDetail::of(
            DeletionBlocker::UntriagedObservations,
        )]),
        (blocked, vec![DeletionBlockerDetail::of(
            DeletionBlocker::FilingBlocked,
        )]),
        // The one code with structured evidence (work#2120): the open
        // item's key and the state the page gatherer read.
        (open, vec![DeletionBlockerDetail {
            blocking_items: Some(vec![DeletionBlockerItem {
                item_key:   "denkhaus/work#61".to_string(),
                item_state: "open".to_string(),
            }]),
            ..DeletionBlockerDetail::of(DeletionBlocker::OpenLinkedItems)
        }]),
        (working, vec![DeletionBlockerDetail::of(
            DeletionBlocker::InProgressLinkedItems,
        )]),
        (current, vec![DeletionBlockerDetail::of(
            DeletionBlocker::OpenCurrentWorkItem,
        )]),
        (pr, vec![DeletionBlockerDetail::of(DeletionBlocker::PrOpen)]),
        (published, vec![DeletionBlockerDetail::of(
            DeletionBlocker::PublishWithoutPr,
        )]),
        (settled, Vec::new()),
    ];
    for (run_id, codes) in expected {
        assert_eq!(
            page.blockers.get(&run_id),
            Some(&codes),
            "run {run_id} names exactly its own trigger's codes"
        );
    }
}

/// The row-carried fact: the projector lifts the fold's
/// `pull_request_creation.status == failed` onto the run row in the
/// same transaction, so the page indicator reads
/// `publish_without_pr` without loading the fold.
#[tokio::test]
async fn a_failed_pull_request_creation_blocks_through_the_row() {
    let state = test_app_state_with_isolated_storage();
    let run_id = seed_run(&state, |projection| {
        projection.pull_request_creation = Some(fabro_types::PullRequestCreation {
            id:           fabro_types::PullRequestCreationId::new(),
            status:       fabro_types::PullRequestCreationStatus::Failed,
            model:        "kimi-k3".to_string(),
            force:        false,
            requested_at: Utc::now(),
            updated_at:   Utc::now(),
            pull_request: None,
            error:        Some("rate limited".to_string()),
        });
    })
    .await;
    seed_project(&state).await;

    let row = state
        .stores
        .run_summaries
        .get(&run_id, Utc::now())
        .await
        .expect("run row read")
        .expect("run row exists");
    assert!(
        row.pull_request_creation_failed,
        "the row carries the lifted creation failure"
    );

    let page = handler::deletion::page_deletion(&state, &[row])
        .await
        .expect("the page derivation reads");
    assert_eq!(
        page.blockers.get(&run_id),
        Some(&vec![DeletionBlockerDetail::of(
            DeletionBlocker::PublishWithoutPr
        )]),
        "a failed creation without a pull request blocks through the row"
    );
}

async fn list_row(app: &axum::Router, run_id: &RunId) -> Value {
    let request = axum::http::Request::builder()
        .method("GET")
        .uri(api("/runs"))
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
    let body: Value = serde_json::from_slice(&bytes).expect("list json");
    assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    body["data"]
        .as_array()
        .expect("data should be array")
        .iter()
        .find(|item| item["id"].as_str() == Some(&run_id.to_string()))
        .cloned()
        .expect("the seeded run is listed")
}

/// The runs list carries the indicator on every row: a settled run
/// reads deletable with an empty list, a blocked run reads
/// `false` with its codes — the badge's wire (ADR-0057 door
/// symmetry).
#[tokio::test]
async fn the_run_list_carries_the_deletion_indicator() {
    let state = test_app_state_with_isolated_storage();
    let settled = seed_settled_run(&state).await;
    let blocked = seed_run(&state, |_| {}).await;
    seed_observation(&state, &blocked).await;

    let app = app(&state);
    let settled_row = list_row(&app, &settled).await;
    assert_eq!(
        settled_row["deletable"], true,
        "a run with no blocker shows deletable: true in the list"
    );
    assert_eq!(
        settled_row["deletion_blockers"],
        json!([]),
        "a run with no blocker shows an empty list in the list"
    );
    let blocked_row = list_row(&app, &blocked).await;
    assert_eq!(
        blocked_row["deletable"], false,
        "a blocked run shows deletable: false in the list"
    );
    assert_eq!(
        blocked_row["deletion_blockers"],
        json!([DeletionBlockerDetail::of(
            DeletionBlocker::UntriagedObservations
        )]),
        "the blocked row names its blocker with its meaning"
    );
}

/// The detail read carries the same indicator (`fabro inspect`-style
/// reasons, ADR-0057 door symmetry), derived through the SAME gatherer
/// as the list.
#[tokio::test]
async fn the_run_detail_carries_the_deletion_indicator() {
    let state = test_app_state_with_isolated_storage();
    let settled = seed_settled_run(&state).await;
    let blocked = seed_run(&state, |_| {}).await;
    seed_observation(&state, &blocked).await;

    let app = app(&state);
    for (run_id, deletable, codes) in [
        (&settled, true, json!([])),
        (
            &blocked,
            false,
            json!([DeletionBlockerDetail::of(
                DeletionBlocker::UntriagedObservations
            )]),
        ),
    ] {
        let request = axum::http::Request::builder()
            .method("GET")
            .uri(api(&format!("/runs/{run_id}")))
            .body(Body::empty())
            .expect("request");
        let response = app.clone().oneshot(request).await.expect("response");
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        let body: Value = serde_json::from_slice(&bytes).expect("detail json");
        assert_eq!(
            body["deletable"], deletable,
            "the detail carries deletable like the list: {body}"
        );
        assert_eq!(
            body["deletion_blockers"], codes,
            "the detail carries the blockers like the list"
        );
    }
}

/// The counts change (ADR-0057): the run list's `untriaged` counts the
/// records whose DERIVED triage state is untriaged — a reviewed record
/// (a `no_filing` decision, no link) no longer counts, so the list and
/// the indicator agree.
#[tokio::test]
async fn a_reviewed_record_no_longer_counts_as_untriaged_in_the_list() {
    let state = test_app_state_with_isolated_storage();
    seed_project(&state).await;
    let reviewed_run = seed_run(&state, |_| {}).await;
    {
        let seq = seed_observation(&state, &reviewed_run).await;
        state
            .work_store()
            .decide_observation(
                &reviewed_run,
                seq,
                "no_filing",
                "judged: no item warranted",
                None,
            )
            .await
            .expect("seed decision");
        state
            .stores
            .run_summaries
            .platform_records()
            .materialize_observation_triage(
                &reviewed_run,
                seq,
                fabro_store::platform_records::ObservationState::Reviewed,
            )
            .await
            .expect("materialize reviewed");
    }
    // The neighbor: an untriaged record still counts.
    let untriaged_run = seed_run(&state, |_| {}).await;
    seed_observation(&state, &untriaged_run).await;

    let app = app(&state);
    let reviewed_row = list_row(&app, &reviewed_run).await;
    assert_eq!(
        reviewed_row["observation_counts"]["total"], 1,
        "the record is counted in total"
    );
    assert_eq!(
        reviewed_row["observation_counts"]["untriaged"], 0,
        "a reviewed record no longer counts as untriaged"
    );
    assert_eq!(
        reviewed_row["deletable"], true,
        "a reviewed record settles — the run is deletable"
    );
    let untriaged_row = list_row(&app, &untriaged_run).await;
    assert_eq!(
        untriaged_row["observation_counts"]["untriaged"], 1,
        "an untriaged record still counts"
    );
}
