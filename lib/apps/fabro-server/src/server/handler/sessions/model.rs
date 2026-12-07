//! The session model selection/resolution cluster (denkhaus/work#1694):
//! how a session's `(ProviderId, model)` pair is chosen — the runless
//! door's `ask.supervisor_model` precedence, canonical selector
//! resolution, and the teaching 400s. Split out of `sessions.rs`, which
//! keeps the HTTP routes and SSE attach.

use fabro_llm::lithos_catalog::Catalog;
use fabro_llm::{ModelSelectionError, selection};
use fabro_types::settings::ModelRef as SettingsModelRef;
use lithos_llm::catalog::{CatalogProvider, ProviderId};

use super::CreateSessionRequest;
use crate::error::ApiError;

/// The runless door's model resolution (work#1690): the explicit request
/// pin wins, then the `ask.supervisor_model` setting, then the catalog
/// default. The setting is deploy-rendered config, so unlike a request pin
/// (whose unknown selectors pass through verbatim) it is validated against
/// the catalog HERE: creation fails with a teaching 400 naming the key,
/// not on the operator's first message.
pub(super) fn create_session_model(
    catalog: &Catalog,
    eligible: &std::collections::HashSet<ProviderId>,
    request: &CreateSessionRequest,
    supervisor_model: Option<&str>,
) -> Result<(ProviderId, String), ApiError> {
    let setting_pinned = request.model.is_none() && supervisor_model.is_some();
    if setting_pinned && supervisor_model.is_some_and(|value| value.trim().is_empty()) {
        return Err(ApiError::bad_request(
            "ask.supervisor_model must not be empty.",
        ));
    }
    let requested = request.model.as_deref().or(supervisor_model);
    let selection =
        match canonical_session_model(catalog, eligible, requested, request.provider.as_ref()) {
            Ok(selection) => selection,
            Err(error) => {
                return Err(if setting_pinned {
                    supervisor_model_error(&error)
                } else {
                    error
                });
            }
        };
    if setting_pinned {
        // The strict creation-time check (work#1690): the resolved pair
        // must name a real offering on an enabled provider. This is where
        // a bare unknown selector lands, because the request path would
        // have passed it through verbatim.
        let known = catalog
            .enabled_provider(selection.0.as_str())
            .is_some_and(|provider| provider.offering(selection.1.as_str()).is_some());
        if !known {
            return Err(unknown_supervisor_model_error(
                catalog,
                eligible,
                supervisor_model.expect("setting_pinned implies the setting is set"),
            ));
        }
    }
    Ok(selection)
}

/// Prefixes a resolution failure with the setting that supplied the value,
/// so a 400 about the session model names `ask.supervisor_model` as its
/// origin (work#1690).
fn supervisor_model_error(error: &ApiError) -> ApiError {
    ApiError::bad_request(format!("ask.supervisor_model: {}", error.detail()))
}

/// The teaching 400 for a setting that names no catalog offering
/// (work#1690): the message names the key, quotes the offending value,
/// and lists the `provider:model` pairs the eligible providers offer.
fn unknown_supervisor_model_error(
    catalog: &Catalog,
    eligible: &std::collections::HashSet<ProviderId>,
    value: &str,
) -> ApiError {
    let mut models: Vec<String> = catalog
        .enabled_providers()
        .into_iter()
        .filter(|provider| eligible.contains(provider.id()))
        .flat_map(CatalogProvider::offerings)
        .map(|offering| format!("{}:{}", offering.provider.id(), offering.model.id()))
        .collect();
    models.sort();
    models.dedup();
    ApiError::bad_request(format!(
        "ask.supervisor_model names unknown model '{}'; available models: {}",
        value.trim(),
        models.join(", ")
    ))
}

pub(super) fn canonical_session_model(
    catalog: &Catalog,
    eligible: &std::collections::HashSet<ProviderId>,
    requested: Option<&str>,
    explicit_provider: Option<&ProviderId>,
) -> Result<(ProviderId, String), ApiError> {
    let explicit_provider = explicit_provider
        .map(|provider| {
            enabled_provider_id(catalog, provider.as_str()).ok_or_else(|| {
                session_selection_error(&ModelSelectionError::UnknownProvider {
                    provider: provider.to_string(),
                })
            })
        })
        .transpose()?;
    let Some(requested) = requested else {
        let selected =
            selection::resolve_selection(catalog, None, explicit_provider.as_ref(), eligible)
                .map_err(|error| session_selection_error(&error))?;
        return Ok((selected.provider, selected.model));
    };
    let requested = requested.trim();
    if requested.is_empty() {
        return Err(ApiError::bad_request("Session model must not be empty."));
    }
    // An aggregator's wire id (`openai/gpt-5.6-sol` on OpenRouter) is matched
    // whole on a pinned provider before its prefix is read as a provider.
    if let Some(explicit) = explicit_provider.as_ref().filter(|p| eligible.contains(*p)) {
        if let Some(entry) = catalog
            .enabled_provider(explicit.as_str())
            .and_then(|provider| provider.offering(requested))
        {
            return Ok((explicit.clone(), entry.model.id().to_string()));
        }
    }
    let model_ref = requested
        .parse::<SettingsModelRef>()
        .map_err(|err| ApiError::bad_request(err.to_string()))?
        .qualify(catalog);
    let (qualified_provider, selector) = match model_ref {
        SettingsModelRef::Qualified { provider, selector } => {
            let provider = enabled_provider_id(catalog, &provider).ok_or_else(|| {
                session_selection_error(&ModelSelectionError::UnknownProvider { provider })
            })?;
            // When the prefixed provider is not ready, the whole string may
            // still be an eligible aggregator's wire id for the same model.
            if explicit_provider.is_none() && !eligible.contains(&provider) {
                if let Some(found) = api_model_on_eligible(catalog, requested, eligible) {
                    return Ok(found);
                }
            }
            if let Some(explicit) = explicit_provider.as_ref() {
                if explicit != &provider {
                    return Err(ApiError::bad_request(format!(
                        "Session provider pin '{explicit}' conflicts with model reference provider \
                         '{provider}'."
                    )));
                }
            }
            (Some(provider), selector)
        }
        SettingsModelRef::Bare(selector) => {
            if explicit_provider.is_none() && catalog.enabled_provider(&selector).is_some() {
                let detail = if catalog.is_model_selector(&selector) {
                    format!(
                        "Session model reference '{selector}' is ambiguous between a provider and \
                         a model selector; supply `provider` or use `provider:model`."
                    )
                } else {
                    format!(
                        "Session model reference '{selector}' names a provider; include a model ID."
                    )
                };
                return Err(ApiError::bad_request(detail));
            }
            (None, selector)
        }
    };
    let provider = qualified_provider.as_ref().or(explicit_provider.as_ref());
    let selected = selection::resolve_selection(catalog, Some(&selector), provider, eligible)
        .map_err(|error| session_selection_error(&error))?;
    Ok((selected.provider, selected.model))
}

/// The highest-priority eligible provider offering `api_model` as a wire id.
fn api_model_on_eligible(
    catalog: &Catalog,
    api_model: &str,
    eligible: &std::collections::HashSet<ProviderId>,
) -> Option<(ProviderId, String)> {
    catalog
        .enabled_providers()
        .into_iter()
        .filter(|provider| eligible.contains(provider.id()))
        .find_map(|provider| {
            provider
                .offerings()
                .find(|model| model.model.api_model() == api_model)
                .map(|model| (provider.id().clone(), model.model.id().to_string()))
        })
}

/// The catalog id of an enabled provider named by id or alias.
fn enabled_provider_id(catalog: &Catalog, selector: &str) -> Option<ProviderId> {
    catalog
        .enabled_provider(selector)
        .map(|provider| provider.id().clone())
}

fn session_selection_error(error: &ModelSelectionError) -> ApiError {
    ApiError::bad_request(error.to_string())
}

#[cfg(test)]
mod tests {

    use axum::http::StatusCode;

    use super::*;

    /// OpenAI and OpenRouter both offer `gpt-5.6-sol` under the `gpt-56-sol`
    /// alias; both ship enabled, and the overlay makes it the default on
    /// each.
    fn portable_session_catalog() -> Catalog {
        fabro_llm::test_support::test_catalog_with_overlay(
            r#"
[providers.openai]
default_model = "gpt-5.6-sol"

[providers.openrouter]
default_model = "gpt-5.6-sol"
enabled = true

"#,
        )
    }

    #[test]
    fn canonical_session_model_uses_readiness_priority_and_explicit_pins() {
        let catalog = portable_session_catalog();
        let openai = lithos_llm::catalog::builtin::openai();
        let openrouter = ProviderId::new("openrouter");

        assert_eq!(
            canonical_session_model(
                &catalog,
                &std::collections::HashSet::from([openai.clone()]),
                Some("gpt-56-sol"),
                None,
            )
            .unwrap(),
            (openai.clone(), "gpt-5.6-sol".to_string())
        );
        assert_eq!(
            canonical_session_model(
                &catalog,
                &std::collections::HashSet::from([openrouter.clone()]),
                Some("gpt-56-sol"),
                None,
            )
            .unwrap(),
            (openrouter.clone(), "gpt-5.6-sol".to_string())
        );
        let both = std::collections::HashSet::from([openai.clone(), openrouter.clone()]);
        assert_eq!(
            canonical_session_model(&catalog, &both, Some("gpt-56-sol"), None).unwrap(),
            (openai, "gpt-5.6-sol".to_string())
        );
        assert_eq!(
            canonical_session_model(&catalog, &both, Some("gpt-56-sol"), Some(&openrouter),)
                .unwrap(),
            (openrouter.clone(), "gpt-5.6-sol".to_string())
        );
        assert_eq!(
            canonical_session_model(&catalog, &both, Some("openrouter:gpt-56-sol"), None,).unwrap(),
            (openrouter.clone(), "gpt-5.6-sol".to_string())
        );
        assert_eq!(
            canonical_session_model(&catalog, &both, Some("openrouter:openai/gpt-5.6-sol"), None,)
                .unwrap(),
            (openrouter, "gpt-5.6-sol".to_string())
        );
    }

    #[test]
    fn canonical_session_model_preserves_unknown_passthrough_on_selected_provider() {
        let catalog = portable_session_catalog();
        let openai = lithos_llm::catalog::builtin::openai();
        let openrouter = ProviderId::new("openrouter");
        let both = std::collections::HashSet::from([openai.clone(), openrouter.clone()]);

        assert_eq!(
            canonical_session_model(&catalog, &both, Some("future-model"), Some(&openrouter),)
                .unwrap(),
            (openrouter, "future-model".to_string())
        );
        assert_eq!(
            canonical_session_model(&catalog, &both, Some("future-model"), None).unwrap(),
            (openai, "future-model".to_string())
        );
    }

    /// A colon in a model ID does not make it provider-qualified. Ollama
    /// `name:tag` values and Bedrock ARNs must still reach the provider.
    #[test]
    fn canonical_session_model_passes_through_colon_bearing_model_ids() {
        let catalog = portable_session_catalog();
        let openai = lithos_llm::catalog::builtin::openai();
        let openrouter = ProviderId::new("openrouter");
        let both = std::collections::HashSet::from([openai.clone(), openrouter.clone()]);

        assert_eq!(
            canonical_session_model(
                &catalog,
                &both,
                Some("future-model:latest"),
                Some(&openrouter),
            )
            .unwrap(),
            (openrouter, "future-model:latest".to_string())
        );
        assert_eq!(
            canonical_session_model(&catalog, &both, Some("future-model:latest"), None).unwrap(),
            (openai, "future-model:latest".to_string())
        );
    }

    #[test]
    fn canonical_session_model_rejects_an_unavailable_explicit_provider() {
        let catalog = portable_session_catalog();
        let error = canonical_session_model(
            &catalog,
            &std::collections::HashSet::from([lithos_llm::catalog::builtin::openai()]),
            Some("gpt-56-sol"),
            Some(&ProviderId::new("openrouter")),
        )
        .unwrap_err();

        assert_eq!(error.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn canonical_session_model_normalizes_legacy_builtin_selector_before_qualification() {
        let catalog = portable_session_catalog();
        let openai = lithos_llm::catalog::builtin::openai();
        let openrouter = ProviderId::new("openrouter");
        let both = std::collections::HashSet::from([openai.clone(), openrouter.clone()]);

        assert_eq!(
            canonical_session_model(&catalog, &both, Some("openai/gpt-5.6-sol"), None,).unwrap(),
            (openai, "gpt-5.6-sol".to_string())
        );
        assert_eq!(
            canonical_session_model(
                &catalog,
                &both,
                Some("openai/gpt-5.6-sol"),
                Some(&openrouter),
            )
            .unwrap(),
            (openrouter.clone(), "gpt-5.6-sol".to_string())
        );
        assert_eq!(
            canonical_session_model(
                &catalog,
                &std::collections::HashSet::from([openrouter.clone()]),
                Some("openai/gpt-5.6-sol"),
                None,
            )
            .unwrap(),
            (openrouter, "gpt-5.6-sol".to_string())
        );
    }

    #[test]
    fn canonical_session_model_treats_colon_qualified_model_as_a_pin() {
        let catalog = portable_session_catalog();
        let openrouter = ProviderId::new("openrouter");

        assert_eq!(
            canonical_session_model(
                &catalog,
                &catalog.enabled_provider_ids().into_iter().collect(),
                Some("openrouter:gpt-56-sol"),
                None,
            )
            .unwrap(),
            (openrouter, "gpt-5.6-sol".to_string())
        );
    }

    #[test]
    fn canonical_session_model_rejects_conflicting_non_legacy_provider_pins() {
        let catalog = portable_session_catalog();
        let error = canonical_session_model(
            &catalog,
            &catalog.enabled_provider_ids().into_iter().collect(),
            Some("openrouter:gpt-56-sol"),
            Some(&lithos_llm::catalog::builtin::openai()),
        )
        .unwrap_err();

        assert_eq!(error.status(), StatusCode::BAD_REQUEST);
        assert!(
            error
                .into_response_entry()
                .detail
                .contains("conflicts with model reference provider")
        );
    }

    fn supervisor_request(model: Option<&str>) -> CreateSessionRequest {
        CreateSessionRequest {
            title:    None,
            model:    model.map(str::to_owned),
            provider: None,
        }
    }

    fn eligible_openai_only() -> std::collections::HashSet<ProviderId> {
        std::collections::HashSet::from([lithos_llm::catalog::builtin::openai()])
    }

    /// The creation resolution (work#1690): no request pin and no setting
    /// keeps the catalog default — today's behavior, unchanged.
    #[test]
    fn create_session_model_keeps_the_catalog_default_when_nothing_is_pinned() {
        let catalog = portable_session_catalog();
        let expected =
            canonical_session_model(&catalog, &eligible_openai_only(), None, None).unwrap();

        assert_eq!(
            create_session_model(
                &catalog,
                &eligible_openai_only(),
                &supervisor_request(None),
                None
            )
            .unwrap(),
            expected
        );
    }

    /// The setting pins the session model when the request names none;
    /// selectors resolve through the same canonical path as a request pin.
    #[test]
    fn create_session_model_pins_the_setting_when_the_request_names_no_model() {
        let catalog = portable_session_catalog();
        let openai = lithos_llm::catalog::builtin::openai();
        let openrouter = ProviderId::new("openrouter");

        assert_eq!(
            create_session_model(
                &catalog,
                &eligible_openai_only(),
                &supervisor_request(None),
                Some("gpt-56-sol"),
            )
            .unwrap(),
            (openai, "gpt-5.6-sol".to_string())
        );
        // A provider-qualified setting pins its provider too.
        assert_eq!(
            create_session_model(
                &catalog,
                &catalog.enabled_provider_ids().into_iter().collect(),
                &supervisor_request(None),
                Some("openrouter:gpt-56-sol"),
            )
            .unwrap(),
            (openrouter, "gpt-5.6-sol".to_string())
        );
    }

    /// An explicit request model wins over the setting; the request path
    /// keeps its passthrough policy untouched.
    #[test]
    fn create_session_model_prefers_the_request_pin_over_the_setting() {
        let catalog = portable_session_catalog();
        let openai = lithos_llm::catalog::builtin::openai();

        assert_eq!(
            create_session_model(
                &catalog,
                &eligible_openai_only(),
                &supervisor_request(Some("future-model")),
                Some("gpt-56-sol"),
            )
            .unwrap(),
            (openai, "future-model".to_string())
        );
    }

    /// The decided validation posture (work#1690): a setting naming an
    /// unknown model id fails creation with a teaching 400 that names the
    /// key, the offending value, and the models an eligible provider offers
    /// — the request path would have passed the same string through.
    #[test]
    fn create_session_model_rejects_an_unknown_setting_model_with_a_teaching_400() {
        let catalog = portable_session_catalog();
        let error = create_session_model(
            &catalog,
            &eligible_openai_only(),
            &supervisor_request(None),
            Some("future-model"),
        )
        .unwrap_err();
        let status = error.status();
        let detail = error.into_response_entry().detail;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(detail.contains("ask.supervisor_model"), "got: {detail}");
        assert!(detail.contains("future-model"), "got: {detail}");
        assert!(
            detail.contains("openai:gpt-5.6-sol"),
            "the teaching must list real alternatives: {detail}"
        );
    }

    /// A setting value that fails resolution otherwise (a provider name
    /// without a model id, or a known model with no eligible offering)
    /// still names the key it came from.
    #[test]
    fn create_session_model_names_the_key_when_the_setting_fails_resolution() {
        let catalog = portable_session_catalog();

        // A bare provider name is not a model id.
        let error = create_session_model(
            &catalog,
            &eligible_openai_only(),
            &supervisor_request(None),
            Some("openrouter"),
        )
        .unwrap_err();
        assert_eq!(error.status(), StatusCode::BAD_REQUEST);
        assert!(
            error
                .into_response_entry()
                .detail
                .contains("ask.supervisor_model")
        );

        // A known selector with no eligible offering.
        let error = create_session_model(
            &catalog,
            &std::collections::HashSet::new(),
            &supervisor_request(None),
            Some("gpt-56-sol"),
        )
        .unwrap_err();
        let status = error.status();
        let detail = error.into_response_entry().detail;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            detail.contains("ask.supervisor_model") && detail.contains("gpt-56-sol"),
            "got: {detail}"
        );
    }

    /// An empty setting value is a loud 400 naming the key, not a silent
    /// fallback to the catalog default.
    #[test]
    fn create_session_model_rejects_an_empty_setting_value() {
        let catalog = portable_session_catalog();
        let error = create_session_model(
            &catalog,
            &eligible_openai_only(),
            &supervisor_request(None),
            Some("   "),
        )
        .unwrap_err();
        let status = error.status();
        let detail = error.into_response_entry().detail;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            detail.contains("ask.supervisor_model") && detail.contains("empty"),
            "got: {detail}"
        );
    }
}

/// The runless door's `ask.supervisor_model` resolution (work#1690): the
/// setting pins the session model at creation, the request pin wins over
/// it, and an unset key keeps the catalog default. These tests build app
/// states with fixture settings and hit the doors directly; no model turns
/// run, so no twin is needed — client resolution is offline.
#[cfg(test)]
mod creation_default_tests {
    use std::sync::Arc;

    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use fabro_config::{RunLayer, ServerSettingsBuilder};
    use fabro_static::EnvVars;
    use tower::ServiceExt;

    use crate::server::AppState;
    use crate::test_support::{TestAppStateBuilder, build_test_router};

    /// A server whose `openai` provider holds a credential (so it is
    /// eligible) and whose settings carry the given `[ask]` TOML.
    fn state_with_ask(ask_toml: &str) -> Arc<AppState> {
        let settings = ServerSettingsBuilder::from_toml(&format!(
            r#"
_version = 1

[server.auth]
methods = ["dev-token"]

{ask_toml}
"#
        ))
        .expect("fixture settings should resolve");
        TestAppStateBuilder::new()
            .runtime_settings(settings, RunLayer::default())
            .vault_entries([(EnvVars::OPENAI_API_KEY, "test-openai-api-key".to_string())])
            .env_lookup(|name| {
                (name == EnvVars::OPENAI_API_KEY).then(|| "test-openai-api-key".to_string())
            })
            .build()
    }

    async fn post_session(
        app: &axum::Router,
        body: &serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/sessions")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json = serde_json::from_slice(&bytes).expect("the door answers with JSON");
        (status, json)
    }

    /// The setting pins the runless session's model at creation.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_runless_door_pins_ask_supervisor_model_at_creation() {
        let state = state_with_ask("[ask]\nsupervisor_model = \"gpt-5.6-terra\"");
        let app = build_test_router(Arc::clone(&state));

        let (status, created) = post_session(&app, &serde_json::json!({})).await;
        assert_eq!(status, StatusCode::CREATED, "got: {created}");
        assert_eq!(
            created["model"], "gpt-5.6-terra",
            "the setting pins the runless session's model: {created}"
        );
        assert_eq!(created["provider"], "openai", "got: {created}");
    }

    /// An unset key is today's behavior: the session resolves the same
    /// catalog default the AskFabro readiness door serves.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_runless_door_keeps_the_catalog_default_when_the_key_is_unset() {
        let state = state_with_ask("");
        let app = build_test_router(Arc::clone(&state));

        let expected = state
            .ask_fabro_readiness()
            .await
            .default_model
            .expect("the fixture server has an eligible default");
        let (status, created) = post_session(&app, &serde_json::json!({})).await;
        assert_eq!(status, StatusCode::CREATED, "got: {created}");
        assert_eq!(
            created["model"], expected,
            "an unset key keeps the catalog default: {created}"
        );
    }

    /// The explicit request pin wins over the setting.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_explicit_request_model_wins_over_the_setting() {
        let state = state_with_ask("[ask]\nsupervisor_model = \"gpt-5.6-terra\"");
        let app = build_test_router(Arc::clone(&state));

        let (status, created) =
            post_session(&app, &serde_json::json!({"model": "gpt-5.6-sol"})).await;
        assert_eq!(status, StatusCode::CREATED, "got: {created}");
        assert_eq!(
            created["model"], "gpt-5.6-sol",
            "the request pin wins over the setting: {created}"
        );
    }

    /// The decided validation posture: a setting naming an unknown model
    /// id fails creation with a teaching 400 naming the key — not on the
    /// operator's first message.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unknown_setting_model_yields_a_teaching_400_at_creation() {
        let state = state_with_ask("[ask]\nsupervisor_model = \"gpt-9-typo\"");
        let app = build_test_router(Arc::clone(&state));

        let (status, body) = post_session(&app, &serde_json::json!({})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "got: {body}");
        let detail = body["errors"][0]["detail"].as_str().unwrap_or_default();
        assert!(detail.contains("ask.supervisor_model"), "got: {detail}");
        assert!(detail.contains("gpt-9-typo"), "got: {detail}");
        assert!(
            detail.contains("openai:gpt-5.6-sol"),
            "the teaching lists real alternatives: {detail}"
        );
    }

    /// The `GET /settings` door serves the new namespace from the fixture
    /// settings.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_settings_door_serves_the_ask_namespace() {
        let state = state_with_ask("[ask]\nsupervisor_model = \"gpt-5.6-terra\"");
        let app = build_test_router(Arc::clone(&state));

        let response = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/settings")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let settings: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            settings["ask"]["supervisor_model"], "gpt-5.6-terra",
            "the settings door serves the ask namespace: {settings}"
        );
    }
}
