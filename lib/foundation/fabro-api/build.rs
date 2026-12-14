#![expect(
    clippy::disallowed_methods,
    reason = "build script: runs at compile time outside any runtime"
)]

use std::path::{Path, PathBuf};
use std::{env, fs};

use heck::ToSnakeCase;
use progenitor::{GenerationSettings, Generator, InterfaceStyle, TypeImpl};

/// Recursively convert OpenAPI 3.1 `type: "null"` patterns to 3.0 `nullable:
/// true`.
///
/// Handles two patterns:
/// - `oneOf: [{...}, {type: "null"}]` → the non-null schema with `nullable:
///   true`
/// - `type: [T1, ..., "null"]` → the remaining types with `nullable: true`
fn patch_nullable(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            // Pattern: oneOf with a {type: "null"} variant
            if let Some(one_of) = map.get_mut("oneOf") {
                if let Some(variants) = one_of.as_array_mut() {
                    let null_idx = variants.iter().position(|v| {
                        v.get("type").and_then(serde_json::Value::as_str) == Some("null")
                    });
                    if let Some(idx) = null_idx {
                        variants.remove(idx);
                        if variants.len() == 1 {
                            // Collapse single-variant oneOf into the schema itself
                            let mut inner = variants.remove(0);
                            if inner.get("$ref").is_some() {
                                inner = serde_json::json!({
                                    "allOf": [inner],
                                    "nullable": true,
                                });
                            } else {
                                inner
                                    .as_object_mut()
                                    .expect("oneOf collapse should leave an object schema")
                                    .insert("nullable".to_string(), serde_json::Value::Bool(true));
                            }
                            patch_nullable(&mut inner);
                            *value = inner;
                            return;
                        }
                        map.insert("nullable".to_string(), serde_json::Value::Bool(true));
                    }
                }
            }

            // Pattern: type array containing "null"
            let needs_nullable_from_type = map
                .get("type")
                .and_then(|v| v.as_array())
                .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("null")));
            if needs_nullable_from_type {
                if let Some(type_val) = map.get_mut("type") {
                    if let Some(arr) = type_val.as_array_mut() {
                        arr.retain(|v| v.as_str() != Some("null"));
                        if arr.len() == 1 {
                            *type_val = arr.remove(0);
                        }
                    }
                }
                map.insert("nullable".to_string(), serde_json::Value::Bool(true));
            }

            for v in map.values_mut() {
                patch_nullable(v);
            }
        }
        serde_json::Value::Array(arr) => {
            for v in arr {
                patch_nullable(v);
            }
        }
        _ => {}
    }
}

/// Progenitor currently panics when an operation advertises more than one
/// request-body media type.
///
/// Keep the source OpenAPI spec accurate for docs, but collapse the
/// generated-client view down to a single preferred media type so code
/// generation can proceed.
fn patch_codegen_request_body_media_types(value: &mut serde_json::Value) {
    let Some(paths) = value
        .get_mut("paths")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return;
    };

    for path_item in paths.values_mut() {
        let Some(item) = path_item.as_object_mut() else {
            continue;
        };

        for method in ["get", "put", "post", "delete", "patch"] {
            let Some(operation) = item
                .get_mut(method)
                .and_then(serde_json::Value::as_object_mut)
            else {
                continue;
            };
            let Some(content) = operation
                .get_mut("requestBody")
                .and_then(|request_body| request_body.get_mut("content"))
                .and_then(serde_json::Value::as_object_mut)
            else {
                continue;
            };
            if content.len() <= 1 {
                continue;
            }

            let preferred = content
                .get("application/octet-stream")
                .cloned()
                .map(|value| ("application/octet-stream".to_string(), value))
                .or_else(|| {
                    content
                        .iter()
                        .next()
                        .map(|(key, value)| (key.clone(), value.clone()))
                });
            if let Some((key, value)) = preferred {
                content.clear();
                content.insert(key, value);
            }
        }
    }
}

/// Progenitor currently panics when an operation advertises a typed success
/// response alongside a no-content success response. Keep the source spec
/// accurate for docs and other generators, but preserve the existing Rust
/// client shape for `DELETE /runs/{id}`: success with no body.
fn patch_codegen_delete_run_responses(value: &mut serde_json::Value) {
    let Some(responses) = value
        .get_mut("paths")
        .and_then(|paths| paths.get_mut("/api/v1/runs/{id}"))
        .and_then(|path| path.get_mut("delete"))
        .and_then(|operation| operation.get_mut("responses"))
        .and_then(serde_json::Value::as_object_mut)
    else {
        return;
    };
    responses.remove("200");
}

/// Every operation the spec declares must survive into the generated
/// client. A stale fabro-api build-script unit — transplanted across
/// worktrees by the shared-target warm pool (work#1885) — silently DROPS
/// operations from the codegen, and the break surfaced only as E0422s in
/// fabro-client when a downstream crate compiled last. After generation,
/// assert each operationId appears as its generated snake_case method
/// and refuse the build naming the missing ones.
fn assert_generated_operations(spec: &openapiv3::OpenAPI, generated: &str) {
    let mut missing: Vec<String> = Vec::new();
    for (path, method, operation) in spec.operations() {
        let Some(operation_id) = operation.operation_id.as_deref() else {
            panic!(
                "{method} {path} declares no operationId; the codegen \
                 completeness net keys on operationIds — give the operation \
                 an id in the spec"
            );
        };
        let method_name = operation_id.to_snake_case();
        if !generated.contains(&format!("fn {method_name}(")) {
            missing.push(method_name);
        }
    }
    if !missing.is_empty() {
        panic!(
            "the generated fabro-api client is missing operation methods the \
             spec declares: {}; a stale build-script unit silently drops \
             codegen operations (work#1885) — the build is refused here so \
             the break never surfaces as missing-client errors downstream",
            missing.join(", ")
        );
    }
}

fn spec_path_from_manifest_dir(manifest_dir: &Path) -> PathBuf {
    manifest_dir
        .ancestors()
        .nth(3)
        .expect("fabro-api manifest dir should be nested under <repo>/lib/foundation/fabro-api")
        .join("docs/public/api-reference/fabro-api.yaml")
}

fn main() {
    let manifest_dir = env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .expect("CARGO_MANIFEST_DIR should be set for build scripts");
    let spec_path = spec_path_from_manifest_dir(&manifest_dir);

    println!("cargo::rerun-if-changed={}", spec_path.display());

    let spec_text = fs::read_to_string(&spec_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", spec_path.display()));
    let mut spec_value: serde_json::Value =
        serde_yaml::from_str(&spec_text).unwrap_or_else(|e| panic!("failed to parse YAML: {e}"));

    // TODO: Remove 3.1→3.0 patch when progenitor supports OpenAPI 3.1.
    // Progenitor only supports OpenAPI 3.0.x; our spec uses 3.1.0 but doesn't
    // rely on any 3.1-only features that affect codegen.
    spec_value["openapi"] = serde_json::Value::String("3.0.3".to_string());
    patch_nullable(&mut spec_value);
    patch_codegen_request_body_media_types(&mut spec_value);
    patch_codegen_delete_run_responses(&mut spec_value);

    let spec: openapiv3::OpenAPI =
        serde_json::from_value(spec_value).expect("failed to deserialize OpenAPI spec");

    let mut settings = GenerationSettings::default();
    settings.with_interface(InterfaceStyle::Builder);
    let replacements: &[(&str, &str, &[TypeImpl])] = &[
        ("RunStatus", "fabro_types::status::RunStatus", &[]),
        ("PendingReason", "fabro_types::status::PendingReason", &[]),
        ("SuccessReason", "fabro_types::status::SuccessReason", &[]),
        ("FailureReason", "fabro_types::status::FailureReason", &[]),
        ("FailureCategory", "fabro_types::FailureCategory", &[]),
        ("FailureSignature", "fabro_types::FailureSignature", &[]),
        ("FailureDetail", "fabro_types::FailureDetail", &[]),
        ("RunFailure", "fabro_types::RunFailure", &[]),
        ("BlockedReason", "fabro_types::status::BlockedReason", &[]),
        (
            "RunControlAction",
            "fabro_types::status::RunControlAction",
            &[],
        ),
        ("Run", "fabro_types::Run", &[]),
        // The deletion blockers on the wire (ADR-0057, work#2120): the
        // shared product vocabulary the summary field and the delete
        // refusal's meta reuse — each blocker as its detail (code,
        // meaning, and open_linked_items' concrete items).
        ("DeletionBlocker", "fabro_types::DeletionBlockerDetail", &[]),
        // The queue's acceptance fold (denkhaus/work#2127, work#1555): the
        // wire enum IS fabro-work's AcceptanceState — replaced instead of
        // generated, so a new state is a one-file change plus regen (no
        // identity bridge in the server).
        ("RunQueueEntryAcceptance", "fabro_work::AcceptanceState", &[
        ]),
        // The observation feed's state (denkhaus/work#2127): the wire enum
        // IS fabro-store's ObservationState — replaced instead of
        // generated, deleting the server's identity bridge.
        (
            "GlobalObservationState",
            "fabro_store::platform_records::ObservationState",
            &[],
        ),
        ("RunApproval", "fabro_types::RunApproval", &[]),
        ("RunApprovalState", "fabro_types::RunApprovalState", &[]),
        ("RunRunnableSource", "fabro_types::RunRunnableSource", &[]),
        ("RunSize", "fabro_types::RunSize", &[]),
        ("DiffSummary", "fabro_types::DiffSummary", &[]),
        ("RepositoryRef", "fabro_types::RepositoryRef", &[]),
        ("WorkflowSettings", "fabro_types::WorkflowSettings", &[]),
        // Run-level GitHub integration settings reuse the canonical resolved
        // types instead of generating parallel API DTOs; the wire shape is
        // identical (InterpString serializes as its source string).
        (
            "RunIntegrationsSettings",
            "fabro_types::settings::run::RunIntegrationsSettings",
            &[],
        ),
        (
            "RunIntegrationsGithubSettings",
            "fabro_types::settings::run::RunIntegrationsGithubSettings",
            &[],
        ),
        ("ServerSettings", "fabro_types::ServerSettings", &[]),
        ("AskNamespace", "fabro_types::settings::AskNamespace", &[]),
        (
            "ServerNamespace",
            "fabro_types::settings::ServerNamespace",
            &[],
        ),
        (
            "ServerListenSettings",
            "fabro_types::settings::server::ServerListenSettings",
            &[],
        ),
        (
            "ServerApiSettings",
            "fabro_types::settings::server::ServerApiSettings",
            &[],
        ),
        (
            "ServerWebSettings",
            "fabro_types::settings::server::ServerWebSettings",
            &[],
        ),
        (
            "ServerAuthSettings",
            "fabro_types::settings::server::ServerAuthSettings",
            &[],
        ),
        (
            "ServerAuthMethod",
            "fabro_types::settings::server::ServerAuthMethod",
            &[],
        ),
        (
            "ServerAuthGithubSettings",
            "fabro_types::settings::server::ServerAuthGithubSettings",
            &[],
        ),
        (
            "RunModelSettings",
            "fabro_types::settings::run::RunModelSettings",
            &[],
        ),
        (
            "RunModelControls",
            "fabro_types::settings::run::RunModelControls",
            &[],
        ),
        (
            "ServerSandboxSettings",
            "fabro_types::settings::server::ServerSandboxSettings",
            &[],
        ),
        (
            "ServerSandboxProvidersSettings",
            "fabro_types::settings::server::ServerSandboxProvidersSettings",
            &[],
        ),
        (
            "ServerSandboxProviderSettings",
            "fabro_types::settings::server::ServerSandboxProviderSettings",
            &[],
        ),
        (
            "SandboxPluginSettings",
            "fabro_types::settings::server::SandboxPluginSettings",
            &[],
        ),
        (
            "ServerStorageSettings",
            "fabro_types::settings::server::ServerStorageSettings",
            &[],
        ),
        (
            "ServerArtifactsSettings",
            "fabro_types::settings::server::ServerArtifactsSettings",
            &[],
        ),
        (
            "ObjectStoreSettings",
            "fabro_types::settings::server::ObjectStoreSettings",
            &[],
        ),
        (
            "ServerSchedulerSettings",
            "fabro_types::settings::server::ServerSchedulerSettings",
            &[],
        ),
        (
            "ServerLoggingSettings",
            "fabro_types::settings::server::ServerLoggingSettings",
            &[],
        ),
        (
            "LogDestination",
            "fabro_types::settings::server::LogDestination",
            &[],
        ),
        (
            "ServerIntegrationsSettings",
            "fabro_types::settings::server::ServerIntegrationsSettings",
            &[],
        ),
        (
            "GithubIntegrationSettings",
            "fabro_types::settings::server::GithubIntegrationSettings",
            &[],
        ),
        (
            "GithubIntegrationStrategy",
            "fabro_types::settings::server::GithubIntegrationStrategy",
            &[],
        ),
        (
            "SlackIntegrationSettings",
            "fabro_types::settings::server::SlackIntegrationSettings",
            &[],
        ),
        (
            "IntegrationWebhooksSettings",
            "fabro_types::settings::server::IntegrationWebhooksSettings",
            &[],
        ),
        (
            "WebhookStrategy",
            "fabro_types::settings::server::WebhookStrategy",
            &[],
        ),
        ("AuthMethod", "fabro_types::AuthMethod", &[]),
        ("IdpIdentity", "fabro_types::IdpIdentity", &[]),
        (
            "RunClientProvenance",
            "fabro_types::RunClientProvenance",
            &[],
        ),
        ("RunProvenance", "fabro_types::RunProvenance", &[]),
        (
            "RunServerProvenance",
            "fabro_types::RunServerProvenance",
            &[],
        ),
        ("Principal", "fabro_types::Principal", &[]),
        ("PrincipalUser", "fabro_types::UserPrincipal", &[]),
        ("SystemActorKind", "fabro_types::SystemActorKind", &[]),
        ("QuestionType", "fabro_types::QuestionType", &[]),
        ("StageCompletion", "fabro_types::StageCompletion", &[]),
        ("Conclusion", "fabro_types::Conclusion", &[]),
        ("StageOutcome", "fabro_types::StageOutcome", &[]),
        ("StageId", "fabro_types::StageId", &[]),
        ("ParallelBranchId", "fabro_types::ParallelBranchId", &[]),
        ("StageHandler", "fabro_types::StageHandler", &[]),
        ("StageState", "fabro_types::StageState", &[]),
        ("CommandTermination", "fabro_types::CommandTermination", &[]),
        ("StageModelUsage", "fabro_types::StageModelUsage", &[]),
        (
            "ParallelBranchResult",
            "fabro_types::ParallelBranchResult",
            &[],
        ),
        ("StageProjection", "fabro_types::StageProjection", &[]),
        ("ModelUsage", "fabro_types::ModelUsage", &[]),
        (
            "StageInferenceProjection",
            "fabro_types::StageInferenceProjection",
            &[],
        ),
        (
            "StageToolBatchProjection",
            "fabro_types::StageToolBatchProjection",
            &[],
        ),
        ("LlmOutputKind", "fabro_types::LlmOutputKind", &[]),
        ("PermissionLevel", "fabro_types::PermissionLevel", &[]),
        (
            "AgentSessionActivatedProps",
            "fabro_types::AgentSessionActivatedProps",
            &[],
        ),
        ("TodoListProjection", "fabro_types::TodoListProjection", &[]),
        ("SkillSummary", "fabro_types::SkillSummary", &[]),
        (
            "SkillActivationSource",
            "fabro_types::SkillActivationSource",
            &[],
        ),
        ("ToolSummary", "fabro_types::ToolSummary", &[]),
        ("ToolSource", "fabro_types::ToolSource", &[]),
        ("ToolCategory", "fabro_types::ToolCategory", &[]),
        ("AgentEventProps", "fabro_types::AgentEventProps", &[]),
        (
            "AgentToolsAvailableProps",
            "fabro_types::AgentToolsAvailableProps",
            &[],
        ),
        // Pebble's own fold of a stage's agent events, embedded in
        // `StageProjection.agent`. Every nested type is pebble's; the schema
        // names carry an `AgentSession` prefix where fabro already has a
        // schema of the same name for its own projection.
        (
            "AgentSessionProjection",
            "pebble_coding_agent::projection::SessionProjection",
            &[],
        ),
        (
            "AgentSessionActivity",
            "pebble_coding_agent::projection::SessionActivity",
            &[],
        ),
        (
            "AgentSessionRoute",
            "pebble_coding_agent::projection::RouteProjection",
            &[],
        ),
        (
            "AgentSessionDescendantAccount",
            "pebble_coding_agent::projection::DescendantAccount",
            &[],
        ),
        (
            "AgentSessionToolActivity",
            "pebble_coding_agent::projection::ToolActivity",
            &[],
        ),
        (
            "AgentSessionSubagentCounts",
            "pebble_coding_agent::projection::SubagentCounts",
            &[],
        ),
        (
            "AgentSessionMcpServer",
            "pebble_coding_agent::projection::McpServerProjection",
            &[],
        ),
        (
            "AgentSessionSkills",
            "pebble_coding_agent::projection::SkillsProjection",
            &[],
        ),
        (
            "AgentSessionActivatedSkill",
            "pebble_coding_agent::projection::ActivatedSkill",
            &[],
        ),
        (
            "AgentSessionSubagent",
            "pebble_coding_agent::projection::SubagentProjection",
            &[],
        ),
        (
            "AgentSessionSubagentStatus",
            "pebble_coding_agent::projection::SubagentStatus",
            &[],
        ),
        (
            "AgentSessionCompaction",
            "pebble_coding_agent::projection::CompactionProjection",
            &[],
        ),
        (
            "AgentSessionRouteFailover",
            "pebble_coding_agent::projection::RouteFailoverProjection",
            &[],
        ),
        (
            "AgentSessionFailoverStop",
            "pebble_coding_agent::projection::FailoverStopProjection",
            &[],
        ),
        (
            "AgentSessionPromptDelta",
            "pebble_coding_agent::projection::PromptDelta",
            &[],
        ),
        (
            "McpToolSummary",
            "pebble_coding_agent::events::McpToolSummary",
            &[],
        ),
        (
            "CompactionReason",
            "pebble_coding_agent::events::CompactionReason",
            &[],
        ),
        (
            "FailoverContinuation",
            "pebble_coding_agent::events::FailoverContinuation",
            &[],
        ),
        (
            "FailoverStop",
            "pebble_coding_agent::events::FailoverStop",
            &[],
        ),
        (
            "AgentErrorData",
            "pebble_coding_agent::events::ErrorData",
            &[],
        ),
        (
            "AgentErrorKind",
            "pebble_coding_agent::events::ErrorKind",
            &[],
        ),
        ("LlmErrorKind", "lithos_llm::types::ErrorKind", &[]),
        (
            "LlmRetryClassification",
            "lithos_llm::types::RetryClassification",
            &[],
        ),
        (
            "McpHttpProtocol",
            "fabro_types::settings::run::McpHttpProtocol",
            &[],
        ),
        (
            "McpTransport",
            "fabro_types::settings::run::McpTransport",
            &[],
        ),
        ("McpTransportView", "fabro_types::McpTransportView", &[]),
        ("StageContextWindow", "fabro_types::StageContextWindow", &[]),
        (
            "ContextWindowSnapshot",
            "fabro_types::ContextWindowSnapshot",
            &[],
        ),
        (
            "ContextWindowBreakdownItem",
            "fabro_types::ContextWindowBreakdownItem",
            &[],
        ),
        (
            "ContextWindowCategory",
            "fabro_types::ContextWindowCategory",
            &[],
        ),
        (
            "ContextWindowCountMethod",
            "fabro_types::ContextWindowCountMethod",
            &[],
        ),
        (
            "ContextWindowStaleness",
            "fabro_types::ContextWindowStaleness",
            &[],
        ),
        (
            "StageContextWindowUnavailableReason",
            "fabro_types::StageContextWindowUnavailableReason",
            &[],
        ),
        (
            "ContextWindowWarning",
            "fabro_types::ContextWindowWarning",
            &[],
        ),
        ("SecretMetadata", "fabro_types::SecretMetadata", &[]),
        ("Variable", "fabro_types::Variable", &[]),
        (
            "VariableListResponse",
            "fabro_types::VariableListResponse",
            &[],
        ),
        (
            "CreateVariableRequest",
            "fabro_types::CreateVariableRequest",
            &[],
        ),
        (
            "UpdateVariableRequest",
            "fabro_types::UpdateVariableRequest",
            &[],
        ),
        ("InterviewOption", "fabro_types::InterviewOption", &[]),
        ("ReviewTarget", "fabro_types::ReviewTarget", &[]),
        ("ReviewTargetKind", "fabro_types::ReviewTargetKind", &[]),
        (
            "InterviewQuestionRecord",
            "fabro_types::InterviewQuestionRecord",
            &[],
        ),
        (
            "PendingInterviewRecord",
            "fabro_types::PendingInterviewRecord",
            &[],
        ),
        ("TokenCounts", "lithos_llm::types::TokenCounts", &[]),
        ("Usage", "lithos_llm::types::Usage", &[]),
        ("UsageModelRef", "fabro_types::ModelRef", &[]),
        ("Speed", "lithos_llm::types::Speed", &[]),
        ("ExecOutputTail", "fabro_types::ExecOutputTail", &[]),
        ("StageTiming", "fabro_types::StageTiming", &[]),
        ("RunTiming", "fabro_types::RunTiming", &[]),
        ("ProviderId", "lithos_llm::catalog::ProviderId", &[]),
        ("ModelHandle", "lithos_llm::catalog::ModelHandle", &[]),
        ("Model", "fabro_types::Model", &[]),
        ("Provider", "fabro_types::Provider", &[]),
        ("ModelLimits", "fabro_types::ModelLimits", &[]),
        ("ReasoningEffort", "lithos_llm::types::ReasoningEffort", &[]),
        ("ModelFeatures", "fabro_types::ModelFeatures", &[]),
        ("ModelControls", "fabro_types::ModelControls", &[]),
        ("ModelCosts", "fabro_types::ModelCosts", &[]),
        ("ModelTestMode", "fabro_types::ModelTestMode", &[]),
        ("RunProjection", "fabro_types::RunProjection", &[]),
        (
            "OrchestrationVerdict",
            "fabro_types::OrchestrationVerdict",
            &[],
        ),
        // The queue's verdict columns (denkhaus/work#2235): the ONE wire
        // fold of an orchestration verdict onto a queue column — the
        // queried-field echo and both field-named columns share the
        // schema and this type, so adding a verdict variant is one
        // schema edit plus the single exhaustive From impl.
        (
            "RunOrchestrationVerdict",
            "fabro_types::RunOrchestrationVerdict",
            &[],
        ),
        ("OrchestrationField", "fabro_types::OrchestrationField", &[]),
        (
            "RunObservationCategory",
            "fabro_types::ObservationCategory",
            &[],
        ),
        ("PairId", "fabro_types::PairId", &[]),
        ("PairMessageId", "fabro_types::PairMessageId", &[]),
        ("PairStatus", "fabro_types::PairStatus", &[]),
        ("PairTarget", "fabro_types::PairTarget", &[]),
        ("PairRecord", "fabro_types::PairRecord", &[]),
        (
            "RunPairStatusResponse",
            "fabro_types::RunPairStatusResponse",
            &[],
        ),
        ("PairStartRequest", "fabro_types::PairStartRequest", &[]),
        ("PairMessageRequest", "fabro_types::PairMessageRequest", &[]),
        ("PairMessageRecord", "fabro_types::PairMessageRecord", &[]),
        (
            "PairTranscriptResponse",
            "fabro_types::PairTranscriptResponse",
            &[],
        ),
        (
            "PairTranscriptEntry",
            "fabro_types::PairTranscriptEntry",
            &[],
        ),
        ("SessionEvent", "fabro_types::SessionEvent", &[]),
        ("RunStreamItem", "fabro_types::RunStreamItem", &[]),
        ("RunStreamItemKind", "fabro_types::RunStreamItemKind", &[]),
        ("PetriAdmission", "fabro_types::PetriAdmission", &[]),
        ("PetriGraphRef", "fabro_types::PetriGraphRef", &[]),
        ("RunGraph", "fabro_types::RunGraph", &[]),
        ("RunGraphNode", "fabro_types::RunGraphNode", &[]),
        ("RunGraphEdge", "fabro_types::RunGraphEdge", &[]),
        ("PullRequest", "fabro_types::PullRequest", &[]),
        ("PullRequestLink", "fabro_types::PullRequestLink", &[]),
        ("PullRequestState", "fabro_types::PullRequestState", &[]),
        (
            "PullRequestCreationId",
            "fabro_types::PullRequestCreationId",
            &[],
        ),
        (
            "PullRequestCreationStatus",
            "fabro_types::PullRequestCreationStatus",
            &[],
        ),
        (
            "PullRequestCreation",
            "fabro_types::PullRequestCreation",
            &[],
        ),
        ("PullRequestDetails", "fabro_types::PullRequestDetails", &[]),
        ("PullRequestMeta", "fabro_types::PullRequestMeta", &[]),
        (
            "PullRequestResponse",
            "fabro_types::PullRequestResponse",
            &[],
        ),
        (
            "PullRequestDetailsStatus",
            "fabro_types::PullRequestDetailsStatus",
            &[],
        ),
        (
            "PullRequestDetailsUnavailableReason",
            "fabro_types::PullRequestDetailsUnavailableReason",
            &[],
        ),
        ("RunSandboxRuntime", "fabro_types::RunSandboxRuntime", &[]),
        ("RunSandboxKind", "fabro_types::RunSandboxKind", &[]),
        ("RunSandboxPlan", "fabro_types::RunSandboxPlan", &[]),
        ("RunSandboxInstance", "fabro_types::RunSandboxInstance", &[]),
        ("RunSandboxFailure", "fabro_types::RunSandboxFailure", &[]),
        ("PullRequestUser", "fabro_types::PullRequestUser", &[]),
        ("PullRequestRef", "fabro_types::PullRequestRef", &[]),
        (
            "MergeMethod",
            "fabro_types::settings::run::MergeStrategy",
            &[],
        ),
        ("SecretType", "fabro_types::SecretType", &[]),
        ("DiffStats", "fabro_types::DiffStats", &[]),
        ("DirtyStatus", "fabro_types::DirtyStatus", &[]),
        ("GitContext", "fabro_types::GitContext", &[]),
        (
            "SandboxProviderKind",
            "fabro_types::SandboxProviderKind",
            &[],
        ),
        (
            "SystemIntegrationsResponse",
            "fabro_types::SystemIntegrationsResponse",
            &[],
        ),
        (
            "SystemIntegrationStatus",
            "fabro_types::SystemIntegrationStatus",
            &[],
        ),
        (
            "IntegrationProvider",
            "fabro_types::IntegrationProvider",
            &[],
        ),
        ("IntegrationStatus", "fabro_types::IntegrationStatus", &[]),
        (
            "IntegrationConnectionStatus",
            "fabro_types::IntegrationConnectionStatus",
            &[],
        ),
        (
            "IntegrationConnectionKind",
            "fabro_types::IntegrationConnectionKind",
            &[],
        ),
        (
            "IntegrationConnectionState",
            "fabro_types::IntegrationConnectionState",
            &[],
        ),
        ("RunSandbox", "fabro_types::RunSandbox", &[]),
        ("SandboxDetails", "fabro_types::SandboxDetails", &[]),
        ("SandboxInfo", "fabro_types::SandboxInfo", &[]),
        (
            "SandboxProviderLookupError",
            "fabro_types::SandboxProviderLookupError",
            &[],
        ),
        ("SandboxListMeta", "fabro_types::SandboxListMeta", &[]),
        (
            "SandboxListResponse",
            "fabro_types::SandboxListResponse",
            &[],
        ),
        // A sandbox's status is the sandbox driver's own type: the API reuses
        // it and the types it carries rather than projecting them.
        ("SandboxStatus", "sandbox_driver::SandboxStatus", &[]),
        ("SandboxState", "sandbox_driver::SandboxState", &[]),
        ("SandboxResources", "sandbox_driver::Resources", &[]),
        ("SandboxNetworkPolicy", "sandbox_driver::NetworkPolicy", &[]),
        ("SandboxKind", "sandbox_driver::SandboxKind", &[]),
        (
            "SandboxWorkspaceOwnership",
            "sandbox_driver::WorkspaceOwnership",
            &[],
        ),
        ("SandboxService", "fabro_types::SandboxService", &[]),
        (
            "SandboxServiceListResponse",
            "fabro_types::SandboxServiceListResponse",
            &[],
        ),
        ("AskFabro", "fabro_types::AskFabro", &[]),
        ("Automation", "fabro_automation::Automation", &[]),
        (
            "AutomationGitWorkflowSource",
            "fabro_types::GitRunTarget",
            &[],
        ),
        ("AutomationRef", "fabro_types::AutomationRef", &[]),
        (
            "AutomationTrigger",
            "fabro_automation::AutomationTrigger",
            &[],
        ),
        (
            "CreateAutomationRequest",
            "fabro_automation::AutomationDraft",
            &[],
        ),
        (
            "ReplaceAutomationRequest",
            "fabro_automation::AutomationReplace",
            &[],
        ),
        // Fork (fabro-b869 step 5b): the provider-window read model rides
        // the domain types, so gate bookkeeping, the stored trigger and the
        // API output cannot drift into parallel shapes.
        // Fork (fabro-3d97): the breaker read model rides the domain type
        // like the window facts, so the scheduler's bookkeeping and the API
        // output cannot drift into parallel shapes.
        (
            "AutomationScheduleBreakerState",
            "fabro_automation::ScheduleBreakerState",
            &[],
        ),
        (
            "AutomationProviderWindowState",
            "fabro_automation::ProviderWindowState",
            &[],
        ),
        (
            "AutomationProviderWindowFact",
            "fabro_automation::ProviderWindowFact",
            &[],
        ),
        // Fork (denkhaus/work#1716): the skip record rides the domain
        // types, so the scheduler's bookkeeping and the API output cannot
        // drift into parallel shapes.
        (
            "AutomationScheduleSkipState",
            "fabro_automation::ScheduleSkipState",
            &[],
        ),
        (
            "AutomationScheduleSkipReason",
            "fabro_automation::ScheduleSkipReason",
            &[],
        ),
        // denkhaus/work#1459: the quiet-cause verdict rides the domain
        // enum, so the door's classification and the API output cannot
        // drift into parallel shapes.
        ("AutomationQuietCause", "fabro_automation::QuietCause", &[]),
        // denkhaus/work#1931: the derived health state and the declared
        // health policy ride the domain types, so the health door's
        // evaluation and the API output cannot drift into parallel
        // shapes.
        (
            "AutomationScheduleHealth",
            "fabro_automation::ScheduleHealth",
            &[],
        ),
        (
            "AutomationScheduleHealthPolicy",
            "fabro_automation::ScheduleHealthPolicy",
            &[],
        ),
        // Fork (fabro-0611, b869 step 3): the admission-derived model
        // providers ride the domain type, so the gate's stored fallback and
        // the API output cannot drift into parallel shapes.
        (
            "AutomationModelProvider",
            "fabro_automation::ModelProviderRequirement",
            &[],
        ),
        // MCP server catalog wire types reuse the domain model rather than
        // generating parallel DTOs. The integer formats in the spec generate as
        // `i64`/`i32`, but the domain types use `u64`/`u16`; the replacements
        // ensure the signed widths never leak into the public client.
        // (`McpTransport`/`McpTransportView`/`McpHttpProtocol` are mapped above.)
        //
        // Read responses use the value-omitting `McpServerView`/`McpTransportView`
        // projection (env/header values are never returned); write requests carry
        // the full transport, so they reuse the draft/replace domain types.
        ("McpServer", "fabro_types::McpServerView", &[]),
        ("CreateMcpServerRequest", "fabro_types::McpServerDraft", &[]),
        (
            "ReplaceMcpServerRequest",
            "fabro_types::McpServerReplace",
            &[],
        ),
        ("Environment", "fabro_environment::Environment", &[]),
        ("SessionId", "fabro_types::SessionId", &[]),
        ("TurnId", "fabro_types::TurnId", &[]),
        ("SessionStatus", "fabro_types::SessionStatus", &[]),
        ("SessionTurn", "fabro_types::SessionTurn", &[]),
        ("AskFabroCapability", "fabro_types::AskFabroCapability", &[]),
        (
            "SetSessionCapabilityRequest",
            "fabro_types::SetSessionCapabilityRequest",
            &[],
        ),
        ("RunSessionMetadata", "fabro_types::RunSessionMetadata", &[]),
        ("SessionSummary", "fabro_types::SessionSummary", &[]),
        ("SessionDetail", "fabro_types::SessionDetail", &[]),
        ("SessionTranscript", "fabro_types::SessionTranscript", &[]),
        (
            "SessionTranscriptMessage",
            "fabro_types::SessionTranscriptMessage",
            &[],
        ),
        (
            "SessionTranscriptRole",
            "fabro_types::SessionTranscriptRole",
            &[],
        ),
        (
            "SessionTranscriptToolCalls",
            "fabro_types::SessionTranscriptToolCalls",
            &[],
        ),
        (
            "SessionTranscriptBudget",
            "fabro_types::SessionTranscriptBudget",
            &[],
        ),
        ("ReasoningOutput", "lithos_llm::types::ReasoningOutput", &[]),
        ("CompletionMessage", "lithos_llm::types::Message", &[]),
        (
            "CompletionContentPart",
            "lithos_llm::types::ContentPart",
            &[],
        ),
        (
            "CompletionToolDefinition",
            "lithos_llm::types::ToolDefinition",
            &[],
        ),
        (
            "CompletionToolDefinitionKind",
            "lithos_llm::types::ToolDefinitionKind",
            &[],
        ),
        ("CompletionToolChoice", "lithos_llm::types::ToolChoice", &[]),
        (
            "CompletionResponseFormat",
            "lithos_llm::types::ResponseFormat",
            &[],
        ),
        ("Cost", "lithos_llm::types::Cost", &[]),
        ("WorkflowVersion", "fabro_types::WorkflowVersion", &[]),
        ("RunIntent", "fabro_types::RunIntent", &[]),
        ("RunIntentArgs", "fabro_types::RunIntentArgs", &[]),
        ("RunTarget", "fabro_types::RunTarget", &[]),
        ("GitRunTarget", "fabro_types::GitRunTarget", &[]),
        ("WorkflowPath", "fabro_types::WorkflowPath", &[]),
        ("WorkflowVersionId", "fabro_types::WorkflowVersionId", &[]),
        ("BlobHash", "fabro_types::BlobHash", &[]),
        ("CostSource", "lithos_llm::types::CostSource", &[]),
        ("WorkItemComment", "fabro_types::WorkItemComment", &[]),
        ("ObservationRef", "fabro_types::ObservationRef", &[]),
    ];
    // The table must keep one entry per schema name. Typify honors the LAST
    // `with_replacement` for a name, so a duplicate silently shadows the
    // earlier entry (work#1461: trailing stale entries shadowed the working
    // `sandbox_driver::` sandbox replacements). Fail the build instead.
    let mut seen = std::collections::HashSet::new();
    let mut duplicates: Vec<&str> = Vec::new();
    for (name, _, _) in replacements {
        if !seen.insert(*name) && !duplicates.contains(name) {
            duplicates.push(name);
        }
    }
    if !duplicates.is_empty() {
        panic!(
            "duplicate with_replacement keys in the OpenAPI type-replacement table: {}; \
             typify honors the last entry for a schema name, so a later duplicate \
             silently shadows the earlier one — keep exactly one entry per schema name",
            duplicates.join(", ")
        );
    }
    for (name, path, impls) in replacements {
        settings.with_replacement(*name, *path, impls.iter().copied());
    }

    let mut generator = Generator::new(&settings);
    let tokens = generator
        .generate_tokens(&spec)
        .expect("failed to generate tokens from OpenAPI spec");
    let syntax_tree = syn::parse2::<syn::File>(tokens).expect("failed to parse generated tokens");
    let formatted = prettyplease::unparse(&syntax_tree);

    assert_generated_operations(&spec, &formatted);

    let out_dir = env::var("OUT_DIR").expect("OUT_DIR should be set for build scripts");
    let out_path = Path::new(&out_dir).join("codegen.rs");
    fs::write(&out_path, formatted).expect("failed to write generated code");
}
