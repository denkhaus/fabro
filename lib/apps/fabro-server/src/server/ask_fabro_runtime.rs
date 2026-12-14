//! The Ask Fabro session runtime (work#1473): the ADR-0046 capability
//! vocabulary and the agent factory behind every Ask Fabro turn. The
//! handler keeps routes, SSE, and turn lifecycle; this module owns what a
//! session's capability MEANS — worker scopes, the backend run-scope pin,
//! the run-tool registries, the permission policy, and the system prompts
//! — milled through ONE capability-indexed constructor, [`AskFabroGrant`],
//! plus the agent construction, the run snapshot, and the agent-event
//! drive loop that persists and streams a turn's events.

use std::collections::HashMap;
use std::convert::Infallible;
use std::fmt::Write as _;
use std::sync::Arc;

use axum::response::sse::Event;
use chrono::{DateTime, Utc};
use fabro_llm::lithos_catalog::Catalog;
use fabro_llm::{FabroClient, ModelSelectionError, selection};
use fabro_redact::SecretRedactor;
use fabro_store::ProjectedRunSession;
use fabro_tool::fabro_client::ClientBackend;
use fabro_types::session_event::{
    SessionAssistantDeltaProps, SessionAssistantMessageProps, SessionToolCallCompletedProps,
    SessionToolCallStartedProps, SessionTurnFailedCode,
};
use fabro_types::{AskFabroCapability, RunId, SessionEvent, SessionEventBody, SessionId, TurnId};
use fabro_workflow::run_tools::register_named_fabro_run_tools;
use fabro_workflow::services::FabroRunToolServices;
use lithos_llm::catalog::ProviderId;
use pebble_coding_agent::environment::{DenyExecEnvironment, Environment};
use pebble_coding_agent::events::{CodingAgentEvent, CodingEvent, ToolSummary};
use pebble_coding_agent::extensions::{
    EnvContext, SystemPromptContext, SystemPromptDecision, SystemPromptTransform,
};
use pebble_coding_agent::sandbox_driver::SandboxEnvironment;
use pebble_coding_agent::tools::{
    PermissionMiddleware, ToolPermission, ToolPermissionPolicy, canonical_tool_name,
};
use pebble_coding_agent::{CodingAgent, CodingAgentOptions, Error as AgentError, ResumeMode};
use serde_json::Value;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::AppState;
use super::handler::fork_ask_docs;
use crate::sandbox_access;
use crate::worker_token::{WorkerScopeSet, issue_worker_token_for_session};

/// The channel a turn's session events stream over to the SSE response.
pub(crate) type SessionSseSender = mpsc::Sender<Result<Event, Infallible>>;

/// The buffer capacity of a turn's SSE event channel.
pub(crate) const SESSION_SSE_BUFFER_CAPACITY: usize = 1024;

const ASK_FABRO_SYSTEM_PROMPT: &str = include_str!("handler/prompts/ask_fabro.md.j2");
const ASK_FABRO_SUPERVISOR_PROMPT: &str =
    include_str!("handler/prompts/ask_fabro_supervisor.md.j2");

/// The read-only analyst's run-tool registry: the two run-inspection
/// doors every Ask Fabro session gets, whatever its posture. Session
/// archaeology (work#1679) is deliberately absent — it is supervisor
/// registry only.
pub(crate) const ASK_FABRO_RUN_TOOL_NAMES: &[&str] = &[
    fabro_tool::FABRO_RUN_EVENTS_TOOL_NAME,
    fabro_tool::FABRO_RUN_GET_TOOL_NAME,
];

/// The audited run-tool registry of a full-access Ask Fabro session
/// (ADR-0046, audited by ADR-0054 / denkhaus/work#1755): every name
/// here passes its door from BOTH session shapes that hold it — the
/// runless supervisor (throwaway run id, supervisor scope, explicit
/// selectors) and the docked full-access session (the run's own token
/// with the supervisor scope). Write doors whose authorization rides
/// the WRITER run's `[run.grants]` declarations — `fabro_run_mark`,
/// `fabro_run_merge`, `fabro_work_close` — are DEAD LETTERS for any
/// Ask Fabro session and are absent (ADR-0054's matrix); so are the
/// stage-bound `fabro_observation_record` and the claim-bound
/// `fabro_work_next` / `fabro_work_update` / `fabro_work_release`,
/// which can never pass from the runless shape.
pub(crate) const ASK_FABRO_SUPERVISOR_RUN_TOOL_NAMES: &[&str] = &[
    // Run control: run creation and the supervisor's pull-request
    // create door (denkhaus/work#1753, ADR-0056) — verdicts and merges
    // stay with the declared-grant runs and the human (ADR-0054); the
    // PR door's own actor check (`RequireRunScoped`) accepts the
    // supervisor worker token for any run.
    fabro_tool::FABRO_RUN_CREATE_TOOL_NAME,
    fabro_tool::FABRO_RUN_PULL_REQUEST_CREATE_TOOL_NAME,
    // The work tracker: reads, the filing write, and the
    // provenance-marked comment write (denkhaus/work#1753 — the door
    // stamps the `via fabro` block naming the acting principal);
    // claim-bound verbs (next/update/release) and the close door are
    // worker-run doors an Ask Fabro session cannot satisfy
    // (ADR-0054).
    fabro_tool::FABRO_WORK_LIST_TOOL_NAME,
    fabro_tool::FABRO_WORK_SHOW_TOOL_NAME,
    fabro_tool::FABRO_WORK_CREATE_TOOL_NAME,
    fabro_tool::FABRO_WORK_COMMENTS_TOOL_NAME,
    fabro_tool::FABRO_WORK_COMMENT_CREATE_TOOL_NAME,
    fabro_tool::FABRO_WORK_RADIUS_TOOL_NAME,
    // Observations: reads only — recording belongs to a workflow stage
    // (ADR-0038), and triage decisions ride the `observation_triage`
    // grant the supervisor's throwaway run never has.
    fabro_tool::FABRO_OBSERVATION_FEED_TOOL_NAME,
    fabro_tool::FABRO_OBSERVATION_LIST_TOOL_NAME,
    // Cross-run inspection and steering.
    fabro_tool::FABRO_RUN_QUEUE_TOOL_NAME,
    fabro_tool::FABRO_RUN_SEARCH_TOOL_NAME,
    // Both wait tools (ADR-0016): the single-run long-poll
    // (`fabro_run_wait`) and the multi-run fan-in sweep
    // (`fabro_run_gather`, <=600 s) — the supervisor fan-in over many
    // child runs is one gather call instead of N waits.
    fabro_tool::FABRO_RUN_WAIT_TOOL_NAME,
    fabro_tool::FABRO_RUN_GATHER_TOOL_NAME,
    fabro_tool::FABRO_BLOB_TOOL_NAME,
    fabro_tool::FABRO_RUN_INTERACT_TOOL_NAME,
    // Session archaeology (ADR-0046 phase 2, work#1679): read doors into
    // the Ask Fabro sessions themselves. Supervisor registry ONLY — a
    // read-only analyst never sees them.
    fabro_tool::FABRO_SESSION_SEARCH_TOOL_NAME,
    fabro_tool::FABRO_SESSION_READ_TOOL_NAME,
    // Run content access (ADR-0046 phase 2, work#1680): the named run's
    // sandbox files (list + bounded read) and the diff inventory, with
    // explicit run selectors — the runless session has no ambient
    // anchor. Supervisor registry ONLY.
    fabro_tool::FABRO_RUN_FILES_TOOL_NAME,
    fabro_tool::FABRO_RUN_FILE_TOOL_NAME,
    fabro_tool::FABRO_RUN_DIFFS_TOOL_NAME,
];

/// The full supervisor registry: the base run tools plus the supervisor
/// doors.
fn supervisor_run_tool_names() -> Vec<&'static str> {
    let mut names = ASK_FABRO_RUN_TOOL_NAMES.to_vec();
    names.extend_from_slice(ASK_FABRO_SUPERVISOR_RUN_TOOL_NAMES);
    names
}

/// One capability's complete posture (work#1473): the ONE
/// capability-indexed constructor behind every Ask Fabro agent. Every
/// encoding of the ADR-0046 capability decision — worker scopes, the
/// backend run-scope pin, the run-tool registry, the permission policy,
/// and the system prompt — is minted through this one type. A new tool
/// lands in exactly one place (its registry line: the registered set,
/// the policy's allowance, and the prompt's tool guidance all derive
/// from the same registry); a new capability tier is one more arm in
/// [`Self::posture`].
#[derive(Clone, Copy)]
pub(crate) struct AskFabroGrant {
    capability: AskFabroCapability,
    /// A runless supervisor session (work#1677): no run anchor, no
    /// sandbox — the conversation determines the context.
    runless:    bool,
}

/// The capability decision's derived posture: the four encodings the
/// handler's `build_agent` used to carry inline, collapsed into data.
struct AskFabroPosture {
    /// The worker scopes the session's token carries.
    scopes:        WorkerScopeSet,
    /// Whether the session's tool backend is pinned to its run (the
    /// read-only analyst's transport scope).
    pin_run_scope: bool,
    /// The run-tool registry the session registers.
    run_tools:     Vec<&'static str>,
}

impl AskFabroGrant {
    pub(crate) fn new(capability: AskFabroCapability, runless: bool) -> Self {
        Self {
            capability,
            runless,
        }
    }

    /// The grant a live session runs under: the capability its events
    /// recorded, runless exactly when the session has no run anchor.
    pub(crate) fn for_session(session: &ProjectedRunSession, run_id: Option<RunId>) -> Self {
        Self::new(session.record.capability, run_id.is_none())
    }

    /// The one place the capability decision is encoded (work#1473):
    /// scopes, run-scope pin, and registry per capability. A runless
    /// session runs the supervisor posture whatever its recorded
    /// capability (work#1677 — preserved from the pre-extraction
    /// runless builder): its token's run_id claim is a throwaway that
    /// grants nothing beyond the scope, and the backend is never
    /// run-scoped.
    fn posture(self) -> AskFabroPosture {
        let capability = if self.runless {
            AskFabroCapability::FullAccess
        } else {
            self.capability
        };
        match capability {
            AskFabroCapability::ReadOnly => AskFabroPosture {
                scopes:        WorkerScopeSet::run_worker_with_agent_run_tools(),
                pin_run_scope: true,
                run_tools:     ASK_FABRO_RUN_TOOL_NAMES.to_vec(),
            },
            AskFabroCapability::FullAccess => AskFabroPosture {
                scopes:        WorkerScopeSet::run_worker_supervisor(),
                // Never run-scoped: the supervisor reaches every run.
                pin_run_scope: false,
                run_tools:     supervisor_run_tool_names(),
            },
        }
    }

    /// The worker scopes the session's minted token carries.
    pub(crate) fn worker_scopes(self) -> WorkerScopeSet {
        self.posture().scopes
    }

    /// The run the session's tool backend is pinned to, if any.
    fn backend_run_scope(self, run_id: Option<RunId>) -> Option<RunId> {
        run_id.filter(|_| self.posture().pin_run_scope)
    }

    /// The session's tool `backend`, pinned to its run exactly when the
    /// posture says so (the read-only run-backed analyst): the scoped
    /// backend rejects accidental cross-run tool calls.
    pub(crate) fn pin_backend(
        self,
        backend: ClientBackend,
        run_id: Option<RunId>,
    ) -> ClientBackend {
        match self.backend_run_scope(run_id) {
            Some(run_id) => backend.with_run_scope(run_id),
            None => backend,
        }
    }

    /// The run-tool registry the session registers.
    pub(crate) fn run_tool_names(self) -> Vec<&'static str> {
        self.posture().run_tools
    }

    /// Whether the model may call `tool_name` under this grant, resolved
    /// through the canonical name so a profile with its own vocabulary
    /// (the Kimi profile uses `Read`/`Grep`/`Glob`) is not denied its
    /// whole tool set. The check is capability-based: a runless session
    /// registers the supervisor registry, but the recorded capability
    /// still gates the calls (preserved behavior of the pre-extraction
    /// policy).
    pub(crate) fn allows_tool(self, tool_name: &str) -> bool {
        let capability_tools = Self::new(self.capability, false).posture().run_tools;
        match canonical_tool_name(tool_name) {
            "read_file" | "grep" | "glob" => true,
            name => {
                capability_tools.contains(&name) || name == fork_ask_docs::FORK_ASK_DOCS_TOOL_NAME
            }
        }
    }

    /// The capability-stateful permission policy (ADR-0046).
    pub(crate) fn tool_policy(self) -> AskFabroToolPolicy {
        AskFabroToolPolicy { grant: self }
    }

    /// The capability-stateful system prompt transform (ADR-0046).
    pub(crate) fn system_prompt_transform(self) -> AskFabroPrompt {
        AskFabroPrompt { grant: self }
    }
}

/// Whether Ask Fabro may call `tool_name` under `capability`, resolved
/// through the canonical name so a profile with its own vocabulary (the
/// Kimi profile uses `Read`/`Grep`/`Glob`) is not denied its whole tool
/// set.
pub(crate) fn ask_fabro_allows_tool(tool_name: &str, capability: AskFabroCapability) -> bool {
    AskFabroGrant::new(capability, false).allows_tool(tool_name)
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum AskFabroBuildError {
    #[error("{0}")]
    LlmUnconfigured(String),
    #[error("{0}")]
    ModelUnavailable(String),
    #[error("run has no sandbox available for Ask Fabro")]
    NoSandbox,
    #[error("run sandbox is unavailable for Ask Fabro: {0}")]
    SandboxUnavailable(#[source] anyhow::Error),
    #[error("failed to create Ask Fabro agent session: {0}")]
    Agent(#[source] anyhow::Error),
}

impl AskFabroBuildError {
    pub(crate) fn code(&self) -> SessionTurnFailedCode {
        match self {
            Self::NoSandbox => SessionTurnFailedCode::NoSandbox,
            Self::SandboxUnavailable(_) => SessionTurnFailedCode::SandboxUnavailable,
            Self::LlmUnconfigured(_) => SessionTurnFailedCode::LlmUnconfigured,
            Self::ModelUnavailable(_) => SessionTurnFailedCode::ModelUnavailable,
            Self::Agent(_) => SessionTurnFailedCode::AgentError,
        }
    }

    /// No Ask-Fabro build failure is retryable (work#1506): a reaped
    /// sandbox never comes back on retry — `attach_running_run_sandbox`
    /// is the one place that could revive a live run's sandbox, and it has
    /// already failed by the time `SandboxUnavailable` exists. Retrying the
    /// turn just re-fails in one second, so the turn event says
    /// `retryable: false` for every build failure.
    pub(crate) fn retryable(&self) -> bool {
        match self {
            // No variant survives a retry: LLM/model failures need
            // operator config, agent failures are session rebuilds the
            // next turn performs anyway, and a reaped sandbox never
            // comes back — `attach_running_run_sandbox` is the one place
            // that could revive a live run's sandbox, and it has already
            // failed by the time `SandboxUnavailable` exists. Retrying the
            // turn just re-fails in one second.
            Self::LlmUnconfigured(_)
            | Self::ModelUnavailable(_)
            | Self::NoSandbox
            | Self::SandboxUnavailable(_)
            | Self::Agent(_) => false,
        }
    }
}

/// One built Ask Fabro agent with the liveness guard over the run sandbox
/// it was built on (fabro-afab): the guard is terminal exactly when the
/// run had already ended, and the turn that loads the agent stops that
/// sandbox again when it ends.
pub(crate) struct BuiltSessionAgent {
    pub(crate) agent: CodingAgent,
    /// The sandbox liveness guard. `None` for a runless session (work#1677):
    /// the supervisor attaches no sandbox at all.
    pub(crate) guard: Option<sandbox_access::InspectionSandbox>,
}

/// The Ask Fabro agent for `session` (work#1473): ONE constructor for both
/// session shapes — run-backed (`run_id` is `Some`: the agent attaches the
/// run's sandbox and acts inside it) and runless (`None`, the global
/// supervisor of work#1677: no projection, no sandbox, the deny-exec
/// environment, purely platform tools over a minted supervisor token).
/// Resumed from its stored record when a turn has been persisted, built
/// fresh otherwise.
pub(crate) async fn build_session_agent(
    state: &AppState,
    run_id: Option<RunId>,
    session: &ProjectedRunSession,
) -> Result<BuiltSessionAgent, AskFabroBuildError> {
    let catalog = state.catalog();
    let llm_result = state.resolve_llm_client().await.map_err(|err| {
        AskFabroBuildError::LlmUnconfigured(format!("LLM credentials are not configured: {err}"))
    })?;
    for (provider, issue) in &llm_result.auth_issues {
        warn!(provider = %provider, error = ?issue, "LLM provider unavailable due to auth issue");
    }
    for issue in &llm_result.build_issues {
        warn!(provider = %issue.provider, error = ?issue.cause, "LLM provider unavailable due to build issue");
    }
    let (provider_id, model) = selected_session_model(&catalog, &llm_result, session)?;
    if !llm_result.has_provider(&provider_id) {
        let message = format!("LLM credentials not configured for provider '{provider_id}'");
        return if session.record.model.is_some() {
            Err(AskFabroBuildError::ModelUnavailable(message))
        } else {
            Err(AskFabroBuildError::LlmUnconfigured(message))
        };
    }

    // The capability decision, once: everything below derives from it.
    let grant = AskFabroGrant::for_session(session, run_id);

    // The run-backed half: attach the run's sandbox. The activation may
    // have restarted the run's sandbox — a live run owns that liveness;
    // a terminal run's sandbox runs only for as long as this agent
    // does, so the guard wraps the handle before anything below can
    // still fail (every such failure drops the guard and its Drop stops
    // the sandbox again — fabro-afab, the legacy turn-scoped
    // terminal-run session).
    let (environment, guard) = match run_id {
        Some(run_id) => {
            let projection = state
                .load_run_projection(&run_id)
                .await
                .map_err(|err| AskFabroBuildError::Agent(anyhow::anyhow!("{}", err.detail())))?;
            let sandbox_record = projection
                .sandbox
                .as_ref()
                .ok_or(AskFabroBuildError::NoSandbox)?;
            let sandbox_instance = sandbox_record.instance().ok_or_else(|| {
                AskFabroBuildError::SandboxUnavailable(anyhow::anyhow!(
                    "run sandbox was not created"
                ))
            })?;
            let access = state
                .provider_access()
                .await
                .map_err(|err| AskFabroBuildError::Agent(anyhow::Error::new(err)))?;
            let handle =
                sandbox_access::attach_running_run_sandbox(&access, sandbox_instance, run_id)
                    .await
                    .map_err(AskFabroBuildError::SandboxUnavailable)?;
            // The eviction stop serializes through the run's gate against
            // access-time windows (fabro-2c17).
            let guard = if projection.is_terminal() {
                Some(sandbox_access::InspectionSandbox::terminal(
                    Arc::clone(&handle),
                    Some(sandbox_access::run_sandbox_gate(&run_id)),
                ))
            } else {
                Some(sandbox_access::InspectionSandbox::live(Arc::clone(&handle)))
            };
            let environment: Arc<dyn Environment> = Arc::new(
                SandboxEnvironment::attach(handle, &sandbox_instance.runtime.working_directory)
                    .await
                    .map_err(|err| {
                        AskFabroBuildError::SandboxUnavailable(anyhow::Error::new(err))
                    })?,
            );
            (environment, guard)
        }
        // The runless supervisor (work#1677): no sandbox at all — the
        // deny-exec environment; the agent acts purely through its
        // platform tools.
        None => (
            Arc::new(DenyExecEnvironment::new("/ask-fabro-supervisor")) as Arc<dyn Environment>,
            None,
        ),
    };

    // The session reaches the local HTTP API via a same-run worker token
    // (a runless supervisor's token carries a fresh throwaway run id that
    // names no real run: strict-equality worker doors can never match it,
    // so the sentinel grants nothing beyond the scope the grant already
    // carries; work doors read the supervisor scope and the session's
    // explicit project id is authoritative for them, work#1709). The run
    // tools require the agent:run_tools capability on worker tokens, and
    // the server's auth middleware remains a backstop for direct HTTP.
    let token_run_id = run_id.unwrap_or_default();
    // The mint-time session-id claim (work#1699): the token names the
    // session it was minted for, so a direct tool-file door call by this
    // principal appends its audit event to the session.
    let worker_token = issue_worker_token_for_session(
        state.worker_token_keys(),
        &token_run_id,
        grant.worker_scopes(),
        session.record.id,
    )
    .map_err(|err| {
        AskFabroBuildError::Agent(anyhow::Error::new(err).context("failed to sign worker token"))
    })?;
    let target = state
        .self_server_target()
        .map_err(AskFabroBuildError::Agent)?;
    let api_client = fabro_client::Client::builder()
        .target(target)
        .credential(fabro_client::Credential::Worker(worker_token))
        .connect()
        .await
        .map_err(AskFabroBuildError::Agent)?;
    let backend = grant.pin_backend(ClientBackend::new(Arc::new(api_client)), run_id);
    let services = FabroRunToolServices {
        backend:        Arc::new(backend),
        // No ambient anchor for a runless session: its tools take
        // explicit run selectors.
        current_run_id: run_id,
        // An Ask Fabro session serves no workflow stage: the observation
        // recorder refuses there (ADR-0038), so it is not in the ask set
        // either.
        stage:          None,
    };
    let mut ask_tools = register_named_fabro_run_tools(&services, &grant.run_tool_names());
    // Fork feature (fabro-43cf): the analyst also reads the embedded
    // platform docs corpus — the target run's checkout is a foreign repo
    // to Fabro's own docs.
    ask_tools.push(fork_ask_docs::docs_tool());
    let selector = format!("{provider_id}/{model}");

    // A resumed session continues its stored conversation on the model it
    // recorded; a record whose events outran it (a crash between the event
    // append and the record write) is moved past the session's last
    // sequence so the stream never reuses a number.
    let stored = state
        .stores
        .session_records
        .get(session.record.id)
        .await
        .map_err(|err| AskFabroBuildError::Agent(anyhow::Error::new(err)))?;
    let builder = match stored {
        Some(stored) => {
            let mut record = stored.record;
            if let Ok(Some(last_seq)) = state
                .stores
                .session_events
                .last_seq(session.record.id)
                .await
            {
                record.resume_after(u64::from(last_seq));
            }
            CodingAgent::resume(
                llm_result.client,
                environment,
                record,
                ResumeMode::RecordedModel,
            )
        }
        None => CodingAgent::builder(llm_result.client, environment)
            .model(selector)
            .options(
                CodingAgentOptions::default()
                    // A short-lived analyst has no project memory or skills of
                    // its own; the prompt says what it may do.
                    .with_context_compaction(true),
            ),
    };
    let agent = builder
        .tools(ask_tools)
        // The capability-stateful policy hides and refuses every other
        // tool: read-only gets exactly the read tools and the two run
        // tools; full access adds the supervisor registry (ADR-0046).
        .tool_middleware(Arc::new(PermissionMiddleware::new(Arc::new(
            grant.tool_policy(),
        ))))
        .system_prompt_transform(Arc::new(grant.system_prompt_transform()))
        .redactor(Arc::new(SecretRedactor))
        .build()
        .await
        .map_err(|err| AskFabroBuildError::Agent(anyhow::Error::new(err)))?;
    Ok(BuiltSessionAgent { agent, guard })
}

fn selected_session_model(
    catalog: &Catalog,
    llm_result: &FabroClient,
    session: &ProjectedRunSession,
) -> Result<(ProviderId, String), AskFabroBuildError> {
    let eligible = llm_result
        .provider_ids()
        .into_iter()
        .collect::<std::collections::HashSet<_>>();
    let record = &session.record;
    let selected = selection::resolve_selection(
        catalog,
        record.model.as_deref(),
        record.provider.as_ref(),
        &eligible,
    )
    .map_err(|error| {
        // A missing default with no provider pin means no LLM is
        // configured at all; every other failure is about the requested
        // model/provider.
        if record.provider.is_none() && matches!(error, ModelSelectionError::NoDefaultModel { .. })
        {
            AskFabroBuildError::LlmUnconfigured(error.to_string())
        } else {
            AskFabroBuildError::ModelUnavailable(error.to_string())
        }
    })?;
    Ok((selected.provider, selected.model))
}

/// The Ask Fabro tool policy, capability-stateful (ADR-0046): read-only
/// hides every write, shell, web, and run-control tool from the model and
/// refuses them if called anyway; full access (the supervisor) adds the
/// widened run-tool registry while sandbox writes, shell, and web stay
/// denied.
pub(crate) struct AskFabroToolPolicy {
    grant: AskFabroGrant,
}

impl ToolPermissionPolicy for AskFabroToolPolicy {
    fn permission(
        &self,
        _session: &pebble_coding_agent::SessionScope,
        tool: &pebble_agent::ToolDescriptor,
    ) -> ToolPermission {
        if self.grant.allows_tool(tool.id().as_str()) {
            ToolPermission::Allow
        } else {
            let reason = match self.grant.capability {
                AskFabroCapability::ReadOnly => {
                    "denied by tool access policy: Ask Fabro is read-only".to_string()
                }
                AskFabroCapability::FullAccess => {
                    "denied by tool access policy: Ask Fabro supervisor allows only the granted \
                     run tools"
                        .to_string()
                }
            };
            ToolPermission::Deny { reason }
        }
    }
}

/// The Ask Fabro system prompt, capability-stateful (ADR-0046): read-only
/// keeps the analyst contract; full access replaces it with the supervisor
/// prompt, which mandates an explicit confirmation before irreversible
/// actions (`fabro_run_create` is the one that remains granted —
/// `fabro_run_merge` left the registry with the ADR-0054 audit). A
/// runless supervisor (work#1677) gets the global variant: no "this run is
/// your default anchor" clause — the conversation determines the context.
pub(crate) struct AskFabroPrompt {
    grant: AskFabroGrant,
}

impl SystemPromptTransform for AskFabroPrompt {
    fn transform(&self, context: SystemPromptContext<'_>) -> SystemPromptDecision {
        let prompt = match (self.grant.capability, self.grant.runless) {
            (AskFabroCapability::ReadOnly, _) => {
                build_ask_fabro_system_prompt(context.environment(), context.tools())
            }
            (AskFabroCapability::FullAccess, true) => {
                build_ask_fabro_supervisor_global_system_prompt(
                    context.environment(),
                    context.tools(),
                )
            }
            (AskFabroCapability::FullAccess, false) => {
                build_ask_fabro_supervisor_system_prompt(context.environment(), context.tools())
            }
        };
        SystemPromptDecision::Replace(prompt)
    }
}

fn render_ask_fabro_tool_guidance(tools: &[ToolSummary], capability: AskFabroCapability) -> String {
    let mut tools: Vec<&ToolSummary> = tools
        .iter()
        .filter(|tool| ask_fabro_allows_tool(&tool.name, capability))
        .collect();
    tools.sort_by(|left, right| left.name.cmp(&right.name));
    tools
        .into_iter()
        .map(|tool| format!("- `{}`: {}", tool.name, tool.description))
        .collect::<Vec<_>>()
        .join("\n")
}

fn render_ask_fabro_env_block(environment: &EnvContext) -> String {
    let mut lines = vec![
        "<environment>".to_string(),
        format!("Working directory: {}", environment.working_directory),
        format!("Is git repository: {}", environment.is_git_repo),
    ];
    if let Some(branch) = &environment.git_branch {
        lines.push(format!("Git branch: {branch}"));
    }
    lines.push(format!("Platform: {}", environment.platform));
    lines.push(format!("OS version: {}", environment.os_version));
    if !environment.current_date.is_empty() {
        lines.push(format!("Today's date: {}", environment.current_date));
    }
    if !environment.model.is_empty() {
        lines.push(format!("Model: {}", environment.model));
    }
    lines.push("</environment>".to_string());
    lines.join("\n")
}

fn render_ask_fabro_prompt(
    template_name: &str,
    template: &str,
    environment: &EnvContext,
    tools: &[ToolSummary],
    capability: AskFabroCapability,
) -> String {
    // `tool_guidance` is passed as a template variable rather than interpolated
    // into the template text: it carries tool names and descriptions that can
    // come from MCP servers, and MiniJinja does not re-render substituted
    // values, so arbitrary `{{ ... }}` in a tool description stays inert.
    let inputs = HashMap::from([
        (
            "env_block".to_string(),
            toml::Value::String(render_ask_fabro_env_block(environment)),
        ),
        (
            "tool_guidance".to_string(),
            toml::Value::String(render_ask_fabro_tool_guidance(tools, capability)),
        ),
    ]);
    let ctx = fabro_template::TemplateContext::new().with_inputs(inputs);
    fabro_template::render_named(template_name, template, &ctx)
        .unwrap_or_else(|err| panic!("embedded Ask Fabro prompt failed to render: {err}"))
}

pub(crate) fn build_ask_fabro_system_prompt(
    environment: &EnvContext,
    tools: &[ToolSummary],
) -> String {
    render_ask_fabro_prompt(
        "ask_fabro.md.j2",
        ASK_FABRO_SYSTEM_PROMPT,
        environment,
        tools,
        AskFabroCapability::ReadOnly,
    )
}

pub(crate) fn build_ask_fabro_supervisor_system_prompt(
    environment: &EnvContext,
    tools: &[ToolSummary],
) -> String {
    render_ask_fabro_prompt(
        "ask_fabro_supervisor.md.j2",
        ASK_FABRO_SUPERVISOR_PROMPT,
        environment,
        tools,
        AskFabroCapability::FullAccess,
    )
}

const ASK_FABRO_SUPERVISOR_GLOBAL_PROMPT: &str =
    include_str!("handler/prompts/ask_fabro_supervisor_global.md.j2");

pub(crate) fn build_ask_fabro_supervisor_global_system_prompt(
    environment: &EnvContext,
    tools: &[ToolSummary],
) -> String {
    render_ask_fabro_prompt(
        "ask_fabro_supervisor_global.md.j2",
        ASK_FABRO_SUPERVISOR_GLOBAL_PROMPT,
        environment,
        tools,
        AskFabroCapability::FullAccess,
    )
}

pub(crate) fn build_ask_fabro_run_snapshot(
    projection: &fabro_types::RunProjection,
    run_id: RunId,
) -> String {
    let mut lines = Vec::new();
    let graph = &projection.spec().graph;
    lines.push(format!("Run ID: {run_id}"));
    lines.push(format!("Goal: {}", graph.goal()));
    lines.push(format!("Status: {}", projection.status()));

    let total_non_meta = graph
        .nodes
        .keys()
        .filter(|node_id| !graph.is_boundary(node_id))
        .count();
    let completed_non_meta = projection
        .iter_stages()
        .filter(|(stage_id, stage)| {
            !graph.is_boundary(stage_id.node_id()) && stage.effective_state().is_terminal()
        })
        .count();
    lines.push(format!(
        "Progress: {completed_non_meta} of {total_non_meta} non-meta stages completed"
    ));

    let recent_stages = projection
        .iter_stages()
        .filter(|(stage_id, _)| !graph.is_boundary(stage_id.node_id()))
        .collect::<Vec<_>>();
    let recent_stages = recent_stages
        .iter()
        .rev()
        .take(5)
        .copied()
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>();
    if !recent_stages.is_empty() {
        lines.push(String::new());
        lines.push("Recent stages:".to_string());
        for (stage_id, stage) in recent_stages {
            lines.push(format!("- {}", ask_fabro_stage_summary(stage_id, stage)));
        }
    }

    if let Some((_, record)) = projection.pending_interviews().iter().next() {
        lines.push(String::new());
        lines.push("Pending human input:".to_string());
        let question_id = if record.question.id.trim().is_empty() {
            "question"
        } else {
            record.question.id.as_str()
        };
        lines.push(format!("- {question_id}: awaiting response"));
    }

    lines.push(String::new());
    lines.push("Use this snapshot as orientation only. For exact, current, or disputed details, inspect run events with `fabro_run_events`.".to_string());
    lines.join("\n")
}

fn ask_fabro_stage_summary(
    stage_id: &fabro_types::StageId,
    stage: &fabro_types::StageProjection,
) -> String {
    let mut line = format!("{}: {}", stage_id.node_id(), stage.effective_state());
    if let Some(handler) = stage
        .handler
        .as_ref()
        .map(ToString::to_string)
        .filter(|handler| !handler.is_empty())
    {
        let _ = write!(line, ", {handler}");
    }
    if let Some(model) = &stage.model {
        let _ = write!(line, ", model {}", model.model_id);
    }
    if let Some(completion) = &stage.completion {
        if let Some(reason) = completion.failure_reason.as_deref() {
            let _ = write!(line, ", reason: {reason}");
        }
    }
    line
}

pub(crate) fn build_ask_fabro_turn_input(input: &str, snapshot: &str) -> String {
    format!(
        "\
Use the following run snapshot as orientation for this turn. Treat it as possibly stale. For exact or current details, inspect run events with `fabro_run_events`.

<run_snapshot>
{snapshot}
</run_snapshot>

User question:
{input}"
    )
}

/// Drives one Ask Fabro turn: the agent prompt races its own event
/// stream, every event is mapped to a session event, persisted, and
/// streamed over the turn's SSE channel.
pub(crate) async fn drive_agent(
    state: &AppState,
    agent: &mut CodingAgent,
    run_id: Option<RunId>,
    session_id: SessionId,
    turn_id: TurnId,
    input: &str,
    cancel_token: &CancellationToken,
    sender: &SessionSseSender,
    output: &mut Option<String>,
) -> anyhow::Result<Result<(), AgentError>> {
    let mut receiver = agent.subscribe();
    let prompt = agent.prompt_with_cancellation(input, cancel_token);
    tokio::pin!(prompt);
    // Same fabro-629b guard as run_publish: a closed channel is
    // Ready(Err) on every poll — an unguarded arm spins this loop hot for
    // the rest of the agent turn. Park the arm and let the prompt decide.
    let mut events_open = true;

    loop {
        tokio::select! {
            report = &mut prompt => {
                while let Ok(event) = receiver.try_recv() {
                    record_turn_output(output, &event);
                    Box::pin(persist_agent_event(
                        state, run_id, session_id, turn_id, event, sender,
                    ))
                    .await?;
                }
                return Ok(report.result.map(|_| ()));
            }
            event = receiver.recv(), if events_open => {
                match event {
                    Ok(event) => {
                        record_turn_output(output, &event);
                        Box::pin(persist_agent_event(
                            state, run_id, session_id, turn_id, event, sender,
                        ))
                        .await?;
                    }
                    Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => events_open = false,
                }
            }
        }
    }
}

fn record_turn_output(output: &mut Option<String>, event: &CodingAgentEvent) {
    if let CodingEvent::AssistantMessage { text, .. } = &event.event {
        *output = Some(text.clone());
    }
}

async fn persist_agent_event(
    state: &AppState,
    run_id: Option<RunId>,
    session_id: SessionId,
    turn_id: TurnId,
    event: CodingAgentEvent,
    sender: &SessionSseSender,
) -> anyhow::Result<()> {
    let ts = event.timestamp.into();
    let Some(body) = agent_event_payload(turn_id, event.event) else {
        return Ok(());
    };
    append_and_send_event(state, sender, run_id, session_id, body, ts)
        .await
        .map_err(Into::into)
}

fn agent_event_payload(event_turn_id: TurnId, event: CodingEvent) -> Option<SessionEventBody> {
    match event {
        CodingEvent::AssistantMessage {
            text, model, usage, ..
        } => Some(SessionEventBody::AssistantMessage(
            SessionAssistantMessageProps {
                turn_id: event_turn_id,
                text,
                model: Some(model),
                usage: serde_json::to_value(usage).unwrap_or(Value::Null),
            },
        )),
        CodingEvent::TextDelta { delta } => Some(SessionEventBody::AssistantDelta(
            SessionAssistantDeltaProps {
                turn_id: event_turn_id,
                delta,
            },
        )),
        CodingEvent::ToolCallStarted {
            tool_name,
            tool_call_id,
            arguments,
        } => Some(SessionEventBody::ToolCallStarted(
            SessionToolCallStartedProps {
                turn_id: event_turn_id,
                tool_name,
                tool_call_id,
                arguments,
            },
        )),
        CodingEvent::ToolCallCompleted {
            tool_name,
            tool_call_id,
            output,
            is_error,
            output_bytes_observed,
            output_bytes_retained,
            output_bytes_omitted,
            ..
        } => Some(SessionEventBody::ToolCallCompleted(
            SessionToolCallCompletedProps {
                turn_id: event_turn_id,
                tool_name,
                tool_call_id,
                output,
                is_error,
                output_bytes_observed: Some(
                    u64::try_from(output_bytes_observed).unwrap_or(u64::MAX),
                ),
                output_bytes_retained: Some(
                    u64::try_from(output_bytes_retained).unwrap_or(u64::MAX),
                ),
                output_bytes_omitted: Some(u64::try_from(output_bytes_omitted).unwrap_or(u64::MAX)),
            },
        )),
        _ => None,
    }
}

pub(crate) async fn append_and_send_event(
    state: &AppState,
    sender: &SessionSseSender,
    run_id: Option<RunId>,
    session_id: SessionId,
    body: SessionEventBody,
    ts: DateTime<Utc>,
) -> fabro_store::Result<()> {
    let event = append_run_session_event(state, run_id, session_id, body, ts).await?;
    send_sse_event(sender, &event).await;
    Ok(())
}

pub(crate) async fn append_run_session_event(
    state: &AppState,
    run_id: Option<RunId>,
    session_id: SessionId,
    body: SessionEventBody,
    ts: DateTime<Utc>,
) -> fabro_store::Result<SessionEvent> {
    state
        .stores
        .session_events
        .append(run_id, session_id, body, ts)
        .await
}

async fn send_sse_event(sender: &SessionSseSender, event: &SessionEvent) -> bool {
    sender.send(Ok(session_sse_event(event))).await.is_ok()
}

pub(crate) fn session_sse_event(event: &SessionEvent) -> Event {
    let data = serde_json::to_string(event).unwrap_or_else(|_| "null".to_string());
    Event::default()
        .id(event.seq.to_string())
        .event(event.event_name())
        .data(data)
}

#[cfg(test)]
mod tests {
    use fabro_types::{PetriAdmission, test_support};
    use pebble_coding_agent::events::{ToolCategory, ToolSource};

    use super::*;

    fn tool_summary(name: &str) -> ToolSummary {
        ToolSummary {
            name:        name.to_string(),
            description: format!("{name} test tool"),
            source:      ToolSource::Native,
            category:    ToolCategory::Other,
            invoked:     false,
        }
    }

    fn ask_fabro_test_tools() -> Vec<ToolSummary> {
        [
            "read_file",
            "grep",
            "glob",
            "write_file",
            "edit_file",
            "shell",
            "web_search",
            "web_fetch",
            fabro_tool::FABRO_RUN_CREATE_TOOL_NAME,
            fabro_tool::FABRO_RUN_EVENTS_TOOL_NAME,
            fabro_tool::FABRO_RUN_GET_TOOL_NAME,
            fabro_tool::FABRO_RUN_INTERACT_TOOL_NAME,
            fabro_tool::FABRO_RUN_PAIR_TOOL_NAME,
        ]
        .into_iter()
        .map(tool_summary)
        .collect()
    }

    #[test]
    fn agent_event_payload_maps_text_delta_to_session_assistant_delta() {
        let turn_id = TurnId::new();
        let body = agent_event_payload(turn_id, CodingEvent::TextDelta {
            delta: "Hello".to_string(),
        });

        match body {
            Some(SessionEventBody::AssistantDelta(props)) => {
                assert_eq!(props.turn_id, turn_id);
                assert_eq!(props.delta, "Hello");
            }
            other => panic!("expected assistant delta event, got {other:?}"),
        }
    }

    #[test]
    fn agent_event_payload_drops_reasoning_delta() {
        let turn_id = TurnId::new();
        let body = agent_event_payload(turn_id, CodingEvent::ReasoningDelta {
            delta: "The user just said hello.".to_string(),
        });

        assert!(body.is_none(), "reasoning delta should not be visible");
    }

    #[test]
    fn ask_fabro_tool_policy_allows_only_expected_tools() {
        for tool_name in [
            "read_file",
            "grep",
            "glob",
            fabro_tool::FABRO_RUN_EVENTS_TOOL_NAME,
            fabro_tool::FABRO_RUN_GET_TOOL_NAME,
        ] {
            assert!(
                ask_fabro_allows_tool(tool_name, AskFabroCapability::ReadOnly),
                "{tool_name}"
            );
        }
        // A profile vocabulary alias resolves to its canonical tool.
        assert!(ask_fabro_allows_tool("Read", AskFabroCapability::ReadOnly));

        for tool_name in [
            "write_file",
            "edit_file",
            "shell",
            "web_search",
            "web_fetch",
            fabro_tool::FABRO_RUN_CREATE_TOOL_NAME,
            fabro_tool::FABRO_RUN_INTERACT_TOOL_NAME,
            fabro_tool::FABRO_RUN_PAIR_TOOL_NAME,
        ] {
            assert!(
                !ask_fabro_allows_tool(tool_name, AskFabroCapability::ReadOnly),
                "{tool_name}"
            );
        }
    }

    #[test]
    fn ask_fabro_tool_policy_denies_with_a_reason_the_model_can_read() {
        let scope = pebble_coding_agent::SessionScope::root(pebble_coding_agent::SessionId::new(
            "ses_test",
        ));
        let descriptor = |name: &str| {
            pebble_agent::ToolDescriptor::new(
                pebble_agent::ToolId::try_new(name).expect("tool id"),
                lithos_llm::types::ToolDefinition::function(
                    name.to_string(),
                    format!("{name} test tool"),
                    serde_json::json!({"type": "object"}),
                ),
            )
        };

        let read_only_policy =
            AskFabroGrant::new(AskFabroCapability::ReadOnly, false).tool_policy();
        assert_eq!(
            read_only_policy.permission(&scope, &descriptor("read_file")),
            ToolPermission::Allow
        );
        match read_only_policy.permission(&scope, &descriptor("shell")) {
            ToolPermission::Deny { reason } => {
                assert!(reason.contains("denied by tool access policy"), "{reason}");
            }
            other => panic!("shell should be denied, got {other:?}"),
        }
    }

    #[test]
    fn ask_fabro_prompt_lists_effective_tools_without_denied_tools() {
        let prompt = build_ask_fabro_system_prompt(
            &EnvContext {
                working_directory: "/workspace".to_string(),
                ..EnvContext::default()
            },
            &ask_fabro_test_tools(),
        );

        for tool_name in [
            "read_file",
            "grep",
            "glob",
            fabro_tool::FABRO_RUN_EVENTS_TOOL_NAME,
            fabro_tool::FABRO_RUN_GET_TOOL_NAME,
        ] {
            assert!(
                prompt.contains(&format!("`{tool_name}`")),
                "prompt should list {tool_name}"
            );
        }

        for hidden_tool in [
            "write_file",
            "edit_file",
            "shell",
            "web_search",
            "web_fetch",
            fabro_tool::FABRO_RUN_CREATE_TOOL_NAME,
            fabro_tool::FABRO_RUN_INTERACT_TOOL_NAME,
        ] {
            assert!(
                !prompt.contains(hidden_tool),
                "prompt should not mention hidden tool {hidden_tool}"
            );
        }
        assert!(prompt.contains("Working directory: /workspace"));
        assert!(prompt.contains("read-only"));
        assert!(prompt.contains("run-scoped"));
        assert!(prompt.contains("interactive read-only"));
        assert!(prompt.contains("Use the provided run snapshot for orientation"));
        assert!(prompt.contains("Use `fabro_run_events` for current status"));
        assert!(prompt.contains("Use workspace file tools only when the question asks"));
    }

    #[test]
    fn ask_fabro_prompt_keeps_tool_descriptions_inert() {
        let mut tool = tool_summary("read_file");
        tool.description = "{{ inputs.env_block }}".to_string();

        let prompt = build_ask_fabro_system_prompt(&EnvContext::default(), &[tool]);

        assert!(prompt.contains("- `read_file`: {{ inputs.env_block }}"));
        assert_eq!(prompt.matches("<environment>").count(), 1);
    }

    #[test]
    fn ask_fabro_run_snapshot_summarizes_goal_progress_and_recent_stages() {
        let run_id = RunId::new();
        let now = Utc::now();
        let mut graph = fabro_types::RunGraph::new("test");
        graph.goal = "Ship the feature".to_string();
        for node_id in ["start", "plan", "code", "test", "review", "deploy", "exit"] {
            let kind = match node_id {
                "start" => fabro_types::StageHandler::Start,
                "exit" => fabro_types::StageHandler::Exit,
                "test" => fabro_types::StageHandler::Command,
                _ => fabro_types::StageHandler::Agent,
            };
            graph
                .nodes
                .insert(node_id.to_string(), fabro_types::RunGraphNode {
                    label: node_id.to_string(),
                    kind,
                });
        }
        let spec = fabro_types::RunSpec {
            run_id,
            settings: fabro_types::WorkflowSettings::default(),
            graph,
            graph_source: None,
            workflow_slug: None,
            workflow_version_id: None,
            target: None,
            automation: None,
            source_directory: None,
            labels: HashMap::default(),
            provenance: test_support::test_run_provenance(),
            definition_blob: None,
            spec_blob: None,
            git: None,
            fork_source_ref: None,
            admission: PetriAdmission::default(),
        };
        let mut projection = fabro_types::RunProjection::new(String::new(), spec, now);
        for (index, node_id) in ["start", "plan", "code", "test", "review", "deploy"]
            .iter()
            .enumerate()
        {
            let handler = projection.spec.graph.node(node_id).map(|node| node.kind);
            let stage = projection.stage_entry(
                node_id,
                1,
                std::num::NonZeroU32::new(u32::try_from(index + 1).unwrap()).unwrap(),
            );
            stage.handler = handler;
            stage.state = if *node_id == "deploy" {
                fabro_types::StageState::Running
            } else {
                fabro_types::StageState::Succeeded
            };
            if *node_id == "test" {
                stage.completion = Some(fabro_types::StageCompletion {
                    outcome:        fabro_types::StageOutcome::Failed {
                        retry_requested: false,
                    },
                    notes:          None,
                    failure_reason: Some("tests failed".to_string()),
                    timestamp:      now,
                });
                stage.state = fabro_types::StageState::Failed;
            }
        }

        let snapshot = build_ask_fabro_run_snapshot(&projection, run_id);

        assert!(snapshot.contains(&format!("Run ID: {run_id}")));
        assert!(snapshot.contains("Goal: Ship the feature"));
        assert!(snapshot.contains("Progress: 4 of 5 non-meta stages completed"));
        assert!(!snapshot.contains("start"));
        assert!(snapshot.contains("- plan: succeeded, agent"));
        assert!(snapshot.contains("- test: failed, command, reason: tests failed"));
        assert!(snapshot.contains("- deploy: running, agent"));
        assert!(snapshot.contains("Use this snapshot as orientation only."));
    }

    #[test]
    fn ask_fabro_turn_input_wraps_snapshot_without_losing_user_question() {
        let input =
            build_ask_fabro_turn_input("Why did it fail?", "Run ID: run_123\nGoal: Fix tests");

        assert!(input.contains("<run_snapshot>"));
        assert!(input.contains("Run ID: run_123"));
        assert!(input.contains("Treat it as possibly stale"));
        assert!(input.ends_with("User question:\nWhy did it fail?"));
    }

    /// A sandbox-unavailable build failure is terminal, not retryable
    /// (work#1506): a reaped sandbox never comes back on retry, so the
    /// turn event must say `retryable: false` instead of inviting a
    /// one-second re-fail.
    #[test]
    fn ask_fabro_build_failures_are_not_retryable() {
        let err = AskFabroBuildError::SandboxUnavailable(anyhow::anyhow!(
            "Failed to reconnect docker sandbox '3bd9c7d9786da6e35c'"
        ));
        assert_eq!(err.code(), SessionTurnFailedCode::SandboxUnavailable);
        assert!(!err.retryable());

        let err = AskFabroBuildError::NoSandbox;
        assert_eq!(err.code(), SessionTurnFailedCode::NoSandbox);
        assert!(!err.retryable());
    }

    /// The capability grant's derived posture (work#1473): one constructor
    /// decides worker scopes, the backend run-scope pin, and the run-tool
    /// registry per capability — the read-only run-backed analyst pins and
    /// keeps the base registry, the supervisor never pins.
    #[test]
    fn read_only_run_backed_grant_pins_the_backend_and_keeps_the_base_registry() {
        let grant = AskFabroGrant::new(AskFabroCapability::ReadOnly, false);
        let run_id = RunId::new();

        assert_eq!(
            grant.worker_scopes(),
            WorkerScopeSet::run_worker_with_agent_run_tools()
        );
        assert_eq!(grant.run_tool_names(), ASK_FABRO_RUN_TOOL_NAMES);
        assert_eq!(grant.backend_run_scope(Some(run_id)), Some(run_id));
    }

    #[test]
    fn full_access_grants_the_supervisor_posture_and_never_pins() {
        let grant = AskFabroGrant::new(AskFabroCapability::FullAccess, false);
        let run_id = RunId::new();

        assert_eq!(
            grant.worker_scopes(),
            WorkerScopeSet::run_worker_supervisor()
        );
        assert_eq!(
            grant.run_tool_names(),
            supervisor_run_tool_names(),
            "the supervisor registry is the base plus the supervisor doors"
        );
        assert_eq!(grant.backend_run_scope(Some(run_id)), None);
    }

    /// Preserved behavior of the pre-extraction runless builder: a runless
    /// session runs the supervisor posture (scopes and registry) whatever
    /// its recorded capability, and never pins a backend.
    #[test]
    fn a_runless_session_runs_the_supervisor_posture() {
        let grant = AskFabroGrant::new(AskFabroCapability::ReadOnly, true);

        assert_eq!(
            grant.worker_scopes(),
            WorkerScopeSet::run_worker_supervisor()
        );
        assert_eq!(
            grant.run_tool_names(),
            supervisor_run_tool_names(),
            "the runless supervisor registers the full registry even under a \
             read-only capability record (preserved behavior)"
        );
        assert_eq!(grant.backend_run_scope(Some(RunId::new())), None);
    }

    /// The red-first pin (work#1473): before the extraction, the capability
    /// decision was encoded FOUR times inline in the handler's builder
    /// (scope set, backend pin, tool-name extension, policy+prompt
    /// switch), so adding a tool or a capability meant edits in all of
    /// them. This test greps both files: each capability decision marker
    /// appears exactly ONCE in the runtime's production code (the grant's
    /// posture) and NOT AT ALL in the handler — the encodings are gone,
    /// and a new tool is one registry line that everything else derives
    /// from. Written before the extraction moved anything, this pin was
    /// red against the handler's four inline encodings.
    #[test]
    fn the_capability_decision_is_encoded_exactly_once() {
        let runtime = include_str!("ask_fabro_runtime.rs");
        let handler = include_str!("handler/sessions.rs");
        // The marker counts cover production code only — this test module
        // may name the constructors freely.
        let production = runtime
            .split_once("#[cfg(test)]")
            .map_or(runtime, |(production, _)| production);

        // Marker text is assembled from two halves so this test's own
        // source does not inflate the counts.
        let once_in_runtime = [
            ("run_worker_", "supervisor()"),
            ("run_worker_", "with_agent_run_tools()"),
            (".", "with_run_scope("),
            ("extend_from_slice(ASK_FABRO_", "SUPERVISOR_RUN_TOOL_NAMES)"),
        ];
        for (head, tail) in once_in_runtime {
            let marker = format!("{head}{tail}");
            assert_eq!(
                production.matches(marker.as_str()).count(),
                1,
                "{marker} must be encoded exactly once in the runtime"
            );
        }

        let gone_from_handler = [
            ("Worker", "ScopeSet"),
            ("with_run", "_scope"),
            ("ASK_FABRO_RUN", "_TOOL_NAMES"),
            ("ASK_FABRO_SUPERVISOR", "_RUN_TOOL_NAMES"),
            ("ask_fabro_", "allows_tool"),
        ];
        for (head, tail) in gone_from_handler {
            let marker = format!("{head}{tail}");
            assert_eq!(
                handler.matches(marker.as_str()).count(),
                0,
                "{marker} must not be encoded in the handler anymore"
            );
        }
    }
}
