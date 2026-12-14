//! Split from the former `server/tests.rs` monolith (denkhaus/work#1520).
use std::collections::HashMap;

use fabro_config::{LlmLayer, RunLayer};

use super::*;
use crate::test_support::*;

#[test]
fn build_app_state_requires_session_secret_for_worker_tokens() {
    let server_settings = server_settings_from_toml(
        r#"
_version = 1

[server.auth]
methods = ["dev-token"]
"#,
    );
    let (store, artifact_store) = test_store_bundle();
    let vault_path = test_secret_store_path();
    let server_env_path = vault_path.with_file_name("server.env");
    let db_pool = test_db_pool_for_vault_path(&vault_path).expect("test db pool should build");
    let preloaded_vault = crate::test_support::test_secret_snapshot(db_pool.clone())
        .expect("test secret snapshot should build");
    let Err(err) = build_app_state(AppStateConfig {
        resolved_settings: resolved_runtime_settings_for_tests(
            server_settings,
            RunLayer::default(),
            LlmLayer::default(),
        ),
        execute_in_process: false,
        max_concurrent_runs: 5,
        store,
        artifact_store,
        db_pool,
        preloaded_vault,
        server_secrets: ServerSecrets::load(server_env_path, HashMap::new()).unwrap(),
        env_lookup: default_env_lookup(),
        github_api_base_url: None,
        active_config_path: tempfile::tempdir().unwrap().path().join("settings.toml"),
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
    }) else {
        panic!("build_app_state should require SESSION_SECRET")
    };

    assert!(err.to_string().contains(
        "Fabro server refuses to start: auth is configured but SESSION_SECRET is not set."
    ));
}
