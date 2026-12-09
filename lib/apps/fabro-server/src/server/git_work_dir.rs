//! The server-owned git repo context (denkhaus/work#2068): a bare
//! repository under the storage root that the server's own forge writes
//! run FROM. A `git push` needs A working directory, but never THE
//! server process's: in a container that cwd is whatever the image
//! starts in (usually `/`), and git fails locally — "not a git
//! repository", or a dubious-ownership refusal on whatever repo the
//! image happens to carry — before the forge is ever contacted, which
//! fail-safes every run deletion whose origin is non-GitHub. The
//! deletion cascade roots its git calls at this directory instead, and
//! boot initializes it so the first delete needs no setup.

use std::path::{Path, PathBuf};

use anyhow::Context;
use tokio::fs;
use tokio::process::Command;

/// The storage-root location of the server-owned bare repository
/// (the location convention lives with its sibling accessors in
/// [`fabro_config::Storage`]).
#[must_use]
pub(crate) fn git_work_dir(storage_dir: &Path) -> PathBuf {
    fabro_config::Storage::new(storage_dir).git_work_dir()
}

/// Idempotently ensure the server-owned bare repository exists under
/// `storage_dir` and return its path. Boot calls this best-effort (a
/// failed init warns and does not stop the serve); the delete cascade
/// re-ensures per use, so an operator who removed the directory while
/// the server runs cannot strand the deletion on a missing repo.
pub(crate) async fn ensure_git_work_dir(storage_dir: &Path) -> anyhow::Result<PathBuf> {
    let dir = git_work_dir(storage_dir);
    fs::create_dir_all(&dir)
        .await
        .with_context(|| format!("creating the server git work directory {}", dir.display()))?;
    // The marker every `git init` lays down, bare or not; an existing
    // repository is left exactly as it is.
    let initialized = fs::try_exists(dir.join("HEAD")).await.unwrap_or(false);
    if !initialized {
        let output = Command::new("git")
            .args(["init", "--bare"])
            .arg(&dir)
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .output()
            .await
            .context("spawning git init for the server git work directory failed")?;
        if !output.status.success() {
            anyhow::bail!(
                "git init failed for the server git work directory: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
    }
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn ensure_creates_and_initializes_the_repo_under_the_storage_root() {
        let storage_dir = tempfile::tempdir().expect("temp storage dir");

        let dir = ensure_git_work_dir(storage_dir.path())
            .await
            .expect("the ensure initializes the repo");

        assert_eq!(dir, git_work_dir(storage_dir.path()));
        assert_eq!(
            dir,
            storage_dir.path().join("git-work"),
            "the repo lives at the Storage convention's location"
        );
        assert!(dir.join("HEAD").exists(), "a git repo carries a HEAD");
    }

    #[tokio::test]
    async fn ensure_is_idempotent_over_an_existing_repo() {
        let storage_dir = tempfile::tempdir().expect("temp storage dir");
        let first = ensure_git_work_dir(storage_dir.path())
            .await
            .expect("the first ensure initializes the repo");

        let second = ensure_git_work_dir(storage_dir.path())
            .await
            .expect("the second ensure reuses the repo");

        assert_eq!(first, second);
        assert!(second.join("HEAD").exists());
    }

    /// The bare shape is the point: nothing ever checks out here, so a
    /// work tree the cascade could accidentally read or write cannot
    /// exist.
    #[tokio::test]
    async fn the_initialized_repo_is_bare() {
        let storage_dir = tempfile::tempdir().expect("temp storage dir");

        let dir = ensure_git_work_dir(storage_dir.path())
            .await
            .expect("the ensure initializes the repo");

        let output = Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(["rev-parse", "--is-bare-repository"])
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .await
            .expect("git rev-parse runs");
        assert!(output.status.success(), "git rev-parse answers");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            "true",
            "the server-owned repo context is bare"
        );
    }

    #[tokio::test]
    async fn the_git_work_dir_never_sits_under_the_scratch_root() {
        let storage_dir = tempfile::tempdir().expect("temp storage dir");

        let dir = ensure_git_work_dir(storage_dir.path())
            .await
            .expect("the ensure initializes the repo");

        assert!(
            !dir.starts_with(fabro_config::Storage::new(storage_dir.path()).scratch_dir()),
            "the run-scratch reap must never sweep the server-owned repo context"
        );
    }
}
