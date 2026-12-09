use std::path::{Path, PathBuf};

use chrono::Local;
use fabro_types::RunId;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Storage {
    root: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeDirectory {
    root: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunScratch {
    root: PathBuf,
}

impl Storage {
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    #[must_use]
    pub fn cache_dir(&self) -> PathBuf {
        self.root.join("cache")
    }

    #[must_use]
    pub fn secrets_path(&self) -> PathBuf {
        self.root
            .join("vaults")
            .join("default")
            .join("secrets.json")
    }

    #[must_use]
    pub fn variables_path(&self) -> PathBuf {
        self.root.join("variables.json")
    }

    #[must_use]
    pub fn sqlite_path(&self) -> PathBuf {
        self.root.join("db").join("fabro.sqlite3")
    }

    #[must_use]
    pub fn runtime_directory(&self) -> RuntimeDirectory {
        RuntimeDirectory::new(self.root.clone())
    }

    #[must_use]
    pub fn run_scratch(&self, run_id: &RunId) -> RunScratch {
        RunScratch::for_run(&self.scratch_dir(), run_id)
    }

    #[must_use]
    pub fn scratch_dir(&self) -> PathBuf {
        self.root.join("scratch")
    }

    /// State home for the automation materializer's per-run staging
    /// directory (work#1659). It sits OUTSIDE `scratch` so the run-scratch
    /// reap never sweeps it: the materializer recreates the dir lazily, and
    /// per-run temp dirs under it are removed by their own `TempDir`
    /// guards, leaving only this empty structural dir.
    #[must_use]
    pub fn automation_state_dir(&self) -> PathBuf {
        self.root.join("automations")
    }

    /// The server-owned git repo context (denkhaus/work#2068): a bare
    /// repository the server initializes at boot and runs its own forge
    /// pushes FROM (`git -C <dir>`), so a forge write never depends on
    /// the server process's working directory — in a container that cwd
    /// is whatever the image starts in (usually `/`, not a repository,
    /// and the delete cascade's git push fails locally before the forge
    /// is ever contacted). Inert: nothing checks out here and no hook of
    /// a real checkout ever runs (the cascade passes
    /// `core.hooksPath=/dev/null` regardless).
    #[must_use]
    pub fn git_work_dir(&self) -> PathBuf {
        self.root.join("git-work")
    }

    #[must_use]
    pub fn objects_dir(&self) -> PathBuf {
        self.root.join("objects")
    }

    #[must_use]
    pub fn artifacts_dir(&self) -> PathBuf {
        self.objects_dir().join("artifacts")
    }
}

impl RuntimeDirectory {
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    #[must_use]
    pub fn logs_dir(&self) -> PathBuf {
        self.root.join("logs")
    }

    #[must_use]
    pub fn record_path(&self) -> PathBuf {
        self.root.join("server.json")
    }

    #[must_use]
    pub fn lock_path(&self) -> PathBuf {
        self.root.join("server.lock")
    }

    #[must_use]
    pub fn log_path(&self) -> PathBuf {
        self.logs_dir().join("server.log")
    }

    #[must_use]
    pub fn env_path(&self) -> PathBuf {
        self.root.join("server.env")
    }

    #[must_use]
    pub fn dev_token_path(&self) -> PathBuf {
        self.root.join("server.dev-token")
    }
}

impl RunScratch {
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Create a `RunScratch` for a given run under a scratch directory.
    #[must_use]
    pub fn for_run(scratch_dir: &Path, run_id: &RunId) -> Self {
        let local_dt = run_id.created_at().with_timezone(&Local);
        Self::new(scratch_dir.join(format!("{}-{run_id}", local_dt.format("%Y%m%d"))))
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    #[must_use]
    pub fn worktree_dir(&self) -> PathBuf {
        self.root.join("worktree")
    }

    #[must_use]
    pub fn runtime_dir(&self) -> PathBuf {
        self.root.join("runtime")
    }

    pub fn create(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(self.worktree_dir())?;
        std::fs::create_dir_all(self.runtime_dir())?;
        Ok(())
    }

    pub fn remove(&self) -> std::io::Result<()> {
        match std::fs::remove_dir_all(&self.root) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::Local;
    use fabro_types::RunId;

    use super::{RunScratch, RuntimeDirectory, Storage};

    #[test]
    fn storage_accessors_are_relative_to_root() {
        let storage = Storage::new("/tmp/fabro-data");
        let runtime = RuntimeDirectory::new("/tmp/fabro-data");

        assert_eq!(storage.root(), std::path::Path::new("/tmp/fabro-data"));
        assert_eq!(
            storage.cache_dir(),
            std::path::Path::new("/tmp/fabro-data/cache")
        );
        assert_eq!(
            storage.secrets_path(),
            std::path::Path::new("/tmp/fabro-data/vaults/default/secrets.json")
        );
        assert_eq!(
            storage.variables_path(),
            std::path::Path::new("/tmp/fabro-data/variables.json")
        );
        assert_eq!(
            storage.sqlite_path(),
            std::path::Path::new("/tmp/fabro-data/db/fabro.sqlite3")
        );
        assert_eq!(
            storage.objects_dir(),
            std::path::Path::new("/tmp/fabro-data/objects")
        );
        assert_eq!(
            storage.artifacts_dir(),
            std::path::Path::new("/tmp/fabro-data/objects/artifacts")
        );
        assert_eq!(
            runtime.logs_dir(),
            std::path::Path::new("/tmp/fabro-data/logs")
        );
        assert_eq!(
            runtime.record_path(),
            std::path::Path::new("/tmp/fabro-data/server.json")
        );
        assert_eq!(
            runtime.lock_path(),
            std::path::Path::new("/tmp/fabro-data/server.lock")
        );
        assert_eq!(
            runtime.log_path(),
            std::path::Path::new("/tmp/fabro-data/logs/server.log")
        );
        assert_eq!(
            runtime.env_path(),
            std::path::Path::new("/tmp/fabro-data/server.env")
        );
    }

    #[test]
    fn automation_state_dir_lives_outside_the_run_scratch_root() {
        let storage = Storage::new("/tmp/fabro-data");

        let automation_state_dir = storage.automation_state_dir();

        assert_eq!(
            automation_state_dir,
            std::path::Path::new("/tmp/fabro-data/automations")
        );
        assert!(
            !automation_state_dir.starts_with(storage.scratch_dir()),
            "the automation state home must never sit under the run scratch root"
        );
    }

    #[test]
    fn git_work_dir_lives_under_the_storage_root_outside_the_run_scratch() {
        let storage = Storage::new("/tmp/fabro-data");

        let git_work_dir = storage.git_work_dir();

        assert_eq!(
            git_work_dir,
            std::path::Path::new("/tmp/fabro-data/git-work")
        );
        assert!(
            !git_work_dir.starts_with(storage.scratch_dir()),
            "the server-owned git repo context must never sit under the run scratch root"
        );
    }

    #[test]
    fn run_scratch_uses_run_id_local_date() {
        let storage = Storage::new("/tmp/fabro-data");
        let run_id: RunId = "01JT56VE4Z5NZ814GZN2JZD65A".parse().unwrap();

        let expected_date = run_id
            .created_at()
            .with_timezone(&Local)
            .format("%Y%m%d")
            .to_string();

        assert_eq!(
            storage.run_scratch(&run_id).root(),
            std::path::Path::new("/tmp/fabro-data/scratch")
                .join(format!("{expected_date}-{run_id}"))
        );
    }

    #[test]
    fn run_scratch_accessors_and_lifecycle_are_relative_to_root() {
        let dir = tempfile::tempdir().unwrap();
        let scratch = RunScratch::new(dir.path().join("20260327-01TEST"));

        assert_eq!(scratch.worktree_dir(), scratch.root().join("worktree"));
        assert_eq!(scratch.runtime_dir(), scratch.root().join("runtime"));

        scratch.create().unwrap();
        assert!(scratch.root().exists());
        assert!(scratch.worktree_dir().exists());
        assert!(scratch.runtime_dir().exists());
        assert!(!scratch.root().join("cache").join("artifacts").exists());
        scratch.remove().unwrap();
        assert!(!scratch.root().exists());
    }
}
