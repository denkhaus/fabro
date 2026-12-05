//! The git fallback behind the terminal run's files doors
//! (denkhaus/work#1933): when a terminal run's sandbox is gone, its
//! committed work is still readable on the forge. Resolution is
//! BRANCH-FIRST:
//!
//! 1. the run's `start.run_branch` tip on the origin (branch lifetime = run
//!    lifetime — the branch survives until the run is deleted);
//! 2. a merged pull request's merge commit — its second parent is the branch
//!    tip for merge commits, and the commit itself for squash and rebase merges
//!    (the line's merge shape) — with the SHA taken from the stored link or
//!    reconstructed through the forge's pull request read for links that merged
//!    before the field existed;
//! 3. nothing: the caller serves the stored final patch, as before.
//!
//! No rehydrate containers: the server fetches exactly the ends of the
//! diff into a per-request shallow bare clone, checks the resolved tip
//! out into a worktree, and hands the doors a [`SandboxCheckout`] over
//! it. Every door keeps its own shape, caps and denylist — the fallback
//! only changes where the bytes come from.

use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use fabro_types::{RunId, normalize_git_commit_sha};
use sandbox_driver::SandboxProvider as _;
use tokio::process::Command;
use tokio::time::timeout;
use tracing::{debug, info, warn};

use crate::git_checkout::{GitAuthConfig, resolve_git_read_auth_config};
use crate::run_files::SandboxCheckout;
use crate::server::AppState;

/// Whole-resolution budget for one fallback attempt: a fetch from the
/// origin is network work; a chain that never settles yields the door to
/// the stored-patch fallback instead of hanging it. Generous enough for
/// a cold fetch of the two diff ends from GitHub.
const RESOLUTION_BUDGET: Duration = Duration::from_mins(1);

/// One network git step's budget. The fetch is the long pole; the
/// plumbing steps (init, rev-parse, worktree add) are local work and
/// finish far inside it.
const GIT_STEP_TIMEOUT: Duration = Duration::from_secs(45);

/// A resolved git fallback: a checkout over a worktree of the fetched
/// commit, and the commit the diff resolves against. The temp
/// directories live as long as the resolution — the checkout reads them,
/// and the fields die in declaration order, so the directories outlive
/// every read through them.
pub(crate) struct GitFallback {
    pub(crate) checkout: SandboxCheckout,
    /// The commit the diff resolves to: the branch tip, or the merge
    /// commit's second parent (the commit itself for a squash/rebase
    /// merge).
    pub(crate) to_sha:   String,
    _bare:               tempfile::TempDir,
    _worktree:           tempfile::TempDir,
}

/// Resolve a dead-sandbox run's committed work from the forge, in the
/// order the design fixed. `None` means every step failed — the caller
/// serves the stored final patch.
pub(crate) async fn resolve(
    state: &Arc<AppState>,
    projection: &fabro_store::RunProjection,
    run_id: &RunId,
) -> Option<GitFallback> {
    match timeout(
        RESOLUTION_BUDGET,
        resolve_under_budget(state, projection, run_id),
    )
    .await
    {
        Ok(resolved) => resolved,
        Err(_elapsed) => {
            warn!(
                run_id = %run_id,
                budget_secs = RESOLUTION_BUDGET.as_secs(),
                "the git fallback resolution exceeded its budget; serving the stored final patch"
            );
            None
        }
    }
}

async fn resolve_under_budget(
    state: &Arc<AppState>,
    projection: &fabro_store::RunProjection,
    run_id: &RunId,
) -> Option<GitFallback> {
    let origin_url = projection
        .spec
        .git
        .as_ref()
        .map(|git| git.origin_url.clone())?;
    let base_sha = projection.start.as_ref()?.base_sha.clone()?;

    // (a) Branch-first: the run branch's tip on the origin.
    if let Some(run_branch) = projection
        .start
        .as_ref()
        .and_then(|start| start.run_branch.clone())
    {
        match resolve_branch(state, &origin_url, &run_branch, &base_sha, run_id).await {
            Ok(resolved) => {
                info!(
                    run_id = %run_id,
                    source = "origin_branch",
                    to_sha = %resolved.to_sha,
                    "serving the run's files from its origin branch"
                );
                return Some(resolved);
            }
            Err(reason) => debug!(
                run_id = %run_id,
                run_branch = %run_branch,
                reason = %reason,
                "the origin branch did not resolve for the files fallback"
            ),
        }
    }

    // (b) The merged pull request's merge commit.
    if let Some(link) = projection.pull_request.as_ref() {
        match resolve_merge_commit(state, &origin_url, link, &base_sha, run_id).await {
            Ok(resolved) => {
                info!(
                    run_id = %run_id,
                    source = "merge_commit",
                    to_sha = %resolved.to_sha,
                    "serving the run's files from its pull request's merge commit"
                );
                return Some(resolved);
            }
            Err(reason) => debug!(
                run_id = %run_id,
                pr_number = link.number,
                reason = %reason,
                "the merge commit did not resolve for the files fallback"
            ),
        }
    }

    // (c) Nothing: the caller serves the stored final patch.
    None
}

/// (a) The branch is alive: fetch its tip, then the base commit, and
/// check the tip out into a worktree.
async fn resolve_branch(
    state: &Arc<AppState>,
    origin_url: &str,
    run_branch: &str,
    base_sha: &str,
    run_id: &RunId,
) -> Result<GitFallback, String> {
    let session = FetchSession::begin(origin_url, state).await?;
    session
        .fetch_ref(&format!("+refs/heads/{run_branch}:refs/heads/{run_branch}"))
        .await?;
    let to_sha = session
        .rev_parse(&format!("refs/heads/{run_branch}^{{commit}}"))
        .await?;
    session.ensure_commit(base_sha).await?;
    session.finish_worktree(run_id, &to_sha).await
}

/// (b) The branch is gone but the pull request merged: the merge
/// commit's second parent is the branch tip; a squash or rebase merge
/// has no second parent and the merge commit itself carries the run's
/// final tree. The SHA comes from the stored link, or from the forge's
/// pull request read for links that merged before the field existed.
async fn resolve_merge_commit(
    state: &Arc<AppState>,
    origin_url: &str,
    link: &fabro_types::PullRequestLink,
    base_sha: &str,
    run_id: &RunId,
) -> Result<GitFallback, String> {
    let merge_sha = match link.merge_commit_sha.as_deref() {
        Some(sha) if normalize_git_commit_sha(sha).is_some() => sha.to_string(),
        _ => fetch_merge_commit_sha_from_forge(state, link)
            .await
            .ok_or_else(|| {
                "no stored merge commit sha and the forge read did not yield one".to_string()
            })?,
    };

    let session = FetchSession::begin(origin_url, state).await?;
    session.ensure_commit(&merge_sha).await?;
    let parents = session.commit_parents(&merge_sha).await?;
    // Second parent for a merge commit; the commit itself for a squash
    // or rebase merge — either way the run's final tree.
    let to_sha = match parents.as_slice() {
        [_, second, ..] if normalize_git_commit_sha(second).is_some() => second.clone(),
        _ => merge_sha.clone(),
    };
    if to_sha != merge_sha {
        session.ensure_commit(&to_sha).await?;
    }
    session.ensure_commit(base_sha).await?;
    session.finish_worktree(run_id, &to_sha).await
}

/// The merge commit's SHA for a link that carries none: the forge's
/// pull request read. Read-only; `None` on any failure, and the caller
/// falls through to the stored patch.
async fn fetch_merge_commit_sha_from_forge(
    state: &Arc<AppState>,
    link: &fabro_types::PullRequestLink,
) -> Option<String> {
    let settings = state.server_settings();
    let credentials = state
        .github_credentials(&settings.server.integrations.github)
        .await
        .ok()??;
    let context =
        fabro_github::GitHubContext::new(&credentials, state.github_api_base_url.as_str());
    let detail = fabro_github::get_pull_request(&context, &link.owner, &link.repo, link.number)
        .await
        .ok()?;
    if !detail.merged {
        return None;
    }
    detail
        .merge_commit_sha
        .filter(|sha| normalize_git_commit_sha(sha).is_some())
}

/// One resolution's shallow fetch session: a per-request bare clone that
/// receives exactly the commits the committed diff reads, and the
/// worktree the doors read through.
struct FetchSession {
    bare:      tempfile::TempDir,
    worktree:  tempfile::TempDir,
    /// The URL the fetch rides: the HTTPS form when the auth env is
    /// built for it, the raw origin otherwise (a local fixture, a
    /// self-hosted remote with ambient credentials).
    fetch_url: String,
    auth:      Option<GitAuthConfig>,
}

impl FetchSession {
    async fn begin(origin_url: &str, state: &Arc<AppState>) -> Result<Self, String> {
        let bare = tempfile::tempdir()
            .map_err(|err| format!("creating the fallback clone directory failed: {err}"))?;
        let worktree = tempfile::tempdir()
            .map_err(|err| format!("creating the fallback worktree directory failed: {err}"))?;
        // The fetch authenticates against the HTTPS form; a local or
        // already-HTTPS URL passes through `ssh_url_to_https` unchanged.
        let clone_url = fabro_github::ssh_url_to_https(origin_url);
        let auth = read_auth(state, &clone_url).await;
        // The remote MUST carry the same URL the auth env is built for:
        // with auth resolved for the HTTPS form, a remote left at an SSH
        // origin would ride SSH and silently drop the token env.
        let fetch_url = if auth.is_some() {
            clone_url
        } else {
            origin_url.to_string()
        };
        let session = Self {
            bare,
            worktree,
            fetch_url,
            auth,
        };
        session
            .git(&["init", "--bare", "."], session.bare.path())
            .await?;
        session
            .git(
                &["remote", "add", "origin", &session.fetch_url],
                session.bare.path(),
            )
            .await?;
        Ok(session)
    }

    /// Fetch `refspec` shallow — one commit's closure per fetch,
    /// exactly what the committed diff reads.
    async fn fetch_ref(&self, refspec: &str) -> Result<(), String> {
        self.git(
            &["fetch", "--depth", "1", "--no-tags", "origin", refspec],
            self.bare.path(),
        )
        .await
        .map(|_| ())
    }

    /// Make sure the object database holds `sha`'s commit, fetching it
    /// by SHA when it does not. GitHub answers a fetch-by-SHA; a
    /// restrictive host refuses, and the fallback reports the miss.
    async fn ensure_commit(&self, sha: &str) -> Result<(), String> {
        if normalize_git_commit_sha(sha).is_none() {
            return Err(format!("`{sha}` is not a full hex commit SHA"));
        }
        if self.has_commit(sha).await {
            return Ok(());
        }
        self.fetch_ref(sha).await
    }

    async fn has_commit(&self, sha: &str) -> bool {
        self.plumbing(&["cat-file", "-e", &format!("{sha}^{{commit}}")])
            .await
            .is_ok()
    }

    /// Resolve a revision to its full commit SHA.
    async fn rev_parse(&self, revision: &str) -> Result<String, String> {
        let stdout = self.plumbing(&["rev-parse", "--verify", revision]).await?;
        let sha = stdout.trim().to_string();
        if normalize_git_commit_sha(&sha).is_none() {
            return Err(format!("git rev-parse resolved `{revision}` to `{sha}`"));
        }
        Ok(sha)
    }

    /// The commit's parent SHAs, in order.
    async fn commit_parents(&self, sha: &str) -> Result<Vec<String>, String> {
        let stdout = self.plumbing(&["show", "-s", "--format=%P", sha]).await?;
        Ok(stdout.split_whitespace().map(str::to_string).collect())
    }

    /// Check `to_sha` out into the session's worktree and wrap it in the
    /// checkout the doors read through.
    async fn finish_worktree(self, run_id: &RunId, to_sha: &str) -> Result<GitFallback, String> {
        let worktree_path = self.worktree.path().display().to_string();
        self.git(
            &["worktree", "add", "--detach", &worktree_path, to_sha],
            self.bare.path(),
        )
        .await?;
        let spec = sandbox_driver::SandboxSpec::new(sandbox_driver::SandboxSource::HostDirectory)
            .working_directory(worktree_path.clone());
        let handle = sandbox_driver_host::HostProvider::new()
            .create(&spec, None)
            .await
            .map_err(|err| format!("attaching the fallback worktree sandbox failed: {err}"))?;
        debug!(
            run_id = %run_id,
            to_sha = %to_sha,
            "the git fallback worktree is checked out"
        );
        let checkout = SandboxCheckout::new(handle, worktree_path, false, None, None);
        Ok(GitFallback {
            checkout,
            to_sha: to_sha.to_string(),
            _bare: self.bare,
            _worktree: self.worktree,
        })
    }

    /// One git step in the session's bare repository, authenticated
    /// through the environment so no credential reaches argv or a URL.
    async fn git(&self, args: &[&str], dir: &Path) -> Result<String, String> {
        let mut command = Command::new("git");
        command
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(auth) = &self.auth {
            for (key, value) in auth.git_env(&self.fetch_url) {
                command.env(key, value);
            }
        }
        let attempt = timeout(GIT_STEP_TIMEOUT, command.output());
        let output = match attempt.await {
            Ok(output) => {
                output.map_err(|err| format!("spawning git {} failed: {err}", first_arg(args)))?
            }
            Err(_elapsed) => {
                return Err(format!("git {} timed out", first_arg(args)));
            }
        };
        if !output.status.success() {
            let stderr = redact(
                &String::from_utf8_lossy(&output.stderr),
                self.auth.as_ref().map(GitAuthConfig::sensitive_values),
            );
            return Err(format!("git {} failed: {}", first_arg(args), stderr.trim()));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    /// One local plumbing step over the completed fetch state: no
    /// network, no auth.
    async fn plumbing(&self, args: &[&str]) -> Result<String, String> {
        let mut command = Command::new("git");
        let output = command
            .arg("-C")
            .arg(self.bare.path())
            .args(args)
            .stdin(Stdio::null())
            .output()
            .await
            .map_err(|err| format!("spawning git {} failed: {err}", first_arg(args)))?;
        if !output.status.success() {
            return Err(format!(
                "git {} failed: {}",
                first_arg(args),
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }
}

fn first_arg<'a>(args: &[&'a str]) -> &'a str {
    args.first().copied().unwrap_or("")
}

/// Scrub the authentication values out of a git failure before it is
/// stored or logged. Crate-visible so the delete door's branch cascade
/// scrubs its push stderr through the same scrub (work#1933 review).
pub(crate) fn redact(message: &str, sensitive: Option<&[String]>) -> String {
    let mut scrubbed = message.to_string();
    if let Some(values) = sensitive {
        for value in values {
            if !value.is_empty() {
                scrubbed = scrubbed.replace(value.as_str(), "[redacted]");
            }
        }
    }
    scrubbed
}

/// The fetch authentication for `clone_url`: GitHub origins resolve the
/// server's read-only clone credentials; every other origin (a local
/// fixture, a self-hosted forge) fetches with git's ambient credentials.
async fn read_auth(state: &Arc<AppState>, clone_url: &str) -> Option<GitAuthConfig> {
    let (owner, repo) = fabro_github::parse_github_owner_repo(clone_url).ok()?;
    let slug = fabro_types::GitHubRepositorySlug::try_new(&format!("{owner}/{repo}"))?;
    let settings = state.server_settings();
    let credentials = state
        .github_credentials(&settings.server.integrations.github)
        .await
        .ok()??;
    resolve_git_read_auth_config(
        Some(&credentials),
        &slug,
        state.github_api_base_url.as_str(),
        None,
    )
    .await
    .ok()?
}
