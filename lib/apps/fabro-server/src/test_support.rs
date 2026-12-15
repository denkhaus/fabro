use std::collections::HashMap;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::Mutex;
use std::sync::{Arc, OnceLock};

use anyhow::Context as _;
use axum::body::{self, Body};
use axum::extract::Request;
#[cfg(test)]
use axum::extract::State as AxumState;
use axum::http::{HeaderMap, HeaderValue, Request as HttpRequest, StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;
use axum::{Router, middleware};
use chrono::Duration as ChronoDuration;
use fabro_api::types::{RunIntent, RunIntentArgs};
use fabro_config::user::default_storage_dir;
use fabro_config::{LlmLayer, RunLayer, ServerSettingsBuilder, Storage, WorkLayer, envfile};
use fabro_db::DbPool;
use fabro_llm::lithos_catalog::Catalog;
use fabro_static::EnvVars;
use fabro_store::{ArtifactStore, Database, test_support as store_test_support};
use fabro_types::settings::ServerAuthMethod;
use fabro_types::settings::run::RunGrantsSettings;
use fabro_types::{
    AuthMethod, IdpIdentity, SandboxProviderKind, ServerSettings, WorkflowVersion,
    WorkflowVersionId,
};
use fabro_vault::{SecretType, Vault};
use lithos_llm::catalog::ProviderId;
use object_store::memory::InMemory as MemoryObjectStore;
use tokio::runtime::Builder as TokioRuntimeBuilder;
use tokio_util::sync::CancellationToken;
use ulid::Ulid;

use crate::auth;
pub use crate::automation_materializer::{
    TestAutomationRunMaterializer, TestAutomationWorkflowDefinitionReader,
};
use crate::interp::process_env_var;
use crate::jwt_auth::{AuthMode, ConfiguredAuth};
#[cfg(test)]
use crate::principal_middleware::{AuthContextSlot, RequestAuthContext};
use crate::sandbox_access::SandboxInventory;
use crate::server::automation_breaker::AutomationBreakerNotifier;
use crate::server::automation_health::AutomationHealthNotifier;
use crate::server::handler::runs;
use crate::server::handler::runs::CreateRunFromIntentRequest;
use crate::server::{
    self, AppState, AppStateConfig, EnvLookup, ResolvedAppStateSettings, RouterOptions,
    build_app_state,
};
use crate::server_secrets::ServerSecrets;
#[cfg(test)]
use crate::worker_runtime::WorkerRuntime;

pub const TEST_DEV_TOKEN: &str =
    "fabro_dev_abababababababababababababababababababababababababababababababab";
pub const TEST_SESSION_SECRET: &str =
    "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const TEST_OPENAI_API_KEY: &str = "test-openai-api-key";
const FABRO_TEST_ASSUME_LLM_READY: &str = "FABRO_TEST_ASSUME_LLM_READY";

/// Supply enabled catalog providers to CLI fixture run materialization.
///
/// This is scoped to the `test-support` feature and an explicit child-process
/// flag. The CLI suite shares a server whose credential state can change
/// between tests, so the flag deliberately ignores that mutable state. It does
/// not register adapters or make model execution available.
pub(crate) fn test_run_materialization_provider_ids(
    catalog: &Catalog,
    ready_provider_ids: &[ProviderId],
) -> Vec<ProviderId> {
    let assume_ready = process_env_var(FABRO_TEST_ASSUME_LLM_READY)
        .is_some_and(|value| !matches!(value.as_str(), "" | "0" | "false" | "no"));
    if assume_ready {
        catalog.enabled_provider_ids().into_iter().collect()
    } else {
        ready_provider_ids.to_vec()
    }
}

pub fn default_test_server_settings() -> ServerSettings {
    ServerSettingsBuilder::from_toml(
        r#"
_version = 1

[server.auth]
methods = ["dev-token"]
"#,
    )
    .expect("default test server settings should resolve")
}

#[must_use]
pub struct TestAppStateBuilder {
    server_settings:              ServerSettings,
    manifest_run_defaults:        RunLayer,
    max_concurrent_runs:          usize,
    execute_in_process:           bool,
    sandbox_inventory:            Option<SandboxInventory>,
    store_bundle:                 Option<(Arc<Database>, ArtifactStore)>,
    vault_path:                   Option<PathBuf>,
    vault_entries:                Vec<(String, String)>,
    server_env_path:              Option<PathBuf>,
    active_config_path:           Option<PathBuf>,
    server_secret_env:            HashMap<String, String>,
    default_environment_provider: Option<SandboxProviderKind>,
    env_lookup:                   EnvLookup,
    llm_overlay:                  LlmLayer,
    work_overlay:                 WorkLayer,
    work_projects:                Vec<fabro_work::WorkProject>,
    automation_materializer:      Option<TestAutomationRunMaterializer>,
    automation_definition_reader: Option<TestAutomationWorkflowDefinitionReader>,
    automation_breaker_notifier:  Option<Arc<dyn AutomationBreakerNotifier>>,
    automation_health_notifier:   Option<Arc<dyn AutomationHealthNotifier>>,
    work_tracker:                 Option<Arc<dyn fabro_work::TrackerProvider>>,
    /// Whether the scripted tracker sits UNDER the materializing adapter
    /// (ADR-0050) instead of replacing it — the IT seam for read-view
    /// behavior.
    work_tracker_materialized:    bool,
    github_api_base_url:          Option<String>,
    /// The publish lane's scan interval a test shortens
    /// (denkhaus/work#2313 loop test); `None` takes the production
    /// constant.
    #[cfg(any(test, feature = "test-support"))]
    run_publish_scan_interval:    Option<std::time::Duration>,
    #[cfg(test)]
    worker_runtime:               Option<Arc<dyn WorkerRuntime>>,
}

impl Default for TestAppStateBuilder {
    fn default() -> Self {
        Self {
            server_settings: default_test_server_settings(),
            manifest_run_defaults: RunLayer::default(),
            max_concurrent_runs: 5,
            execute_in_process: false,
            sandbox_inventory: None,
            store_bundle: None,
            vault_path: None,
            vault_entries: Vec::new(),
            server_env_path: None,
            active_config_path: None,
            server_secret_env: HashMap::new(),
            default_environment_provider: Some(SandboxProviderKind::DOCKER),
            env_lookup: default_env_lookup(),
            llm_overlay: LlmLayer::default(),
            work_overlay: WorkLayer::default(),
            work_projects: Vec::new(),
            automation_materializer: None,
            automation_definition_reader: None,
            automation_breaker_notifier: None,
            automation_health_notifier: None,
            work_tracker: None,
            work_tracker_materialized: false,
            github_api_base_url: None,
            #[cfg(any(test, feature = "test-support"))]
            run_publish_scan_interval: None,
            #[cfg(test)]
            worker_runtime: None,
        }
    }
}

impl TestAppStateBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn runtime_settings(
        mut self,
        server_settings: ServerSettings,
        manifest_run_defaults: RunLayer,
    ) -> Self {
        self.server_settings = server_settings;
        self.manifest_run_defaults = manifest_run_defaults;
        self
    }

    /// Seed the work-project registry the way an operator's
    /// `[work.projects.<id>]` section seeds it in production (fabro-f1a9).
    /// An automation created through these apps binds to one of these ids.
    pub fn work_projects<I>(mut self, projects: I) -> Self
    where
        I: IntoIterator<Item = fabro_work::WorkProject>,
    {
        self.work_projects.extend(projects);
        self
    }

    pub fn max_concurrent_runs(mut self, max_concurrent_runs: usize) -> Self {
        self.max_concurrent_runs = max_concurrent_runs;
        self
    }

    /// Execute runs in the server process instead of a worker, so a
    /// scenario needs no worker binary.
    pub fn in_process_execution(mut self) -> Self {
        self.execute_in_process = true;
        self
    }

    #[cfg(test)]
    pub(crate) fn sandbox_inventory(mut self, sandbox_inventory: SandboxInventory) -> Self {
        self.sandbox_inventory = Some(sandbox_inventory);
        self
    }

    pub fn env_lookup(
        mut self,
        env_lookup: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        self.env_lookup = Arc::new(env_lookup);
        self
    }

    /// Replaces the operator `[llm]` overlay applied above the built-in and
    /// policy layers.
    pub fn llm_overlay(mut self, overlay: LlmLayer) -> Self {
        self.llm_overlay = overlay;
        self
    }

    /// Parses `toml` as the operator `[llm]` overlay.
    pub fn llm_overlay_toml(self, toml: &str) -> Self {
        self.llm_overlay(llm_overlay_from_toml(toml))
    }

    pub fn automation_materializer(mut self, materializer: TestAutomationRunMaterializer) -> Self {
        self.automation_materializer = Some(materializer);
        self
    }

    /// Shorten the publish lane's scan interval so the loop test
    /// (denkhaus/work#2313) settles a planted run within seconds.
    #[cfg(any(test, feature = "test-support"))]
    pub fn run_publish_scan_interval(mut self, interval: std::time::Duration) -> Self {
        self.run_publish_scan_interval = Some(interval);
        self
    }

    /// Script the scheduler's workflow-definition read (the pre-fire fire
    /// condition, ADR-0052) so scheduler tests never touch git.
    pub fn automation_definition_reader(
        mut self,
        reader: TestAutomationWorkflowDefinitionReader,
    ) -> Self {
        self.automation_definition_reader = Some(reader);
        self
    }

    /// Capture automation breaker pause notifications instead of posting to
    /// Slack (fabro-3d97). Test-only builder: the only callers are cfg(test)
    /// scheduler tests.
    #[cfg(test)]
    pub(crate) fn automation_breaker_notifier(
        mut self,
        notifier: Arc<dyn AutomationBreakerNotifier>,
    ) -> Self {
        self.automation_breaker_notifier = Some(notifier);
        self
    }

    /// Capture automation health alarm notifications instead of posting to
    /// Slack (denkhaus/work#1931). Test-only builder: the only caller is
    /// a cfg(test) scheduler test.
    #[cfg(test)]
    pub(crate) fn automation_health_notifier(
        mut self,
        notifier: Arc<dyn AutomationHealthNotifier>,
    ) -> Self {
        self.automation_health_notifier = Some(notifier);
        self
    }

    #[cfg(test)]
    pub(crate) fn worker_runtime(mut self, worker_runtime: Arc<dyn WorkerRuntime>) -> Self {
        self.worker_runtime = Some(worker_runtime);
        self
    }

    pub fn provider_base_url(
        mut self,
        provider: impl Into<String>,
        base_url: impl Into<String>,
    ) -> Self {
        let overlay = llm_overlay_with_provider_base_url(provider, base_url);
        let mut merged = toml::Value::Table(std::mem::take(&mut self.llm_overlay).0);
        merge_toml(&mut merged, toml::Value::Table(overlay.0));
        let toml::Value::Table(table) = merged else {
            unreachable!("merging two tables yields a table");
        };
        self.llm_overlay = LlmLayer(table);
        self
    }

    pub fn server_secret_env(mut self, server_secret_env: HashMap<String, String>) -> Self {
        self.server_secret_env = server_secret_env;
        self
    }

    pub fn default_environment_provider(mut self, provider: Option<SandboxProviderKind>) -> Self {
        self.default_environment_provider = provider;
        self
    }

    pub fn store_bundle(mut self, store: Arc<Database>, artifact_store: ArtifactStore) -> Self {
        self.store_bundle = Some((store, artifact_store));
        self
    }

    /// Point the server's GitHub API client at a mock server (e.g. an
    /// `httpmock::MockServer` base URL) instead of github.com.
    pub fn github_api_base_url(mut self, github_api_base_url: impl Into<String>) -> Self {
        self.github_api_base_url = Some(github_api_base_url.into());
        self
    }

    /// The work tracker provider for every project (ADR-0032): scripted in
    /// tests; production resolves GitHub credentials per project.
    pub fn work_tracker(mut self, tracker: Arc<dyn fabro_work::TrackerProvider>) -> Self {
        self.work_tracker = Some(tracker);
        self
    }

    /// [`Self::work_tracker`] with the scripted tracker seated UNDER the
    /// materializing adapter (ADR-0050) — the composition production
    /// uses at its tracker seam. Reads resolve through the read view
    /// (cache-first, forge on demand); the scripted tracker plays the
    /// forge.
    pub fn work_tracker_through_view(
        mut self,
        tracker: Arc<dyn fabro_work::TrackerProvider>,
    ) -> Self {
        self.work_tracker = Some(tracker);
        self.work_tracker_materialized = true;
        self
    }

    fn server_env_path(mut self, server_env_path: PathBuf) -> Self {
        self.server_env_path = Some(server_env_path);
        self
    }

    pub fn vault_path(mut self, vault_path: PathBuf) -> Self {
        self.vault_path = Some(vault_path);
        self
    }

    pub fn active_config_path(mut self, active_config_path: PathBuf) -> Self {
        self.active_config_path = Some(active_config_path);
        self
    }

    /// Pre-populate the vault file with optional integration secrets (token
    /// type) before [`build_app_state`] opens it.
    pub fn vault_entries<I, K, V>(mut self, entries: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.vault_entries
            .extend(entries.into_iter().map(|(k, v)| (k.into(), v.into())));
        self
    }

    pub fn build(self) -> Arc<AppState> {
        self.try_build().expect("test app state should build")
    }

    pub fn try_build(mut self) -> anyhow::Result<Arc<AppState>> {
        let (store, artifact_store) = self.store_bundle.unwrap_or_else(test_store_bundle);
        let vault_path = self.vault_path.unwrap_or_else(test_secret_store_path);
        self.server_settings = redirect_default_storage_root(self.server_settings, &vault_path)?;
        if !self.vault_entries.is_empty() {
            let mut vault = Vault::load(vault_path.clone()).expect("test vault should load");
            for (name, value) in &self.vault_entries {
                vault
                    .set(name, value, SecretType::Token, None)
                    .expect("test vault entry should persist");
            }
        }
        let server_env_path = self
            .server_env_path
            .unwrap_or_else(|| vault_path.with_file_name("server.env"));
        let active_config_path = self
            .active_config_path
            .unwrap_or_else(|| vault_path.with_file_name("settings.toml"));
        let db_pool = test_db_pool_for_vault_path_with_default_environment(
            &vault_path,
            self.default_environment_provider,
        )?;
        import_test_legacy_automations(
            db_pool.clone(),
            server::automation_dir_for_active_config(&active_config_path),
        )?;
        let preloaded_vault = test_secret_snapshot(db_pool.clone())?;
        seed_test_work_projects(db_pool.clone(), std::mem::take(&mut self.work_projects))?;
        // A test that scripts no reader gets a definition that declares
        // nothing: no scheduled fire of a test reaches the network.
        let automation_definition_reader_override = Some(
            self.automation_definition_reader
                .unwrap_or_else(|| TestAutomationWorkflowDefinitionReader::succeed(""))
                .into_reader(),
        );
        let automation_materializer_override = self.automation_materializer.map(|materializer| {
            materializer.into_materializer(fabro_workflow_version::WorkflowVersionStore::new(
                store.blobs(),
            ))
        });
        build_app_state(AppStateConfig {
            resolved_settings: ResolvedAppStateSettings {
                server_settings:       self.server_settings,
                manifest_run_defaults: self.manifest_run_defaults,
                llm_overlay:           self.llm_overlay,
                work_overlay:          std::mem::take(&mut self.work_overlay),
            },
            execute_in_process: self.execute_in_process,
            max_concurrent_runs: self.max_concurrent_runs,
            store,
            artifact_store,
            db_pool,
            preloaded_vault,
            server_secrets: load_test_server_secrets(server_env_path, self.server_secret_env),
            env_lookup: self.env_lookup,
            github_api_base_url: self.github_api_base_url,
            active_config_path,
            http_client: Some(
                fabro_http::test_http_client().expect("test HTTP client should build"),
            ),
            sandbox_inventory: self.sandbox_inventory,
            shutdown: CancellationToken::new(),
            auth_mode: test_auth_mode(),
            #[cfg(test)]
            worker_control_bus: None,
            #[cfg(test)]
            worker_runtime: self.worker_runtime,
            automation_materializer_override,
            automation_definition_reader_override,
            work_tracker_override: self.work_tracker,
            work_tracker_override_materialized: self.work_tracker_materialized,
            automation_breaker_notifier_override: self.automation_breaker_notifier,
            automation_health_notifier_override: self.automation_health_notifier,
            #[cfg(any(test, feature = "test-support"))]
            run_publish_scan_interval_override: self.run_publish_scan_interval,
        })
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "sync test builders may run inside Tokio; a dedicated thread avoids a nested runtime"
)]
pub(crate) fn test_secret_snapshot(pool: DbPool) -> anyhow::Result<Vault> {
    std::thread::spawn(move || {
        let runtime = TokioRuntimeBuilder::new_current_thread()
            .enable_all()
            .build()?;
        runtime
            .block_on(fabro_vault::SecretStore::new(pool).snapshot())
            .map(fabro_vault::SecretSnapshot::into_vault)
            .map_err(anyhow::Error::new)
    })
    .join()
    .expect("test secret snapshot thread should not panic")
}

/// The grants of a test run whose workflow writes content verdicts and
/// closes work items (ADR-0052): `merge` and the close door.
pub fn test_grants_verdict_writer() -> RunGrantsSettings {
    RunGrantsSettings {
        verdict_fields:     vec![fabro_types::OrchestrationField::Merge],
        observation_triage: false,
        work_item_close:    true,
        merge:              false,
        resolve_push:       false,
        run_resolve:        false,
        run_content_read:   false,
    }
}

/// The grants of a test run whose workflow integrates: `closable`, the
/// merge door and the resolve push door (ADR-0052).
pub fn test_grants_integrator() -> RunGrantsSettings {
    RunGrantsSettings {
        verdict_fields:     vec![fabro_types::OrchestrationField::Closable],
        observation_triage: false,
        work_item_close:    false,
        merge:              true,
        resolve_push:       true,
        run_resolve:        false,
        run_content_read:   false,
    }
}

/// The grants of a test run whose workflow resolves parked runs through
/// the run-resolve door (denkhaus/work#2081, ADR-0052); no verdict field.
pub fn test_grants_run_resolver() -> RunGrantsSettings {
    RunGrantsSettings {
        run_resolve: true,
        ..RunGrantsSettings::default()
    }
}

/// The grants of a test run whose workflow writes observation triage
/// decisions (ADR-0052); no verdict field.
pub fn test_grants_triage_writer() -> RunGrantsSettings {
    RunGrantsSettings {
        observation_triage: true,
        ..RunGrantsSettings::default()
    }
}

/// A fully wired test project: the shape an automation binds to
/// (tracker provider, repository, and label are what the fire gate checks).
pub fn test_work_project(project_id: &str) -> fabro_work::WorkProject {
    fabro_work::WorkProject {
        project_id:               project_id.to_owned(),
        display_name:             project_id.to_owned(),
        tracker_provider:         "github".to_owned(),
        tracker_repo:             "denkhaus/work".to_owned(),
        target_repo:              None,
        project_label:            format!("project:{project_id}"),
        lane_labels:              std::collections::BTreeMap::new(),
        claim_label_prefix:       fabro_work::DEFAULT_CLAIM_LABEL_PREFIX.to_owned(),
        claim_comment_enabled:    false,
        backpressure_open_pr_cap: 0,
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "sync test builders may run inside Tokio; a dedicated thread avoids a nested runtime"
)]
fn seed_test_work_projects(
    pool: DbPool,
    projects: Vec<fabro_work::WorkProject>,
) -> anyhow::Result<()> {
    if projects.is_empty() {
        return Ok(());
    }
    std::thread::spawn(move || {
        let runtime = TokioRuntimeBuilder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(async move {
            let store = fabro_work::WorkStore::new(pool);
            for project in projects {
                store
                    .upsert_project(&project)
                    .await
                    .map_err(anyhow::Error::new)?;
            }
            anyhow::Ok(())
        })
    })
    .join()
    .expect("work project seed thread should not panic")
}

/// Merges `overlay` into `base` the way lithos layers merge: tables merge
/// key by key and every other value replaces.
fn merge_toml(base: &mut toml::Value, overlay: toml::Value) {
    match (base, overlay) {
        (toml::Value::Table(base), toml::Value::Table(overlay)) => {
            for (key, value) in overlay {
                if let Some(existing) = base.get_mut(&key) {
                    merge_toml(existing, value);
                } else {
                    base.insert(key, value);
                }
            }
        }
        (base, overlay) => *base = overlay,
    }
}

/// Parses `toml` as an operator `[llm]` overlay.
pub fn llm_overlay_from_toml(toml: &str) -> LlmLayer {
    LlmLayer(toml::from_str(toml).expect("test llm overlay should parse"))
}

/// An overlay that points one provider at `base_url`, the way an operator
/// repoints a provider at a proxy or a test double.
pub fn llm_overlay_with_provider_base_url(
    provider: impl Into<String>,
    base_url: impl Into<String>,
) -> LlmLayer {
    let provider = provider.into();
    llm_overlay_from_toml(&format!(
        "[providers.{}]\nbase_url = {}\n",
        toml::Value::String(provider),
        toml::Value::String(base_url.into())
    ))
}

/// The catalog a test app state builds from `overlay`.
pub fn test_catalog_with_overlay(overlay: &LlmLayer) -> Catalog {
    fabro_llm::build_catalog(overlay, &|_| None).expect("test catalog should build")
}

pub fn test_app_state() -> Arc<AppState> {
    ready_test_app_state_builder().build()
}

/// JWT-auth test state whose builtin `openai` provider points at
/// `base_url`. `session_secret` must be the caller's module constant:
/// the server suite's jwt helpers define SERVER_TEST_SESSION_SECRET, a
/// DIFFERENT value from test_support's TEST_SESSION_SECRET, and worker tokens
/// validate against whatever this state loads. Ask-Fabro session tests use this
/// for hermetic LLM round trips.
#[expect(
    clippy::disallowed_methods,
    reason = "test helper writes a fixture server.env with sync std::fs::write"
)]
pub fn jwt_auth_state_with_openai_base_url(base_url: &str, session_secret: &str) -> Arc<AppState> {
    let vault_path = test_secret_store_path();
    let server_env_path = vault_path
        .parent()
        .expect("test secrets path should have parent")
        .join("server.env");
    std::fs::write(
        &server_env_path,
        format!("SESSION_SECRET={session_secret}\n"),
    )
    .expect("test server env should be writable");
    TestAppStateBuilder::new()
        .vault_entries([(EnvVars::OPENAI_API_KEY, TEST_OPENAI_API_KEY)])
        .provider_base_url("openai", base_url)
        .vault_path(vault_path)
        .server_env_path(server_env_path)
        .build()
}
pub fn test_app_state_in_process() -> Arc<AppState> {
    ready_test_app_state_builder()
        .in_process_execution()
        .build()
}

pub fn test_app_state_with_settings_in_process(
    server_settings: ServerSettings,
    manifest_run_defaults: RunLayer,
) -> Arc<AppState> {
    ready_test_app_state_builder()
        .runtime_settings(server_settings, manifest_run_defaults)
        .in_process_execution()
        .build()
}

pub fn test_app_state_with_options_in_process(
    server_settings: ServerSettings,
    manifest_run_defaults: RunLayer,
    max_concurrent_runs: usize,
) -> Arc<AppState> {
    ready_test_app_state_builder()
        .runtime_settings(server_settings, manifest_run_defaults)
        .max_concurrent_runs(max_concurrent_runs)
        .in_process_execution()
        .build()
}

pub fn test_app_state_with_options(
    server_settings: ServerSettings,
    manifest_run_defaults: RunLayer,
    max_concurrent_runs: usize,
) -> Arc<AppState> {
    ready_test_app_state_builder()
        .runtime_settings(server_settings, manifest_run_defaults)
        .max_concurrent_runs(max_concurrent_runs)
        .build()
}

fn ready_test_app_state_builder() -> TestAppStateBuilder {
    TestAppStateBuilder::new().vault_entries([(EnvVars::OPENAI_API_KEY, TEST_OPENAI_API_KEY)])
}

/// Only the in-crate server tests build a resolved settings bundle by hand.
#[cfg(test)]
pub(crate) fn resolved_runtime_settings_for_tests(
    server_settings: ServerSettings,
    manifest_run_defaults: RunLayer,
    llm_overlay: LlmLayer,
) -> ResolvedAppStateSettings {
    ResolvedAppStateSettings {
        server_settings,
        manifest_run_defaults,
        llm_overlay,
        work_overlay: WorkLayer::default(),
    }
}

pub fn test_app_state_with_runtime_settings_in_process(
    server_settings: ServerSettings,
    manifest_run_defaults: RunLayer,
) -> Arc<AppState> {
    ready_test_app_state_builder()
        .runtime_settings(server_settings, manifest_run_defaults)
        .in_process_execution()
        .build()
}

pub fn test_app_state_with_runtime_settings_and_options_in_process(
    server_settings: ServerSettings,
    manifest_run_defaults: RunLayer,
    max_concurrent_runs: usize,
) -> Arc<AppState> {
    ready_test_app_state_builder()
        .runtime_settings(server_settings, manifest_run_defaults)
        .max_concurrent_runs(max_concurrent_runs)
        .in_process_execution()
        .build()
}

pub fn test_app_state_with_runtime_settings_and_options(
    server_settings: ServerSettings,
    manifest_run_defaults: RunLayer,
    max_concurrent_runs: usize,
) -> Arc<AppState> {
    ready_test_app_state_builder()
        .runtime_settings(server_settings, manifest_run_defaults)
        .max_concurrent_runs(max_concurrent_runs)
        .build()
}

pub fn test_app_state_with_runtime_settings_and_env_lookup(
    server_settings: ServerSettings,
    manifest_run_defaults: RunLayer,
    max_concurrent_runs: usize,
    env_lookup: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
) -> Arc<AppState> {
    TestAppStateBuilder::new()
        .runtime_settings(server_settings, manifest_run_defaults)
        .max_concurrent_runs(max_concurrent_runs)
        .env_lookup(env_lookup)
        .build()
}

pub fn test_app_state_with_runtime_settings_and_env_lookup_and_server_secret_env(
    server_settings: ServerSettings,
    manifest_run_defaults: RunLayer,
    max_concurrent_runs: usize,
    env_lookup: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
    server_secret_env: &HashMap<String, String>,
) -> Arc<AppState> {
    TestAppStateBuilder::new()
        .runtime_settings(server_settings, manifest_run_defaults)
        .max_concurrent_runs(max_concurrent_runs)
        .env_lookup(env_lookup)
        .server_secret_env(server_secret_env.clone())
        .build()
}

pub fn test_app_state_with_env_lookup(
    server_settings: ServerSettings,
    manifest_run_defaults: RunLayer,
    max_concurrent_runs: usize,
    env_lookup: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
) -> Arc<AppState> {
    TestAppStateBuilder::new()
        .runtime_settings(server_settings, manifest_run_defaults)
        .max_concurrent_runs(max_concurrent_runs)
        .env_lookup(env_lookup)
        .build()
}

#[expect(
    clippy::disallowed_methods,
    reason = "test helper writes a fixture server.env with sync std::fs::write"
)]
pub fn test_app_state_with_runtime_settings_and_session_key(
    server_settings: ServerSettings,
    manifest_run_defaults: RunLayer,
    session_secret: Option<&str>,
) -> Arc<AppState> {
    let vault_path = test_secret_store_path();
    let server_env_path = vault_path
        .parent()
        .expect("test secrets path should have parent")
        .join("server.env");
    if let Some(session_secret) = session_secret {
        std::fs::write(
            &server_env_path,
            format!("SESSION_SECRET={session_secret}\n"),
        )
        .expect("test server env should be writable");
    }
    ready_test_app_state_builder()
        .runtime_settings(server_settings, manifest_run_defaults)
        .vault_path(vault_path)
        .server_env_path(server_env_path)
        .build()
}

pub fn test_app_state_with_session_key(
    server_settings: ServerSettings,
    manifest_run_defaults: RunLayer,
    session_secret: Option<&str>,
) -> Arc<AppState> {
    test_app_state_with_runtime_settings_and_session_key(
        server_settings,
        manifest_run_defaults,
        session_secret,
    )
}

pub fn test_app_state_with_store(
    server_settings: ServerSettings,
    manifest_run_defaults: RunLayer,
    max_concurrent_runs: usize,
    store: Arc<Database>,
    artifact_store: ArtifactStore,
) -> Arc<AppState> {
    ready_test_app_state_builder()
        .runtime_settings(server_settings, manifest_run_defaults)
        .max_concurrent_runs(max_concurrent_runs)
        .store_bundle(store, artifact_store)
        .build()
}

/// [`test_app_state_with_store`] with a scripted work tracker: the
/// IT surfaces that resolve linked item states through the tracker
/// (the observations read's item_state column) get deterministic
/// provider answers instead of reaching for production credentials.
pub fn test_app_state_with_store_and_tracker(
    server_settings: ServerSettings,
    manifest_run_defaults: RunLayer,
    max_concurrent_runs: usize,
    store: Arc<Database>,
    artifact_store: ArtifactStore,
    tracker: Arc<dyn fabro_work::TrackerProvider>,
) -> Arc<AppState> {
    ready_test_app_state_builder()
        .runtime_settings(server_settings, manifest_run_defaults)
        .max_concurrent_runs(max_concurrent_runs)
        .store_bundle(store, artifact_store)
        .work_tracker(tracker)
        .build()
}

pub fn test_store_bundle() -> (Arc<Database>, ArtifactStore) {
    let object_store: Arc<dyn object_store::ObjectStore> = Arc::new(MemoryObjectStore::new());
    let store = Arc::new(store_test_support::test_database());
    let artifact_store = ArtifactStore::new(object_store, "artifacts");
    (store, artifact_store)
}

#[cfg(test)]
pub(crate) fn test_db_pool_for_vault_path(vault_path: &Path) -> anyhow::Result<DbPool> {
    test_db_pool_for_vault_path_with_default_environment(
        vault_path,
        Some(SandboxProviderKind::DOCKER),
    )
}

pub(crate) fn test_db_pool_for_vault_path_with_default_environment(
    vault_path: &Path,
    default_environment_provider: Option<SandboxProviderKind>,
) -> anyhow::Result<DbPool> {
    test_db_pool(
        sqlite_path_for_vault_path(vault_path),
        vault_path.to_path_buf(),
        default_environment_provider,
    )
}

fn sqlite_path_for_vault_path(vault_path: &Path) -> PathBuf {
    vault_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("db")
        .join("fabro.sqlite3")
}

pub async fn test_environment_from_storage_dir(
    storage_dir: &Path,
    id: &str,
) -> anyhow::Result<Option<fabro_environment::Environment>> {
    let database = fabro_db::Database::connect(Storage::new(storage_dir).sqlite_path()).await?;
    let store = fabro_environment::EnvironmentStore::load(database.clone_pool(), false).await?;
    let id = fabro_environment::EnvironmentId::new(id)?;
    Ok(store.get(&id))
}

#[expect(
    clippy::disallowed_methods,
    reason = "sync test builders may be called inside async tests; a short-lived OS thread avoids nested Tokio runtimes"
)]
fn test_db_pool(
    path: PathBuf,
    vault_path: PathBuf,
    default_environment_provider: Option<SandboxProviderKind>,
) -> anyhow::Result<DbPool> {
    std::thread::spawn(move || {
        let runtime = TokioRuntimeBuilder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(async move {
            let database = fabro_db::Database::connect(&path).await?;
            database.migrate().await?;
            fabro_vault::import_legacy_json_once(database.pool(), vault_path).await?;
            if let Some(provider) = default_environment_provider {
                fabro_environment::seed_default_environment(database.pool(), provider).await?;
            }
            Ok(database.clone_pool())
        })
    })
    .join()
    .expect("test database setup thread should not panic")
}

#[expect(
    clippy::disallowed_methods,
    reason = "sync test builders may run inside async tests; a short-lived OS thread avoids nested Tokio runtimes"
)]
fn import_test_legacy_automations(pool: DbPool, source_dir: PathBuf) -> anyhow::Result<()> {
    std::thread::spawn(move || {
        let runtime = TokioRuntimeBuilder::new_current_thread()
            .enable_all()
            .build()?;
        runtime
            .block_on(fabro_automation::import_legacy_directory_once(
                &pool, source_dir,
            ))
            .map(|_| ())
            .map_err(anyhow::Error::new)
    })
    .join()
    .expect("test automation import thread should not panic")
}

pub fn test_app_state_with_store_and_runtime_settings(
    server_settings: ServerSettings,
    manifest_run_defaults: RunLayer,
    max_concurrent_runs: usize,
    store: Arc<Database>,
    artifact_store: ArtifactStore,
) -> Arc<AppState> {
    ready_test_app_state_builder()
        .runtime_settings(server_settings, manifest_run_defaults)
        .max_concurrent_runs(max_concurrent_runs)
        .store_bundle(store, artifact_store)
        .build()
}

pub(crate) fn default_env_lookup() -> EnvLookup {
    hermetic_provider_env_lookup(process_env_var)
}

/// The default test env lookup: `raw` (the process environment) minus the
/// provider-configuration overrides, so an explicit test override — the
/// builder's `provider_base_url` overlay — outranks whatever the ambient
/// process carries (fabro-2dac). Tests that want env-driven provider
/// behavior inject their own lookup via [`TestAppStateBuilder::env_lookup`].
///
/// `OPENAI_BASE_URL` is the one environment override catalog construction
/// honors above the `[llm]` overlay; scrubbing it here changes test
/// resolution only, never production env resolution.
fn hermetic_provider_env_lookup(raw: fn(&str) -> Option<String>) -> EnvLookup {
    Arc::new(move |name: &str| {
        if name == EnvVars::OPENAI_BASE_URL {
            return None;
        }
        raw(name)
    })
}

pub(crate) fn load_test_server_secrets(
    path: PathBuf,
    env: HashMap<String, String>,
) -> ServerSecrets {
    let mut env = env;
    let file_has_session_secret = envfile::read_env_file(&path)
        .ok()
        .is_some_and(|entries| entries.contains_key(EnvVars::SESSION_SECRET));
    if !env.contains_key(EnvVars::SESSION_SECRET) && !file_has_session_secret {
        env.insert(
            EnvVars::SESSION_SECRET.to_string(),
            "server-test-session-key-0123456789".to_string(),
        );
    }
    ServerSecrets::load(path, env).expect("test server secrets should load")
}

/// The database pool the app state's stores share, for a test that reads
/// what a run wrote through another store over the same database.
#[must_use]
pub fn test_app_db_pool(state: &AppState) -> DbPool {
    state.db_pool.clone()
}

pub fn test_secret_store_path() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("fabro-test-{}", Ulid::new()));
    std::fs::create_dir_all(&dir).expect("test temp dir should be creatable");
    dir.join("secrets.json")
}

/// Keeps tests off the developer's real `~/.fabro/storage`.
///
/// Settings built for tests usually omit `[server.storage] root`, which
/// resolves to the production default. Handlers that walk that tree — `df`,
/// `system/resources`, `prune` — then read whatever runs and scratch
/// directories the machine happens to have, making tests slow and
/// machine-dependent, and letting run-creating tests write there.
///
/// Only settings still carrying the production default are redirected; a test
/// that chose its own root keeps it. The redirect goes through
/// [`ServerSettings::with_storage_override`] so the derived local object-store
/// roots move with it instead of pointing back at the real storage tree.
fn redirect_default_storage_root(
    settings: ServerSettings,
    vault_path: &Path,
) -> anyhow::Result<ServerSettings> {
    if Path::new(&settings.server.storage.root) != default_storage_dir() {
        return Ok(settings);
    }
    let root = vault_path.with_file_name("storage");
    std::fs::create_dir_all(&root)
        .with_context(|| format!("creating test storage root at {}", root.display()))?;
    Ok(settings.with_storage_override(&root))
}

#[must_use]
pub fn test_auth_mode() -> AuthMode {
    AuthMode::Enabled(ConfiguredAuth {
        methods:    vec![ServerAuthMethod::DevToken, ServerAuthMethod::Github],
        dev_token:  Some(TEST_DEV_TOKEN.to_string()),
        jwt_key:    Some(
            auth::derive_jwt_key(TEST_SESSION_SECRET.as_bytes())
                .expect("test jwt signing key should derive"),
        ),
        jwt_issuer: Some("https://fabro.test".to_string()),
    })
}

pub fn build_test_router(state: Arc<AppState>) -> Router {
    with_test_user(server::build_router(state, test_auth_mode()))
}

/// A real run with a git target (denkhaus/work#991): the work-route
/// scope binds run -> target repository -> project through the run's
/// projection, so channel ITs need a run that EXISTS — the production
/// channel only ever spawns for one. Minting an invented run id (the
/// pre-binding IT pattern) now resolves no project.
pub async fn create_test_run_with_target(
    state: &Arc<AppState>,
    repo: &str,
    branch: &str,
) -> fabro_types::RunId {
    create_test_run_with_workflow_dir(state, repo, branch, None).await
}

/// The variant with a workflow directory: the intent path derives the
/// run's workflow slug from the entrypoint directory.
pub async fn create_test_run_with_workflow_dir(
    state: &Arc<AppState>,
    repo: &str,
    branch: &str,
    workflow_dir: Option<&str>,
) -> fabro_types::RunId {
    create_test_run_with_workflow_definition(state, repo, branch, workflow_dir, None).await
}

/// The variant with a workflow DEFINITION beside the entrypoint
/// (ADR-0052): `config_toml` is the text of the sibling `workflow.toml`
/// the admission parses, so the created run carries whatever the
/// definition declares — a `[run.grants]` block, for a run meant to pass
/// a door.
pub async fn create_test_run_with_workflow_definition(
    state: &Arc<AppState>,
    repo: &str,
    branch: &str,
    workflow_dir: Option<&str>,
    config_toml: Option<&str>,
) -> fabro_types::RunId {
    const MINIMAL_DOT: &str = r#"digraph Test {
        graph [goal="Test"]
        start [shape=Mdiamond]
        exit  [shape=Msquare]
        start -> exit
    }"#;
    let entrypoint_path = match workflow_dir {
        Some(dir) => format!("{dir}/workflow.fabro"),
        None => "workflow.fabro".to_string(),
    };
    let entrypoint =
        fabro_types::WorkflowPath::new(&entrypoint_path).expect("a static workflow path");
    let config_path = match workflow_dir {
        Some(dir) => format!("{dir}/workflow.toml"),
        None => "workflow.toml".to_string(),
    };
    let mut files =
        std::collections::BTreeMap::from([(entrypoint.clone(), MINIMAL_DOT.to_string())]);
    if let Some(config) = config_toml {
        files.insert(
            fabro_types::WorkflowPath::new(&config_path).expect("a static config path"),
            config.to_string(),
        );
    }
    let version =
        fabro_types::WorkflowVersion::new(entrypoint, files, std::collections::BTreeMap::default())
            .expect("the static workflow version should build");
    let version = fabro_workflow_version::ValidatedWorkflowVersion::new(version)
        .expect("the static workflow version should validate");
    let workflow_version_id =
        fabro_workflow_version::WorkflowVersionStore::new(state.store_ref().blobs())
            .put(&version)
            .await
            .expect("the workflow version fixture should store");
    let run_id = fabro_types::RunId::new();
    let response = Box::pin(runs::create_run_from_intent(
        Arc::clone(state),
        CreateRunFromIntentRequest {
            intent:          RunIntent {
                workflow_version_id,
                target: fabro_types::RunTarget::Git(fabro_types::GitRunTarget {
                    repo:   repo.to_string(),
                    branch: branch.to_string(),
                    tag:    None,
                    sha:    None,
                }),
                args: RunIntentArgs::default(),
                environment_id: None,
                parent_id: None,
                title: None,
                goal: None,
                force: None,
            },
            explicit_run_id: Some(run_id),
            actor:           fabro_types::Principal::System {
                system_kind: fabro_types::SystemActorKind::Engine,
            },
            headers:         HeaderMap::new(),
            automation:      None,
        },
    ))
    .await;
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "the run fixture must be created"
    );
    run_id
}

/// A spawned per-run capability channel over a temp-dir socket (ADR
/// 0035 IT support): the run's worker principal stamped internally, the
/// socket returned for raw bearer-less HTTP. ITs prove the scope matrix
/// over the wire the sandbox CLI will speak.
pub struct TestRunChannel {
    inner: server::run_channel::RunChannel,
}

impl TestRunChannel {
    #[must_use]
    pub fn socket_path(&self) -> &std::path::Path {
        self.inner.socket_path()
    }

    /// The handshake token this channel requires (work#1043): ITs put
    /// it on `x-fabro-run-channel-token` — the wire the sandbox speaks.
    #[must_use]
    pub fn handshake_token(&self) -> &str {
        self.inner.handshake_token()
    }

    pub async fn stop(self) {
        self.inner.stop().await;
    }
}

pub fn spawn_test_run_channel(state: Arc<AppState>, run_id: &fabro_types::RunId) -> TestRunChannel {
    let dir = std::env::temp_dir().join(format!(
        "fabro-run-channel-{}",
        uuid::Uuid::new_v4().simple()
    ));
    let socket = dir.join("channel.sock");
    let inner = server::run_channel::RunChannel::spawn(state, test_auth_mode(), *run_id, socket)
        .expect("the test run channel should spawn");
    TestRunChannel { inner }
}

/// What the terminal transition calls (denkhaus/work#1003): drains the
/// run's channel registration; `true` when THIS call won the take, so
/// a second drain is provably a no-op.
pub fn drain_test_run_channel(state: &AppState, run_id: &fabro_types::RunId) -> bool {
    server::run_channel::cleanup_run_channel_for_run(state, *run_id)
}

/// The PRODUCTION spawn path (denkhaus/work#989) exposed for ITs:
/// spawn the run's channel through the settings/env switch and the
/// `<root>/<run>/channel.sock` layout exactly as the run launch does,
/// returning the socket path AND its handshake token (work#1043), or
/// `None` when the kill switch is off.
pub async fn spawn_for_run_for_test(
    state: &Arc<AppState>,
    run_id: fabro_types::RunId,
) -> Option<(std::path::PathBuf, String)> {
    server::run_channel::spawn_for_run(state, run_id)
        .await
        .map(|endpoint| (endpoint.socket, endpoint.token))
}

/// Spawn the channel ON A GIVEN socket path — the crash-path ITs own
/// their stale/live file and cannot use spawn_test_run_channel's
/// self-chosen temp path.
pub fn spawn_run_channel_on(
    state: Arc<AppState>,
    run_id: &fabro_types::RunId,
    socket: std::path::PathBuf,
) -> TestRunChannel {
    try_spawn_run_channel_on_state(state, run_id, socket)
        .expect("the run channel should spawn on the given path")
}

/// The same spawn with the error surfaced (the live-listener refusal
/// IT asserts the EADDRINUSE outcome).
pub fn try_spawn_run_channel_on(
    state: &Arc<AppState>,
    run_id: &fabro_types::RunId,
    socket: std::path::PathBuf,
) -> anyhow::Result<TestRunChannel> {
    try_spawn_run_channel_on_state(Arc::clone(state), run_id, socket)
}

fn try_spawn_run_channel_on_state(
    state: Arc<AppState>,
    run_id: &fabro_types::RunId,
    socket: std::path::PathBuf,
) -> anyhow::Result<TestRunChannel> {
    server::run_channel::RunChannel::spawn(state, test_auth_mode(), *run_id, socket)
        .map(|inner| TestRunChannel { inner })
}

pub fn build_test_router_with_options(state: Arc<AppState>, options: RouterOptions) -> Router {
    with_test_user(server::build_router_with_options(
        state,
        &test_auth_mode(),
        options,
    ))
}

pub fn with_test_user(router: Router) -> Router {
    router.layer(middleware::from_fn(inject_test_user_bearer))
}

async fn inject_test_user_bearer(mut req: Request, next: Next) -> Response {
    if req.uri().path().starts_with("/api/") && !req.headers().contains_key(header::AUTHORIZATION) {
        static BEARER: OnceLock<HeaderValue> = OnceLock::new();
        let bearer = BEARER.get_or_init(|| {
            HeaderValue::from_str(&format!("Bearer {}", issue_test_user_token()))
                .expect("test JWT bearer header is valid")
        });
        req.headers_mut()
            .insert(header::AUTHORIZATION, bearer.clone());
    }
    next.run(req).await
}

fn issue_test_user_token() -> String {
    let key = auth::derive_jwt_key(TEST_SESSION_SECRET.as_bytes())
        .expect("test jwt signing key should derive");
    auth::issue(
        &key,
        "https://fabro.test",
        &auth::JwtSubject {
            identity:    IdpIdentity::new("fabro:dev", "dev")
                .expect("test identity should be valid"),
            login:       "dev".to_string(),
            name:        "Dev Token".to_string(),
            email:       "dev@fabro.local".to_string(),
            avatar_url:  String::new(),
            user_url:    String::new(),
            auth_method: AuthMethod::DevToken,
        },
        ChronoDuration::days(3650),
    )
}

#[cfg(test)]
pub(crate) async fn capture_auth_context(
    AxumState(captured): AxumState<Arc<Mutex<Vec<RequestAuthContext>>>>,
    mut req: Request,
    next: Next,
) -> Response {
    let slot = AuthContextSlot::initial();
    req.extensions_mut().insert(slot.clone());
    let response = next.run(req).await;
    captured
        .lock()
        .expect("captured auth contexts lock poisoned")
        .push(slot.snapshot());
    response
}

/// Register fixture content through the same HTTP boundary as run producers.
pub async fn test_register_workflow_version(
    app: &Router,
    version: &WorkflowVersion,
    bearer: Option<&str>,
) -> WorkflowVersionId {
    use tower::ServiceExt as _;

    let mut request = HttpRequest::builder()
        .method("POST")
        .uri("/api/v1/workflow-versions")
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(bearer) = bearer {
        request = request.header(header::AUTHORIZATION, format!("Bearer {bearer}"));
    }
    let response = app
        .clone()
        .oneshot(
            request
                .body(Body::from(
                    serde_json::to_vec(version).expect("fixture version should serialize"),
                ))
                .expect("version registration request should build"),
        )
        .await
        .expect("version registration should route");
    let status = response.status();
    let bytes = body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("version registration response body should be readable");
    assert_eq!(
        status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let body: serde_json::Value =
        serde_json::from_slice(&bytes).expect("version registration response should be JSON");
    serde_json::from_value(body["workflow_version_id"].clone())
        .expect("version registration response should contain a valid ID")
}

// ---- lifted from the former `server/tests.rs` monolith (denkhaus/work#1520)
// ----

#[cfg(test)]
use std::sync::Arc as StdArc;
use std::time::Duration;

use axum::body::to_bytes;
use axum::http::Method;
use chrono::Utc;
#[cfg(test)]
use fabro_interview::{WorkerControlAck, WorkerControlEnvelope, WorkerControlOutcome};
use fabro_llm::test_support as llm_test_support;
use fabro_store::platform_records::{PlatformRecord, RunLifecycleKind, StoredPlatformRecord};
use fabro_types::RunId;
use serde_json::json;
use tokio::sync::Notify;
use tokio::time::timeout;
use tower::ServiceExt;

use crate::github_webhooks::WEBHOOK_SECRET_ENV;
#[cfg(test)]
use crate::server::RunAnswerTransport;
use crate::server::{build_router, build_router_with_options, spawn_scheduler};
#[cfg(test)]
use crate::worker_control::{
    LocalWorkerControlBus, WorkerControlAcks, WorkerControlBus, WorkerControlCursor,
    WorkerControlReceiver,
};
use crate::worker_token::{
    WorkerScopeSet, WorkerTokenKeys, issue_worker_token_for_session, issue_worker_token_with_scopes,
};

pub const MINIMAL_DOT: &str = r#"digraph Test {
    graph [goal="Test"]
    start [shape=Mdiamond]
    exit  [shape=Msquare]
    start -> exit
}"#;

pub const TEST_WEBHOOK_SECRET: &str = "webhook-secret";

pub const SERVER_TEST_SESSION_SECRET: &str = "server-test-session-key-0123456789";

pub const TEST_JWT_ISSUER: &str = "https://fabro.example";

pub fn manifest_run_defaults_from_toml(source: &str) -> fabro_config::RunLayer {
    let mut document: toml::Table = source.parse().expect("run defaults should parse");
    document
        .remove("run")
        .map(toml::Value::try_into::<fabro_config::RunLayer>)
        .transpose()
        .expect("run defaults should parse")
        .unwrap_or_default()
}

pub fn server_settings_from_toml(source: &str) -> ServerSettings {
    ServerSettingsBuilder::from_toml(source).expect("server settings should resolve")
}

pub fn test_app_with() -> Router {
    let state = test_app_state();
    build_test_router_with_options(state, RouterOptions {
        static_asset_root: Some(spa_fixture_root()),
        ..RouterOptions::default()
    })
}

pub fn spa_fixture_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/spa")
}

pub fn state_test_catalog() -> Arc<Catalog> {
    Arc::new(llm_test_support::test_catalog())
}

pub fn test_app_with_scheduler(state: Arc<AppState>) -> Router {
    spawn_scheduler(Arc::clone(&state));
    build_test_router(state)
}

pub fn test_app_state_with_isolated_storage() -> Arc<AppState> {
    let storage_dir = std::env::temp_dir().join(format!("fabro-server-test-{}", Ulid::new()));
    std::fs::create_dir_all(&storage_dir).expect("test storage dir should be creatable");
    let source = format!(
        r#"
_version = 1

[server.storage]
root = "{}"

[server.auth]
methods = ["dev-token"]
"#,
        storage_dir.display()
    );

    test_app_state_with_options(
        server_settings_from_toml(&source),
        manifest_run_defaults_from_toml(&source),
        5,
    )
}

pub async fn body_json(body: Body) -> serde_json::Value {
    let bytes = to_bytes(body, usize::MAX)
        .await
        .expect("lifted test fixture should build");
    serde_json::from_slice(&bytes).expect("lifted test fixture should build")
}

pub fn run_json_id(run: &serde_json::Value) -> Option<&str> {
    run["id"].as_str().or_else(|| run["run_id"].as_str())
}

pub fn run_json_status(run: &serde_json::Value) -> &serde_json::Value {
    &run["lifecycle"]["status"]
}

pub fn run_json_pending_control(run: &serde_json::Value) -> &serde_json::Value {
    &run["lifecycle"]["pending_control"]
}

pub fn openai_oauth_credential() -> fabro_auth::OAuthCredential {
    fabro_auth::OAuthCredential {
        tokens:     fabro_auth::OAuthTokens {
            access_token:  "access".to_string(),
            refresh_token: Some("refresh".to_string()),
            expires_at:    Utc::now() + ChronoDuration::hours(1),
        },
        config:     fabro_auth::OAuthConfig {
            auth_url:     "https://auth.openai.com".to_string(),
            token_url:    "https://auth.openai.com/oauth/token".to_string(),
            client_id:    "client".to_string(),
            scopes:       vec!["openid".to_string()],
            redirect_uri: Some("https://auth.openai.com/deviceauth/callback".to_string()),
            use_pkce:     true,
        },
        account_id: Some("acct_123".to_string()),
    }
}

pub fn openai_responses_payload(text: &str) -> serde_json::Value {
    json!({
        "id": "resp_1",
        "model": "gpt-5.4",
        "output": [
            {
                "type": "message",
                "role": "assistant",
                "content": [
                    {
                        "type": "output_text",
                        "text": text
                    }
                ]
            }
        ],
        "status": "completed",
        "usage": {
            "input_tokens": 10,
            "output_tokens": 20
        }
    })
}

/// An operator-defined OpenAI-compatible provider `acme` offering one model,
/// `acme-large`, with `credential` (`env:NAME` or `vault:NAME`).
/// An operator-defined provider. Its API key is `ACME_API_KEY`, the name
/// lithos derives from the provider id, whether it lives in the vault or the
/// environment.
pub fn acme_overlay(base_url: &str) -> String {
    format!(
        r#"
[providers.acme]
display_name = "Acme"
base_url = {base_url}
auth = {{ type = "bearer" }}
priority = 120
default_model = "acme-large"

[providers.acme.metadata.agent]
profile = "openai"

[providers.acme.models."acme-large"]
display_name = "Acme Large"
api_model = "acme-large"
limits = {{ context_tokens = 128000, max_output_tokens = 8192 }}
capabilities = {{ text = true, tools = true }}
probe = true

"#,
        base_url = toml::Value::String(base_url.to_string()),
    )
}

pub fn api(path: &str) -> String {
    format!("/api/v1{path}")
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "Test helper mirrors the public build_router convenience API."
)]
pub fn webhook_test_app(auth_mode: AuthMode) -> Router {
    let state = TestAppStateBuilder::new()
        .env_lookup(|_| None)
        .vault_entries([(WEBHOOK_SECRET_ENV, TEST_WEBHOOK_SECRET)])
        .build();
    build_router_with_options(state, &auth_mode, RouterOptions {
        web_enabled: false,
        ..RouterOptions::default()
    })
}

pub fn webhook_request(
    signature: Option<&str>,
    authorization: Option<&str>,
    body: &[u8],
) -> Request<Body> {
    let mut builder = Request::builder()
        .method("POST")
        .uri(api("/webhooks/github"))
        .header("x-github-delivery", "delivery-1")
        .header("x-github-event", "pull_request");
    if let Some(sig) = signature {
        builder = builder.header("x-hub-signature-256", sig);
    }
    if let Some(value) = authorization {
        builder = builder.header(header::AUTHORIZATION, value);
    }
    builder
        .body(Body::from(body.to_vec()))
        .expect("lifted test fixture should build")
}

pub fn dev_token_auth_mode() -> AuthMode {
    AuthMode::Enabled(ConfiguredAuth {
        methods:    vec![ServerAuthMethod::DevToken],
        dev_token:  Some(TEST_DEV_TOKEN.to_string()),
        jwt_key:    None,
        jwt_issuer: None,
    })
}

/// The served OpenAPI document's paths, sorted — the wire surface
/// shared with the fork presence pins (run-scoped seeds API).
pub async fn test_router_paths() -> String {
    let state = TestAppStateBuilder::new().build();
    let app = build_router(Arc::clone(&state), jwt_auth_mode());
    let response = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(api("/openapi.json"))
                .body(Body::empty())
                .expect("lifted test fixture should build"),
        )
        .await
        .expect("lifted test fixture should build");
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("lifted test fixture should build");
    let document: serde_json::Value =
        serde_json::from_slice(&body).expect("lifted test fixture should build");
    let mut paths: Vec<String> = document
        .get("paths")
        .and_then(|paths| paths.as_object())
        .map(|paths| paths.keys().cloned().collect())
        .unwrap_or_default();
    paths.sort();
    paths.join("\n")
}

pub fn jwt_auth_mode() -> AuthMode {
    AuthMode::Enabled(ConfiguredAuth {
        methods:    vec![ServerAuthMethod::Github],
        dev_token:  None,
        jwt_key:    Some(
            auth::derive_jwt_key(SERVER_TEST_SESSION_SECRET.as_bytes())
                .expect("test JWT key should derive"),
        ),
        jwt_issuer: Some(TEST_JWT_ISSUER.to_string()),
    })
}

pub fn jwt_auth_state() -> Arc<AppState> {
    test_app_state_with_session_key(
        default_test_server_settings(),
        RunLayer::default(),
        Some(SERVER_TEST_SESSION_SECRET),
    )
}

pub fn jwt_auth_app() -> (Arc<AppState>, Router) {
    let state = jwt_auth_state();
    let app = build_router(Arc::clone(&state), jwt_auth_mode());
    (state, app)
}

pub(crate) fn test_user_subject() -> auth::JwtSubject {
    auth::JwtSubject {
        identity:    fabro_types::IdpIdentity::new("https://github.com", "12345")
            .expect("lifted test fixture should build"),
        login:       "octocat".to_string(),
        name:        "The Octocat".to_string(),
        email:       "octocat@example.com".to_string(),
        avatar_url:  "https://example.com/octocat.png".to_string(),
        user_url:    "https://github.com/octocat".to_string(),
        auth_method: AuthMethod::Github,
    }
}

pub fn issue_test_user_jwt() -> String {
    let key = auth::derive_jwt_key(SERVER_TEST_SESSION_SECRET.as_bytes())
        .expect("test JWT key should derive");
    auth::issue(
        &key,
        TEST_JWT_ISSUER,
        &test_user_subject(),
        ChronoDuration::minutes(10),
    )
}

pub fn issue_test_worker_token(run_id: &RunId) -> String {
    let keys = WorkerTokenKeys::from_master_secret(SERVER_TEST_SESSION_SECRET.as_bytes())
        .expect("worker keys should derive");
    issue_worker_token_with_scopes(&keys, run_id, WorkerScopeSet::run_worker())
        .expect("worker token should issue")
}

pub fn issue_test_run_tools_worker_token(run_id: &RunId) -> String {
    let keys = WorkerTokenKeys::from_master_secret(SERVER_TEST_SESSION_SECRET.as_bytes())
        .expect("worker keys should derive");
    issue_worker_token_with_scopes(
        &keys,
        run_id,
        WorkerScopeSet::run_worker_with_agent_run_tools(),
    )
    .expect("worker token should issue")
}

/// A full-access Ask Fabro supervisor's token (denkhaus/work#1753): the
/// run's worker token plus the supervisor capability, the shape the
/// comment write door's actor check accepts.
pub fn issue_test_supervisor_worker_token(run_id: &RunId) -> String {
    let keys = WorkerTokenKeys::from_master_secret(SERVER_TEST_SESSION_SECRET.as_bytes())
        .expect("worker keys should derive");
    issue_worker_token_with_scopes(&keys, run_id, WorkerScopeSet::run_worker_supervisor())
        .expect("worker token should issue")
}

/// A supervisor worker token carrying the mint-time session claim
/// (work#1699): the shape a full-access ask session's backend presents,
/// so direct tool-file door calls append their audit event to `session`.
pub fn issue_test_supervisor_worker_token_for_session(
    run_id: &RunId,
    session_id: &fabro_types::SessionId,
) -> String {
    let keys = WorkerTokenKeys::from_master_secret(SERVER_TEST_SESSION_SECRET.as_bytes())
        .expect("worker keys should derive");
    issue_worker_token_for_session(
        &keys,
        run_id,
        WorkerScopeSet::run_worker_supervisor(),
        *session_id,
    )
    .expect("worker token should issue")
}

pub fn bearer_request(method: Method, path: &str, bearer: &str, body: Body) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(api(path))
        .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
        .body(body)
        .expect("lifted test fixture should build")
}

pub fn json_bearer_request(
    method: Method,
    path: &str,
    bearer: &str,
    body: &serde_json::Value,
) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(api(path))
        .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_vec(&body).expect("lifted test fixture should build"),
        ))
        .expect("lifted test fixture should build")
}

pub fn json_request(method: Method, path: &str, body: &serde_json::Value) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(api(path))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_vec(&body).expect("lifted test fixture should build"),
        ))
        .expect("lifted test fixture should build")
}

pub fn canonical_origin_settings(url: &str) -> ServerSettings {
    server_settings_from_toml(&format!(
        r#"
_version = 1

[server.auth]
methods = ["dev-token"]

[server.web]
url = "{url}"
"#
    ))
}

/// Waits up to one second for `condition` to hold, re-checking whenever
/// `notify` fires.
pub async fn wait_until(notify: &Notify, condition: impl Fn() -> bool, expectation: &str) {
    timeout(Duration::from_secs(1), async {
        loop {
            let notified = notify.notified();
            if condition() {
                return;
            }
            notified.await;
        }
    })
    .await
    .expect(expectation);
}

/// How long a test transport waits for a worker's answer: short, so a
/// test whose worker never answers sees `pending` at once.
pub const TEST_WORKER_CONTROL_ACK_WAIT: Duration = Duration::from_millis(100);

#[cfg(test)]
pub(crate) async fn worker_transport_with_receiver(
    run_id: RunId,
) -> (RunAnswerTransport, WorkerControlReceiver) {
    let (transport, receiver, _) = worker_transport_with_acks(run_id).await;
    (transport, receiver)
}

/// A worker transport over a private bus, with the acknowledgements a
/// test answers through.
#[cfg(test)]
pub(crate) async fn worker_transport_with_acks(
    run_id: RunId,
) -> (
    RunAnswerTransport,
    WorkerControlReceiver,
    StdArc<WorkerControlAcks>,
) {
    let bus = StdArc::new(LocalWorkerControlBus::new());
    let receiver = bus
        .subscribe(run_id, WorkerControlCursor::Start)
        .await
        .expect("test worker bus should subscribe");
    // Ensure the subscription task is waiting before the test publishes.
    tokio::task::yield_now().await;
    let bus: StdArc<dyn WorkerControlBus> = bus;
    let acks = StdArc::new(WorkerControlAcks::new(TEST_WORKER_CONTROL_ACK_WAIT));
    let transport = RunAnswerTransport::Worker {
        run_id,
        bus,
        acks: StdArc::clone(&acks),
    };
    (transport, receiver, acks)
}

/// A worker that answers every control carrying a request id with
/// `outcome`, as the real worker answers over its control stream. The
/// deliveries it read, for the test to inspect.
#[cfg(test)]
pub(crate) fn answering_worker(
    run_id: RunId,
    mut receiver: WorkerControlReceiver,
    acks: StdArc<WorkerControlAcks>,
    outcome: WorkerControlOutcome,
) -> tokio::sync::mpsc::UnboundedReceiver<WorkerControlEnvelope> {
    let (seen_tx, seen_rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(Ok(delivery)) = receiver.recv().await {
            if let Some(request_id) = delivery.envelope.request_id() {
                acks.resolve(run_id, WorkerControlAck::new(request_id, outcome.clone()));
            }
            if seen_tx.send(delivery.envelope).is_err() {
                return;
            }
        }
    });
    seen_rx
}

#[cfg(test)]
pub(crate) async fn recv_worker_control_envelope(
    receiver: &mut WorkerControlReceiver,
) -> WorkerControlEnvelope {
    receiver
        .recv()
        .await
        .expect("test worker control receiver should stay open")
        .expect("test worker control delivery should succeed")
        .envelope
}

pub async fn test_intent_with_bearer(
    app: &Router,
    entrypoint: &str,
    source: &str,
    config: Option<&str>,
    bearer: Option<&str>,
) -> serde_json::Value {
    let entrypoint =
        fabro_types::WorkflowPath::new(entrypoint).expect("lifted test fixture should build");
    let mut files = std::collections::BTreeMap::from([(entrypoint.clone(), source.to_string())]);
    if let Some(config) = config {
        files.insert(
            entrypoint
                .resolve_reference("workflow.toml")
                .expect("lifted test fixture should build"),
            config.to_string(),
        );
    }
    let version =
        fabro_types::WorkflowVersion::new(entrypoint, files, std::collections::BTreeMap::new())
            .expect("lifted test fixture should build");
    let id = test_register_workflow_version(app, &version, bearer).await;
    json!({"workflow_version_id": id, "target": {"kind": "none"}, "args": {}})
}

pub async fn test_intent(app: &Router, source: &str) -> serde_json::Value {
    test_intent_with_bearer(app, "workflow.fabro", source, None, None).await
}

pub async fn intent_body(app: &Router, source: &str) -> Body {
    Body::from(test_intent(app, source).await.to_string())
}

pub async fn create_run(app: &Router, dot_source: &str) -> String {
    let req = Request::builder()
        .method("POST")
        .uri(api("/runs"))
        .header("content-type", "application/json")
        .body(intent_body(app, dot_source).await)
        .expect("lifted test fixture should build");
    let response = app
        .clone()
        .oneshot(req)
        .await
        .expect("lifted test fixture should build");
    let body = body_json(response.into_body()).await;
    body["id"]
        .as_str()
        .expect("lifted test fixture should build")
        .to_string()
}

pub async fn post_run_intent_response(app: &Router, intent: serde_json::Value) -> Response {
    app.clone()
        .oneshot(json_request(Method::POST, "/runs", &intent))
        .await
        .expect("lifted test fixture should build")
}

pub async fn store_workflow_version(
    state: &AppState,
    graph: &str,
    workflow_toml: Option<&str>,
) -> fabro_types::WorkflowVersionId {
    store_workflow_version_with_entrypoint(state, "workflow.fabro", graph, workflow_toml).await
}

pub async fn store_workflow_version_with_entrypoint(
    state: &AppState,
    entrypoint: &str,
    graph: &str,
    workflow_toml: Option<&str>,
) -> fabro_types::WorkflowVersionId {
    let entrypoint =
        fabro_types::WorkflowPath::new(entrypoint).expect("lifted test fixture should build");
    let mut files = std::collections::BTreeMap::from([(entrypoint.clone(), graph.to_string())]);
    if let Some(workflow_toml) = workflow_toml {
        files.insert(
            fabro_types::WorkflowPath::new("workflow.toml")
                .expect("lifted test fixture should build"),
            workflow_toml.to_string(),
        );
        files.insert(
            fabro_types::WorkflowPath::new("goal.md").expect("lifted test fixture should build"),
            "Goal loaded from immutable version bytes".to_string(),
        );
        files.insert(
            fabro_types::WorkflowPath::new("Dockerfile").expect("lifted test fixture should build"),
            "FROM alpine:3".to_string(),
        );
    }
    let version =
        fabro_types::WorkflowVersion::new(entrypoint, files, std::collections::BTreeMap::new())
            .expect("lifted test fixture should build");
    let version = fabro_workflow_version::ValidatedWorkflowVersion::new(version)
        .expect("lifted test fixture should build");
    let blobs = state.store_ref().blobs();
    fabro_workflow_version::WorkflowVersionStore::new(blobs)
        .put(&version)
        .await
        .expect("lifted test fixture should build")
}

/// Every platform record of the run, in seq order.
pub async fn platform_records(state: &AppState, run_id: RunId) -> Vec<StoredPlatformRecord> {
    state
        .stores
        .run_summaries
        .platform_records()
        .read(&run_id)
        .await
        .expect("lifted test fixture should build")
}

/// The records a freshly created run holds: `run.created`, then the
/// `submitted` lifecycle transition.
pub fn assert_created_then_submitted(records: &[StoredPlatformRecord]) {
    assert_eq!(
        records
            .iter()
            .map(|stored| stored.record.kind().to_string())
            .collect::<Vec<_>>(),
        ["run.created", "run.lifecycle"]
    );
    let PlatformRecord::RunLifecycle(lifecycle) = &records[1].record else {
        panic!("the second record should be a lifecycle transition");
    };
    assert_eq!(lifecycle.transition, RunLifecycleKind::Submitted);
}

/// Create a run via POST /runs, then start it via POST /runs/{id}/start.
/// Returns the run_id string.
pub async fn create_and_start_run(app: &Router, dot_source: &str) -> String {
    let run_id = create_run(app, dot_source).await;

    let req = Request::builder()
        .method("POST")
        .uri(api(&format!("/runs/{run_id}/start")))
        .body(Body::empty())
        .expect("lifted test fixture should build");
    app.clone()
        .oneshot(req)
        .await
        .expect("lifted test fixture should build");

    run_id
}

#[cfg(test)]
pub fn github_token_settings() -> ServerSettings {
    ServerSettingsBuilder::from_toml(
        r#"
_version = 1

[server.auth]
methods = ["dev-token"]

[server.integrations.github]
strategy = "token"
"#,
    )
    .expect("github token settings fixture should resolve")
}
#[cfg(test)]
pub fn create_github_token_app_state(
    token: Option<&str>,
    github_api_base_url: Option<String>,
) -> Arc<AppState> {
    create_github_token_app_state_with_env_lookup(token, github_api_base_url, |_| None)
}

#[cfg(test)]
pub fn create_github_token_app_state_with_env_lookup(
    token: Option<&str>,
    github_api_base_url: Option<String>,
    env_lookup: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
) -> Arc<AppState> {
    create_github_token_app_state_with_env_lookup_and_llm_catalog_settings(
        token,
        github_api_base_url,
        env_lookup,
        LlmLayer::default(),
    )
}

#[cfg(test)]
pub fn create_github_token_app_state_with_env_lookup_and_llm_catalog_settings(
    token: Option<&str>,
    github_api_base_url: Option<String>,
    env_lookup: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
    llm_overlay: LlmLayer,
) -> Arc<AppState> {
    let (store, artifact_store) = test_store_bundle();
    let vault_path = test_secret_store_path();
    let server_env_path = vault_path.with_file_name("server.env");
    let active_config_path = vault_path.with_file_name("settings.toml");
    if let Some(token) = token {
        Vault::load(vault_path.clone())
            .expect("test vault should load")
            .set("GITHUB_TOKEN", token, SecretType::Token, None)
            .expect("test github token should be writable");
    }
    Vault::load(vault_path.clone())
        .expect("test vault should load")
        .set(
            EnvVars::OPENAI_API_KEY,
            "test-openai-api-key",
            SecretType::Token,
            None,
        )
        .expect("test OpenAI credential should be writable");
    let db_pool = test_db_pool_for_vault_path(&vault_path).expect("test db pool should build");
    let preloaded_vault = crate::test_support::test_secret_snapshot(db_pool.clone())
        .expect("test secret snapshot should build");
    let config = AppStateConfig {
        resolved_settings: resolved_runtime_settings_for_tests(
            github_token_settings(),
            RunLayer::default(),
            llm_overlay,
        ),
        execute_in_process: false,
        max_concurrent_runs: 5,
        store,
        artifact_store,
        db_pool,
        preloaded_vault,
        server_secrets: load_test_server_secrets(server_env_path, HashMap::new()),
        env_lookup: Arc::new(env_lookup),
        github_api_base_url,
        active_config_path,
        http_client: Some(fabro_http::test_http_client().expect("test HTTP client should build")),
        sandbox_inventory: None,
        shutdown: tokio_util::sync::CancellationToken::new(),
        auth_mode: crate::test_support::test_auth_mode(),
        worker_control_bus: None,
        worker_runtime: None,
        automation_materializer_override: None,
        automation_definition_reader_override: None,
        work_tracker_override: None,
        work_tracker_override_materialized: false,
        #[cfg(any(test, feature = "test-support"))]
        automation_breaker_notifier_override: None,
        #[cfg(any(test, feature = "test-support"))]
        automation_health_notifier_override: None,
        #[cfg(any(test, feature = "test-support"))]
        run_publish_scan_interval_override: None,
    };
    build_app_state(config).expect("test app state should build")
}

#[cfg(test)]
mod tests {
    use fabro_static::EnvVars;
    use fabro_types::settings::ObjectStoreSettings;

    use super::*;

    fn local_store_root(store: &ObjectStoreSettings) -> &Path {
        let ObjectStoreSettings::Local { root } = store else {
            panic!("test server settings should use a local object store");
        };
        Path::new(root)
    }

    #[test]
    fn default_env_lookup_scrubs_provider_env_overrides_so_explicit_test_overrides_win() {
        let lookup = hermetic_provider_env_lookup(|name| Some(format!("process-{name}")));

        assert_eq!(
            lookup(EnvVars::OPENAI_BASE_URL),
            None,
            "an ambient OPENAI_BASE_URL must not defeat the provider_base_url overlay"
        );
        assert_eq!(
            lookup(EnvVars::FABRO_LOG),
            Some(format!("process-{}", EnvVars::FABRO_LOG)),
            "unrelated process env still flows through the default test lookup"
        );
    }

    #[test]
    fn default_storage_redirect_updates_derived_local_store_roots() {
        let temp_dir = tempfile::tempdir().expect("test temp dir should be created");
        let vault_path = temp_dir.path().join("secrets.json");

        let settings = redirect_default_storage_root(default_test_server_settings(), &vault_path)
            .expect("default test storage root should redirect");
        let storage_root = temp_dir.path().join("storage");

        assert_eq!(Path::new(&settings.server.storage.root), storage_root);
        assert_eq!(
            local_store_root(&settings.server.artifacts.store),
            storage_root.join("objects/artifacts")
        );
    }

    #[test]
    fn default_storage_redirect_preserves_explicit_storage_root() {
        let temp_dir = tempfile::tempdir().expect("test temp dir should be created");
        let vault_path = temp_dir.path().join("secrets.json");
        let expected =
            default_test_server_settings().with_storage_override(&temp_dir.path().join("custom"));

        let settings = redirect_default_storage_root(expected.clone(), &vault_path)
            .expect("explicit test storage root should be preserved");

        assert_eq!(settings, expected);
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "synchronous fixture setup creates a blocking file before exercising the helper"
    )]
    fn default_storage_redirect_preserves_directory_creation_error_chain() {
        let temp_dir = tempfile::tempdir().expect("test temp dir should be created");
        let vault_path = temp_dir.path().join("secrets.json");
        std::fs::write(temp_dir.path().join("storage"), "not a directory")
            .expect("blocking storage path should be created");

        let error = redirect_default_storage_root(default_test_server_settings(), &vault_path)
            .expect_err("storage redirect should reject a file at the directory path");

        assert!(error.to_string().contains("creating test storage root at"));
        assert!(
            error.chain().count() >= 2,
            "filesystem error should remain in the source chain"
        );
    }
}
