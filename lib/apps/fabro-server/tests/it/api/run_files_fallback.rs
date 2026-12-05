//! The terminal run's files doors survive sandbox death
//! (denkhaus/work#1933): the git fallback serves the committed diff from
//! the run's branch tip on the origin (branch-first), then — for a merged
//! run whose branch is already deleted — from the merge commit's second
//! parent, and run deletion cascades the origin branch's deletion
//! (branch lifetime = run lifetime). Every fixture drives REAL git
//! against a local origin repository; the dead sandbox is a recorded
//! provider whose connect fails deterministically, exactly the
//! sandbox-gone error the live resolution answers with today.

#![expect(
    clippy::disallowed_methods,
    reason = "integration tests stage git fixtures with sync std::process and std::fs"
)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use fabro_store::platform_records::{PlatformRecord, RunBranchPublishOutcome};
use fabro_types::{
    DirtyStatus, GitContext, PullRequestLink, PullRequestState, RunId, RunSandbox,
    RunSandboxInstance, RunSandboxPlan, RunSandboxRuntime, RunStatus, StartRecord, SuccessReason,
};
use tower::ServiceExt;

use crate::helpers::{api, test_settings};

/// The committed file content a fixture branch carries — the pin looks
/// for this string in the served file contents.
const BRANCH_FILE_CONTENT: &str = "the committed branch content";

// ── The git origin fixture ────────────────────────────────────────────────

/// A real local origin repository with a base commit and a run branch on
/// top — the shape `run_publish` leaves behind for a successful run.
struct OriginFixture {
    origin:        PathBuf,
    base_sha:      String,
    run_branch:    String,
    branch_tip:    Option<String>,
    merge_sha:     Option<String>,
    /// The merge commit's second parent — the deleted branch's tip.
    second_parent: Option<String>,
}

/// What happened to the run branch on the origin.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BranchFate {
    /// The branch stays on the origin, never merged (the failed-run shape
    /// is impossible here — the fixture only models published branches).
    Alive,
    /// The branch merged with a merge commit and the branch stays on the
    /// origin — the new world (`delete_branch_on_merge=false`).
    Merged,
    /// The branch merged with a merge commit and was then deleted —
    /// the legacy shape the reconstruction serves.
    MergedAndDeleted,
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = raw_git(dir, args);
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// Git without the success assertion, for probes whose failure IS the
/// answer (a ref that should be gone).
fn git_probe(dir: &Path, args: &[&str]) -> bool {
    raw_git(dir, args).status.success()
}

fn raw_git(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .arg("-c")
        .arg("user.name=Fixture")
        .arg("-c")
        .arg("user.email=fixture@fabro.sh")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("git spawns")
}

fn commit_file(dir: &Path, name: &str, content: &str) -> String {
    std::fs::write(dir.join(name), content).expect("fixture file writes");
    git(dir, &["add", name]);
    git(dir, &["commit", "-m", &format!("add {name}")]);
    git(dir, &["rev-parse", "HEAD"])
}

/// An origin with `base.txt` on main and the run branch carrying
/// `feature.txt`. The branch's fate models the two worlds:
/// `BranchFate::Alive` keeps it on the origin (the new world,
/// `delete_branch_on_merge=false`); `MergedAndDeleted` merges with a
/// merge commit and deletes the branch — the legacy-run shape.
fn origin_fixture(run_branch: &str, fate: BranchFate) -> OriginFixture {
    let dir = tempfile::tempdir().expect("fixture tempdir").keep();
    git(&dir, &["init", "--initial-branch=main"]);
    let base_sha = commit_file(&dir, "base.txt", "base\n");
    git(&dir, &["checkout", "-b", run_branch]);
    let branch_tip = commit_file(&dir, "feature.txt", BRANCH_FILE_CONTENT);

    let (merge_sha, second_parent) = match fate {
        BranchFate::Alive => (None, None),
        BranchFate::Merged | BranchFate::MergedAndDeleted => {
            git(&dir, &["checkout", "main"]);
            git(&dir, &["merge", "--no-ff", "--no-edit", run_branch]);
            let merge_sha = git(&dir, &["rev-parse", "HEAD"]);
            let parents = git(&dir, &["show", "-s", "--format=%P", "HEAD"]);
            let second = parents
                .split_whitespace()
                .nth(1)
                .expect("a no-ff merge has two parents")
                .to_string();
            if fate == BranchFate::MergedAndDeleted {
                git(&dir, &["branch", "-D", run_branch]);
                assert!(
                    !git_probe(&dir, &["rev-parse", "--verify", run_branch]),
                    "the branch should be gone"
                );
            }
            (Some(merge_sha), Some(second))
        }
    };

    let branch_tip = if second_parent.is_none() || fate == BranchFate::Merged {
        Some(branch_tip)
    } else {
        None
    };

    OriginFixture {
        origin: dir,
        base_sha,
        run_branch: run_branch.to_string(),
        branch_tip,
        merge_sha,
        second_parent,
    }
}

// ── The seeded run ────────────────────────────────────────────────────────

/// The test app with its store bundle in reach: the pins seed the run row
/// and append the publish record through the same store the server reads.
fn fallback_app() -> (
    Arc<fabro_server::server::AppState>,
    Arc<fabro_store::Database>,
) {
    let settings = test_settings();
    let (store, artifact_store) = fabro_server::test_support::test_store_bundle();
    let state = fabro_server::test_support::test_app_state_with_store(
        settings.server_settings,
        settings.manifest_run_defaults,
        5,
        Arc::clone(&store),
        artifact_store,
    );
    (state, store)
}

/// Seed a terminal run. With `dead_sandbox`, the sandbox record names a
/// provider no test server can connect to — the deterministic
/// sandbox-gone error the live resolution answers with. With `None`, the
/// run has no sandbox record (the delete pin needs the run to delete
/// cleanly; the files pins need the dead record).
async fn seed_terminal_run(
    store: &Arc<fabro_store::Database>,
    run_id: &RunId,
    fixture: &OriginFixture,
    pull_request: Option<PullRequestLink>,
    dead_sandbox: bool,
) {
    let mut projection = fabro_types::RunProjection::new(
        "the surviving files run".to_string(),
        fabro_types::RunSpec {
            run_id:              *run_id,
            settings:            fabro_types::WorkflowSettings::default(),
            graph:               fabro_types::RunGraph::new("test"),
            graph_source:        None,
            workflow_slug:       Some("develop".to_string()),
            workflow_version_id: None,
            target:              None,
            automation:          None,
            source_directory:    None,
            labels:              std::collections::HashMap::new(),
            provenance:          fabro_types::test_support::test_run_provenance(),
            definition_blob:     None,
            spec_blob:           None,
            git:                 Some(GitContext {
                origin_url: fixture.origin.display().to_string(),
                branch:     "main".to_string(),
                sha:        Some(fixture.base_sha.clone()),
                dirty:      DirtyStatus::Clean,
            }),
            fork_source_ref:     None,
            admission:           fabro_types::PetriAdmission::default(),
        },
        chrono::Utc::now(),
    );
    projection.status = RunStatus::Succeeded {
        reason: SuccessReason::Completed,
    };
    projection.start = Some(StartRecord {
        start_time: chrono::Utc::now(),
        run_branch: Some(fixture.run_branch.clone()),
        base_sha:   Some(fixture.base_sha.clone()),
    });
    projection.pull_request = pull_request;
    // The dead sandbox: a provider the test server cannot connect to.
    projection.sandbox = dead_sandbox.then(|| {
        RunSandbox::ready(
            RunSandboxPlan {
                provider: fabro_types::SandboxProviderKind::try_new("daytona").expect("kind"),
                image:    None,
                snapshot: None,
            },
            RunSandboxInstance {
                provider:          fabro_types::SandboxProviderKind::try_new("daytona")
                    .expect("kind"),
                image:             None,
                snapshot:          None,
                runtime:           RunSandboxRuntime {
                    id:                format!("sbx-{run_id}"),
                    working_directory: "/workspace/the-repo".to_string(),
                    repo_cloned:       None,
                    clone_origin_url:  None,
                    clone_branch:      None,
                    workspace_root:    None,
                    repos_root:        None,
                    primary_repo_path: None,
                    primary_repo_link: None,
                },
                ready_duration_ms: None,
                retained:          Some(true),
            },
        )
    });

    let pool = store.run_summary_store().pool();
    let mut tx = pool.begin().await.expect("seed tx");
    fabro_store::RunSummaryStore::write_petri_run_row_on_connection(&mut tx, run_id, &projection)
        .await
        .expect("seed run row");
    let projection_json = serde_json::to_string(&projection).expect("projection json");
    sqlx::query(
        "INSERT INTO petri_projection (run_id, projection_json, fold_json, positions_json, \
         stream_seq, updated_at_ms) VALUES (?, ?, '{}', '{}', 0, 0) \
         ON CONFLICT(run_id) DO UPDATE SET projection_json = excluded.projection_json",
    )
    .bind(run_id.to_string())
    .bind(projection_json)
    .execute(&mut *tx)
    .await
    .expect("seed projection row");
    tx.commit().await.expect("seed commit");
}

async fn append_published_record(
    store: &Arc<fabro_store::Database>,
    run_id: &RunId,
    fixture: &OriginFixture,
) {
    store
        .run_summary_store()
        .platform_records()
        .append(
            run_id,
            &PlatformRecord::RunBranchPublished(
                fabro_store::platform_records::RunBranchPublishedRecord {
                    run_branch: fixture.run_branch.clone(),
                    head_sha:   fixture
                        .branch_tip
                        .clone()
                        .or_else(|| fixture.second_parent.clone())
                        .expect("the fixture knows the pushed commit"),
                    outcome:    RunBranchPublishOutcome::Published,
                },
            ),
            None,
        )
        .await
        .expect("publish record seed");
}

async fn get_files(
    state: &Arc<fabro_server::server::AppState>,
    run_id: &RunId,
) -> (StatusCode, serde_json::Value) {
    let app = fabro_server::test_support::build_test_router(Arc::clone(state));
    let response = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!(
                    "{}?scope=committed",
                    api(&format!("/runs/{run_id}/files"))
                ))
                .body(Body::empty())
                .expect("the files request builds"),
        )
        .await
        .expect("the files request completes");
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the files body reads");
    (
        status,
        serde_json::from_slice(&body).expect("the files body is JSON"),
    )
}

fn contents_of(body: &serde_json::Value, name: &str) -> Option<String> {
    body["data"]
        .as_array()?
        .iter()
        .find(|entry| entry["new_file"]["name"] == name)
        .and_then(|entry| entry["new_file"]["contents"].as_str())
        .map(str::to_string)
}

// ── The pins ──────────────────────────────────────────────────────────────

/// PIN (denkhaus/work#1933): a dead-sandbox terminal run serves file
/// CONTENT from its branch tip on the origin — the diff view survives
/// the sandbox.
#[tokio::test]
async fn a_dead_sandbox_run_serves_file_content_from_its_branch() {
    let (state, store) = fallback_app();
    let run_id = RunId::new();
    let fixture = origin_fixture(&format!("fabro/run/{run_id}"), BranchFate::Alive);
    seed_terminal_run(&store, &run_id, &fixture, None, true).await;

    let (status, body) = get_files(&state, &run_id).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the dead sandbox does not kill the files view: {body}"
    );
    assert_eq!(
        body["meta"]["source"].as_str(),
        Some("origin"),
        "the served diff comes from the origin branch: {body}"
    );
    assert_eq!(
        contents_of(&body, "feature.txt").as_deref(),
        Some(BRANCH_FILE_CONTENT),
        "the branch file's real content is served: {body}"
    );
}

/// PIN (denkhaus/work#1933): a branch-deleted merged run serves from the
/// merge commit's second parent — the legacy runs whose branch is already
/// gone keep their files view.
#[tokio::test]
async fn a_branch_deleted_merged_run_serves_from_the_merge_commit() {
    let (state, store) = fallback_app();
    let run_id = RunId::new();
    let fixture = origin_fixture(&format!("fabro/run/{run_id}"), BranchFate::MergedAndDeleted);
    let merge_sha = fixture.merge_sha.clone().expect("the fixture merged");
    seed_terminal_run(
        &store,
        &run_id,
        &fixture,
        Some(PullRequestLink {
            owner:            "fixture".to_string(),
            repo:             "origin".to_string(),
            number:           806,
            state:            Some(PullRequestState::Merged),
            merge_commit_sha: Some(merge_sha),
        }),
        true,
    )
    .await;

    let (status, body) = get_files(&state, &run_id).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the merged run's files view survives its deleted branch: {body}"
    );
    assert_eq!(body["meta"]["source"].as_str(), Some("origin"));
    assert_eq!(
        contents_of(&body, "feature.txt").as_deref(),
        Some(BRANCH_FILE_CONTENT),
        "content resolved through the merge commit's second parent: {body}"
    );
}

/// PIN (denkhaus/work#1933): run deletion cascades the origin branch's
/// deletion — branch lifetime = run lifetime. The run is deletable (its
/// PR merged; ADR-0057's pr_open blocker guarantees no open PR behind a
/// cascade).
#[tokio::test]
async fn deleting_a_run_cascades_its_origin_branch() {
    let (state, store) = fallback_app();
    let run_id = RunId::new();
    let fixture = origin_fixture(&format!("fabro/run/{run_id}"), BranchFate::Merged);
    let merge_sha = fixture.merge_sha.clone().expect("the fixture merged");
    seed_terminal_run(
        &store,
        &run_id,
        &fixture,
        Some(PullRequestLink {
            owner:            "fixture".to_string(),
            repo:             "origin".to_string(),
            number:           806,
            state:            Some(PullRequestState::Merged),
            merge_commit_sha: Some(merge_sha),
        }),
        false,
    )
    .await;
    append_published_record(&store, &run_id, &fixture).await;
    assert!(
        git_probe(&fixture.origin, &[
            "rev-parse",
            "--verify",
            &format!("refs/heads/{}", fixture.run_branch)
        ]),
        "the fixture's branch exists before the delete"
    );

    let app = fabro_server::test_support::build_test_router(Arc::clone(&state));
    let response = app
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri(api(&format!("/runs/{run_id}")))
                .body(Body::empty())
                .expect("the delete request builds"),
        )
        .await
        .expect("the delete request completes");
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the delete body reads");
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "the deletable run deletes: {}",
        String::from_utf8_lossy(&body)
    );
    assert!(
        !git_probe(&fixture.origin, &[
            "rev-parse",
            "--verify",
            &format!("refs/heads/{}", fixture.run_branch)
        ]),
        "the origin branch died with the run"
    );
}
