//! Sparse `[server]` settings layer definitions.

use std::collections::BTreeMap;

use fabro_types::SandboxProviderKind;
use fabro_types::settings::InterpString;
use fabro_types::settings::server::{
    GithubIntegrationStrategy, LogDestination, ObjectStoreProvider, ServerAuthMethod,
    WebhookStrategy,
};
use serde::{Deserialize, Serialize};

use super::LogFilter;
use super::combine::Combine;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, fabro_macros::Combine)]
#[serde(deny_unknown_fields)]
pub struct ServerLayer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listen:       Option<ServerListenLayer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api:          Option<ServerApiLayer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web:          Option<ServerWebLayer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth:         Option<ServerAuthLayer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox:      Option<ServerSandboxLayer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage:      Option<ServerStorageLayer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifacts:    Option<ServerArtifactsLayer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduler:    Option<ServerSchedulerLayer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retention:    Option<ServerRetentionLayer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_channel:  Option<ServerRunChannelLayer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logging:      Option<ServerLoggingLayer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integrations: Option<ServerIntegrationsLayer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flow_plane:   Option<ServerFlowPlaneLayer>,
}

/// `[server.listen]` — shared bind transport.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, tag = "type", rename_all = "lowercase")]
pub enum ServerListenLayer {
    Tcp {
        #[serde(default)]
        address: Option<InterpString>,
    },
    Unix {
        #[serde(default)]
        path: Option<String>,
    },
}

/// `[server.api]` — API surface settings.
///
/// `url` is an optional public URL; it is **not** derived from `server.listen`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerApiLayer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// `[server.web]` — web surface settings.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, fabro_macros::Combine)]
#[serde(deny_unknown_fields)]
pub struct ServerWebLayer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url:     Option<String>,
}

/// `[server.auth]` — cohesive server auth surface.
///
/// When absent or resolved to no enabled API or web auth configuration, the
/// default server startup posture is fail-closed. Demo and test helpers may
/// explicitly opt in to insecure configurations.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, fabro_macros::Combine)]
#[serde(deny_unknown_fields)]
pub struct ServerAuthLayer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub methods: Option<Vec<ServerAuthMethod>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github:  Option<ServerAuthGithubLayer>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerAuthGithubLayer {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_usernames: Vec<String>,
}

/// `[server.sandbox]` — server-owned sandbox provider policy.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, fabro_macros::Combine)]
#[serde(deny_unknown_fields)]
pub struct ServerSandboxLayer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub providers: Option<ServerSandboxProvidersLayer>,
}

/// `[server.sandbox.providers.<kind>]`, keyed by provider kind. Bundled
/// kinds carry only `enabled`; any other kind names a plugin executable.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ServerSandboxProvidersLayer {
    pub entries: BTreeMap<SandboxProviderKind, ServerSandboxProviderLayer>,
}

impl Combine for ServerSandboxProvidersLayer {
    fn combine(self, other: Self) -> Self {
        let mut combined = other.entries;
        for (kind, layer) in self.entries {
            let layer = match combined.remove(&kind) {
                Some(fallback) => layer.combine(fallback),
                None => layer,
            };
            combined.insert(kind, layer);
        }
        Self { entries: combined }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, fabro_macros::Combine)]
#[serde(deny_unknown_fields)]
pub struct ServerSandboxProviderLayer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled:     Option<bool>,
    /// Plugin executable path. Rejected for bundled kinds at resolve time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path:        Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256:      Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dev:         Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args:        Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env:         Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherit_env: Option<Vec<String>>,
}

/// `[server.storage]` — single managed local disk root.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, fabro_macros::Combine)]
#[serde(deny_unknown_fields)]
pub struct ServerStorageLayer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
}

/// `[server.artifacts]` — object-store-backed artifact storage.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, fabro_macros::Combine)]
#[serde(deny_unknown_fields)]
pub struct ServerArtifactsLayer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ObjectStoreProvider>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix:   Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local:    Option<ObjectStoreLocalLayer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub s3:       Option<ObjectStoreS3Layer>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObjectStoreLocalLayer {
    /// Overrides the default root, which otherwise falls back to
    /// `{server.storage.root}/objects/{domain}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObjectStoreS3Layer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bucket:     Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region:     Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint:   Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_style: Option<bool>,
}

/// `[server.scheduler]` — server-managed execution policy.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, fabro_macros::Combine)]
#[serde(deny_unknown_fields)]
pub struct ServerSchedulerLayer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent_runs: Option<usize>,
}

/// `[server.retention]` — the periodic sandbox reap (fabro-3377; fork).
/// The retired `max_run_age_days` key is tolerated and ignored so a
/// settings file written before ADR-0057 still loads (the migration
/// removes it with a backup; this keeps a hand-restored copy readable).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, fabro_macros::Combine)]
#[serde(deny_unknown_fields)]
pub struct ServerRetentionLayer {
    /// Retired with ADR-0057: read, ignored, never written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_run_age_days:           Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_sandbox_age_hours: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_brake_percent:         Option<u64>,
    /// The filesystem path the disk brake reads (work#2044): must host
    /// the docker data-root. Empty/unset resolves to the default `/`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_brake_path:            Option<String>,
}

/// `[server.run_channel]` — the per-run capability channel (ADR-0035,
/// fork): spawn toggle and the daemon-visible channel root directory.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, fabro_macros::Combine)]
#[serde(deny_unknown_fields)]
pub struct ServerRunChannelLayer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir:     Option<String>,
}

/// `[server.flow_plane]` — the deterministic flow plane's liveness
/// declaration (ADR-0061 decision 7, work#2170): the work reconciler's
/// pass-age verdict thresholds. Absent fields resolve to `None`, and
/// the server derives the engine default from its own constants (the
/// reconciler's pass interval and boot delay) — no prose copy here.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, fabro_macros::Combine)]
#[serde(deny_unknown_fields)]
pub struct ServerFlowPlaneLayer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stall_passes:  Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grace_minutes: Option<u64>,
}

/// `[server.logging]` — process-owned logging configuration for the server.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, fabro_macros::Combine)]
#[serde(deny_unknown_fields)]
pub struct ServerLoggingLayer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level:       Option<LogFilter>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination: Option<LogDestination>,
}

/// `[server.integrations.<provider>]` — cohesive integration surface for Slack
/// and git providers (GitHub App, webhooks, etc.).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, fabro_macros::Combine)]
#[serde(deny_unknown_fields)]
pub struct ServerIntegrationsLayer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github: Option<GithubIntegrationLayer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slack:  Option<SlackIntegrationLayer>,
}

/// `[server.integrations.github]` — GitHub App, credentials, and inbound
/// webhooks.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, fabro_macros::Combine)]
#[serde(deny_unknown_fields)]
pub struct GithubIntegrationLayer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled:   Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strategy:  Option<GithubIntegrationStrategy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_id:    Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug:      Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webhooks:  Option<IntegrationWebhooksLayer>,
}

/// `[server.integrations.slack]` — Slack workspace credentials and defaults.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, fabro_macros::Combine)]
#[serde(deny_unknown_fields)]
pub struct SlackIntegrationLayer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled:         Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_channel: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, fabro_macros::Combine)]
#[serde(deny_unknown_fields)]
pub struct IntegrationWebhooksLayer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strategy: Option<WebhookStrategy>,
}
