//! Git snapshots of a Petri run's workspaces: the checkpoint commit and
//! what recovery does with it.
//!
//! A Fabro stage's files are committed on the run branch of its workspace
//! before the stage's finish is recorded, so a durable finish implies a
//! durable snapshot (the integration plan's F3.1). The commit message
//! carries the snapshot's identity as trailers, the run key, execution,
//! firing and attempt, so a restart reconciles a missing platform record
//! from the branch alone.
//!
//! # Where the workspace is
//!
//! Petri's host backend keeps a scope's workspace under the run directory
//! at `scopes/<workspace id>/work`, the layout `HostExecutor::workspace_for`
//! names. This module reaches it there and runs `git` on the host, which
//! is where the worker, and the server at recovery, run. A Docker or
//! Daytona workspace lives inside its sandbox: there `git` runs inside the
//! scope through the environment Petri hands the hooks at
//! `scope_acquired`, the same capability a step spawns its process with,
//! and the same commands run on both sites through one runner
//! ([`Site`]). Only the transfer differs: a sandbox commit leaves its
//! sandbox as a Git bundle and a restore enters one the same way.
//!
//! # The snapshot repository
//!
//! Every checkpoint commit is also published to a bare repository beside
//! the run's workspaces, `snapshots/<workspace id>.git`, under an immutable
//! ref per checkpoint (`refs/checkpoints/<execution>/<firing>/<attempt>`).
//! A host workspace pushes to it; a sandbox workspace bundles the commit
//! (`git bundle create`, against the newest ancestor the repository already
//! holds), the bundle is read out of the sandbox through the environment's
//! file transfer in parts the transport accepts, and the repository fetches
//! it. A workspace that is gone at recovery is restored from the
//! repository: a host directory fetches from it, a sandbox receives a
//! bundle of the checkpoint and fetches from that. The refs are what
//! recovery reconciles a missing record from, whatever the provider.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use fabro_checkpoint::author::GitAuthor;
use fabro_checkpoint::trailer::{self, Trailer};
use fabro_store::platform_records::{DecisionRef, OperationKey};
use fabro_types::settings::run::{RunCheckpointSettings, RunNamespace};
use fabro_types::{DiffSummary, GitIdentitySource, SandboxProviderKind};
use petri_runtime::executor::{EnvError, ExecEnv, OutputMode, ProcessSpec, Sig};
use petri_runtime::ir::LogStream;
use tokio::process::Command;
use tokio::{fs, time};
use tracing::debug;

use crate::fork_exec_guard::{EXEC_RETRY_DELAYS, retry_on_resource_unavailable};

/// The failure class of a stage whose checkpoint commit failed: fatal to
/// the run, and terminal for a restart.
pub const CHECKPOINT_FAILED_CLASS: &str = "checkpoint_failed";

/// The effect kind of a checkpoint in its operation identity.
pub const CHECKPOINT_EFFECT: &str = "checkpoint";

pub const RUN_TRAILER: &str = "Fabro-Run";
pub const EXECUTION_TRAILER: &str = "Fabro-Execution";
pub const FIRING_TRAILER: &str = "Fabro-Firing";
pub const ATTEMPT_TRAILER: &str = "Fabro-Attempt";

const FOOTER: &str = "\u{2692}\u{fe0f} Generated with [Fabro](https://fabro.sh)";
const REFS_PREFIX: &str = "refs/checkpoints/";

/// Git's empty tree: what a root commit is diffed against.
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// Where a bundle waits inside a sandbox on its way in or out: outside the
/// workspace, so no checkpoint ever commits it.
const TRANSFER_DIR: &str = "/tmp/fabro-snapshots";
/// The largest piece of a bundle read out of a sandbox at once: half the
/// plugin transport's 16 MiB cap on one file read.
const TRANSFER_PART_BYTES: u64 = 8 * 1024 * 1024;

/// The backoff before the publish fetch's single slow-window retry
/// (denkhaus/work#2104): one fetch that outran `commit_timeout_ms` under
/// concurrent gear laps is retried once after this pause. The checkpoint
/// layer owns the retry — the budget stays a per-command budget, so the
/// retry is one more attempt of at most the same bound plus this backoff,
/// never an unbounded ladder.
const FETCH_RETRY_BACKOFF: Duration = Duration::from_millis(500);

/// Directories never committed, the legacy executor's list: build output
/// and dependency caches a stage regenerates.
pub const EXCLUDE_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    ".pnpm-store",
    ".npm",
    "target",
    ".next",
    "__pycache__",
    ".venv",
    "venv",
    ".cache",
    ".tox",
    ".pytest_cache",
];

/// The settings a run's Git work runs under, as its namespace gives them:
/// who authors the checkpoint commits and where that identity came from,
/// the checkpoint settings, and whether the sandbox provider keeps the
/// workspaces on this host. The hooks and recovery both start from it.
#[derive(Clone, Debug)]
pub struct RunGitSettings {
    pub author:          GitAuthor,
    pub identity_source: GitIdentitySource,
    pub checkpoint:      RunCheckpointSettings,
    /// Whether the run's workspaces are on this host (the local sandbox
    /// provider). A run elsewhere snapshots inside its sandboxes.
    pub host_workspaces: bool,
}

impl From<&RunNamespace> for RunGitSettings {
    fn from(settings: &RunNamespace) -> Self {
        let author = settings
            .git
            .author
            .as_ref()
            .map(GitAuthor::from)
            .unwrap_or_default();
        let identity_source = if author.is_default() {
            GitIdentitySource::Default
        } else {
            GitIdentitySource::Explicit
        };
        Self {
            author,
            identity_source,
            checkpoint: settings.checkpoint.clone(),
            host_workspaces: settings.environment.provider == SandboxProviderKind::LOCAL,
        }
    }
}

impl Default for RunGitSettings {
    /// Fabro's default author and checkpoint settings, on this host.
    fn default() -> Self {
        Self {
            author:          GitAuthor::default(),
            identity_source: GitIdentitySource::Default,
            checkpoint:      RunCheckpointSettings::default(),
            host_workspaces: true,
        }
    }
}

/// The identity of one snapshot: the attempt whose files it holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CheckpointKey {
    pub execution: u64,
    pub firing:    u64,
    pub attempt:   u32,
}

impl CheckpointKey {
    /// The immutable ref the snapshot is published under.
    #[must_use]
    pub fn snapshot_ref(self) -> String {
        format!(
            "{REFS_PREFIX}{}/{}/{}",
            self.execution, self.firing, self.attempt
        )
    }

    /// The operation identity of the checkpoint effect: the attempt's
    /// decision in its execution, effect kind `checkpoint`.
    #[must_use]
    pub fn operation(self) -> OperationKey {
        self.operation_for(CHECKPOINT_EFFECT)
    }

    /// The operation identity of another effect performed for the same
    /// attempt, under `effect`.
    #[must_use]
    pub fn operation_for(self, effect: &str) -> OperationKey {
        OperationKey {
            execution: self.execution,
            decision:  DecisionRef::AttemptStart {
                firing:  self.firing,
                attempt: self.attempt,
            },
            effect:    effect.to_string(),
        }
    }

    /// The key an operation identity names, when it is a checkpoint's.
    #[must_use]
    pub fn from_operation(operation: &OperationKey) -> Option<Self> {
        match operation.decision {
            DecisionRef::AttemptStart { firing, attempt }
                if operation.effect == CHECKPOINT_EFFECT =>
            {
                Some(Self {
                    execution: operation.execution,
                    firing,
                    attempt,
                })
            }
            DecisionRef::AttemptStart { .. }
            | DecisionRef::ExecutionStart
            | DecisionRef::Route { .. } => None,
        }
    }

    /// The key as a file name fragment.
    fn transfer_name(self) -> String {
        format!("{}-{}-{}", self.execution, self.firing, self.attempt)
    }

    fn from_ref(name: &str) -> Option<Self> {
        let mut parts = name.strip_prefix(REFS_PREFIX)?.split('/');
        let execution = parts.next()?.parse().ok()?;
        let firing = parts.next()?.parse().ok()?;
        let attempt = parts.next()?.parse().ok()?;
        parts.next().is_none().then_some(Self {
            execution,
            firing,
            attempt,
        })
    }

    /// The key a checkpoint commit's message carries in its trailers.
    #[must_use]
    pub fn from_message(message: &str) -> Option<Self> {
        Some(Self {
            execution: trailer::parse(message, EXECUTION_TRAILER)?.parse().ok()?,
            firing:    trailer::parse(message, FIRING_TRAILER)?.parse().ok()?,
            attempt:   trailer::parse(message, ATTEMPT_TRAILER)?.parse().ok()?,
        })
    }
}

impl std::fmt::Display for CheckpointKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "execution {} firing {} attempt {}",
            self.execution, self.firing, self.attempt
        )
    }
}

/// Why a snapshot could not be taken, found or restored.
#[derive(Debug, thiserror::Error)]
pub enum CheckpointError {
    #[error("the workspace `{workspace}` does not exist at {}", path.display())]
    WorkspaceMissing {
        workspace: String,
        path:      PathBuf,
    },
    #[error("git {action} failed ({status}): {detail}")]
    Command {
        action: String,
        status: String,
        detail: String,
    },
    #[error("git {action} could not run")]
    Spawn {
        action: String,
        #[source]
        source: std::io::Error,
    },
    #[error("git {action} did not finish within {timeout:?}")]
    TimedOut { action: String, timeout: Duration },
    #[error("the workspace could not be prepared at {}", path.display())]
    Io {
        path:   PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("the restored workspace is at {actual}, not the snapshot {expected}")]
    RestoreMismatch { expected: String, actual: String },
    #[error("the snapshot bundle could not be {action} the sandbox")]
    Transfer {
        /// `read out of` or `written into`.
        action: &'static str,
        #[source]
        source: EnvError,
    },
    /// The staged publish bundle did not carry every object its fetch
    /// needed: `git bundle create` on a shallow checkout — a full clone of
    /// a shallow source is silently shallow — or on one read while its
    /// object store mutated truncates at the boundary without declaring a
    /// prerequisite, and the fetch into the repository dies traversing the
    /// packed commit's parents (the fabro-df60 class; denkhaus/work#799,
    /// #2041). The publish retried once, healed from the platform
    /// worktree, and still missed objects.
    #[error(
        "the snapshot bundle of {key} did not carry all objects it referenced (an incomplete bundle — the sandbox checkout is shallow or was read mid-mutation; retry and heal from the platform worktree both failed): {detail}"
    )]
    IncompleteBundle {
        key:    CheckpointKey,
        detail: String,
    },
}

/// Where a workspace's `git` runs: in a directory on this host, or inside
/// a scope's sandbox through the environment Petri handed the hooks.
#[derive(Clone)]
pub enum Site {
    Host(PathBuf),
    Sandbox(Arc<dyn ExecEnv>),
}

impl std::fmt::Debug for Site {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Host(path) => f.debug_tuple("Host").field(path).finish(),
            Self::Sandbox(env) => f
                .debug_tuple("Sandbox")
                .field(&env.workspace_path())
                .finish(),
        }
    }
}

/// What one `git` run produced, on either site.
pub struct GitOutput {
    pub success: bool,
    pub stdout:  Vec<u8>,
    pub stderr:  Vec<u8>,
}

/// A checkpoint commit: the commit, whether an earlier attempt of the same
/// operation had already made it, and, when this commit created the run
/// branch in its workspace, where the branch started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub sha:      String,
    pub reused:   bool,
    pub branched: Option<BranchPoint>,
}

/// Where a workspace's run branch was created: the commit the workspace
/// stood on, or `None` in a repository that had no commit yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchPoint {
    pub base_sha: Option<String>,
}

/// The difference between two snapshots: the summary `git diff --numstat`
/// gives and the patch itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceDiff {
    pub summary: DiffSummary,
    pub patch:   String,
}

impl WorkspaceDiff {
    /// Whether the two snapshots hold the same tree.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.patch.trim().is_empty()
    }
}

/// One published snapshot of a workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishedSnapshot {
    pub key: CheckpointKey,
    pub sha: String,
}

/// The workspaces of one run on this host, and the Git operations Fabro
/// performs on them.
#[derive(Clone, Debug)]
pub struct RunWorkspaces {
    run_dir:       PathBuf,
    run_id:        String,
    author:        GitAuthor,
    exclude_globs: Vec<String>,
    timeout:       Duration,
}

impl RunWorkspaces {
    #[must_use]
    pub fn new(
        run_dir: PathBuf,
        run_id: String,
        author: GitAuthor,
        settings: &RunCheckpointSettings,
    ) -> Self {
        Self {
            run_dir,
            run_id,
            author,
            exclude_globs: settings.exclude_globs.clone(),
            timeout: Duration::from_millis(settings.commit_timeout_ms.max(1)),
        }
    }

    /// The run branch every workspace of the run commits on.
    #[must_use]
    pub fn run_branch(&self) -> String {
        format!("fabro/run/{}", self.run_id)
    }

    /// Where the host backend keeps the workspace: `scopes/<id>/work` under
    /// the run directory.
    #[must_use]
    pub fn workspace_path(&self, workspace: &str) -> PathBuf {
        self.run_dir.join("scopes").join(workspace).join("work")
    }

    /// The bare repository the workspace's snapshots are published to.
    #[must_use]
    pub fn snapshot_repository(&self, workspace: &str) -> PathBuf {
        self.run_dir
            .join("snapshots")
            .join(format!("{workspace}.git"))
    }

    /// Whether the workspace exists on this host.
    pub async fn workspace_exists(&self, workspace: &str) -> bool {
        fs::try_exists(self.workspace_path(workspace))
            .await
            .unwrap_or(false)
    }

    /// The host site of a workspace: where `git` runs for a workspace kept
    /// on this host.
    #[must_use]
    pub fn host(&self, workspace: &str) -> Site {
        Site::Host(self.workspace_path(workspace))
    }

    /// Commit the workspace's files on the run branch as the snapshot of
    /// `key`, and publish it. An earlier commit of the same key that the
    /// workspace still sits on, unchanged, is reused. `excluded` names
    /// workspace-relative paths the commit must NOT carry: the stage
    /// envelope quarantine (ADR-0051) — they are unstaged, excluded from
    /// the `git add`, and left in the working tree. On a sandbox site
    /// `git` runs in the scope through its environment, and the commit
    /// reaches the snapshot repository as a bundle.
    pub async fn commit(
        &self,
        site: &Site,
        workspace: &str,
        key: CheckpointKey,
        node: &str,
        status: &str,
        excluded: &[String],
    ) -> Result<Snapshot, CheckpointError> {
        if let Site::Host(path) = site {
            if !fs::try_exists(path).await.unwrap_or(false) {
                return Err(CheckpointError::WorkspaceMissing {
                    workspace: workspace.to_string(),
                    path:      path.clone(),
                });
            }
        }
        let branched = self.ensure_repository(site).await?;
        if let Some(existing) = self.published_sha(workspace, key).await? {
            if self.head(site).await?.as_deref() == Some(existing.as_str())
                && self.is_clean(site).await?
            {
                return Ok(Snapshot {
                    sha: existing,
                    reused: true,
                    branched,
                });
            }
        }
        self.unstage(site, excluded).await?;
        self.stage(site, excluded).await?;
        let message = self.message(key, node, status);
        let user_name = format!("user.name={}", self.author.name);
        let user_email = format!("user.email={}", self.author.email);
        self.git(site, "commit", &[
            "-c",
            &user_name,
            "-c",
            &user_email,
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            &message,
        ])
        .await?;
        let sha = self.git(site, "rev-parse", &["rev-parse", "HEAD"]).await?;
        match site {
            Site::Host(path) => self.publish(workspace, path, key, &sha).await?,
            Site::Sandbox(env) => self.publish_from_sandbox(env, workspace, key, &sha).await?,
        }
        Ok(Snapshot {
            sha,
            reused: false,
            branched,
        })
    }

    /// Take `paths` back out of the index (ADR-0051). The quarantine
    /// detection stages the whole workspace, and the exclude pathspecs of
    /// [`Self::stage`] only filter what `git add` touches — an
    /// already-staged path stays staged without this. `git reset --
    /// <paths>` restores each index entry to `HEAD` (the empty tree when
    /// the workspace has no commit yet), so a tracked file keeps its
    /// committed version and only the stage's own change is excluded.
    /// The files stay in the working tree.
    async fn unstage(&self, site: &Site, paths: &[String]) -> Result<(), CheckpointError> {
        if paths.is_empty() {
            return Ok(());
        }
        let mut reset = vec!["reset".to_string(), "--".to_string()];
        reset.extend(paths.iter().cloned());
        self.git(site, "reset", &reset).await?;
        Ok(())
    }

    /// Stage the workspace's files exactly as a commit would: everything,
    /// minus the excluded caches, the configured exclusions, and the
    /// quarantined `excluded` paths. Idempotent; `commit` stages again
    /// without harm.
    async fn stage(&self, site: &Site, excluded: &[String]) -> Result<(), CheckpointError> {
        let mut add = vec![
            "add".to_string(),
            "-A".to_string(),
            "--".to_string(),
            ".".to_string(),
        ];
        add.extend(
            EXCLUDE_DIRS
                .iter()
                .map(|dir| format!(":(glob,exclude)**/{dir}/**")),
        );
        add.extend(
            self.exclude_globs
                .iter()
                .map(|glob| format!(":(glob,exclude){glob}")),
        );
        add.extend(
            excluded
                .iter()
                .map(|path| format!(":(literal,exclude){path}")),
        );
        self.git(site, "add", &add).await?;
        Ok(())
    }

    /// The files a commit would snapshot right now: the staged set against
    /// the current head (the empty tree for a workspace with no commits
    /// yet), after staging. This is what the stage-envelope guard judges
    /// (fabro-aa5f): a path here is a path the checkpoint is about to make
    /// durable — or, since ADR-0051, to quarantine.
    pub async fn staged_paths(&self, site: &Site) -> Result<Vec<String>, CheckpointError> {
        // A commit first ensures the repository exists — the scan must
        // see the same. The FIRST checkpoint of a run can scan a
        // workspace whose repository no commit initialized yet: the
        // graph-level delivery exclusion (work#1648) runs the scan on
        // every node, shape-only nodes that never ran a script included.
        self.ensure_repository(site).await?;
        self.stage(site, &[]).await?;
        let base = self
            .head(site)
            .await?
            .unwrap_or_else(|| EMPTY_TREE.to_string());
        let names = self
            .git(site, "diff --name-only --cached", &[
                "diff",
                "--name-only",
                "--no-color",
                "--cached",
                &base,
            ])
            .await?;
        Ok(names
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect())
    }

    /// The parent of a published commit, or `None` for a root commit.
    pub async fn commit_parent(
        &self,
        workspace: &str,
        sha: &str,
    ) -> Result<Option<String>, CheckpointError> {
        let repository = Site::Host(self.ensure_snapshot_repository(workspace).await?);
        self.git_status(&repository, "rev-parse", &[
            "rev-parse",
            "-q",
            "--verify",
            &format!("{sha}^"),
        ])
        .await
    }

    /// The diff from `base` (the empty tree when `None`) to `head`, both
    /// published in the workspace's snapshot repository.
    pub async fn diff(
        &self,
        workspace: &str,
        base: Option<&str>,
        head: &str,
    ) -> Result<WorkspaceDiff, CheckpointError> {
        let repository = Site::Host(self.ensure_snapshot_repository(workspace).await?);
        let base = base.unwrap_or(EMPTY_TREE);
        let numstat = self
            .git(&repository, "diff --numstat", &[
                "diff",
                "--numstat",
                "--no-color",
                base,
                head,
            ])
            .await?;
        let patch = self
            .git(&repository, "diff", &["diff", "--no-color", base, head])
            .await?;
        let mut patch = patch;
        if !patch.is_empty() {
            patch.push('\n');
        }
        let patch = self
            .textualize_binary_sections(&repository, base, head, patch)
            .await?;
        Ok(WorkspaceDiff {
            summary: numstat_summary(&numstat),
            patch,
        })
    }

    /// The plain diff's binary-classified sections re-rendered as text
    /// (denkhaus/work#190): git classifies a file binary on a NUL byte,
    /// and the section then reads "Binary files … differ" — hunks the
    /// reviewer cannot see. A deliberate NUL in a text fixture made every
    /// patch reader shell-read the file by hand; the fallback here makes
    /// the stored patch carry the forced-text hunks instead, so every
    /// consumer of the checkpoint and whole-run patches (the reviewer's
    /// `fabro_run_diffs` + `fabro_blob` pulls, the run files view) sees
    /// the change as text. Size stays governed by the one existing
    /// mechanism — the patch rides one blob the reader pages — no second
    /// cap.
    ///
    /// The pass is fail-open end to end: a range without a binary marker
    /// skips it, a failed `--text` render keeps the plain patch (the
    /// enrichment must not fail a checkpoint the plain diff already
    /// served), and a section whose forced-text bytes are not readable
    /// (a true binary) keeps its `Binary files differ` line.
    async fn textualize_binary_sections(
        &self,
        repository: &Site,
        base: &str,
        head: &str,
        patch: String,
    ) -> Result<String, CheckpointError> {
        if !patch.lines().any(is_binary_marker) {
            return Ok(patch);
        }
        let raw = self
            .run(repository, "diff --text", &[
                "diff",
                "--no-color",
                "--text",
                base,
                head,
            ])
            .await?;
        if !raw.success {
            return Ok(patch);
        }
        Ok(splice_binary_sections(
            &patch,
            &readable_textual_sections(&raw.stdout),
        ))
    }

    /// The commit of `key`, from the snapshot repository first, else from
    /// the host workspace's own history by the trailers.
    pub async fn find(
        &self,
        workspace: &str,
        key: CheckpointKey,
    ) -> Result<Option<String>, CheckpointError> {
        if let Some(sha) = self.published_sha(workspace, key).await? {
            return Ok(Some(sha));
        }
        let site = self.host(workspace);
        if !self.workspace_exists(workspace).await || self.head(&site).await?.is_none() {
            return Ok(None);
        }
        let listed = self
            .git(&site, "log", &[
                "log",
                "--format=%H",
                "--extended-regexp",
                &format!("--grep=^{EXECUTION_TRAILER}: {}$", key.execution),
                &format!("--grep=^{FIRING_TRAILER}: {}$", key.firing),
                &format!("--grep=^{ATTEMPT_TRAILER}: {}$", key.attempt),
                "--all-match",
                "HEAD",
            ])
            .await?;
        Ok(listed.lines().next().map(str::to_owned))
    }

    /// Every snapshot published for the workspace.
    pub async fn published(
        &self,
        workspace: &str,
    ) -> Result<Vec<PublishedSnapshot>, CheckpointError> {
        let repository = self.snapshot_repository(workspace);
        if !fs::try_exists(&repository).await.unwrap_or(false) {
            return Ok(Vec::new());
        }
        let listed = self
            .git(&Site::Host(repository), "for-each-ref", &[
                "for-each-ref",
                "--format=%(refname) %(objectname)",
                REFS_PREFIX,
            ])
            .await?;
        Ok(listed
            .lines()
            .filter_map(|line| {
                let (name, sha) = line.split_once(' ')?;
                Some(PublishedSnapshot {
                    key: CheckpointKey::from_ref(name)?,
                    sha: sha.to_string(),
                })
            })
            .collect())
    }

    /// Whether `ancestor` is reachable from `descendant` in the workspace's
    /// published history.
    pub async fn is_ancestor(
        &self,
        workspace: &str,
        ancestor: &str,
        descendant: &str,
    ) -> Result<bool, CheckpointError> {
        let repository = Site::Host(self.snapshot_repository(workspace));
        Ok(self
            .git_status(&repository, "merge-base", &[
                "merge-base",
                "--is-ancestor",
                ancestor,
                descendant,
            ])
            .await?
            .is_some())
    }

    /// Whether the workspace sits on `sha` with nothing changed since.
    pub async fn matches(&self, site: &Site, sha: &str) -> Result<bool, CheckpointError> {
        Ok(self.head(site).await?.as_deref() == Some(sha) && self.is_clean(site).await?)
    }

    /// Whether the workspace's repository holds the commit `sha`, so a
    /// reset can reach it (without a transfer, in a sandbox); a directory
    /// that is gone or is no repository holds none.
    pub async fn has_commit(&self, site: &Site, sha: &str) -> Result<bool, CheckpointError> {
        if let Site::Host(path) = site {
            if !fs::try_exists(path).await.unwrap_or(false) {
                return Ok(false);
            }
        }
        if self
            .git_status(site, "rev-parse", &["rev-parse", "--git-dir"])
            .await?
            .is_none()
        {
            return Ok(false);
        }
        Ok(self
            .git_status(site, "cat-file", &[
                "cat-file",
                "-e",
                &format!("{sha}^{{commit}}"),
            ])
            .await?
            .is_some())
    }

    /// Bring the workspace back to `sha`: tracked files reset, untracked
    /// files removed, the excluded caches left alone.
    pub async fn reset(&self, site: &Site, sha: &str) -> Result<(), CheckpointError> {
        self.git(site, "reset", &["reset", "-q", "--hard", sha])
            .await?;
        let mut clean = vec!["clean".to_string(), "-fdq".to_string()];
        for dir in EXCLUDE_DIRS {
            clean.push("-e".to_string());
            clean.push((*dir).to_string());
        }
        for glob in &self.exclude_globs {
            clean.push("-e".to_string());
            clean.push(glob.clone());
        }
        self.git(site, "clean", &clean).await?;
        Ok(())
    }

    /// Recreate a gone workspace from the published snapshot `key`, at
    /// `sha`, on the run branch. On a host site the workspace directory is
    /// created and the snapshot fetched from the repository beside it. Into
    /// a sandbox the snapshot enters the scope as a bundle of the
    /// checkpoint's ref, and the workspace, fresh or stale, is fetched from
    /// it and forced onto the run branch at `sha`.
    pub async fn restore(
        &self,
        site: &Site,
        workspace: &str,
        key: CheckpointKey,
        sha: &str,
    ) -> Result<(), CheckpointError> {
        match site {
            Site::Host(path) => self.restore_on_host(path, workspace, key, sha).await,
            Site::Sandbox(env) => self.restore_in_sandbox(env, workspace, key, sha).await,
        }
    }

    async fn restore_on_host(
        &self,
        path: &Path,
        workspace: &str,
        key: CheckpointKey,
        sha: &str,
    ) -> Result<(), CheckpointError> {
        fs::create_dir_all(path)
            .await
            .map_err(|source| CheckpointError::Io {
                path: path.to_path_buf(),
                source,
            })?;
        let site = Site::Host(path.to_path_buf());
        self.git(&site, "init", &["init", "-q"]).await?;
        let repository = self.snapshot_repository(workspace);
        let repository = repository.to_string_lossy().into_owned();
        self.git(&site, "fetch", &[
            "fetch",
            "-q",
            &repository,
            &key.snapshot_ref(),
        ])
        .await?;
        let branch = self.run_branch();
        self.git(&site, "checkout", &[
            "checkout",
            "-q",
            "-B",
            &branch,
            "FETCH_HEAD",
        ])
        .await?;
        self.verify_restored(&site, sha).await
    }

    async fn restore_in_sandbox(
        &self,
        env: &Arc<dyn ExecEnv>,
        workspace: &str,
        key: CheckpointKey,
        sha: &str,
    ) -> Result<(), CheckpointError> {
        let site = Site::Sandbox(Arc::clone(env));
        let repository = self.snapshot_repository(workspace);
        let bundle = self.transfer_path(&format!("restore-{}.bundle", key.transfer_name()));
        let staged = self.run_dir.join("snapshots").join(format!(
            "{workspace}.restore-{}.bundle",
            key.transfer_name()
        ));
        self.git(&Site::Host(repository), "bundle create", &[
            "bundle",
            "create",
            &staged.to_string_lossy(),
            &key.snapshot_ref(),
        ])
        .await?;
        let bytes = fs::read(&staged)
            .await
            .map_err(|source| CheckpointError::Io {
                path: staged.clone(),
                source,
            })?;
        let _ = fs::remove_file(&staged).await;
        env.write_file(Path::new(&bundle), &bytes)
            .await
            .map_err(|source| CheckpointError::Transfer {
                action: "written into",
                source,
            })?;
        let restored = async {
            self.git(&site, "init", &["init", "-q"]).await?;
            self.git(&site, "fetch", &[
                "fetch",
                "-q",
                &bundle,
                &key.snapshot_ref(),
            ])
            .await?;
            let branch = self.run_branch();
            self.git(&site, "checkout", &[
                "checkout",
                "-q",
                "-f",
                "-B",
                &branch,
                "FETCH_HEAD",
            ])
            .await?;
            self.reset(&site, "HEAD").await?;
            self.verify_restored(&site, sha).await
        }
        .await;
        self.remove_transfer(&site, &bundle).await;
        restored
    }

    async fn verify_restored(&self, site: &Site, sha: &str) -> Result<(), CheckpointError> {
        let actual = self.git(site, "rev-parse", &["rev-parse", "HEAD"]).await?;
        if actual != sha {
            return Err(CheckpointError::RestoreMismatch {
                expected: sha.to_string(),
                actual,
            });
        }
        Ok(())
    }

    /// The commit message: Fabro's subject, the footer, and the identity
    /// trailers last, so `git interpret-trailers` and
    /// [`CheckpointKey::from_message`] both read them.
    fn message(&self, key: CheckpointKey, node: &str, status: &str) -> String {
        let subject = format!("fabro({}): {node} ({status})", self.run_id);
        let execution = key.execution.to_string();
        let firing = key.firing.to_string();
        let attempt = key.attempt.to_string();
        let mut trailers = vec![
            Trailer {
                key:   RUN_TRAILER,
                value: &self.run_id,
            },
            Trailer {
                key:   EXECUTION_TRAILER,
                value: &execution,
            },
            Trailer {
                key:   FIRING_TRAILER,
                value: &firing,
            },
            Trailer {
                key:   ATTEMPT_TRAILER,
                value: &attempt,
            },
        ];
        let defaults = GitAuthor::default();
        let co_author = format!("{} <{}>", defaults.name, defaults.email);
        if !self.author.is_default() {
            trailers.push(Trailer {
                key:   "Co-Authored-By",
                value: &co_author,
            });
        }
        trailer::format_message(&subject, FOOTER, &trailers)
    }

    /// A repository on the run branch, initialised when the workspace has
    /// none. `Some` when the run branch was created here, with the commit
    /// the workspace stood on.
    async fn ensure_repository(&self, site: &Site) -> Result<Option<BranchPoint>, CheckpointError> {
        if self
            .git_status(site, "rev-parse", &["rev-parse", "--git-dir"])
            .await?
            .is_none()
        {
            self.git(site, "init", &["init", "-q"]).await?;
        }
        let branch = self.run_branch();
        let current = self
            .git_status(site, "symbolic-ref", &[
                "symbolic-ref",
                "-q",
                "--short",
                "HEAD",
            ])
            .await?;
        if current.as_deref() == Some(branch.as_str()) {
            return Ok(None);
        }
        let base_sha = self.head(site).await?;
        self.git(site, "checkout", &["checkout", "-q", "-B", &branch])
            .await?;
        Ok(Some(BranchPoint { base_sha }))
    }

    /// The bare snapshot repository of the workspace, created on first use.
    async fn ensure_snapshot_repository(
        &self,
        workspace: &str,
    ) -> Result<PathBuf, CheckpointError> {
        let repository = self.snapshot_repository(workspace);
        if !fs::try_exists(&repository).await.unwrap_or(false) {
            fs::create_dir_all(&repository)
                .await
                .map_err(|source| CheckpointError::Io {
                    path: repository.clone(),
                    source,
                })?;
            self.git(&Site::Host(repository.clone()), "init --bare", &[
                "init", "-q", "--bare",
            ])
            .await?;
        }
        Ok(repository)
    }

    /// Publish a host workspace's commit: a push into the snapshot
    /// repository.
    async fn publish(
        &self,
        workspace: &str,
        path: &Path,
        key: CheckpointKey,
        sha: &str,
    ) -> Result<(), CheckpointError> {
        let repository = self.ensure_snapshot_repository(workspace).await?;
        let refspec = format!("{sha}:{}", key.snapshot_ref());
        let repository = repository.to_string_lossy().into_owned();
        self.git(&Site::Host(path.to_path_buf()), "push", &[
            "push",
            "-q",
            "--force",
            &repository,
            &refspec,
        ])
        .await?;
        Ok(())
    }

    /// Publish a sandbox workspace's commit: a bundle of the run branch
    /// since the newest ancestor the snapshot repository already holds,
    /// read out of the sandbox in parts, fetched into the repository, and
    /// named there under the checkpoint's ref.
    ///
    /// The pack is healed once when it comes back incomplete
    /// (denkhaus/work#2041, the fabro-df60 class): `git bundle create`
    /// truncates silently at a shallow boundary without declaring a
    /// prerequisite, so the fetch into the repository dies traversing the
    /// packed commit's parents. The heal backfills the repository's
    /// ancestry from the platform worktree the checkout was packed from
    /// — the concurrent-mutation window's other end, where the history is
    /// complete by the time the checkpoint runs — and packs and fetches
    /// once more. A second incomplete fetch fails as
    /// [`CheckpointError::IncompleteBundle`], naming the bundle case
    /// instead of the bare git error.
    async fn publish_from_sandbox(
        &self,
        env: &Arc<dyn ExecEnv>,
        workspace: &str,
        key: CheckpointKey,
        sha: &str,
    ) -> Result<(), CheckpointError> {
        let site = Site::Sandbox(Arc::clone(env));
        let repository = self.ensure_snapshot_repository(workspace).await?;
        let branch = format!("refs/heads/{}", self.run_branch());
        // The bundle carries only what the repository lacks when the
        // commit's parent is already there; the whole history otherwise.
        let parent = self
            .git_status(&site, "rev-parse", &[
                "rev-parse",
                "-q",
                "--verify",
                "HEAD~1",
            ])
            .await?;
        let basis = match parent {
            Some(parent)
                if self
                    .git_status(&Site::Host(repository.clone()), "cat-file", &[
                        "cat-file",
                        "-e",
                        &format!("{parent}^{{commit}}"),
                    ])
                    .await?
                    .is_some() =>
            {
                Some(parent)
            }
            _ => None,
        };
        let revision = match &basis {
            Some(parent) => format!("{parent}..{branch}"),
            None => branch.clone(),
        };
        let bundle = self.transfer_path(&format!("publish-{}.bundle", key.transfer_name()));
        let published = async {
            self.sh(&site, "prepare the transfer directory", &[
                "mkdir -p -- \"$(dirname -- \"$1\")\"",
                "sh",
                &bundle,
            ])
            .await?;
            let staged = self.run_dir.join("snapshots").join(format!(
                "{workspace}.publish-{}.bundle",
                key.transfer_name()
            ));
            // A shallow checkout truncates the bundle at its graft
            // boundary, and the first fetch dies on the ancestry the
            // bundle then misses: backfill that ancestry up front.
            if self.shallow_checkout(&site).await? {
                self.backfill_ancestry(&repository).await;
            }
            let fetched = self
                .pack_and_fetch(
                    env,
                    &site,
                    &repository,
                    &staged,
                    &bundle,
                    &revision,
                    &branch,
                )
                .await;
            match fetched {
                Err(error) if incomplete_bundle(&error) => {
                    // The pack missed objects the fetch needed — a
                    // shallow or mid-mutation checkout. Heal the
                    // repository's ancestry from the platform worktree,
                    // then pack and fetch once more.
                    self.backfill_ancestry(&repository).await;
                    self.pack_and_fetch(
                        env,
                        &site,
                        &repository,
                        &staged,
                        &bundle,
                        &revision,
                        &branch,
                    )
                    .await
                    .map_err(|error| {
                        if incomplete_bundle(&error) {
                            CheckpointError::IncompleteBundle {
                                key,
                                detail: command_detail(&error),
                            }
                        } else {
                            error
                        }
                    })?;
                }
                other => other?,
            }
            self.git(&Site::Host(repository.clone()), "update-ref", &[
                "update-ref",
                &key.snapshot_ref(),
                sha,
            ])
            .await?;
            Ok(())
        }
        .await;
        self.remove_transfer(&site, &bundle).await;
        published
    }

    /// One publish attempt: pack the run branch in the sandbox, read the
    /// bundle out in parts, and fetch it into the snapshot repository.
    async fn pack_and_fetch(
        &self,
        env: &Arc<dyn ExecEnv>,
        site: &Site,
        repository: &Path,
        staged: &Path,
        bundle: &str,
        revision: &str,
        branch: &str,
    ) -> Result<(), CheckpointError> {
        self.git(site, "bundle create", &[
            "bundle", "create", bundle, revision,
        ])
        .await?;
        let bytes = self.read_out(env, site, bundle).await?;
        fs::write(staged, &bytes)
            .await
            .map_err(|source| CheckpointError::Io {
                path: staged.to_path_buf(),
                source,
            })?;
        let staged = staged.to_string_lossy().into_owned();
        let fetched = self
            .fetch_staged_bundle(&Site::Host(repository.to_path_buf()), &staged, branch)
            .await;
        let _ = fs::remove_file(&staged).await;
        fetched
    }

    /// The publish fetch of a staged bundle, with the slow-window retry of
    /// denkhaus/work#2104: under five parallel gear laps a single fetch once
    /// outran `checkpoint.commit_timeout_ms` and killed the lap 0ms after the
    /// timeout. The checkpoint layer owns the retry (not a workflow
    /// declaration): a fetch that times out is retried once, after
    /// [`FETCH_RETRY_BACKOFF`], each attempt still bounded by the commit
    /// timeout — one slow window survives, a second slow fetch fails as
    /// before. Every other failure passes through untouched: the
    /// incomplete-bundle class belongs to the heal path around this call.
    async fn fetch_staged_bundle(
        &self,
        site: &Site,
        staged: &str,
        branch: &str,
    ) -> Result<(), CheckpointError> {
        let first = self
            .git(site, "fetch", &["fetch", "-q", staged, branch])
            .await;
        let attempt = match first {
            Err(CheckpointError::TimedOut { .. }) => {
                debug!(
                    run = %self.run_id,
                    timeout = ?self.timeout,
                    "the checkpoint publish fetch timed out in a slow window, retrying once after backoff (denkhaus/work#2104)"
                );
                time::sleep(FETCH_RETRY_BACKOFF).await;
                self.git(site, "fetch", &["fetch", "-q", staged, branch])
                    .await
            }
            other => other,
        };
        attempt.map(|_| ())
    }

    /// Whether the sandbox checkout's repository is shallow: its bundles
    /// truncate at the graft boundary without declaring a prerequisite,
    /// the fabro-df60 class (denkhaus/work#799, #2041). A failed probe
    /// is `false` — the fetch decides, not the probe.
    async fn shallow_checkout(&self, site: &Site) -> Result<bool, CheckpointError> {
        Ok(self
            .git_status(site, "rev-parse", &["rev-parse", "--is-shallow-repository"])
            .await?
            .as_deref()
            .is_some_and(|answer| answer.trim() == "true"))
    }

    /// Bring the run branch's ancestry into the snapshot repository from
    /// the platform worktree the checkout was packed from: the run
    /// scratch root's `worktree`, beside this run directory. The fetch
    /// claims no ref (FETCH_HEAD only); it places the objects an
    /// incomplete bundle's fetch needs to traverse its packed commits'
    /// parents. Best effort: no worktree, or a fetch that fails, leaves
    /// the retry to decide — the heal never fails a publish by itself.
    async fn backfill_ancestry(&self, repository: &Path) {
        let Some(worktree) = self.platform_worktree() else {
            return;
        };
        let worktree = worktree.to_string_lossy().into_owned();
        match self
            .git(&Site::Host(repository.to_path_buf()), "fetch", &[
                "fetch", "-q", &worktree, "HEAD",
            ])
            .await
        {
            Ok(_) => tracing::info!(
                worktree = %worktree,
                "backfilled the snapshot repository's ancestry from the platform worktree"
            ),
            Err(error) => tracing::warn!(
                error = ?error,
                worktree = %worktree,
                "could not backfill the snapshot repository's ancestry from the platform worktree"
            ),
        }
    }

    /// The platform worktree the run's checkout was packed from, when the
    /// run directory sits in the run scratch layout that keeps one beside
    /// it (`RunScratch::worktree_dir`, beside the `petri` root).
    fn platform_worktree(&self) -> Option<PathBuf> {
        let worktree = self.run_dir.parent()?.join("worktree");
        worktree.exists().then_some(worktree)
    }

    /// Where a transfer file of this run waits inside a sandbox.
    fn transfer_path(&self, name: &str) -> String {
        format!("{TRANSFER_DIR}/{}/{name}", self.run_id)
    }

    /// Read a file out of the sandbox in parts the transport accepts: the
    /// file is split beside itself, each part comes through the
    /// environment's file read, and the parts are removed as they go.
    async fn read_out(
        &self,
        env: &Arc<dyn ExecEnv>,
        site: &Site,
        path: &str,
    ) -> Result<Vec<u8>, CheckpointError> {
        let script = format!(
            "split -b {TRANSFER_PART_BYTES} -a 4 -- \"$1\" \"$1.part.\" && rm -f -- \"$1\" && ls \
             -1 -- \"$1\".part.*"
        );
        let listed = self
            .sh(site, "split the bundle", &[&script, "sh", path])
            .await?;
        let mut bytes = Vec::new();
        for part in listed
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
        {
            let read = env.read_file(Path::new(part)).await.map_err(|source| {
                CheckpointError::Transfer {
                    action: "read out of",
                    source,
                }
            })?;
            let Some(read) = read else {
                return Err(CheckpointError::Command {
                    action: "read the bundle".to_string(),
                    status: "missing".to_string(),
                    detail: format!("`{part}` is not in the sandbox"),
                });
            };
            bytes.extend(read);
            self.remove_transfer(site, part).await;
        }
        Ok(bytes)
    }

    /// Remove a transfer file from the sandbox, best effort.
    async fn remove_transfer(&self, site: &Site, path: &str) {
        let _ = self
            .sh(site, "remove the bundle", &["rm -f -- \"$1\"", "sh", path])
            .await;
    }

    /// Run a shell command in the sandbox; a non-zero exit is the error.
    async fn sh(
        &self,
        site: &Site,
        action: &str,
        args: &[&str],
    ) -> Result<String, CheckpointError> {
        let Site::Sandbox(env) = site else {
            return Err(CheckpointError::Command {
                action: action.to_string(),
                status: "no sandbox".to_string(),
                detail: "a shell transfer runs in a sandbox only".to_string(),
            });
        };
        let mut all = vec!["-c"];
        all.extend(args);
        let output = self.run_sandbox(env, "sh", &all, action).await?;
        if output.success {
            Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
        } else {
            Err(CheckpointError::Command {
                action: action.to_string(),
                status: "failed".to_string(),
                detail: detail(&output.stderr),
            })
        }
    }

    async fn published_sha(
        &self,
        workspace: &str,
        key: CheckpointKey,
    ) -> Result<Option<String>, CheckpointError> {
        let repository = self.snapshot_repository(workspace);
        if !fs::try_exists(&repository).await.unwrap_or(false) {
            return Ok(None);
        }
        self.git_status(&Site::Host(repository), "rev-parse", &[
            "rev-parse",
            "-q",
            "--verify",
            &key.snapshot_ref(),
        ])
        .await
    }

    /// The workspace's `HEAD`, or `None` when it has no commit.
    pub async fn head(&self, site: &Site) -> Result<Option<String>, CheckpointError> {
        self.git_status(site, "rev-parse", &["rev-parse", "-q", "--verify", "HEAD"])
            .await
    }

    async fn is_clean(&self, site: &Site) -> Result<bool, CheckpointError> {
        let status = self.git(site, "status", &["status", "--porcelain"]).await?;
        Ok(status.trim().is_empty())
    }

    /// Run `git` at `site`; a non-zero exit is the error.
    async fn git<S: AsRef<str>>(
        &self,
        site: &Site,
        action: &str,
        args: &[S],
    ) -> Result<String, CheckpointError> {
        let output = self.run(site, action, args).await?;
        if output.success {
            Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
        } else {
            Err(CheckpointError::Command {
                action: action.to_string(),
                status: "non-zero exit".to_string(),
                detail: detail(&output.stderr),
            })
        }
    }

    /// Run `git` at `site`; a non-zero exit is `None`, for the queries whose
    /// answer it is (an unborn `HEAD`, a missing ref, no repository).
    async fn git_status<S: AsRef<str>>(
        &self,
        site: &Site,
        action: &str,
        args: &[S],
    ) -> Result<Option<String>, CheckpointError> {
        let output = self.run(site, action, args).await?;
        Ok(output
            .success
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned()))
    }

    /// Run `git` with the arguments and the configuration every checkpoint
    /// command carries, at either site.
    async fn run<S: AsRef<str>>(
        &self,
        site: &Site,
        action: &str,
        args: &[S],
    ) -> Result<GitOutput, CheckpointError> {
        let mut all: Vec<&str> = vec![
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "gc.auto=0",
            "-c",
            "advice.detachedHead=false",
            "-c",
            "init.defaultBranch=main",
        ];
        // A sandbox workspace carries the engine-delivered checkout, whose
        // archive records the SERVER's uid; the sandbox's git runs as its
        // own user, and git refuses a repository it does not own
        // ("detected dubious ownership", fabro-b6c5 pass 3). The
        // checkpoint's content is trusted by construction — it commits
        // what the engine delivered and the model wrote — so the
        // ownership check is dropped for sandbox sites only.
        if matches!(site, Site::Sandbox(_)) {
            all.extend(["-c", "safe.directory=*"]);
        }
        all.extend(args.iter().map(AsRef::as_ref));
        // Fork seam (fabro-0c08): a resource-exhausted sandbox fails
        // every new exec while staying alive; the guard retries that
        // class on a bounded cooldown ladder. Everything else is
        // unchanged.
        retry_on_resource_unavailable(action, &EXEC_RETRY_DELAYS, || async {
            match site {
                Site::Host(cwd) => self.run_host(cwd, &all, action).await,
                Site::Sandbox(env) => self.run_sandbox(env, "git", &all, action).await,
            }
        })
        .await
    }

    async fn run_host(
        &self,
        cwd: &Path,
        args: &[&str],
        action: &str,
    ) -> Result<GitOutput, CheckpointError> {
        let mut command = Command::new("git");
        command
            .args(args)
            .current_dir(cwd)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            // Git resolves the commit author from GIT_AUTHOR_* /
            // GIT_COMMITTER_* BEFORE any `-c user.name/email` config, so an
            // ambient identity (the stage-env injection every run sandbox
            // carries, fabro-19f9) would override the checkpoint's own
            // author. The checkpoint names its identity on the command
            // line; the ambient one must not win (fabro-114c).
            .env_remove("GIT_AUTHOR_NAME")
            .env_remove("GIT_AUTHOR_EMAIL")
            .env_remove("GIT_COMMITTER_NAME")
            .env_remove("GIT_COMMITTER_EMAIL")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        match time::timeout(self.timeout, command.output()).await {
            Ok(Ok(output)) => Ok(GitOutput {
                success: output.status.success(),
                stdout:  output.stdout,
                stderr:  output.stderr,
            }),
            Ok(Err(source)) => Err(CheckpointError::Spawn {
                action: action.to_string(),
                source,
            }),
            Err(_) => Err(CheckpointError::TimedOut {
                action:  action.to_string(),
                timeout: self.timeout,
            }),
        }
    }

    /// Run `program` inside the sandbox, in its workspace, with the
    /// checkpoint's deadline on the process and both streams captured.
    async fn run_sandbox(
        &self,
        env: &Arc<dyn ExecEnv>,
        program: &str,
        args: &[&str],
        action: &str,
    ) -> Result<GitOutput, CheckpointError> {
        let spec = ProcessSpec::new(program, args)
            .with_output(OutputMode::Bytes)
            .with_timeout(Some(self.timeout))
            .with_env(
                [("GIT_TERMINAL_PROMPT".into(), "0".into())]
                    .into_iter()
                    .collect(),
            );
        let mut handle = env
            .spawn(spec)
            .await
            .map_err(|error| CheckpointError::Command {
                action: action.to_string(),
                status: "spawn failed".to_string(),
                detail: error.to_string(),
            })?;
        let Some(mut chunks) = handle.bytes() else {
            let _ = handle.signal(Sig::Kill).await;
            let _ = handle.wait().await;
            return Err(CheckpointError::Command {
                action: action.to_string(),
                status: "no output stream".to_string(),
                detail: "the sandbox offered no byte stream for the command".to_string(),
            });
        };
        let drain = tokio::spawn(async move {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            while let Some(chunk) = chunks.recv().await {
                match chunk.stream {
                    LogStream::Stdout => stdout.extend(chunk.bytes),
                    LogStream::Stderr => stderr.extend(chunk.bytes),
                }
            }
            (stdout, stderr)
        });
        let status = handle
            .wait()
            .await
            .map_err(|error| CheckpointError::Command {
                action: action.to_string(),
                status: "wait failed".to_string(),
                detail: error.to_string(),
            })?;
        let (stdout, stderr) = drain.await.unwrap_or_default();
        if status.timed_out {
            return Err(CheckpointError::TimedOut {
                action:  action.to_string(),
                timeout: self.timeout,
            });
        }
        Ok(GitOutput {
            success: status.is_success(),
            stdout,
            stderr,
        })
    }
}

/// The summary `git diff --numstat` lines add up to: one line per file,
/// `<additions>\t<deletions>\t<path>`, with `-` for a binary file.
fn numstat_summary(numstat: &str) -> DiffSummary {
    let mut summary = DiffSummary::default();
    for line in numstat.lines() {
        let mut parts = line.splitn(3, '\t');
        let (Some(additions), Some(deletions), Some(_path)) =
            (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        summary.files_changed += 1;
        summary.additions += additions.parse::<i64>().unwrap_or(0);
        summary.deletions += deletions.parse::<i64>().unwrap_or(0);
    }
    summary
}

/// git's binary classification line inside a diff section body — the
/// same predicate the run files view keys its binary placeholder on.
fn is_binary_marker(line: &str) -> bool {
    line.starts_with("Binary files ") && line.trim_end().ends_with(" differ")
}

/// Where a patch's per-file sections start: every line-start
/// `diff --git ` header. The indices are char boundaries (the marker is
/// ASCII and follows a newline or the string start), so callers slice a
/// `&str` at them.
fn section_starts(raw: &[u8]) -> Vec<usize> {
    const MARKER: &[u8] = b"diff --git ";
    let mut starts = Vec::new();
    let mut from = 0;
    while let Some(found) = raw[from..]
        .windows(MARKER.len())
        .position(|window| window == MARKER)
        .map(|position| position + from)
    {
        if found == 0 || raw[found - 1] == b'\n' {
            starts.push(found);
        }
        from = found + 1;
    }
    starts
}

/// The `--text` re-diff's READABLE sections as `(header, section)`: the
/// raw bytes split at their section headers, each kept only when it
/// decodes as UTF-8 and normalized to one trailing newline. A true
/// binary's forced-text section is invalid UTF-8 and drops out here — an
/// escaped dump of garbage bytes renders noise a reviewer cannot judge,
/// so its `Binary files differ` line stays.
fn readable_textual_sections(raw: &[u8]) -> Vec<(String, String)> {
    let starts = section_starts(raw);
    let mut sections = Vec::new();
    for (idx, start) in starts.iter().enumerate() {
        let end = starts.get(idx + 1).copied().unwrap_or(raw.len());
        let Ok(section) = std::str::from_utf8(&raw[*start..end]) else {
            continue;
        };
        let Some(header) = section.lines().next() else {
            continue;
        };
        sections.push((header.to_owned(), format!("{}\n", section.trim_end())));
    }
    sections
}

/// Overwrite every binary-marked section of `patch` whose header the
/// `--text` render answers with that render's section. The join key is
/// the `diff --git` header line, which both renders emit identically —
/// `--text` changes section bodies, never headers. Sections without a
/// binary marker, with a header the `--text` render does not carry, or
/// whose replacement was unreadable stay byte-identical: the splice
/// never loses data it cannot replace.
fn splice_binary_sections(patch: &str, replacements: &[(String, String)]) -> String {
    if replacements.is_empty() {
        return patch.to_owned();
    }
    let starts = section_starts(patch.as_bytes());
    let mut out = String::with_capacity(patch.len());
    out.push_str(&patch[..starts.first().copied().unwrap_or(patch.len())]);
    for (idx, start) in starts.iter().enumerate() {
        let end = starts.get(idx + 1).copied().unwrap_or(patch.len());
        let section = &patch[*start..end];
        if !section.lines().any(is_binary_marker) {
            out.push_str(section);
            continue;
        }
        let header = section.lines().next().unwrap_or("");
        match replacements
            .iter()
            .find(|(candidate, _)| candidate == header)
        {
            Some((_, textual)) => out.push_str(textual),
            None => out.push_str(section),
        }
    }
    out
}

/// The tail of git's stderr for an error message: what the run's record
/// carries about the failure, bounded.
fn detail(stderr: &[u8]) -> String {
    const LIMIT: usize = 512;
    let text = String::from_utf8_lossy(stderr);
    let text = text.trim();
    if text.is_empty() {
        return "no output".to_string();
    }
    let start = text.len().saturating_sub(LIMIT);
    let start = text
        .char_indices()
        .map(|(index, _)| index)
        .find(|index| *index >= start)
        .unwrap_or(0);
    text[start..].to_string()
}

/// Whether a publish failure is the incomplete-bundle case: the staged
/// bundle did not carry every object its fetch needed — git's
/// `did not send all necessary objects` / `Failed to traverse parents`
/// signature of a bundle that `git bundle create` truncated at a shallow
/// or mid-mutation boundary without declaring a prerequisite (the
/// fabro-df60 class; denkhaus/work#799, #2041).
fn incomplete_bundle(error: &CheckpointError) -> bool {
    let CheckpointError::Command { action, detail, .. } = error else {
        return false;
    };
    action == "fetch"
        && (detail.contains("did not send all necessary objects")
            || detail.contains("Failed to traverse parents"))
}

/// The git detail of a command failure, for the named incomplete-bundle
/// error: the run's record keeps the underlying git output.
fn command_detail(error: &CheckpointError) -> String {
    match error {
        CheckpointError::Command { detail, .. } => detail.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use petri_runtime::executor::{ByteStream, ExitStatus, LineStream, OutputChunk, ProcessHandle};
    use tokio::sync::mpsc;

    use super::*;

    fn workspaces(dir: &Path) -> RunWorkspaces {
        RunWorkspaces::new(
            dir.to_path_buf(),
            "run-1".to_string(),
            GitAuthor::default(),
            &RunCheckpointSettings::default(),
        )
    }

    #[test]
    fn a_key_round_trips_through_its_ref_and_its_operation() {
        let key = CheckpointKey {
            execution: 3,
            firing:    17,
            attempt:   2,
        };
        assert_eq!(key.snapshot_ref(), "refs/checkpoints/3/17/2");
        assert_eq!(CheckpointKey::from_ref(&key.snapshot_ref()), Some(key));
        assert_eq!(CheckpointKey::from_ref("refs/heads/main"), None);
        assert_eq!(CheckpointKey::from_operation(&key.operation()), Some(key));
        assert_eq!(
            CheckpointKey::from_operation(&OperationKey {
                execution: 3,
                decision:  DecisionRef::Route {
                    firing:  17,
                    attempt: 2,
                },
                effect:    CHECKPOINT_EFFECT.to_string(),
            }),
            None
        );
    }

    #[test]
    fn the_message_carries_the_identity_as_trailers_last() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let key = CheckpointKey {
            execution: 0,
            firing:    4,
            attempt:   1,
        };
        let message = workspaces(dir.path()).message(key, "build", "success");
        assert!(message.starts_with("fabro(run-1): build (success)\n\n"));
        assert_eq!(CheckpointKey::from_message(&message), Some(key));
        assert_eq!(trailer::parse(&message, RUN_TRAILER), Some("run-1"));
    }

    #[tokio::test]
    async fn a_commit_is_published_found_and_restored() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let workspaces = workspaces(dir.path());
        let workspace = "invocation-0-scope-0";
        let path = workspaces.workspace_path(workspace);
        fs::create_dir_all(&path).await.expect("the workspace");
        fs::write(path.join("out.txt"), "one\n")
            .await
            .expect("a file");
        let key = CheckpointKey {
            execution: 0,
            firing:    2,
            attempt:   1,
        };

        let first = workspaces
            .commit(
                &workspaces.host(workspace),
                workspace,
                key,
                "build",
                "success",
                &[],
            )
            .await
            .expect("the commit");
        assert!(!first.reused);
        assert_eq!(
            first.branched,
            Some(BranchPoint { base_sha: None }),
            "the first commit created the run branch in a fresh repository"
        );
        let again = workspaces
            .commit(
                &workspaces.host(workspace),
                workspace,
                key,
                "build",
                "success",
                &[],
            )
            .await
            .expect("the second commit");
        assert_eq!(again, Snapshot {
            sha:      first.sha.clone(),
            reused:   true,
            branched: None,
        });
        assert_eq!(
            workspaces
                .commit_parent(workspace, &first.sha)
                .await
                .expect("the parent lookup"),
            None
        );
        let diff = workspaces
            .diff(workspace, None, &first.sha)
            .await
            .expect("the diff from the empty tree");
        assert_eq!(diff.summary, DiffSummary {
            files_changed: 1,
            additions:     1,
            deletions:     0,
        });
        assert!(diff.patch.contains("+one"), "{}", diff.patch);
        assert_eq!(
            workspaces.find(workspace, key).await.expect("the lookup"),
            Some(first.sha.clone())
        );
        assert_eq!(
            workspaces.published(workspace).await.expect("the listing"),
            vec![PublishedSnapshot {
                key,
                sha: first.sha.clone(),
            }]
        );
        assert!(
            workspaces
                .matches(&workspaces.host(workspace), &first.sha)
                .await
                .expect("matches")
        );

        // The stage goes on, then the workspace is lost.
        fs::write(path.join("out.txt"), "two\n")
            .await
            .expect("a change");
        fs::write(path.join("scratch.txt"), "junk\n")
            .await
            .expect("an untracked file");
        assert!(
            !workspaces
                .matches(&workspaces.host(workspace), &first.sha)
                .await
                .expect("matches")
        );
        workspaces
            .reset(&workspaces.host(workspace), &first.sha)
            .await
            .expect("the reset");
        assert_eq!(
            fs::read_to_string(path.join("out.txt"))
                .await
                .expect("the file"),
            "one\n"
        );
        assert!(
            !fs::try_exists(path.join("scratch.txt"))
                .await
                .expect("exists")
        );

        fs::remove_dir_all(&path).await.expect("the workspace goes");
        assert_eq!(
            workspaces.find(workspace, key).await.expect("the lookup"),
            Some(first.sha.clone()),
            "the snapshot repository still knows the commit"
        );
        workspaces
            .restore(&workspaces.host(workspace), workspace, key, &first.sha)
            .await
            .expect("the restore");
        assert_eq!(
            fs::read_to_string(path.join("out.txt"))
                .await
                .expect("the restored file"),
            "one\n"
        );
        assert_eq!(
            workspaces
                .head(&workspaces.host(workspace))
                .await
                .expect("the head"),
            Some(first.sha)
        );
    }

    #[tokio::test]
    async fn an_unusable_repository_fails_the_commit() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let workspaces = workspaces(dir.path());
        let workspace = "invocation-0-scope-0";
        let path = workspaces.workspace_path(workspace);
        fs::create_dir_all(&path).await.expect("the workspace");
        fs::write(path.join(".git"), "garbage\n")
            .await
            .expect("a broken gitfile");
        let key = CheckpointKey {
            execution: 0,
            firing:    2,
            attempt:   1,
        };
        let error = workspaces
            .commit(
                &workspaces.host(workspace),
                workspace,
                key,
                "build",
                "success",
                &[],
            )
            .await
            .expect_err("the commit fails");
        assert!(matches!(error, CheckpointError::Command { .. }), "{error}");
    }

    #[tokio::test]
    async fn a_second_commit_diffs_from_its_parent_and_a_branch_from_its_base() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let workspaces = workspaces(dir.path());
        let workspace = "invocation-0-scope-0";
        let path = workspaces.workspace_path(workspace);
        fs::create_dir_all(&path).await.expect("the workspace");
        fs::write(path.join("story.txt"), "line 1\n")
            .await
            .expect("a file");
        // A source repository with a commit: the run branch starts from it.
        for args in [vec!["init", "-q"], vec!["add", "."], vec![
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-q",
            "-m",
            "initial",
        ]] {
            let status = Command::new("git")
                .args(&args)
                .current_dir(&path)
                .status()
                .await
                .expect("git runs");
            assert!(status.success(), "git {args:?}");
        }
        let base = String::from_utf8(
            Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&path)
                .output()
                .await
                .expect("git runs")
                .stdout,
        )
        .expect("utf-8")
        .trim()
        .to_string();

        let first_key = CheckpointKey {
            execution: 0,
            firing:    1,
            attempt:   1,
        };
        let first = workspaces
            .commit(
                &workspaces.host(workspace),
                workspace,
                first_key,
                "start",
                "success",
                &[],
            )
            .await
            .expect("the first commit");
        assert_eq!(
            first.branched,
            Some(BranchPoint {
                base_sha: Some(base.clone()),
            })
        );
        fs::write(path.join("story.txt"), "line 1\nline 2\n")
            .await
            .expect("a change");
        let second_key = CheckpointKey {
            execution: 0,
            firing:    2,
            attempt:   1,
        };
        let second = workspaces
            .commit(
                &workspaces.host(workspace),
                workspace,
                second_key,
                "write",
                "success",
                &[],
            )
            .await
            .expect("the second commit");
        assert_eq!(second.branched, None);
        assert_eq!(
            workspaces
                .commit_parent(workspace, &second.sha)
                .await
                .expect("the parent lookup"),
            Some(first.sha.clone())
        );
        let stage = workspaces
            .diff(workspace, Some(&first.sha), &second.sha)
            .await
            .expect("the stage diff");
        assert_eq!(stage.summary, DiffSummary {
            files_changed: 1,
            additions:     1,
            deletions:     0,
        });
        assert!(stage.patch.contains("+line 2"), "{}", stage.patch);
        let run = workspaces
            .diff(workspace, Some(&base), &second.sha)
            .await
            .expect("the run diff");
        assert_eq!(run.summary, stage.summary);
        let unchanged = workspaces
            .diff(workspace, Some(&base), &first.sha)
            .await
            .expect("the empty diff");
        assert!(unchanged.is_empty());
        assert_eq!(unchanged.summary, DiffSummary::default());
    }

    #[tokio::test]
    async fn a_binary_classified_text_file_diffs_as_text_and_a_true_binary_stays() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let workspaces = workspaces(dir.path());
        let workspace = "invocation-0-scope-0";
        let path = workspaces.workspace_path(workspace);
        fs::create_dir_all(&path).await.expect("the workspace");
        // The work#190 shape: a text fixture whose DELIBERATE NUL byte
        // makes git classify the whole file binary (the same test data
        // .fabro/scripts/planner-preflight-anchor-fixtures.nu carries),
        // beside a true binary whose bytes are not even valid UTF-8.
        fs::write(path.join("anchor.txt"), "line one\nline two\n\0marker\n")
            .await
            .expect("the NUL fixture");
        fs::write(path.join("blob.bin"), [0xFFu8, 0x0A, 0x00, 0xFF, 0x0A])
            .await
            .expect("the true binary");
        let first_key = CheckpointKey {
            execution: 0,
            firing:    1,
            attempt:   1,
        };
        let first = workspaces
            .commit(
                &workspaces.host(workspace),
                workspace,
                first_key,
                "start",
                "success",
                &[],
            )
            .await
            .expect("the first commit");
        fs::write(
            path.join("anchor.txt"),
            "line one\nline two changed\n\0marker\n",
        )
        .await
        .expect("the fixture change");
        fs::write(path.join("blob.bin"), [
            0xFEu8, 0x0A, 0x00, 0xFF, 0x0A, 0xFF, 0x0A,
        ])
        .await
        .expect("the binary change");
        let second_key = CheckpointKey {
            execution: 0,
            firing:    2,
            attempt:   1,
        };
        let second = workspaces
            .commit(
                &workspaces.host(workspace),
                workspace,
                second_key,
                "write",
                "success",
                &[],
            )
            .await
            .expect("the second commit");
        let diff = workspaces
            .diff(workspace, Some(&first.sha), &second.sha)
            .await
            .expect("the stage diff");
        assert_eq!(
            diff.summary,
            DiffSummary {
                files_changed: 2,
                additions:     0,
                deletions:     0,
            },
            "numstat still classifies both files binary: the summary counts files, not lines"
        );
        assert!(
            !diff.patch.contains("Binary files a/anchor.txt"),
            "the NUL fixture's section renders as text: {}",
            diff.patch
        );
        assert!(
            diff.patch.contains("+line two changed"),
            "the forced-text hunks are in the patch: {}",
            diff.patch
        );
        assert!(
            diff.patch
                .contains("Binary files a/blob.bin and b/blob.bin differ"),
            "a true binary keeps its binary line: {}",
            diff.patch
        );
    }

    #[test]
    fn numstat_lines_add_up_and_binary_files_count_as_changed() {
        assert_eq!(
            numstat_summary("3\t1\ta.txt\n-\t-\timage.png\n"),
            DiffSummary {
                files_changed: 2,
                additions:     3,
                deletions:     1,
            }
        );
        assert_eq!(numstat_summary(""), DiffSummary::default());
    }

    #[test]
    fn binary_sections_splice_the_readable_text_render() {
        let plain = concat!(
            "diff --git a/src/lib.rs b/src/lib.rs\n",
            "index 111..222 100644\n",
            "--- a/src/lib.rs\n",
            "+++ b/src/lib.rs\n",
            "@@ -1 +1 @@\n",
            "-old\n",
            "+new\n",
            "diff --git a/data/anchor.txt b/data/anchor.txt\n",
            "index 333..444 100644\n",
            "Binary files a/data/anchor.txt and b/data/anchor.txt differ\n",
            "diff --git a/img.png b/img.png\n",
            "index 555..666 100644\n",
            "Binary files a/img.png and b/img.png differ\n",
        );
        // Only the anchor section has a replacement: the img render was
        // invalid UTF-8 and dropped out before the splice.
        let replacements = [(
            "diff --git a/data/anchor.txt b/data/anchor.txt".to_owned(),
            concat!(
                "diff --git a/data/anchor.txt b/data/anchor.txt\n",
                "index 333..444 100644\n",
                "--- a/data/anchor.txt\n",
                "+++ b/data/anchor.txt\n",
                "@@ -1 +1 @@\n",
                "-\u{0}anchor\n",
                "+\u{0}anchor changed\n",
            )
            .to_owned(),
        )];
        let spliced = splice_binary_sections(plain, &replacements);
        assert!(spliced.contains("+new"), "text sections survive: {spliced}");
        assert!(
            spliced.contains("+\u{0}anchor changed"),
            "the readable replacement lands: {spliced}"
        );
        assert!(
            !spliced.contains("Binary files a/data/anchor.txt"),
            "the replaced binary line is gone: {spliced}"
        );
        assert!(
            spliced.contains("Binary files a/img.png and b/img.png differ"),
            "a header the --text render does not answer keeps its section: {spliced}"
        );
        assert_eq!(
            splice_binary_sections(plain, &[]),
            plain,
            "no replacements is the identity"
        );
    }

    #[test]
    fn readable_text_sections_keep_utf8_and_drop_true_binaries() {
        let mut raw =
            b"diff --git a/data/anchor.txt b/data/anchor.txt\n@@ -1 +1 @@\n-\0anchor\n+\0changed\n"
                .to_vec();
        raw.extend_from_slice(
            b"diff --git a/img.png b/img.png\n@@ -1 +1 @@\n-\xff\x00\n+\xff\xfe\n",
        );
        assert_eq!(section_starts(&raw).len(), 2, "both headers found");
        let sections = readable_textual_sections(&raw);
        assert_eq!(
            sections.len(),
            1,
            "the invalid-UTF-8 section drops out: {sections:?}"
        );
        assert_eq!(
            sections[0].0, "diff --git a/data/anchor.txt b/data/anchor.txt",
            "the header is the splice key"
        );
        assert!(
            sections[0].1.ends_with("+\0changed\n"),
            "the section normalizes to one trailing newline: {:?}",
            sections[0].1
        );
    }

    #[test]
    fn detail_keeps_the_tail_of_long_output() {
        let long = "x".repeat(600);
        assert_eq!(detail(long.as_bytes()).len(), 512);
        assert_eq!(detail(b""), "no output");
    }

    #[test]
    fn incomplete_bundle_matches_the_publish_fetch_signature_only() {
        let signature = CheckpointError::Command {
            action: "fetch".to_string(),
            status: "non-zero exit".to_string(),
            detail: "error: Could not read 76c7e2c63940dfa06d2e0174c90f6e472bcf5c68\n\
                     fatal: Failed to traverse parents of commit c2bcabc8e94e1623ca43a8f0523bdb2cddbdca1a\n\
                     error: the bundle did not send all necessary objects"
                .to_string(),
        };
        assert!(
            incomplete_bundle(&signature),
            "the fabro-df60 signature classifies as the incomplete-bundle case"
        );
        let traverse_only = CheckpointError::Command {
            action: "fetch".to_string(),
            status: "non-zero exit".to_string(),
            detail: "fatal: Failed to traverse parents of commit c2bcabc".to_string(),
        };
        assert!(incomplete_bundle(&traverse_only));
        let other_fetch = CheckpointError::Command {
            action: "fetch".to_string(),
            status: "non-zero exit".to_string(),
            detail: "fatal: could not read Username".to_string(),
        };
        assert!(!incomplete_bundle(&other_fetch));
        let bundle_create = CheckpointError::Command {
            action: "bundle create".to_string(),
            status: "non-zero exit".to_string(),
            detail: "fatal: Repository does not have any refs".to_string(),
        };
        assert!(!incomplete_bundle(&bundle_create));
        let timed_out = CheckpointError::TimedOut {
            action:  "fetch".to_string(),
            timeout: Duration::from_secs(1),
        };
        assert!(!incomplete_bundle(&timed_out));
        let named = CheckpointError::IncompleteBundle {
            key:    CheckpointKey {
                execution: 0,
                firing:    1,
                attempt:   1,
            },
            detail: "the git detail".to_string(),
        };
        assert!(
            named.to_string().contains("incomplete bundle"),
            "the failure detail names the bundle case: {named}"
        );
        assert!(named.to_string().contains("the git detail"));
    }

    /// Run `git` in `cwd` and return its stdout; a failure fails the test
    /// with git's stderr.
    async fn run_git(cwd: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@fabro.test")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@fabro.test")
            .output()
            .await
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?} in {} failed: {}",
            cwd.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    /// The fabro-df60 heal (denkhaus/work#2041): a publish bundle packed
    /// from a checkout that came up shallow truncates at the graft
    /// boundary, its fetch into the snapshot repository fails traversing
    /// the packed commit's parents, and the backfill from the platform
    /// worktree beside the run directory lets the retry complete — the
    /// start checkpoint passes instead of killing the lap.
    #[tokio::test]
    async fn an_incomplete_publish_bundle_is_healed_from_the_platform_worktree() {
        let root = tempfile::tempdir().expect("a temp dir");
        let scratch = root.path();
        // The run scratch layout: the platform worktree beside the run's
        // petri directory, whose snapshots/ holds the repository and the
        // staged bundle.
        let workspaces = RunWorkspaces::new(
            scratch.join("petri"),
            "run-1".to_string(),
            GitAuthor::default(),
            &RunCheckpointSettings::default(),
        );
        let workspace = "invocation-0-scope-0";
        let key = CheckpointKey {
            execution: 0,
            firing:    1,
            attempt:   1,
        };

        // The platform worktree: full history at the target tip.
        let worktree = scratch.join("worktree");
        fs::create_dir_all(&worktree).await.expect("the worktree");
        run_git(&worktree, &["init", "-q"]).await;
        fs::write(worktree.join("story.txt"), "one\n")
            .await
            .expect("a file");
        run_git(&worktree, &["add", "."]).await;
        run_git(&worktree, &["commit", "-q", "-m", "c1"]).await;
        fs::write(worktree.join("story.txt"), "one\ntwo\n")
            .await
            .expect("a change");
        run_git(&worktree, &["commit", "-q", "-am", "c2"]).await;

        // The sandbox checkout a mid-mutation pack delivered: a clone that
        // grafted at the tip (a full clone of a shallow source is silently
        // shallow), with the checkpoint commit on the run branch.
        let sandbox = scratch.join("sandbox");
        run_git(scratch, &[
            "clone",
            "-q",
            "--depth",
            "1",
            &format!("file://{}", worktree.display()),
            "sandbox",
        ])
        .await;
        let branch = workspaces.run_branch();
        run_git(&sandbox, &["checkout", "-q", "-B", &branch]).await;
        fs::write(sandbox.join("story.txt"), "one\ntwo\nthree\n")
            .await
            .expect("the stage's change");
        run_git(&sandbox, &["commit", "-q", "-am", "checkpoint"]).await;
        let sha = run_git(&sandbox, &["rev-parse", "HEAD"]).await;
        let refspec = format!("refs/heads/{branch}");

        // The staged publish bundle, as read_out would deliver it.
        let repository = workspaces
            .ensure_snapshot_repository(workspace)
            .await
            .expect("the snapshot repository");
        let staged = repository
            .parent()
            .expect("the snapshots directory")
            .join(format!("{workspace}.publish-0-1-1.bundle"));
        run_git(&sandbox, &[
            "bundle",
            "create",
            &staged.to_string_lossy(),
            &refspec,
        ])
        .await;

        // The first fetch fails with the incomplete-bundle signature.
        let site = Site::Host(repository.clone());
        let staged = staged.to_string_lossy().into_owned();
        let error = workspaces
            .git(&site, "fetch", &["fetch", "-q", &staged, &refspec])
            .await
            .expect_err("the truncated bundle's fetch fails");
        assert!(
            incomplete_bundle(&error),
            "the failure names the incomplete-bundle case: {error}"
        );

        // The heal: backfill the repository's ancestry from the platform
        // worktree, then retry.
        workspaces.backfill_ancestry(&repository).await;
        workspaces
            .git(&site, "fetch", &["fetch", "-q", &staged, &refspec])
            .await
            .expect("the healed fetch");

        // The checkpoint's ref lands and the history traverses: the
        // published commit's whole ancestry is in the repository.
        workspaces
            .git(&site, "update-ref", &[
                "update-ref",
                &key.snapshot_ref(),
                &sha,
            ])
            .await
            .expect("the ref");
        assert_eq!(
            workspaces.find(workspace, key).await.expect("the lookup"),
            Some(sha.clone()),
            "the checkpoint is published"
        );
        let count: usize = run_git(&repository, &["rev-list", "--count", &sha])
            .await
            .parse()
            .expect("a count");
        assert!(
            count >= 3,
            "the repository holds the run branch's whole ancestry, not a graft: {count} commits"
        );
    }

    /// A sandbox environment whose every spawn is one scripted `git` exit
    /// status, counted: the seam the fetch-retry tests drive. The process
    /// never really runs, so a `timed_out` status is the slow-fetch window
    /// made deterministic — the environment reports the deadline the
    /// checkpoint's timeout would have enforced.
    struct ScriptedEnv {
        workspace: String,
        script:    Mutex<VecDeque<ExitStatus>>,
        spawns:    AtomicUsize,
    }

    impl ScriptedEnv {
        fn new(script: Vec<ExitStatus>) -> Arc<Self> {
            Arc::new(Self {
                workspace: "/workspace".to_string(),
                script:    Mutex::new(script.into_iter().collect()),
                spawns:    AtomicUsize::new(0),
            })
        }

        fn spawned(&self) -> usize {
            self.spawns.load(Ordering::SeqCst)
        }
    }

    struct ScriptedHandle {
        status: ExitStatus,
        bytes:  Option<mpsc::Receiver<OutputChunk>>,
    }

    #[async_trait::async_trait]
    impl ProcessHandle for ScriptedHandle {
        fn lines(&mut self) -> Option<LineStream> {
            None
        }

        fn bytes(&mut self) -> Option<ByteStream> {
            self.bytes.take()
        }

        async fn wait(&mut self) -> Result<ExitStatus, EnvError> {
            Ok(self.status)
        }

        async fn signal(&mut self, _sig: Sig) -> Result<(), EnvError> {
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl ExecEnv for ScriptedEnv {
        async fn spawn(&self, _spec: ProcessSpec) -> Result<Box<dyn ProcessHandle>, EnvError> {
            self.spawns.fetch_add(1, Ordering::SeqCst);
            let status = self
                .script
                .lock()
                .expect("the script")
                .pop_front()
                .unwrap_or(ExitStatus::code(0));
            // A channel whose sender is already dropped: no output, the
            // drain loop in run_sandbox ends at once.
            let (_sender, receiver) = mpsc::channel(1);
            Ok(Box::new(ScriptedHandle {
                status,
                bytes: Some(receiver),
            }))
        }

        fn workspace_path(&self) -> &str {
            &self.workspace
        }

        async fn read_file(&self, _relative: &Path) -> Result<Option<Vec<u8>>, EnvError> {
            Ok(None)
        }

        async fn write_file(&self, _relative: &Path, _contents: &[u8]) -> Result<(), EnvError> {
            Ok(())
        }

        fn grace(&self) -> Duration {
            Duration::from_secs(1)
        }
    }

    /// The pin of denkhaus/work#2104: a publish fetch that outruns the
    /// commit timeout once — the slow-fetch window that killed three gear
    /// laps — is retried after the backoff and succeeds, so the checkpoint
    /// commit (and the lap) survives the window.
    #[tokio::test]
    async fn a_slow_fetch_window_is_retried_once_and_survives() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let workspaces = workspaces(dir.path());
        let env = ScriptedEnv::new(vec![ExitStatus::timed_out(9), ExitStatus::code(0)]);
        let site = Site::Sandbox(env.clone());
        workspaces
            .fetch_staged_bundle(&site, "/tmp/staged.bundle", "refs/heads/fabro/run/run-1")
            .await
            .expect("the retried fetch succeeds");
        assert_eq!(
            env.spawned(),
            2,
            "the timed-out fetch was retried exactly once"
        );
    }

    /// The retry is bounded: a second slow window fails the fetch as
    /// before, with exactly one retry spent.
    #[tokio::test]
    async fn a_second_slow_fetch_window_still_fails_the_fetch() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let workspaces = workspaces(dir.path());
        let env = ScriptedEnv::new(vec![ExitStatus::timed_out(9), ExitStatus::timed_out(9)]);
        let site = Site::Sandbox(env.clone());
        let error = workspaces
            .fetch_staged_bundle(&site, "/tmp/staged.bundle", "refs/heads/fabro/run/run-1")
            .await
            .expect_err("two slow windows exhaust the retry");
        assert!(
            matches!(error, CheckpointError::TimedOut { .. }),
            "the failure stays the timeout class: {error}"
        );
        assert_eq!(env.spawned(), 2, "no attempt beyond the single retry");
    }

    /// Only the timeout class retries: a fetch that fails outright is
    /// passed through untouched — the incomplete-bundle heal around the
    /// publish owns every other failure, and this seam must not mask it
    /// with a blind retry.
    #[tokio::test]
    async fn a_failed_fetch_is_not_retried() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let workspaces = workspaces(dir.path());
        let env = ScriptedEnv::new(vec![ExitStatus::code(128)]);
        let site = Site::Sandbox(env.clone());
        let error = workspaces
            .fetch_staged_bundle(&site, "/tmp/staged.bundle", "refs/heads/fabro/run/run-1")
            .await
            .expect_err("the outright failure surfaces");
        assert!(
            matches!(error, CheckpointError::Command { .. }),
            "the failure stays the command class: {error}"
        );
        assert_eq!(env.spawned(), 1, "an outright failure is not retried");
    }
}
