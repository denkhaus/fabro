//! The origin-branch cascade's two arms (denkhaus/work#2068): GitHub
//! origins delete the ref through the forge API, every other origin
//! pushes with git FROM the server-owned repo context. The fail-safe
//! semantics the doors share: a failing forge answer keeps the run,
//! and only a confirmed-missing ref counts as success.
//!
//! The fixtures seed run rows and chain state through the stores and
//! drive REAL git against throwaway bare origins for the non-GitHub
//! arm — never through a hand-written runtime file.

use std::path::Path;

use axum::http::StatusCode;
use chrono::Utc;
use fabro_store::platform_records::{
    PlatformRecord, RunBranchPublishOutcome, RunBranchPublishedRecord,
};
use fabro_types::{DirtyStatus, GitContext, RunId, RunStatus};
use httpmock::MockServer;
use tokio::fs;
use tokio::process::Command;

use super::handler::deletion::delete_run_origin_branch;
use super::*;
use crate::test_support::{create_github_token_app_state, test_app_state_with_isolated_storage};

const TOKEN: &str = "ghu_test";

/// A terminal run row + projection carrying the git context, seeded the
/// projector's way (row + `petri_projection` insert).
async fn seed_run_with_origin(state: &AppState, origin_url: &str) -> (RunId, String) {
    let run_id = RunId::new();
    let run_branch = format!("fabro/run/{run_id}");
    let mut projection = fabro_types::RunProjection::new(
        "origin-branch fixture".to_string(),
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
            labels: std::collections::HashMap::new(),
            provenance: fabro_types::test_support::test_run_provenance(),
            definition_blob: None,
            spec_blob: None,
            git: Some(GitContext {
                origin_url: origin_url.to_string(),
                branch:     run_branch.clone(),
                sha:        None,
                dirty:      DirtyStatus::Clean,
            }),
            fork_source_ref: None,
            admission: fabro_types::PetriAdmission::default(),
        },
        Utc::now(),
    );
    projection.status = RunStatus::Succeeded {
        reason: fabro_types::SuccessReason::Completed,
    };
    let pool = state.stores.run_summaries.pool();
    let mut tx = pool.begin().await.expect("seed tx");
    fabro_store::RunSummaryStore::write_petri_run_row_on_connection(&mut tx, &run_id, &projection)
        .await
        .expect("run row seed writes");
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
    .expect("projection row seed");
    tx.commit().await.expect("seed tx commits");
    (run_id, run_branch)
}

/// The record the publish sweep writes when the branch went out: the
/// cascade's input.
async fn seed_branch_published(state: &AppState, run_id: &RunId, run_branch: &str) {
    state
        .stores
        .run_summaries
        .platform_records()
        .append(
            run_id,
            &PlatformRecord::RunBranchPublished(RunBranchPublishedRecord {
                run_branch: run_branch.to_string(),
                head_sha:   "1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b".to_string(),
                outcome:    RunBranchPublishOutcome::Published,
            }),
            None,
        )
        .await
        .expect("publish record seed");
}

async fn run_git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .await
        .expect("git runs");
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert!(output.status.success(), "git {args:?} failed: {stderr}");
    stderr
}

/// A throwaway bare origin with `refs/heads/{branch}` pushed from a
/// scratch work repository. Returns the origin's path.
async fn seed_bare_origin(branch: &str) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().expect("temp origin home");
    let origin = dir.path().join("origin.git");
    run_git(dir.path(), &[
        "init",
        "--bare",
        origin.to_str().expect("utf8 origin path"),
    ])
    .await;
    let work = dir.path().join("work");
    run_git(dir.path(), &[
        "init",
        work.to_str().expect("utf8 work path"),
    ])
    .await;
    run_git(&work, &["config", "user.email", "fixture@example.com"]).await;
    run_git(&work, &["config", "user.name", "Fixture"]).await;
    let file = work.join("file.txt");
    fs::write(&file, "fixture").await.expect("fixture file");
    run_git(&work, &["add", "."]).await;
    run_git(&work, &["commit", "-m", "fixture"]).await;
    run_git(&work, &["branch", branch]).await;
    run_git(&work, &[
        "push",
        origin.to_str().expect("utf8 origin path"),
        branch,
    ])
    .await;
    (dir, origin)
}

/// The bare origin's refs under `refs/heads/`.
async fn origin_branches(origin: &Path) -> Vec<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(origin)
        .args(["for-each-ref", "--format=%(refname:short)", "refs/heads"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .await
        .expect("git for-each-ref runs");
    assert!(output.status.success(), "git for-each-ref answers");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::to_string)
        .collect()
}

//
// The GitHub arm: the forge API.
//

/// The happy path: the delete is one DELETE-ref call with the minted
/// token, and it succeeds — no git process, no repo context.
#[tokio::test]
async fn a_github_origin_deletes_the_ref_through_the_api() {
    let github = MockServer::start();
    let state = create_github_token_app_state(Some(TOKEN), Some(github.base_url()));
    let (run_id, run_branch) =
        seed_run_with_origin(&state, "https://github.com/acme/widgets.git").await;
    seed_branch_published(&state, &run_id, &run_branch).await;

    let ref_mock = github.mock(|when, then| {
        when.method("DELETE")
            .path(format!("/repos/acme/widgets/git/refs/heads/{run_branch}"))
            .header("authorization", format!("Bearer {TOKEN}"));
        then.status(204);
    });

    delete_run_origin_branch(&state, &run_id)
        .await
        .expect("the forge deleted the ref");

    assert_eq!(
        ref_mock.calls(),
        1,
        "exactly one DELETE-ref call carries the cascade"
    );
}

/// A ref that is already gone is SUCCESS — both missing-ref answers the
/// forge produces (the documented 422 "Reference does not exist" and a
/// bare 404), the exact semantics the old push stderr granted.
#[tokio::test]
async fn a_github_origin_with_the_ref_already_gone_succeeds() {
    for (status, body) in [
        (422u16, r#"{"message":"Reference does not exist"}"#),
        (404, r#"{"message":"Not Found"}"#),
    ] {
        let github = MockServer::start();
        let state = create_github_token_app_state(Some(TOKEN), Some(github.base_url()));
        let (run_id, run_branch) =
            seed_run_with_origin(&state, "https://github.com/acme/widgets.git").await;
        seed_branch_published(&state, &run_id, &run_branch).await;
        github.mock(|when, then| {
            when.method("DELETE")
                .path(format!("/repos/acme/widgets/git/refs/heads/{run_branch}"));
            then.status(status).body(body);
        });

        delete_run_origin_branch(&state, &run_id)
            .await
            .unwrap_or_else(|_| panic!("status {status} names a missing ref: success"));
    }
}

/// A forge that refuses the write refuses the delete: BAD_GATEWAY, the
/// run stays until the forge answers.
#[tokio::test]
async fn a_failing_github_forge_refuses_the_delete() {
    let github = MockServer::start();
    let state = create_github_token_app_state(Some(TOKEN), Some(github.base_url()));
    let (run_id, run_branch) =
        seed_run_with_origin(&state, "https://github.com/acme/widgets.git").await;
    seed_branch_published(&state, &run_id, &run_branch).await;
    github.mock(|when, then| {
        when.method("DELETE")
            .path(format!("/repos/acme/widgets/git/refs/heads/{run_branch}"));
        then.status(500).body("boom");
    });

    let error = delete_run_origin_branch(&state, &run_id)
        .await
        .expect_err("a failing forge refuses the delete");

    assert_eq!(error.status(), StatusCode::BAD_GATEWAY);
}

//
// The non-GitHub arm: the git push from the server-owned repo context.
//

/// The happy path: the push deletes the branch on a real bare origin,
/// running FROM the server-owned repo context (the fix for the prod
/// break: the server process's cwd — `/` in the container — is never
/// consulted).
#[tokio::test]
async fn a_local_origin_pushes_the_delete_from_the_server_owned_repo_context() {
    let state = test_app_state_with_isolated_storage();
    let branch = "fabro/run/fixture";
    let (_origin_dir, origin) = seed_bare_origin(branch).await;

    let (run_id, _) = seed_run_with_origin(&state, &origin.display().to_string()).await;
    seed_branch_published(&state, &run_id, branch).await;

    delete_run_origin_branch(&state, &run_id)
        .await
        .expect("the origin branch dies with the run");

    assert!(
        !origin_branches(&origin)
            .await
            .iter()
            .any(|name| name == branch),
        "the branch is gone from the origin"
    );
    // The server-owned repo context was created under the storage root,
    // where the fix roots the git call:
    let work_dir = super::git_work_dir::git_work_dir(&state.server_storage_dir());
    assert!(work_dir.join("HEAD").exists(), "the repo context exists");
}

/// A branch that is already gone is success: the "remote ref does not
/// exist" stderr arm stays the idempotent success path.
#[tokio::test]
async fn a_local_origin_with_the_branch_already_gone_succeeds() {
    let state = test_app_state_with_isolated_storage();
    let (_origin_dir, origin) = seed_bare_origin("holder").await;
    let branch = "fabro/run/never-pushed";

    let (run_id, _) = seed_run_with_origin(&state, &origin.display().to_string()).await;
    seed_branch_published(&state, &run_id, branch).await;

    delete_run_origin_branch(&state, &run_id)
        .await
        .expect("a missing branch is a success for the idempotent cascade");
}

/// A local forge that refuses the delete (denyDeletes) refuses the
/// delete: BAD_GATEWAY, and the branch stays on the origin.
#[tokio::test]
async fn a_failing_local_forge_keeps_the_branch_and_refuses_the_delete() {
    let state = test_app_state_with_isolated_storage();
    let (origin_dir, origin) = seed_bare_origin("fabro/run/fixture").await;
    run_git(&origin, &["config", "receive.denyDeletes", "true"]).await;
    let branch = "fabro/run/fixture";

    let (run_id, _) = seed_run_with_origin(&state, &origin.display().to_string()).await;
    seed_branch_published(&state, &run_id, branch).await;

    let error = delete_run_origin_branch(&state, &run_id)
        .await
        .expect_err("a refusing forge refuses the delete");

    assert_eq!(error.status(), StatusCode::BAD_GATEWAY);
    assert!(
        origin_branches(&origin)
            .await
            .iter()
            .any(|name| name == branch),
        "the branch stays on the origin until the forge answers"
    );
    drop(origin_dir);
}

/// The hook pin: a hostile pre-push hook in the server-owned repo
/// context must never run — `core.hooksPath=/dev/null` keeps the
/// cascade a forge write. This is the exact prod hazard the old cwd
/// carried (the line's own lefthook living at the server's cwd).
#[tokio::test]
async fn the_cascade_never_runs_a_hook_from_the_server_owned_repo_context() {
    let state = test_app_state_with_isolated_storage();
    let (_origin_dir, origin) = seed_bare_origin("fabro/run/fixture").await;
    let branch = "fabro/run/fixture";

    let (run_id, _) = seed_run_with_origin(&state, &origin.display().to_string()).await;
    seed_branch_published(&state, &run_id, branch).await;

    // Plant the hostile hook where the cascade pushes FROM:
    let work_dir = super::git_work_dir::git_work_dir(&state.server_storage_dir());
    let hooks = work_dir.join("hooks");
    fs::create_dir_all(&hooks)
        .await
        .expect("hooks dir in the repo context");
    let marker = work_dir.join("hook-ran");
    #[cfg(target_family = "unix")]
    let hook = format!("#!/bin/sh\ntouch {}\nexit 1\n", marker.display());
    #[cfg(target_family = "unix")]
    fs::write(hooks.join("pre-push"), hook)
        .await
        .expect("hostile hook written");
    #[cfg(target_family = "unix")]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            hooks.join("pre-push"),
            std::fs::Permissions::from_mode(0o755),
        )
        .await
        .expect("hook executable");
    }

    #[cfg(target_family = "unix")]
    delete_run_origin_branch(&state, &run_id)
        .await
        .expect("the hook never gates the cascade");

    #[cfg(target_family = "unix")]
    assert!(
        !marker.exists(),
        "the pre-push hook in the repo context must never run"
    );
}
