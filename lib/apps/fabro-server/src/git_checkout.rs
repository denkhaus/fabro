use std::borrow::Cow;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use fabro_proc::ProcessError;
use fabro_store::KeyedMutex;
use fabro_types::{GitHubRepositorySlug, GitRunTarget};
use fabro_util::error::collect_chain;
use tokio::fs;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

const GIT_CLONE_TIMEOUT: Duration = Duration::from_mins(2);
const GIT_FETCH_TIMEOUT: Duration = Duration::from_mins(1);
/// A complete repository (the fork's is ~150 MB): one-off, cache-warming.
const GIT_FULL_CLONE_TIMEOUT: Duration = Duration::from_mins(10);
/// Deepening a shallow cache to complete history.
const GIT_FULL_FETCH_TIMEOUT: Duration = Duration::from_mins(5);
const GIT_WORKTREE_ADD_TIMEOUT: Duration = Duration::from_secs(30);
const GIT_WORKTREE_PRUNE_TIMEOUT: Duration = Duration::from_secs(10);
const GIT_REV_PARSE_TIMEOUT: Duration = Duration::from_secs(10);

/// Error returned while preparing a checkout from a git source.
#[derive(thiserror::Error, Debug)]
pub(crate) enum GitCheckoutError {
    #[error("failed to create Git cache directory {path}")]
    CacheDirectory {
        path:   PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to clone repository")]
    Clone {
        #[source]
        source: GitCommandError,
    },
    #[error("failed to fetch branch {branch:?}")]
    FetchBranch {
        branch: String,
        #[source]
        source: GitCommandError,
    },
    #[error("failed to fetch tag {tag:?}")]
    FetchTag {
        tag:    String,
        #[source]
        source: GitCommandError,
    },
    #[error("failed to fetch exact commit {sha}")]
    FetchCommit {
        sha:    String,
        #[source]
        source: GitCommandError,
    },
    #[error("failed to deepen the shallow bare repository cache to complete history")]
    Unshallow {
        #[source]
        source: GitCommandError,
    },
    #[error(
        "the bare repository cache is blocked by a stale Git lock file {path} that could not be removed; no prepare of this server holds it, so once no git process uses the cache directory remove the file and retry"
    )]
    StaleLock {
        path:   PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to resolve fetched Git target to a commit")]
    ResolveCommit {
        #[source]
        source: GitCommandError,
    },
    #[error("failed to add Git worktree")]
    AddWorktree {
        #[source]
        source: GitCommandError,
    },
    #[error("path {path:?} does not exist at commit {sha}")]
    PathNotFound {
        path:   String,
        sha:    String,
        #[source]
        source: GitCommandError,
    },
    #[error("path {path:?} is not a file at commit {sha}")]
    NotAFile { path: String, sha: String },
    #[error("path {path:?} at commit {sha} is not UTF-8 text")]
    NotUtf8 { path: String, sha: String },
    #[error("failed to read path {path:?} at commit {sha}")]
    ReadFile {
        path:   String,
        sha:    String,
        #[source]
        source: GitCommandError,
    },
}

/// A file's bytes as stored in one commit of the bare cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileAtRef {
    /// The commit the selector resolved to on the remote.
    pub sha:   String,
    pub bytes: Vec<u8>,
}

/// The inputs of a file read at a selector: the bare-cache half of
/// [`WorktreePrepareInput`], without a worktree.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FileAtRefInput<'a> {
    pub repo:     &'a GitHubRepositorySlug,
    pub selector: GitCheckoutSelector<'a>,
    /// Repository-relative path of the file, using `/` separators.
    pub path:     &'a str,
    pub auth:     Option<&'a GitAuthConfig>,
}

/// Why an automation's workflow selector does not name a definition file
/// inside its repository.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum WorkflowDefinitionPathError {
    #[error("workflow selector {selector:?} must be a relative path inside the repository")]
    OutsideRepository { selector: String },
}

const GIT_SHOW_TIMEOUT: Duration = Duration::from_secs(10);

/// The repository path of the workflow definition an automation's
/// `workflow` selector names, by the rule the version collector applies
/// (`fabro_manifest::collect_workflow_versions`): an extensionless value is
/// a slug under `.fabro/workflows/`, a `.toml` path is the definition
/// itself, and any other file is a graph whose sibling `workflow.toml`
/// defines it.
///
/// # Errors
///
/// Returns [`WorkflowDefinitionPathError::OutsideRepository`] when the
/// selector is empty, absolute, or contains a `.`/`..`/empty component —
/// a definition is only ever read from inside the repository root.
pub(crate) fn workflow_definition_path(
    workflow: &str,
) -> Result<String, WorkflowDefinitionPathError> {
    let refuse = || WorkflowDefinitionPathError::OutsideRepository {
        selector: workflow.to_string(),
    };
    let path = Path::new(workflow);
    if path.is_absolute()
        || workflow.contains('\\')
        || workflow
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(refuse());
    }
    let definition = if path.is_relative() && path.extension().is_none() {
        Path::new(".fabro/workflows")
            .join(path)
            .join("workflow.toml")
    } else if path.extension().is_some_and(|ext| ext == "toml") {
        path.to_path_buf()
    } else {
        path.with_file_name("workflow.toml")
    };
    definition
        .to_str()
        .filter(|definition| !definition.is_empty())
        .map(str::to_string)
        .ok_or_else(refuse)
}

#[derive(thiserror::Error, Debug)]
pub(crate) enum GitCommandError {
    #[error("{command} timed out after {timeout_secs}s")]
    Timeout {
        command:      String,
        timeout_secs: u64,
    },
    #[error("failed to run {command}")]
    Spawn {
        command: String,
        #[source]
        source:  std::io::Error,
    },
    #[error("{message}")]
    Exit { message: String },
}

/// Persistent on-disk cache of bare GitHub clones, one per `(owner, repo)`.
///
/// Materializing an automation run only needs to read the workflow + its
/// supporting files out of the repo at a given ref. Cloning fresh on every
/// click costs 5-15s on the request thread. With this cache, the first
/// materialize for a repo pays the clone, and every subsequent one pays only
/// the delta `git fetch` plus a cheap `git worktree add` into the per-call
/// scratch dir.
#[derive(Debug)]
pub(crate) struct GitRepoCache {
    cache_root: PathBuf,
    locks:      Arc<KeyedMutex<(String, String)>>,
}

impl GitRepoCache {
    pub(crate) fn new(cache_root: PathBuf) -> Self {
        Self {
            cache_root,
            locks: Arc::new(KeyedMutex::new()),
        }
    }

    fn bare_dir(&self, repo: &GitHubRepositorySlug) -> PathBuf {
        self.cache_root
            .join(repo.owner())
            .join(format!("{}.git", repo.repo()))
    }

    /// Prepare a worktree containing the requested ref of `repo`, fetched from
    /// `clone_url`, at
    /// `worktree_dir`. Returns the resolved commit SHA.
    ///
    /// First call for a repo: a `--bare --depth 1` clone is created at
    /// `<cache>/<owner>/<repo>.git`. Subsequent calls reuse the bare clone
    /// and only `git fetch --depth 1` the requested ref. In both cases a
    /// short-lived worktree is added at `worktree_dir`; the caller owns its
    /// lifetime (typically a `TempDir`). If stale worktree admin entries from
    /// crashed prior calls block the add, the cache prunes those entries and
    /// retries once.
    ///
    /// With [`WorktreeDepth::Full`], a shallow cache deepens first, in a
    /// task that outlives this future: a client timeout drops the request
    /// mid-way, and the deepening must finish for the next request instead
    /// of starting over on every attempt (denkhaus/work#259).
    pub(crate) async fn prepare_worktree(
        &self,
        args: WorktreePrepareInput<'_>,
        clone_url: &str,
    ) -> Result<String, GitCheckoutError> {
        let mut guard = self.lock_repo(args.repo).await;
        let bare_dir = self.bare_dir(args.repo);
        if args.depth == WorktreeDepth::Full && is_shallow(&bare_dir).await {
            drop(guard);
            self.deepen_cache(args.repo, clone_url, args.auth).await?;
            guard = self.lock_repo(args.repo).await;
        }

        let _guard = guard;
        with_bare_cache_recovery(&bare_dir, |bare_dir| {
            try_prepare_worktree(bare_dir, &args, clone_url)
        })
        .await
    }

    /// Deepen the shallow bare cache of `repo` to complete history under
    /// the per-repository lock, in a task that a dropped caller does not
    /// cancel. The lock travels into the task, so no later prepare of this
    /// process runs Git beside the deepening.
    async fn deepen_cache(
        &self,
        repo: &GitHubRepositorySlug,
        clone_url: &str,
        auth: Option<&GitAuthConfig>,
    ) -> Result<(), GitCheckoutError> {
        let locks = Arc::clone(&self.locks);
        let key = (repo.owner().to_string(), repo.repo().to_string());
        let bare_dir = self.bare_dir(repo);
        let clone_url = clone_url.to_string();
        let auth = auth.cloned();

        let deepening = tokio::spawn(async move {
            let _guard = locks.lock(key).await;
            // A deepening that queued behind another one finds the cache complete.
            if !is_shallow(&bare_dir).await {
                return Ok(());
            }
            // A dropped prepare cannot clean up after its killed Git step.
            clear_stale_locks(&bare_dir).await?;
            let result = run_cache_git_plan(
                &bare_dir,
                build_unshallow_plan(&bare_dir, &clone_url, auth.as_ref()),
            )
            .await;
            match &result {
                Ok(_) => tracing::info!(
                    clone_url = %safe_clone_url(&clone_url),
                    bare_dir = %bare_dir.display(),
                    "deepened the shallow bare repository cache to complete history"
                ),
                Err(error) => tracing::error!(
                    error_chain = ?collect_chain(error),
                    clone_url = %safe_clone_url(&clone_url),
                    bare_dir = %bare_dir.display(),
                    "failed to deepen the shallow bare repository cache"
                ),
            }
            result
                .map(|_| ())
                .map_err(|source| GitCheckoutError::Unshallow { source })
        });
        deepening
            .await
            .map_err(|join_error| GitCheckoutError::Unshallow {
                source: GitCommandError::Spawn {
                    command: "git fetch --unshallow origin".to_string(),
                    source:  std::io::Error::other(join_error),
                },
            })
            .and_then(|deepened| deepened)
    }

    /// Read one file out of the commit a selector names on the remote,
    /// without a checkout: the bare cache is cloned or fetched exactly as
    /// [`Self::prepare_worktree`] does — under the same per-repository
    /// lock, so the two cannot race — the commit is resolved, and `git show`
    /// runs in the bare cache. No worktree and no temporary checkout is
    /// written. The fetch always runs, so a branch selector yields the
    /// remote's current bytes, never a stale copy of an earlier read.
    pub(crate) async fn read_file_at_selector(
        &self,
        args: FileAtRefInput<'_>,
        clone_url: &str,
    ) -> Result<FileAtRef, GitCheckoutError> {
        let _guard = self.lock_repo(args.repo).await;
        let bare_dir = self.bare_dir(args.repo);

        let sha = with_bare_cache_recovery(&bare_dir, |bare_dir| {
            fetch_selector_head(
                bare_dir,
                args.selector,
                args.auth,
                clone_url,
                WorktreeDepth::Shallow,
            )
        })
        .await?;
        let object = format!("{}:{}", sha, args.path);
        let kind = run_git_plan(build_cat_file_type_plan(
            &bare_dir, clone_url, &object, args.auth,
        ))
        .await
        .map_err(|source| GitCheckoutError::PathNotFound {
            path: args.path.to_string(),
            sha: sha.clone(),
            source,
        })?;
        if kind.trim_ascii() != b"blob" {
            return Err(GitCheckoutError::NotAFile {
                path: args.path.to_string(),
                sha,
            });
        }
        let bytes = run_git_plan(build_show_plan(&bare_dir, clone_url, &object, args.auth))
            .await
            .map_err(|source| GitCheckoutError::ReadFile {
                path: args.path.to_string(),
                sha: sha.clone(),
                source,
            })?;

        tracing::debug!(
            clone_url = %safe_clone_url(clone_url),
            selector = %args.selector.selector(),
            path = args.path,
            sha,
            bytes = bytes.len(),
            "read a file at a selector from the bare git cache"
        );
        Ok(FileAtRef { sha, bytes })
    }

    async fn lock_repo(
        &self,
        repo: &GitHubRepositorySlug,
    ) -> fabro_store::KeyedMutexGuard<'_, (String, String)> {
        self.locks
            .lock((repo.owner().to_string(), repo.repo().to_string()))
            .await
    }
}

/// Run `operation` against the bare cache, and once more after a wipe when
/// the cache looks corrupt.
///
/// Corruption is rare; auth and network failures don't trip the retry
/// because [`bare_clone_may_be_corrupt`] only returns true when the bare
/// repo's `HEAD` file is missing or empty.
async fn with_bare_cache_recovery<'a, T, F, Fut>(
    bare_dir: &'a Path,
    operation: F,
) -> Result<T, GitCheckoutError>
where
    F: Fn(&'a Path) -> Fut,
    Fut: Future<Output = Result<T, GitCheckoutError>> + 'a,
{
    match operation(bare_dir).await {
        Ok(value) => Ok(value),
        Err(first_err) if bare_clone_may_be_corrupt(bare_dir).await => {
            if let Err(remove_err) = fs::remove_dir_all(bare_dir).await {
                tracing::warn!(
                    path = %bare_dir.display(),
                    error = ?remove_err,
                    "failed to remove corrupt cached git repository"
                );
                return Err(first_err);
            }
            operation(bare_dir).await.map_err(|_| first_err)
        }
        Err(err) => Err(err),
    }
}

/// The clone URL as a log field: never carrying userinfo or credential-like
/// query keys, and never a raw unparseable value.
fn safe_clone_url(clone_url: &str) -> Cow<'_, str> {
    fabro_redact::DisplaySafeUrl::parse(clone_url).map_or_else(
        |_| Cow::Borrowed("<unparseable>"),
        |url| Cow::Owned(url.redacted_string()),
    )
}

/// Bring the bare cache to `args.selector` and return the commit it names
/// on the remote.
async fn try_prepare_worktree(
    bare_dir: &Path,
    args: &WorktreePrepareInput<'_>,
    clone_url: &str,
) -> Result<String, GitCheckoutError> {
    let checked_out_sha =
        fetch_selector_head(bare_dir, args.selector, args.auth, clone_url, args.depth).await?;

    add_worktree_with_stale_retry(bare_dir, args.worktree_dir, &checked_out_sha).await?;

    Ok(checked_out_sha)
}

/// Clone the bare cache when it does not exist, fetch the selector, and
/// resolve the fetched tip to a commit SHA. With [`WorktreeDepth::Full`] an
/// existing shallow cache deepens once first.
async fn fetch_selector_head(
    bare_dir: &Path,
    selector: GitCheckoutSelector<'_>,
    auth: Option<&GitAuthConfig>,
    clone_url: &str,
    depth: WorktreeDepth,
) -> Result<String, GitCheckoutError> {
    let bare_exists = fs::try_exists(bare_dir.join("HEAD")).await.unwrap_or(false);
    if bare_exists {
        // A dropped prepare cannot clean up after its killed Git step; the
        // next prepare under the same per-repository lock finds its locks.
        clear_stale_locks(bare_dir).await?;
    }
    if !bare_exists {
        if let Some(parent) = bare_dir.parent() {
            fs::create_dir_all(parent).await.map_err(|source| {
                GitCheckoutError::CacheDirectory {
                    path: parent.to_path_buf(),
                    source,
                }
            })?;
        }
        let clone_plan = match depth {
            WorktreeDepth::Shallow => build_bare_clone_plan(clone_url, bare_dir, auth),
            WorktreeDepth::Full => build_full_bare_clone_plan(clone_url, bare_dir, auth),
        };
        run_cache_git_plan(bare_dir, clone_plan)
            .await
            .map_err(|source| GitCheckoutError::Clone { source })?;
    } else if depth == WorktreeDepth::Full && is_shallow(bare_dir).await {
        // A shallow cache from the materializer's default deepens once;
        // `fetch --unshallow` makes the shared cache complete for every
        // later caller. [`GitRepoCache::prepare_worktree`] deepens before
        // taking the lock, so this arm only catches a cache another
        // process left shallow — the fetch below never re-shallows a
        // complete cache (denkhaus/work#2217).
        run_cache_git_plan(bare_dir, build_unshallow_plan(bare_dir, clone_url, auth))
            .await
            .map_err(|source| GitCheckoutError::Unshallow { source })?;
    }

    // Probed after any clone or unshallow above: a fresh depth-1 clone
    // is shallow by construction and keeps its cut, while a complete
    // cache must stay complete — a `--depth 1` fetch would rewrite the
    // shared shallow file and re-shallow every worktree already
    // delivered from this cache (the fabro-df60 race, denkhaus/work#2217).
    let cache_is_shallow = is_shallow(bare_dir).await;
    run_cache_git_plan(
        bare_dir,
        build_bare_fetch_plan(
            bare_dir,
            clone_url,
            &selector.selector(),
            auth,
            depth,
            cache_is_shallow,
        ),
    )
    .await
    .map_err(|source| selector.checkout_error(source))?;

    run_git_plan(build_rev_parse_fetch_head_plan(bare_dir))
        .await
        .map_err(|source| GitCheckoutError::ResolveCommit { source })
        .map(|stdout| String::from_utf8_lossy(&stdout).trim().to_string())
}

pub(crate) struct WorktreePrepareInput<'a> {
    pub repo:         &'a GitHubRepositorySlug,
    pub selector:     GitCheckoutSelector<'a>,
    pub auth:         Option<&'a GitAuthConfig>,
    pub worktree_dir: &'a Path,
    /// How much history the prepared worktree carries. `Shallow` is the
    /// materializer's cheap default (it reads files at one ref); `Full`
    /// is what a run's bound checkout needs — the engine's checkpoint
    /// publishing traverses the workspace commit's whole ancestry, and a
    /// shallow cut fails that traversal (fabro-b6c5 pass 4).
    pub depth:        WorktreeDepth,
}

/// The history depth a prepared worktree carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum WorktreeDepth {
    /// `--depth 1`: one commit, the file-reading default.
    #[default]
    Shallow,
    /// The ref's complete history: deepens an existing shallow cache
    /// with `fetch --unshallow` before the ref fetch.
    Full,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GitCheckoutSelector<'a> {
    Branch(&'a str),
    Tag(&'a str),
    Commit(&'a str),
}

impl<'a> From<&'a GitRunTarget> for GitCheckoutSelector<'a> {
    fn from(target: &'a GitRunTarget) -> Self {
        if let Some(sha) = target.sha.as_deref() {
            Self::Commit(sha)
        } else if let Some(tag) = target.tag.as_deref() {
            Self::Tag(tag)
        } else {
            Self::Branch(&target.branch)
        }
    }
}

impl GitCheckoutSelector<'_> {
    pub(crate) fn selector(&self) -> Cow<'_, str> {
        match self {
            Self::Branch(selector) | Self::Commit(selector) => Cow::Borrowed(selector),
            Self::Tag(tag) => Cow::Owned(format!("refs/tags/{tag}")),
        }
    }

    fn checkout_error(&self, source: GitCommandError) -> GitCheckoutError {
        match self {
            Self::Branch(branch) => GitCheckoutError::FetchBranch {
                branch: (*branch).to_string(),
                source,
            },
            Self::Tag(tag) => GitCheckoutError::FetchTag {
                tag: (*tag).to_string(),
                source,
            },
            Self::Commit(sha) => GitCheckoutError::FetchCommit {
                sha: (*sha).to_string(),
                source,
            },
        }
    }
}

async fn bare_clone_may_be_corrupt(bare_dir: &Path) -> bool {
    match fs::metadata(&bare_dir.join("HEAD")).await {
        Ok(meta) => meta.len() == 0,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            fs::try_exists(bare_dir).await.unwrap_or(false)
        }
        Err(err) => {
            tracing::warn!(
                path = %bare_dir.join("HEAD").display(),
                %err,
                "Failed to inspect cached git repository HEAD"
            );
            false
        }
    }
}

pub(crate) fn github_clone_url(repo: &GitHubRepositorySlug) -> String {
    let mut url = repo.https_url();
    url.push_str(".git");
    url
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GitAuthConfig {
    extraheader:      String,
    sensitive_values: Vec<String>,
}

impl GitAuthConfig {
    pub(crate) fn new(credentials: &fabro_github::GitCloneCredentials) -> Self {
        Self::from_parts(credentials.username(), credentials.password())
    }

    pub(crate) fn from_parts(username: &str, password: &str) -> Self {
        let encoded_credentials = BASE64_STANDARD.encode(format!("{username}:{password}"));
        let extraheader = basic_auth_header_from_encoded(&encoded_credentials);
        Self {
            sensitive_values: vec![
                password.to_string(),
                encoded_credentials,
                extraheader.clone(),
            ],
            extraheader,
        }
    }

    pub(crate) fn git_env(&self, clone_url: &str) -> Vec<(String, String)> {
        vec![
            ("GIT_CONFIG_COUNT".to_string(), "1".to_string()),
            (
                "GIT_CONFIG_KEY_0".to_string(),
                format!("http.{clone_url}.extraheader"),
            ),
            ("GIT_CONFIG_VALUE_0".to_string(), self.extraheader.clone()),
        ]
    }

    /// The values that must never reach a log or an error message.
    pub(crate) fn sensitive_values(&self) -> &[String] {
        &self.sensitive_values
    }
}

pub(crate) async fn resolve_git_read_auth_config(
    credentials: Option<&fabro_github::GitHubCredentials>,
    repo: &GitHubRepositorySlug,
    github_api_base_url: &str,
    http_client: Option<fabro_http::HttpClient>,
) -> anyhow::Result<Option<GitAuthConfig>> {
    let Some(credentials) = credentials else {
        return Ok(None);
    };
    let context = match http_client {
        Some(client) => {
            fabro_github::GitHubContext::with_http_client(credentials, github_api_base_url, client)
        }
        None => fabro_github::GitHubContext::new(credentials, github_api_base_url),
    };
    let credentials =
        fabro_github::resolve_read_only_clone_credentials(&context, repo.owner(), repo.repo())
            .await?;
    Ok(Some(GitAuthConfig::new(&credentials)))
}

#[cfg(test)]
fn basic_auth_header(username: &str, password: &str) -> String {
    basic_auth_header_from_encoded(&BASE64_STANDARD.encode(format!("{username}:{password}")))
}

fn basic_auth_header_from_encoded(encoded_credentials: &str) -> String {
    format!("AUTHORIZATION: basic {encoded_credentials}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GitCommandPlan {
    program:          String,
    args:             Vec<String>,
    env:              Vec<(String, String)>,
    current_dir:      Option<PathBuf>,
    timeout:          Duration,
    sensitive_values: Vec<String>,
}

impl GitCommandPlan {
    fn new(args: impl IntoIterator<Item = impl Into<String>>, timeout: Duration) -> Self {
        Self {
            program: "git".to_string(),
            args: args.into_iter().map(Into::into).collect(),
            env: vec![("GIT_TERMINAL_PROMPT".to_string(), "0".to_string())],
            current_dir: None,
            timeout,
            sensitive_values: Vec::new(),
        }
    }

    fn current_dir(mut self, current_dir: impl Into<PathBuf>) -> Self {
        self.current_dir = Some(current_dir.into());
        self
    }

    fn with_auth(mut self, clone_url: &str, auth: Option<&GitAuthConfig>) -> Self {
        if let Some(auth) = auth {
            self.env.extend(auth.git_env(clone_url));
            self.sensitive_values
                .extend(auth.sensitive_values().iter().cloned());
        }
        self
    }

    #[cfg(test)]
    fn env_value(&self, name: &str) -> Option<&str> {
        self.env
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

fn build_bare_clone_plan(
    clone_url: &str,
    bare_dir: &Path,
    auth: Option<&GitAuthConfig>,
) -> GitCommandPlan {
    GitCommandPlan::new(
        [
            "clone".to_string(),
            "--bare".to_string(),
            "--depth".to_string(),
            "1".to_string(),
            clone_url.to_string(),
            bare_dir.display().to_string(),
        ],
        GIT_CLONE_TIMEOUT,
    )
    .with_auth(clone_url, auth)
}

/// The full-history twin of the bare clone: no depth cut, a budget that
/// fits a complete repository, and the same auth channel.
fn build_full_bare_clone_plan(
    clone_url: &str,
    bare_dir: &Path,
    auth: Option<&GitAuthConfig>,
) -> GitCommandPlan {
    GitCommandPlan::new(
        [
            "clone".to_string(),
            "--bare".to_string(),
            clone_url.to_string(),
            bare_dir.display().to_string(),
        ],
        GIT_FULL_CLONE_TIMEOUT,
    )
    .with_auth(clone_url, auth)
}

/// Deepen an existing shallow bare cache to complete history.
fn build_unshallow_plan(
    bare_dir: &Path,
    clone_url: &str,
    auth: Option<&GitAuthConfig>,
) -> GitCommandPlan {
    GitCommandPlan::new(
        [
            "fetch".to_string(),
            "--unshallow".to_string(),
            "origin".to_string(),
        ],
        GIT_FULL_FETCH_TIMEOUT,
    )
    .current_dir(bare_dir)
    .with_auth(clone_url, auth)
}

fn build_bare_fetch_plan(
    bare_dir: &Path,
    clone_url: &str,
    ref_selector: &str,
    auth: Option<&GitAuthConfig>,
    depth: WorktreeDepth,
    cache_is_shallow: bool,
) -> GitCommandPlan {
    let mut argv = vec!["fetch".to_string()];
    // `--depth 1` on a complete repository rewrites the shared shallow
    // file in the cache's common git dir, re-shallowing every worktree
    // already delivered from it (the fabro-df60 race, denkhaus/work#2217).
    // A complete cache takes no cut; the fetch stays a cheap delta and
    // the cache stays complete after its first deepening forever. A
    // shallow cache keeps the depth-1 cut — it stays a cheap delta
    // until a Full prepare deepens it.
    if depth == WorktreeDepth::Shallow && cache_is_shallow {
        argv.extend(["--depth".to_string(), "1".to_string()]);
    }
    argv.extend([
        "origin".to_string(),
        "--".to_string(),
        ref_selector.to_string(),
    ]);
    let timeout = match depth {
        WorktreeDepth::Shallow => GIT_FETCH_TIMEOUT,
        WorktreeDepth::Full => GIT_FULL_FETCH_TIMEOUT,
    };
    GitCommandPlan::new(argv, timeout)
        .current_dir(bare_dir)
        .with_auth(clone_url, auth)
}

/// Whether the bare cache at `bare_dir` is shallow (a `shallow` file).
async fn is_shallow(bare_dir: &Path) -> bool {
    fs::try_exists(bare_dir.join("shallow"))
        .await
        .unwrap_or(false)
}

/// `git cat-file -t <object>`: the type of one object, which tells a file
/// (`blob`) apart from a missing path (non-zero exit) and a directory
/// (`tree`).
fn build_cat_file_type_plan(
    bare_dir: &Path,
    clone_url: &str,
    object: &str,
    auth: Option<&GitAuthConfig>,
) -> GitCommandPlan {
    GitCommandPlan::new(["cat-file", "-t", object], GIT_SHOW_TIMEOUT)
        .current_dir(bare_dir)
        .with_auth(clone_url, auth)
}

fn build_worktree_add_plan(bare_dir: &Path, worktree_dir: &Path, target: &str) -> GitCommandPlan {
    GitCommandPlan::new(
        [
            "worktree".to_string(),
            "add".to_string(),
            "--detach".to_string(),
            "--force".to_string(),
            worktree_dir.display().to_string(),
            target.to_string(),
        ],
        GIT_WORKTREE_ADD_TIMEOUT,
    )
    .current_dir(bare_dir)
}

/// `git show <sha>:<path>` inside the bare cache. Credentials travel the
/// same `GIT_CONFIG_*` environment channel as the clone and fetch plans.
fn build_show_plan(
    bare_dir: &Path,
    clone_url: &str,
    object: &str,
    auth: Option<&GitAuthConfig>,
) -> GitCommandPlan {
    GitCommandPlan::new(["show", object], GIT_SHOW_TIMEOUT)
        .current_dir(bare_dir)
        .with_auth(clone_url, auth)
}

fn build_worktree_prune_plan(bare_dir: &Path) -> GitCommandPlan {
    GitCommandPlan::new(["worktree", "prune"], GIT_WORKTREE_PRUNE_TIMEOUT).current_dir(bare_dir)
}

fn build_rev_parse_fetch_head_plan(bare_dir: &Path) -> GitCommandPlan {
    GitCommandPlan::new(["rev-parse", "FETCH_HEAD^{commit}"], GIT_REV_PARSE_TIMEOUT)
        .current_dir(bare_dir)
}

async fn add_worktree_with_stale_retry(
    bare_dir: &Path,
    worktree_dir: &Path,
    target: &str,
) -> Result<(), GitCheckoutError> {
    match run_git_plan(build_worktree_add_plan(bare_dir, worktree_dir, target)).await {
        Ok(_) => Ok(()),
        Err(first_err) => {
            tracing::warn!(
                error = ?first_err,
                bare_dir = %bare_dir.display(),
                worktree_dir = %worktree_dir.display(),
                "git worktree add failed; pruning stale worktree entries and retrying"
            );
            if let Err(prune_err) = run_git_plan(build_worktree_prune_plan(bare_dir)).await {
                tracing::warn!(
                    error = ?prune_err,
                    bare_dir = %bare_dir.display(),
                    "failed to prune stale git worktree entries"
                );
            }
            run_git_plan(build_worktree_add_plan(bare_dir, worktree_dir, target))
                .await
                .map(|_| ())
                .map_err(|source| GitCheckoutError::AddWorktree { source })
        }
    }
}

/// A leftover lock file, and the path the failure is attributed to.
type LeftoverLocks = Result<Vec<PathBuf>, (PathBuf, std::io::Error)>;

/// Remove the top-level `*.lock` files (`shallow.lock`, `packed-refs.lock`,
/// ...) that a Git process killed mid-write leaves in a repository: Git
/// cannot unwind a `SIGKILL`, so its lock survives. Returns the removed
/// files, or the path the inspection or a removal failed on.
async fn remove_lock_files(bare_dir: &Path) -> LeftoverLocks {
    let failed = |path: PathBuf| move |source| (path, source);
    let mut removed = Vec::new();
    let mut entries = fs::read_dir(bare_dir)
        .await
        .map_err(failed(bare_dir.to_path_buf()))?;
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(failed(bare_dir.to_path_buf()))?
    {
        let path = entry.path();
        if entry
            .file_type()
            .await
            .map_err(failed(path.clone()))?
            .is_file()
            && path.extension().is_some_and(|ext| ext == "lock")
        {
            fs::remove_file(&path).await.map_err(failed(path.clone()))?;
            removed.push(path);
        }
    }
    Ok(removed)
}

/// Clear the lock files an interrupted Git step left in the bare cache.
///
/// Callers hold the cache's per-repository lock, and every Git step of the
/// cache is bounded and serialized under that same lock, so a lock file
/// found here is held by no prepare of this process. A lock that cannot be
/// removed is refused by name: an unknown holder must never be overridden
/// silently.
async fn clear_stale_locks(bare_dir: &Path) -> Result<(), GitCheckoutError> {
    for path in remove_lock_files(bare_dir)
        .await
        .map_err(|(path, source)| GitCheckoutError::StaleLock { path, source })?
    {
        tracing::warn!(
            path = %path.display(),
            "removed a stale Git lock file left by an interrupted step in the bare repository cache"
        );
    }
    Ok(())
}

/// Run a Git step that writes into the bare cache, and remove the lock
/// files it leaves behind when it fails or is interrupted: `git fetch` dies
/// before its cleanup handlers whenever it is killed at its deadline, and a
/// surviving `shallow.lock` would make every later fetch of the repository
/// fail on `Unable to create ... shallow.lock`. The original error is
/// returned; a failed removal is logged and left to [`clear_stale_locks`] on
/// the next prepare.
async fn run_cache_git_plan(
    bare_dir: &Path,
    plan: GitCommandPlan,
) -> Result<Vec<u8>, GitCommandError> {
    let result = run_git_plan(plan).await;
    if result.is_err() {
        match remove_lock_files(bare_dir).await {
            Ok(removed) => {
                for path in removed {
                    tracing::warn!(
                        path = %path.display(),
                        "removed a Git lock file left by a failed or interrupted step in the bare repository cache"
                    );
                }
            }
            Err((path, error)) => tracing::warn!(
                path = %path.display(),
                %error,
                "failed to remove a Git lock file left by a failed or interrupted step in the bare repository cache"
            ),
        }
    }
    result
}

async fn run_git_plan(plan: GitCommandPlan) -> Result<Vec<u8>, GitCommandError> {
    let mut command = Command::new(&plan.program);
    command.args(&plan.args);
    command.envs(plan.env.iter().map(|(key, value)| (key, value)));
    if let Some(current_dir) = plan.current_dir.as_ref() {
        command.current_dir(current_dir);
    }
    let output = fabro_proc::capture(
        &mut command,
        Some(plan.timeout),
        &CancellationToken::new(),
        None,
    )
    .await
    .map_err(|err| match err {
        ProcessError::TimedOut => GitCommandError::Timeout {
            command:      safe_command_label(&plan),
            timeout_secs: plan.timeout.as_secs(),
        },
        ProcessError::Io(source) => GitCommandError::Spawn {
            command: safe_command_label(&plan),
            source,
        },
        ProcessError::Cancelled => GitCommandError::Spawn {
            command: safe_command_label(&plan),
            source:  std::io::Error::new(std::io::ErrorKind::Interrupted, err),
        },
    })?
    .output;

    if output.status.success() {
        return Ok(output.stdout);
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let mut message = format!(
        "{} exited with status {}",
        safe_command_label(&plan),
        output.status
    );
    if !stderr.trim().is_empty() {
        message.push_str(": ");
        message.push_str(stderr.trim());
    } else if !stdout.trim().is_empty() {
        message.push_str(": ");
        message.push_str(stdout.trim());
    }
    Err(GitCommandError::Exit {
        message: redact_git_output(&message, &plan.sensitive_values),
    })
}

fn safe_command_label(plan: &GitCommandPlan) -> String {
    if plan.args.is_empty() {
        plan.program.clone()
    } else {
        format!("{} {}", plan.program, plan.args.join(" "))
    }
}

fn redact_git_output(text: &str, sensitive_values: &[String]) -> String {
    let mut redacted = fabro_redact::redact_string(text);
    for value in sensitive_values
        .iter()
        .map(String::as_str)
        .filter(|value| !value.is_empty())
    {
        redacted = redacted.replace(value, "REDACTED");
    }
    redacted
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::disallowed_methods,
        reason = "Git checkout unit tests build local git repositories and inspect temp files synchronously."
    )]

    use std::error::Error;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use tempfile::TempDir;
    use tokio::{task, time};

    use super::*;

    fn shell_plan(script: &str, directory: &Path) -> GitCommandPlan {
        GitCommandPlan {
            program:          "sh".to_string(),
            args:             vec!["-c".to_string(), script.to_string()],
            env:              vec![
                ("HOME".to_string(), directory.display().to_string()),
                ("GIT_CONFIG_NOSYSTEM".to_string(), "1".to_string()),
                ("GIT_CONFIG_GLOBAL".to_string(), "/dev/null".to_string()),
            ],
            current_dir:      Some(directory.to_path_buf()),
            timeout:          Duration::from_secs(5),
            sensitive_values: vec![],
        }
    }

    #[tokio::test]
    async fn git_plan_capture_preserves_bytes_environment_and_diagnostics() {
        let temp = TempDir::new().unwrap();
        let mut plan = shell_plan(
            "printf '%s' \"$TEST_CAPTURE_VALUE\"; head -c 200000 /dev/zero; printf '\\377'",
            temp.path(),
        );
        plan.env.push((
            "TEST_CAPTURE_VALUE".to_string(),
            "literal $(command)".to_string(),
        ));
        let output = run_git_plan(plan).await.unwrap();
        assert!(output.starts_with(b"literal $(command)"));
        assert_eq!(output.len(), 200_019);
        assert_eq!(output.last(), Some(&255));

        let mut plan = shell_plan(
            "printf stdout; printf '%s' \"$TEST_CAPTURE_VALUE\" >&2; exit 7",
            temp.path(),
        );
        let secret = "fixture-secret-value";
        plan.env
            .push(("TEST_CAPTURE_VALUE".to_string(), secret.to_string()));
        plan.sensitive_values.push(secret.to_string());
        let error = run_git_plan(plan).await.unwrap_err();
        let message = error.to_string();
        assert!(!message.contains(secret));
        assert!(message.ends_with("REDACTED"));

        let mut plan = shell_plan("exit 0", temp.path());
        plan.program = "/nonexistent/fabro-test-git".to_string();
        let error = run_git_plan(plan).await.unwrap_err();
        assert!(Error::source(&error).unwrap().is::<std::io::Error>());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn git_plan_deadline_includes_held_pipe() {
        struct Cleanup(TempDir);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                if let Some(pid) = fs::read_to_string(self.0.path().join("leader.pid"))
                    .ok()
                    .and_then(|value| value.trim().parse().ok())
                {
                    fabro_proc::sigkill_process_group(pid);
                }
            }
        }
        let fixture = Cleanup(TempDir::new().unwrap());
        let mut plan = shell_plan(
            "echo $$ > leader.pid; sleep 60 & echo $! > helper.pid; exit 0",
            fixture.0.path(),
        );
        plan.timeout = Duration::from_millis(200);
        let error = time::timeout(Duration::from_secs(8), run_git_plan(plan))
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(error, GitCommandError::Timeout { .. }));
        let helper: u32 = fs::read_to_string(fixture.0.path().join("helper.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        time::timeout(Duration::from_secs(5), async {
            while task::spawn_blocking(move || fabro_proc::process_running_strict(helper))
                .await
                .unwrap()
            {
                time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
    }

    fn repository_slug(value: &str) -> GitHubRepositorySlug {
        GitHubRepositorySlug::try_new(value).expect("slug should parse")
    }

    fn git_target(branch: &str, tag: Option<&str>, sha: Option<&str>) -> GitRunTarget {
        GitRunTarget {
            repo:   "fabro-sh/fabro".to_string(),
            branch: branch.to_string(),
            tag:    tag.map(str::to_string),
            sha:    sha.map(str::to_string),
        }
    }

    fn workflow_source(branch: &str, tag: Option<&str>, sha: Option<&str>) -> GitRunTarget {
        GitRunTarget {
            repo:   "fabro-sh/workflows".to_string(),
            branch: branch.to_string(),
            tag:    tag.map(str::to_string),
            sha:    sha.map(str::to_string),
        }
    }

    #[test]
    fn checkout_selectors_use_sha_then_tag_then_branch_precedence() {
        let target = git_target(
            "main",
            Some("v1"),
            Some("abcdef0123456789abcdef0123456789abcdef01"),
        );
        assert_eq!(
            GitCheckoutSelector::from(&target),
            GitCheckoutSelector::Commit("abcdef0123456789abcdef0123456789abcdef01")
        );

        for (source, expected) in [
            (
                workflow_source("main", None, None),
                GitCheckoutSelector::Branch("main"),
            ),
            (
                workflow_source("main", Some("v1"), None),
                GitCheckoutSelector::Tag("v1"),
            ),
            (
                workflow_source(
                    "unrelated-context",
                    Some("v1"),
                    Some("abcdef0123456789abcdef0123456789abcdef01"),
                ),
                GitCheckoutSelector::Commit("abcdef0123456789abcdef0123456789abcdef01"),
            ),
        ] {
            assert_eq!(GitCheckoutSelector::from(&source), expected);
        }
    }

    #[test]
    fn checkout_reuse_identity_folds_only_repository_case() {
        assert_eq!(
            repository_slug("Fabro-Sh/Workflows"),
            repository_slug("fabro-sh/workflows")
        );
        assert_ne!(
            GitCheckoutSelector::Branch("Main"),
            GitCheckoutSelector::Branch("main")
        );
        assert_ne!(
            GitCheckoutSelector::Branch("v1"),
            GitCheckoutSelector::Tag("v1")
        );
        assert_eq!(
            GitCheckoutSelector::Commit("abcdef0123456789abcdef0123456789abcdef01"),
            GitCheckoutSelector::Commit("abcdef0123456789abcdef0123456789abcdef01")
        );
    }

    #[test]
    fn target_repository_urls_are_github_metadata_urls_without_credentials() {
        let repo = repository_slug("fabro-sh/fabro");

        assert_eq!(repo.owner(), "fabro-sh");
        assert_eq!(repo.repo(), "fabro");
        assert_eq!(
            github_clone_url(&repo),
            "https://github.com/fabro-sh/fabro.git"
        );
        assert_eq!(repo.https_url(), "https://github.com/fabro-sh/fabro");
        assert!(!github_clone_url(&repo).contains('@'));
    }

    #[test]
    fn target_repository_validation_matches_automation_validation() {
        let repo = repository_slug("owner/.github");

        assert_eq!(repo.owner(), "owner");
        assert_eq!(repo.repo(), ".github");
        assert_eq!(repo.https_url(), "https://github.com/owner/.github");
    }

    #[test]
    fn bare_cache_command_plans_use_argv_prompt_disable_and_timeouts() {
        let repo = repository_slug("fabro-sh/fabro");
        let clone_url = github_clone_url(&repo);
        let temp = TempDir::new().unwrap();
        let bare_dir = temp.path().join("fabro-sh/fabro.git");
        let worktree_dir = temp.path().join("worktree/repo");

        let clone = build_bare_clone_plan(&clone_url, &bare_dir, None);
        assert_eq!(clone.program, "git");
        assert_eq!(clone.args, vec![
            "clone",
            "--bare",
            "--depth",
            "1",
            "https://github.com/fabro-sh/fabro.git",
            bare_dir.to_str().unwrap(),
        ]);
        assert_eq!(clone.timeout, Duration::from_mins(2));
        assert_eq!(clone.env_value("GIT_TERMINAL_PROMPT"), Some("0"));

        let fetch = build_bare_fetch_plan(
            &bare_dir,
            &clone_url,
            "feature/materialize",
            None,
            WorktreeDepth::Shallow,
            true,
        );
        assert_eq!(fetch.args, vec![
            "fetch",
            "--depth",
            "1",
            "origin",
            "--",
            "feature/materialize",
        ]);
        assert_eq!(fetch.current_dir.as_deref(), Some(bare_dir.as_path()));
        assert_eq!(fetch.timeout, Duration::from_mins(1));
        assert_eq!(fetch.env_value("GIT_TERMINAL_PROMPT"), Some("0"));

        // A complete cache takes no depth-1 cut: the fetch must not
        // re-shallow the shared cache (denkhaus/work#2217).
        let fetch_complete = build_bare_fetch_plan(
            &bare_dir,
            &clone_url,
            "feature/materialize",
            None,
            WorktreeDepth::Shallow,
            false,
        );
        assert_eq!(fetch_complete.args, vec![
            "fetch",
            "origin",
            "--",
            "feature/materialize"
        ]);
        assert_eq!(fetch_complete.timeout, Duration::from_mins(1));

        let worktree = build_worktree_add_plan(
            &bare_dir,
            &worktree_dir,
            "0123456789abcdef0123456789abcdef01234567",
        );
        assert_eq!(worktree.args, vec![
            "worktree",
            "add",
            "--detach",
            "--force",
            worktree_dir.to_str().unwrap(),
            "0123456789abcdef0123456789abcdef01234567",
        ]);
        assert_eq!(worktree.current_dir.as_deref(), Some(bare_dir.as_path()));
        assert_eq!(worktree.timeout, Duration::from_secs(30));
        assert_eq!(worktree.env_value("GIT_TERMINAL_PROMPT"), Some("0"));

        let prune = build_worktree_prune_plan(&bare_dir);
        assert_eq!(prune.args, vec!["worktree", "prune"]);
        assert_eq!(prune.current_dir.as_deref(), Some(bare_dir.as_path()));
        assert_eq!(prune.timeout, Duration::from_secs(10));

        let rev_parse = build_rev_parse_fetch_head_plan(&bare_dir);
        assert_eq!(rev_parse.args, vec!["rev-parse", "FETCH_HEAD^{commit}"]);
        assert_eq!(rev_parse.current_dir.as_deref(), Some(bare_dir.as_path()));
        assert_eq!(rev_parse.timeout, Duration::from_secs(10));
    }

    #[test]
    fn credential_redaction_removes_tokens_and_basic_auth_headers() {
        let secret = "ghu_materializer_secret";
        let basic = basic_auth_header("x-access-token", secret);
        let message = format!(
            "fatal: could not read Username for https://github.com/fabro-sh/fabro.git; token={secret}; header={basic}"
        );

        let redacted = redact_git_output(&message, &[secret.to_string(), basic.clone()]);

        assert!(!redacted.contains(secret), "token leaked: {redacted}");
        assert!(
            !redacted.contains(&basic),
            "basic header leaked: {redacted}"
        );
        let encoded_secret = BASE64_STANDARD.encode(format!("x-access-token:{secret}"));
        assert!(
            !redacted.contains(&encoded_secret),
            "encoded credential leaked: {redacted}"
        );
        assert!(
            redacted.contains("REDACTED"),
            "expected redaction marker: {redacted}"
        );
    }

    #[test]
    fn credential_config_env_keeps_clone_url_uncredentialed() {
        let repo = repository_slug("fabro-sh/fabro");
        let clone_url = github_clone_url(&repo);
        let auth = GitAuthConfig::from_parts("x-access-token", "ghu_secret");
        let plan = build_bare_clone_plan(&clone_url, Path::new("/tmp/fabro-checkout"), Some(&auth));

        assert!(
            plan.args
                .iter()
                .any(|arg| arg == "https://github.com/fabro-sh/fabro.git")
        );
        assert!(plan.args.iter().all(|arg| !arg.contains("ghu_secret")));
        assert_eq!(plan.env_value("GIT_CONFIG_COUNT"), Some("1"));
        assert_eq!(
            plan.env_value("GIT_CONFIG_KEY_0"),
            Some("http.https://github.com/fabro-sh/fabro.git.extraheader")
        );
        assert!(
            plan.env_value("GIT_CONFIG_VALUE_0")
                .is_some_and(|value| value.starts_with("AUTHORIZATION: basic "))
        );
    }

    fn seed_upstream(upstream: &Path) -> String {
        std::process::Command::new("git")
            .args([
                "init",
                "--bare",
                "--initial-branch=main",
                upstream.to_str().unwrap(),
            ])
            .status()
            .expect("git init --bare");
        let work = upstream.parent().unwrap().join("seed");
        fs::create_dir_all(&work).unwrap();
        std::process::Command::new("git")
            .args(["init", "--initial-branch=main", work.to_str().unwrap()])
            .status()
            .expect("git init seed");
        let configure = |key: &str, value: &str| {
            std::process::Command::new("git")
                .args(["-C", work.to_str().unwrap(), "config", key, value])
                .status()
                .expect("git config seed");
        };
        configure("user.email", "test@fabro.sh");
        configure("user.name", "Fabro Test");
        configure("commit.gpgsign", "false");
        fs::write(work.join("README.md"), "seed\n").unwrap();
        std::process::Command::new("git")
            .args(["-C", work.to_str().unwrap(), "add", "."])
            .status()
            .expect("git add seed");
        std::process::Command::new("git")
            .args(["-C", work.to_str().unwrap(), "commit", "-m", "seed"])
            .status()
            .expect("git commit seed");
        std::process::Command::new("git")
            .args(["-C", work.to_str().unwrap(), "tag", "-a", "v1", "-m", "v1"])
            .status()
            .expect("git tag seed");
        std::process::Command::new("git")
            .args([
                "-C",
                work.to_str().unwrap(),
                "push",
                "--follow-tags",
                upstream.to_str().unwrap(),
                "main",
            ])
            .status()
            .expect("git push seed");
        let output = std::process::Command::new("git")
            .args(["-C", work.to_str().unwrap(), "rev-parse", "HEAD"])
            .output()
            .expect("git rev-parse seed");
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    fn objects_signature(dir: &Path) -> Vec<(String, u64)> {
        let mut files = Vec::new();
        let mut stack = vec![dir.join("objects")];
        while let Some(path) = stack.pop() {
            let Ok(iter) = fs::read_dir(&path) else {
                continue;
            };
            for entry in iter.flatten() {
                let entry_path = entry.path();
                let Ok(meta) = entry.metadata() else { continue };
                if meta.is_dir() {
                    stack.push(entry_path);
                } else if meta.is_file() {
                    let rel = entry_path
                        .strip_prefix(dir.join("objects"))
                        .unwrap()
                        .to_string_lossy()
                        .into_owned();
                    files.push((rel, meta.len()));
                }
            }
        }
        files.sort();
        files
    }

    #[tokio::test]
    async fn bare_clone_reused_across_calls() {
        let temp = TempDir::new().unwrap();
        let upstream = temp.path().join("upstream.git");
        let expected_sha = seed_upstream(&upstream);
        let cache = GitRepoCache::new(temp.path().join("cache"));
        let repo = repository_slug("fabro-sh/fabro");
        let upstream_url = upstream.to_str().unwrap().to_string();
        let target = git_target("main", None, None);

        let worktree_a = temp.path().join("wt-a");
        let sha_a = cache
            .prepare_worktree(
                WorktreePrepareInput {
                    repo:         &repo,
                    selector:     GitCheckoutSelector::from(&target),
                    auth:         None,
                    worktree_dir: &worktree_a,
                    depth:        WorktreeDepth::Shallow,
                },
                &upstream_url,
            )
            .await
            .expect("first prepare_worktree");
        assert_eq!(sha_a, expected_sha);
        let bare_dir = cache.bare_dir(&repo);
        assert!(bare_dir.join("HEAD").exists(), "bare clone should exist");
        let signature_before = objects_signature(&bare_dir);
        assert!(
            !signature_before.is_empty(),
            "expected object files after clone"
        );

        let worktree_b = temp.path().join("wt-b");
        let sha_b = cache
            .prepare_worktree(
                WorktreePrepareInput {
                    repo:         &repo,
                    selector:     GitCheckoutSelector::from(&target),
                    auth:         None,
                    worktree_dir: &worktree_b,
                    depth:        WorktreeDepth::Shallow,
                },
                &upstream_url,
            )
            .await
            .expect("second prepare_worktree");
        assert_eq!(sha_b, expected_sha);
        let signature_after = objects_signature(&bare_dir);
        assert_eq!(
            signature_before, signature_after,
            "second call should reuse the bare clone, not re-clone",
        );
    }

    /// The fabro-df60 race pin (denkhaus/work#2217): a depth-1 fetch on a
    /// complete shared cache must not re-shallow it — the run-create
    /// prepare deepens the cache to `Full`, a later gear fire fetches the
    /// same cache at `Shallow`, and every worktree already delivered from
    /// the cache must keep full history. A shallow cache still gets the
    /// depth-1 cut: the first shallow prepare of a fresh cache leaves the
    /// depth-1 shallow file in place. A `file://` remote keeps `--depth 1`
    /// real (a plain path clone hardlinks complete history).
    #[tokio::test]
    async fn shallow_fetch_keeps_a_complete_cache_complete_and_cuts_a_shallow_one() {
        let temp = TempDir::new().unwrap();
        let upstream = temp.path().join("upstream.git");
        let expected_sha = seed_upstream(&upstream);
        let cache = GitRepoCache::new(temp.path().join("cache"));
        let repo = repository_slug("fabro-sh/fabro");
        let upstream_url = format!("file://{}", upstream.display());
        let target = git_target("main", None, None);

        // The engine's run-create prepare: depth Full deepens the cache.
        let worktree_full = temp.path().join("wt-full");
        let sha_full = cache
            .prepare_worktree(
                WorktreePrepareInput {
                    repo:         &repo,
                    selector:     GitCheckoutSelector::from(&target),
                    auth:         None,
                    worktree_dir: &worktree_full,
                    depth:        WorktreeDepth::Full,
                },
                &upstream_url,
            )
            .await
            .expect("full prepare_worktree");
        assert_eq!(sha_full, expected_sha);
        let bare_dir = cache.bare_dir(&repo);
        assert!(
            !bare_dir.join("shallow").exists(),
            "a Full prepare leaves the cache complete"
        );

        // A concurrent gear fire's depth-1 read: the fetch must stay a
        // delta on the complete cache, not rewrite the shallow file.
        let worktree_shallow = temp.path().join("wt-shallow");
        let sha_shallow = cache
            .prepare_worktree(
                shallow_prepare_input(&repo, &target, &worktree_shallow),
                &upstream_url,
            )
            .await
            .expect("shallow prepare_worktree over a complete cache");
        assert_eq!(sha_shallow, expected_sha);
        assert!(
            !bare_dir.join("shallow").exists(),
            "the depth-1 fetch must not re-shallow the complete cache"
        );

        // A shallow cache still gets the cut: the first shallow prepare
        // of a fresh cache leaves the depth-1 shallow file in place.
        let cache_fresh = GitRepoCache::new(temp.path().join("cache-fresh"));
        let worktree_cut = temp.path().join("wt-cut");
        let sha_cut = cache_fresh
            .prepare_worktree(
                shallow_prepare_input(&repo, &target, &worktree_cut),
                &upstream_url,
            )
            .await
            .expect("shallow prepare_worktree on a fresh cache");
        assert_eq!(sha_cut, expected_sha);
        let bare_dir_fresh = cache_fresh.bare_dir(&repo);
        assert!(
            bare_dir_fresh.join("shallow").exists(),
            "a shallow cache must still get the depth-1 cut"
        );
    }

    #[tokio::test]
    async fn bare_clone_recovers_from_corruption() {
        let temp = TempDir::new().unwrap();
        let upstream = temp.path().join("upstream.git");
        let expected_sha = seed_upstream(&upstream);
        let cache = GitRepoCache::new(temp.path().join("cache"));
        let repo = repository_slug("fabro-sh/fabro");
        let upstream_url = upstream.to_str().unwrap().to_string();
        let target = git_target("main", None, None);

        let worktree_a = temp.path().join("wt-a");
        cache
            .prepare_worktree(
                WorktreePrepareInput {
                    repo:         &repo,
                    selector:     GitCheckoutSelector::from(&target),
                    auth:         None,
                    worktree_dir: &worktree_a,
                    depth:        WorktreeDepth::Shallow,
                },
                &upstream_url,
            )
            .await
            .expect("first prepare_worktree");

        // Simulate corruption by truncating HEAD.
        let bare_dir = cache.bare_dir(&repo);
        fs::write(bare_dir.join("HEAD"), "").unwrap();

        let worktree_b = temp.path().join("wt-b");
        let sha = cache
            .prepare_worktree(
                WorktreePrepareInput {
                    repo:         &repo,
                    selector:     GitCheckoutSelector::from(&target),
                    auth:         None,
                    worktree_dir: &worktree_b,
                    depth:        WorktreeDepth::Shallow,
                },
                &upstream_url,
            )
            .await
            .expect("prepare_worktree should recover from corruption");
        assert_eq!(sha, expected_sha);
        assert!(bare_dir.join("HEAD").exists());
        assert!(
            !fs::read_to_string(bare_dir.join("HEAD"))
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn tag_and_exact_commit_modes_return_the_peeled_sha() {
        let temp = TempDir::new().unwrap();
        let upstream = temp.path().join("upstream.git");
        let expected_sha = seed_upstream(&upstream);
        let cache = GitRepoCache::new(temp.path().join("cache"));
        let repo = repository_slug("fabro-sh/fabro");
        let upstream_url = upstream.to_str().unwrap().to_string();

        for (name, target) in [
            ("tag", git_target("main", Some("v1"), None)),
            (
                "pinned-tag",
                git_target("main", Some("v1"), Some(&expected_sha)),
            ),
            ("commit", git_target("main", None, Some(&expected_sha))),
        ] {
            let sha = cache
                .prepare_worktree(
                    WorktreePrepareInput {
                        repo:         &repo,
                        selector:     GitCheckoutSelector::from(&target),
                        auth:         None,
                        worktree_dir: &temp.path().join(name),
                        depth:        WorktreeDepth::Shallow,
                    },
                    &upstream_url,
                )
                .await
                .expect("target should materialize");
            assert_eq!(sha, expected_sha, "{name}");
        }
    }

    #[tokio::test]
    async fn missing_tag_and_unavailable_commit_are_distinct_errors() {
        let temp = TempDir::new().unwrap();
        let upstream = temp.path().join("upstream.git");
        seed_upstream(&upstream);
        let cache = GitRepoCache::new(temp.path().join("cache"));
        let repo = repository_slug("fabro-sh/fabro");
        let upstream_url = upstream.to_str().unwrap().to_string();
        let missing_tag = git_target("main", Some("missing"), None);
        let unavailable_sha = "ffffffffffffffffffffffffffffffffffffffff";
        let unavailable_commit = git_target("main", None, Some(unavailable_sha));

        let tag_error = cache
            .prepare_worktree(
                WorktreePrepareInput {
                    repo:         &repo,
                    selector:     GitCheckoutSelector::from(&missing_tag),
                    auth:         None,
                    worktree_dir: &temp.path().join("missing-tag"),
                    depth:        WorktreeDepth::Shallow,
                },
                &upstream_url,
            )
            .await
            .expect_err("missing tag should fail");
        assert!(matches!(
            tag_error,
            GitCheckoutError::FetchTag { tag, .. } if tag == "missing"
        ));

        let commit_error = cache
            .prepare_worktree(
                WorktreePrepareInput {
                    repo:         &repo,
                    selector:     GitCheckoutSelector::from(&unavailable_commit),
                    auth:         None,
                    worktree_dir: &temp.path().join("missing-commit"),
                    depth:        WorktreeDepth::Shallow,
                },
                &upstream_url,
            )
            .await
            .expect_err("unavailable commit should fail");
        assert!(matches!(
            commit_error,
            GitCheckoutError::FetchCommit { sha, .. } if sha == unavailable_sha
        ));
    }

    fn shallow_prepare_input<'a>(
        repo: &'a GitHubRepositorySlug,
        target: &'a GitRunTarget,
        worktree_dir: &'a Path,
    ) -> WorktreePrepareInput<'a> {
        WorktreePrepareInput {
            repo,
            selector: GitCheckoutSelector::from(target),
            auth: None,
            worktree_dir,
            depth: WorktreeDepth::Shallow,
        }
    }

    /// A `shallow.lock` left by an interrupted fetch must not block the next
    /// prepare: the cache owns the per-repository lock, so nothing holds that
    /// file, and the next prepare removes it instead of failing on git's
    /// `Unable to create ... shallow.lock` (denkhaus/work#1829).
    #[tokio::test]
    async fn stale_lock_from_an_interrupted_fetch_is_removed_by_the_next_prepare() {
        let temp = TempDir::new().unwrap();
        let upstream = temp.path().join("upstream.git");
        let expected_sha = seed_upstream(&upstream);
        let cache = GitRepoCache::new(temp.path().join("cache"));
        let repo = repository_slug("fabro-sh/fabro");
        let upstream_url = upstream.to_str().unwrap().to_string();
        let target = git_target("main", None, None);
        cache
            .prepare_worktree(
                shallow_prepare_input(&repo, &target, &temp.path().join("wt-a")),
                &upstream_url,
            )
            .await
            .expect("first prepare_worktree");
        let bare_dir = cache.bare_dir(&repo);

        fs::write(bare_dir.join("shallow.lock"), []).unwrap();

        let sha = cache
            .prepare_worktree(
                shallow_prepare_input(&repo, &target, &temp.path().join("wt-b")),
                &upstream_url,
            )
            .await
            .expect("the next prepare must recover from the stale lock");
        assert_eq!(sha, expected_sha);
        assert!(
            !bare_dir.join("shallow.lock").exists(),
            "the stale lock must be gone"
        );
    }

    /// A lock that cannot be removed is a named refusal: it names the file
    /// and the remedy instead of surfacing git's raw fatal.
    #[cfg(unix)]
    #[tokio::test]
    async fn unremovable_stale_lock_names_the_file_and_the_remedy() {
        // Root ignores directory write permissions (DAC override), so the
        // read-only bare directory below cannot make the lock unremovable
        // and the refusal is unobservable. `id` is probed instead of a libc
        // call to avoid a new dependency; a missing `id` runs the test.
        if std::process::Command::new("id")
            .arg("-u")
            .output()
            .is_ok_and(|output| {
                output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == "0"
            })
        {
            // Skipped: an unremovable lock is not expressible as root.
            return;
        }
        let temp = TempDir::new().unwrap();
        let upstream = temp.path().join("upstream.git");
        seed_upstream(&upstream);
        let cache = GitRepoCache::new(temp.path().join("cache"));
        let repo = repository_slug("fabro-sh/fabro");
        let upstream_url = upstream.to_str().unwrap().to_string();
        let target = git_target("main", None, None);
        cache
            .prepare_worktree(
                shallow_prepare_input(&repo, &target, &temp.path().join("wt-a")),
                &upstream_url,
            )
            .await
            .expect("first prepare_worktree");
        let bare_dir = cache.bare_dir(&repo);
        let lock = bare_dir.join("shallow.lock");
        fs::write(&lock, []).unwrap();
        let mode = fs::metadata(&bare_dir).unwrap().permissions().mode();
        fs::set_permissions(&bare_dir, PermissionsExt::from_mode(mode & !0o222)).unwrap();

        let error = cache
            .prepare_worktree(
                shallow_prepare_input(&repo, &target, &temp.path().join("wt-b")),
                &upstream_url,
            )
            .await
            .expect_err("an unremovable lock must refuse");

        fs::set_permissions(&bare_dir, PermissionsExt::from_mode(mode)).unwrap();

        let rendered = fabro_util::error::collect_chain(&error).join(": ");
        assert!(
            rendered.contains(&lock.display().to_string()),
            "names the lock file: {rendered}"
        );
        assert!(
            rendered.contains("remove the file"),
            "names the remedy: {rendered}"
        );
        assert!(
            !rendered.contains("Unable to create"),
            "must not surface git's raw fatal: {rendered}"
        );
    }

    /// A Git step of the bare cache that is interrupted (here: killed at its
    /// deadline, the path a cancelled or timed-out fetch takes) leaves no
    /// lock file behind.
    #[cfg(unix)]
    #[tokio::test]
    async fn interrupted_cache_git_step_leaves_no_lock_file() {
        let temp = TempDir::new().unwrap();
        let upstream = temp.path().join("upstream.git");
        seed_upstream(&upstream);
        let cache = GitRepoCache::new(temp.path().join("cache"));
        let repo = repository_slug("fabro-sh/fabro");
        let bare_dir = cache.bare_dir(&repo);
        fs::create_dir_all(&bare_dir).unwrap();
        let mut plan = shell_plan(
            "touch shallow.lock packed-refs.lock; echo $$ > leader.pid; sleep 60",
            &bare_dir,
        );
        plan.timeout = Duration::from_millis(500);

        let error = run_cache_git_plan(&bare_dir, plan).await.unwrap_err();

        assert!(matches!(error, GitCommandError::Timeout { .. }));
        assert!(
            !bare_dir.join("shallow.lock").exists(),
            "the interrupted step must not leave its shallow lock"
        );
        assert!(
            !bare_dir.join("packed-refs.lock").exists(),
            "the interrupted step must not leave any top-level lock"
        );
    }

    /// A bare cache the materializer's depth-1 prepare left shallow, whose
    /// remote counts its `git upload-pack` runs.
    struct ShallowFixture {
        cache:          GitRepoCache,
        repo:           GitHubRepositorySlug,
        clone_url:      String,
        expected_sha:   String,
        /// Appended once per `git upload-pack` the cache's remote runs.
        uploadpack_log: PathBuf,
    }

    fn full_prepare_input<'a>(
        repo: &'a GitHubRepositorySlug,
        worktree_dir: &'a Path,
    ) -> WorktreePrepareInput<'a> {
        WorktreePrepareInput {
            repo,
            selector: GitCheckoutSelector::Branch("main"),
            auth: None,
            worktree_dir,
            depth: WorktreeDepth::Full,
        }
    }

    /// A `file://` remote keeps `--depth 1` real (a plain path clone
    /// hardlinks complete history), so the materializer's first prepare
    /// leaves a genuinely shallow cache.
    async fn seed_shallow_cache(root: &Path, uploadpack_body: &str) -> ShallowFixture {
        let upstream = root.join("upstream.git");
        let expected_sha = seed_upstream(&upstream);
        let uploadpack_log = root.join("uploadpack.log");
        let script = root.join("uploadpack.sh");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\necho run >> '{}'\n{uploadpack_body}\nexec git upload-pack \"$@\"\n",
                uploadpack_log.display()
            ),
        )
        .unwrap();
        let mut permissions = fs::metadata(&script).unwrap().permissions();
        #[cfg(unix)]
        {
            permissions.set_mode(0o755);
        }
        fs::set_permissions(&script, permissions).unwrap();

        let cache = GitRepoCache::new(root.join("cache"));
        let repo = repository_slug("fabro-sh/fabro");
        let clone_url = format!("file://{}", upstream.display());
        cache
            .prepare_worktree(
                shallow_prepare_input(
                    &repo,
                    &git_target("main", None, None),
                    &root.join("wt-seed"),
                ),
                &clone_url,
            )
            .await
            .expect("the materializer's shallow prepare");
        let bare_dir = cache.bare_dir(&repo);
        assert!(
            bare_dir.join("shallow").exists(),
            "the seeded cache must be shallow"
        );
        git_in(&bare_dir, &[
            "config",
            "remote.origin.uploadpack",
            script.to_str().unwrap(),
        ]);
        ShallowFixture {
            cache,
            repo,
            clone_url,
            expected_sha,
            uploadpack_log,
        }
    }

    fn uploadpack_runs(fixture: &ShallowFixture) -> usize {
        fs::read_to_string(&fixture.uploadpack_log)
            .map(|log| log.lines().filter(|line| *line == "run").count())
            .unwrap_or_default()
    }

    /// A full-depth prepare dropped mid-deepening — the handler future a
    /// client timeout cancels — must not throw the deepening away: the next
    /// prepare finds the cache complete instead of starting the unshallow
    /// over (denkhaus/work#259).
    #[tokio::test]
    async fn a_dropped_deepening_is_finished_for_the_next_prepare() {
        let temp = TempDir::new().unwrap();
        let fixture = seed_shallow_cache(temp.path(), "sleep 2").await;

        let dropped = time::timeout(
            Duration::from_millis(500),
            fixture.cache.prepare_worktree(
                full_prepare_input(&fixture.repo, &temp.path().join("wt-dropped")),
                &fixture.clone_url,
            ),
        )
        .await;
        assert!(
            dropped.is_err(),
            "the first prepare must still be deepening"
        );

        let sha = fixture
            .cache
            .prepare_worktree(
                full_prepare_input(&fixture.repo, &temp.path().join("wt-next")),
                &fixture.clone_url,
            )
            .await
            .expect("the next prepare must succeed");

        assert_eq!(sha, fixture.expected_sha);
        assert!(
            !fixture
                .cache
                .bare_dir(&fixture.repo)
                .join("shallow")
                .exists(),
            "the cache must be complete"
        );
        assert_eq!(
            uploadpack_runs(&fixture),
            2,
            "one deepening and one selector fetch: a dropped deepening is never restarted"
        );
    }

    /// A failed deepening names the step it was and carries git's own error
    /// as the source: no placeholder branch, no swallowed stderr
    /// (denkhaus/work#259).
    #[tokio::test]
    async fn failed_deepening_names_the_step_and_keeps_the_git_error() {
        let temp = TempDir::new().unwrap();
        let fixture = seed_shallow_cache(
            temp.path(),
            "echo 'fixture: the remote refused' >&2; exit 3",
        )
        .await;

        let error = fixture
            .cache
            .prepare_worktree(
                full_prepare_input(&fixture.repo, &temp.path().join("wt")),
                &fixture.clone_url,
            )
            .await
            .expect_err("a refused deepening must fail");

        let GitCheckoutError::Unshallow { .. } = &error else {
            panic!("the failure must name the deepening: {error:?}");
        };
        let named = error.to_string();
        assert!(!named.contains("<unshallow>"), "no placeholder: {named}");
        let rendered = fabro_util::error::collect_chain(&error).join(": ");
        assert!(
            rendered.contains("fixture: the remote refused"),
            "git's error must be the source: {rendered}"
        );
        assert!(
            !fixture
                .cache
                .bare_dir(&fixture.repo)
                .join("shallow.lock")
                .exists(),
            "a failed deepening leaves no lock"
        );
    }

    const DEMO_WORKFLOW_DEFINITION: &str = "_version = 1\n[workflow]\ngraph = \"workflow.fabro\"\n";

    /// A working repository holding the files the definition read exercises,
    /// and a bare clone of it on disk that serves as the file-path remote.
    struct DefinitionFixture {
        work: PathBuf,
        bare: PathBuf,
        sha:  String,
    }

    fn git_in(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git command should start");
        assert!(status.success(), "git command failed: {args:?}");
    }

    fn git_output_in(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("git command should start");
        assert!(output.status.success(), "git command failed: {args:?}");
        String::from_utf8(output.stdout)
            .expect("git output should be UTF-8")
            .trim()
            .to_string()
    }

    fn seed_definition_repository(root: &Path) -> DefinitionFixture {
        let workdir = root.join("origin-work");
        let bare = root.join("origin.git");
        git_in(root, &[
            "init",
            "--initial-branch=main",
            workdir.to_str().unwrap(),
        ]);
        for (key, value) in [
            ("user.email", "test@fabro.sh"),
            ("user.name", "Fabro Test"),
            ("commit.gpgsign", "false"),
        ] {
            git_in(&workdir, &["config", key, value]);
        }
        fs::create_dir_all(workdir.join(".fabro/workflows/demo")).unwrap();
        fs::write(
            workdir.join(".fabro/workflows/demo/workflow.toml"),
            DEMO_WORKFLOW_DEFINITION,
        )
        .unwrap();
        fs::create_dir_all(workdir.join(".fabro/workflows/graph")).unwrap();
        fs::write(
            workdir.join(".fabro/workflows/graph/workflow.fabro"),
            "digraph Graph { start -> exit }\n",
        )
        .unwrap();
        fs::write(
            workdir.join(".fabro/workflows/graph/workflow.toml"),
            "graph\n",
        )
        .unwrap();
        fs::write(workdir.join("empty.toml"), "").unwrap();
        fs::write(workdir.join("utf8.toml"), "Grüße — 🎉\n").unwrap();
        fs::write(workdir.join("literal.toml"), "a\0b\r\nc").unwrap();
        git_in(&workdir, &["add", "."]);
        git_in(&workdir, &["commit", "-m", "definition files"]);
        // `--bare` clones carry no worktrees; this is the file-path remote.
        git_in(root, &[
            "clone",
            "--bare",
            workdir.to_str().unwrap(),
            bare.to_str().unwrap(),
        ]);
        let sha = git_output_in(&workdir, &["rev-parse", "HEAD"]);
        DefinitionFixture {
            work: workdir,
            bare,
            sha,
        }
    }

    fn advance_definition_repository(fixture: &DefinitionFixture, marker: &str) -> String {
        fs::write(
            fixture.work.join(".fabro/workflows/demo/workflow.toml"),
            format!("{DEMO_WORKFLOW_DEFINITION}# {marker}\n"),
        )
        .unwrap();
        git_in(&fixture.work, &["add", "."]);
        git_in(&fixture.work, &["commit", "-m", "advance definition"]);
        git_in(&fixture.work, &[
            "push",
            fixture.bare.to_str().unwrap(),
            "main",
        ]);
        git_output_in(&fixture.work, &["rev-parse", "HEAD"])
    }

    fn definition_fixture_input<'a>(
        repo: &'a GitHubRepositorySlug,
        selector: GitCheckoutSelector<'a>,
        path: &'a str,
    ) -> FileAtRefInput<'a> {
        FileAtRefInput {
            repo,
            selector,
            path,
            auth: None,
        }
    }

    fn worktree_entries(bare: &Path) -> Vec<String> {
        let listing = git_output_in(bare, &["worktree", "list", "--porcelain"]);
        listing
            .lines()
            .filter(|line| line.starts_with("worktree "))
            .map(|line| line.trim_start_matches("worktree ").to_string())
            .collect()
    }

    #[tokio::test]
    async fn read_file_at_selector_returns_committed_bytes_without_a_worktree() {
        let temp = TempDir::new().unwrap();
        let fixture = seed_definition_repository(temp.path());
        let cache = GitRepoCache::new(temp.path().join("cache"));
        let repo = repository_slug("fabro-sh/fabro");
        let clone_url = fixture.bare.to_str().unwrap().to_string();

        let file = cache
            .read_file_at_selector(
                definition_fixture_input(
                    &repo,
                    GitCheckoutSelector::Branch("main"),
                    ".fabro/workflows/demo/workflow.toml",
                ),
                &clone_url,
            )
            .await
            .expect("definition should read");

        assert_eq!(file.sha, fixture.sha);
        assert_eq!(file.bytes, DEMO_WORKFLOW_DEFINITION.as_bytes());
        let bare_dir = cache.bare_dir(&repo);
        assert_eq!(
            worktree_entries(&bare_dir),
            vec![bare_dir.display().to_string()],
            "a definition read must not create a worktree"
        );
        assert_eq!(
            fs::read_dir(temp.path().join("cache")).unwrap().count(),
            1,
            "the cache holds the owner directory and nothing else"
        );
    }

    #[tokio::test]
    async fn read_file_at_selector_missing_path_names_path_and_sha() {
        let temp = TempDir::new().unwrap();
        let fixture = seed_definition_repository(temp.path());
        let cache = GitRepoCache::new(temp.path().join("cache"));
        let repo = repository_slug("fabro-sh/fabro");

        let error = cache
            .read_file_at_selector(
                definition_fixture_input(
                    &repo,
                    GitCheckoutSelector::Branch("main"),
                    ".fabro/workflows/absent/workflow.toml",
                ),
                fixture.bare.to_str().unwrap(),
            )
            .await
            .expect_err("a missing path should fail");

        assert!(
            matches!(
                &error,
                GitCheckoutError::PathNotFound { path, sha, .. }
                    if path == ".fabro/workflows/absent/workflow.toml" && sha == &fixture.sha
            ),
            "unexpected error: {error:?}"
        );
        assert!(error.to_string().contains("absent/workflow.toml"));
        assert!(error.to_string().contains(&fixture.sha));
    }

    #[tokio::test]
    async fn read_file_at_selector_directory_is_not_a_file() {
        let temp = TempDir::new().unwrap();
        let fixture = seed_definition_repository(temp.path());
        let cache = GitRepoCache::new(temp.path().join("cache"));
        let repo = repository_slug("fabro-sh/fabro");

        let error = cache
            .read_file_at_selector(
                definition_fixture_input(
                    &repo,
                    GitCheckoutSelector::Branch("main"),
                    ".fabro/workflows/demo",
                ),
                fixture.bare.to_str().unwrap(),
            )
            .await
            .expect_err("a directory should not read as a file");

        assert!(matches!(
            &error,
            GitCheckoutError::NotAFile { path, .. } if path == ".fabro/workflows/demo"
        ));
    }

    #[tokio::test]
    async fn read_file_at_selector_refetches_the_branch_tip() {
        let temp = TempDir::new().unwrap();
        let fixture = seed_definition_repository(temp.path());
        let cache = GitRepoCache::new(temp.path().join("cache"));
        let repo = repository_slug("fabro-sh/fabro");
        let clone_url = fixture.bare.to_str().unwrap().to_string();

        let first = cache
            .read_file_at_selector(
                definition_fixture_input(
                    &repo,
                    GitCheckoutSelector::Branch("main"),
                    ".fabro/workflows/demo/workflow.toml",
                ),
                &clone_url,
            )
            .await
            .expect("first read");
        let advanced_sha = advance_definition_repository(&fixture, "advanced");
        let second = cache
            .read_file_at_selector(
                definition_fixture_input(
                    &repo,
                    GitCheckoutSelector::Branch("main"),
                    ".fabro/workflows/demo/workflow.toml",
                ),
                &clone_url,
            )
            .await
            .expect("second read");

        assert_eq!(first.sha, fixture.sha);
        assert_eq!(second.sha, advanced_sha);
        assert_ne!(second.sha, first.sha, "the second read must fetch");
        assert_eq!(
            String::from_utf8(second.bytes).unwrap(),
            format!("{DEMO_WORKFLOW_DEFINITION}# advanced\n")
        );
        // A pinned commit keeps reading its own bytes after the branch moved.
        let pinned = cache
            .read_file_at_selector(
                definition_fixture_input(
                    &repo,
                    GitCheckoutSelector::Commit(fixture.sha.as_str()),
                    ".fabro/workflows/demo/workflow.toml",
                ),
                &clone_url,
            )
            .await
            .expect("pinned read");
        assert_eq!(pinned.sha, fixture.sha);
        assert_eq!(pinned.bytes, DEMO_WORKFLOW_DEFINITION.as_bytes());
    }

    #[tokio::test]
    async fn read_file_at_selector_round_trips_utf8_empty_and_raw_bytes() {
        let temp = TempDir::new().unwrap();
        let fixture = seed_definition_repository(temp.path());
        let cache = GitRepoCache::new(temp.path().join("cache"));
        let repo = repository_slug("fabro-sh/fabro");
        let clone_url = fixture.bare.to_str().unwrap().to_string();

        for (path, expected) in [
            ("utf8.toml", "Grüße — 🎉\n".as_bytes()),
            ("empty.toml", b"".as_slice()),
            ("literal.toml", b"a\0b\r\nc".as_slice()),
        ] {
            let file = cache
                .read_file_at_selector(
                    definition_fixture_input(&repo, GitCheckoutSelector::Branch("main"), path),
                    &clone_url,
                )
                .await
                .unwrap_or_else(|error| panic!("{path} should read: {error}"));
            assert_eq!(file.bytes, expected, "{path}");
        }
    }

    #[tokio::test]
    async fn read_file_at_selector_follows_a_tag_selector() {
        let temp = TempDir::new().unwrap();
        let fixture = seed_definition_repository(temp.path());
        git_in(&fixture.work, &["tag", "-a", "v9", "-m", "v9"]);
        git_in(&fixture.work, &[
            "push",
            fixture.bare.to_str().unwrap(),
            "v9",
        ]);
        let cache = GitRepoCache::new(temp.path().join("cache"));
        let repo = repository_slug("fabro-sh/fabro");

        let file = cache
            .read_file_at_selector(
                definition_fixture_input(
                    &repo,
                    GitCheckoutSelector::Tag("v9"),
                    ".fabro/workflows/demo/workflow.toml",
                ),
                fixture.bare.to_str().unwrap(),
            )
            .await
            .expect("tagged definition should read");

        assert_eq!(file.sha, fixture.sha);
        assert_eq!(file.bytes, DEMO_WORKFLOW_DEFINITION.as_bytes());
    }

    #[tokio::test]
    async fn read_file_at_selector_recovers_from_a_corrupt_cache() {
        let temp = TempDir::new().unwrap();
        let fixture = seed_definition_repository(temp.path());
        let cache = GitRepoCache::new(temp.path().join("cache"));
        let repo = repository_slug("fabro-sh/fabro");
        let clone_url = fixture.bare.to_str().unwrap().to_string();

        cache
            .read_file_at_selector(
                definition_fixture_input(&repo, GitCheckoutSelector::Branch("main"), "empty.toml"),
                &clone_url,
            )
            .await
            .expect("first read");
        fs::write(cache.bare_dir(&repo).join("HEAD"), "").unwrap();

        let file = cache
            .read_file_at_selector(
                definition_fixture_input(&repo, GitCheckoutSelector::Branch("main"), "empty.toml"),
                &clone_url,
            )
            .await
            .expect("the read should recover from a corrupt cache");

        assert_eq!(file.sha, fixture.sha);
    }

    #[test]
    fn workflow_definition_path_maps_slugs_toml_paths_and_graph_siblings() {
        for (selector, expected) in [
            ("demo", ".fabro/workflows/demo/workflow.toml"),
            ("nested/demo", ".fabro/workflows/nested/demo/workflow.toml"),
            (
                ".fabro/workflows/demo/workflow.toml",
                ".fabro/workflows/demo/workflow.toml",
            ),
            (
                ".fabro/workflows/graph/workflow.fabro",
                ".fabro/workflows/graph/workflow.toml",
            ),
            ("graphs/release.dot", "graphs/workflow.toml"),
        ] {
            assert_eq!(
                workflow_definition_path(selector).expect("selector should map"),
                expected,
                "{selector}"
            );
        }
    }

    #[test]
    fn workflow_definition_path_refuses_traversal_and_non_relative_selectors() {
        for selector in [
            "../x",
            ".fabro/workflows/../x/workflow.toml",
            "demo/../workflow.toml",
            "/etc/passwd",
            ".fabro/workflows/./demo",
            "",
            ".fabro//workflow.toml",
        ] {
            let error = workflow_definition_path(selector).expect_err("selector should be refused");
            assert_eq!(
                error,
                WorkflowDefinitionPathError::OutsideRepository {
                    selector: selector.to_string(),
                },
                "{selector:?}"
            );
        }
    }

    #[test]
    fn show_plan_runs_in_the_bare_cache_with_the_auth_environment() {
        let bare_dir = Path::new("/tmp/fabro-checkout/repo.git");
        let auth = GitAuthConfig::from_parts("x-access-token", "ghu_secret");
        let plan = build_show_plan(
            bare_dir,
            "https://github.com/fabro-sh/fabro.git",
            "0123456789abcdef0123456789abcdef01234567:.fabro/workflows/demo/workflow.toml",
            Some(&auth),
        );

        assert_eq!(plan.args, vec![
            "show",
            "0123456789abcdef0123456789abcdef01234567:.fabro/workflows/demo/workflow.toml",
        ]);
        assert_eq!(plan.current_dir.as_deref(), Some(bare_dir));
        assert_eq!(plan.env_value("GIT_CONFIG_COUNT"), Some("1"));
        assert!(
            plan.env_value("GIT_CONFIG_VALUE_0")
                .is_some_and(|value| value.starts_with("AUTHORIZATION: basic "))
        );
        assert!(
            plan.args.iter().all(|arg| !arg.contains("ghu_secret")),
            "credentials belong in the environment, never in argv"
        );
        assert_eq!(plan.sensitive_values, auth.sensitive_values());
    }
}
