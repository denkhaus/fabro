use std::collections::HashSet;
use std::sync::LazyLock;

use croner::Cron;
use croner::errors::CronError;
use croner::parser::{CronParser, Seconds, Year};
use fabro_types::{GitRunTarget, RunTarget};
use serde::{Deserialize, Serialize};

use crate::{
    AutomationId, AutomationRevision, AutomationStoreError, AutomationTriggerId,
    AutomationValidationError,
};

/// Shared cron parser used to validate and evaluate automation schedule trigger
/// expressions. Schedule triggers use the same five-field UTC cron grammar as
/// validation, so both sites must share configuration.
static SCHEDULE_CRON_PARSER: LazyLock<CronParser> = LazyLock::new(|| {
    CronParser::builder()
        .seconds(Seconds::Disallowed)
        .year(Year::Disallowed)
        .build()
});

pub(crate) const MANUAL_TRIGGER_ID: &str = "manual";

/// Parse an automation schedule trigger expression with the canonical
/// configuration (no seconds, no year). Returned `Cron` instances can be cached
/// and used to find next occurrences.
pub fn parse_schedule_expression(expression: &str) -> Result<Cron, CronError> {
    SCHEDULE_CRON_PARSER.parse(expression)
}

/// What a scheduled fire does when a previous run of the same automation
/// is still non-terminal (running, queued, or blocked — a human gate can
/// wait indefinitely). An untagged policy resolves to `Skip` at scheduled
/// fire time, so overlapping scheduled passes are impossible by default;
/// `Fire` must be an explicit choice.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    strum::Display,
    strum::EnumString,
    strum::IntoStaticStr,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum AutomationOverlapPolicy {
    /// Fire regardless of an overlapping run. Explicit user intent only:
    /// an untagged policy never resolves to `Fire`.
    Fire,
    /// Skip the fire while a previous run of this automation is
    /// non-terminal; the next tick retries. Unattended runs never pile
    /// up behind a gate that is waiting for a human. This is the
    /// effective default for scheduled fires.
    Skip,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Automation {
    pub id:              AutomationId,
    pub revision:        AutomationRevision,
    pub name:            String,
    pub description:     Option<String>,
    /// Server-managed environment selected when the automation fires. Legacy
    /// rows may be incomplete until an operator selects one.
    pub environment_id:  Option<String>,
    /// Most recent scheduler failure. Runtime status is not part of the
    /// optimistic-concurrency revision.
    pub last_error:      Option<String>,
    /// The model providers the workflow's admission last required (fork,
    /// fabro-0611): learned by the create path at every fire and read by the
    /// provider-window gate when no terminal run names them yet. Read-only
    /// through the API; input paths never carry it; not part of the
    /// optimistic-concurrency revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_providers: Option<Vec<ModelProviderRequirement>>,
    pub target:          RunTarget,
    pub workflow:        String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_source: Option<AutomationGitWorkflowSource>,
    /// Overlap policy for scheduled fires (fabro-09ea). `None` (untagged)
    /// resolves to `Skip` at scheduled fire time — see
    /// `effective_scheduled_overlap_policy`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_overlap:      Option<AutomationOverlapPolicy>,
    /// The work project this automation's runs claim through (fabro-f1a9,
    /// join-design review 2026-10-23): a reference, not a string match on
    /// the target repository. `None` on legacy rows until an operator sets
    /// it; the scheduler's binding gate treats a missing reference as a
    /// dead binding and refuses to fire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_project:    Option<String>,
    pub triggers:        Vec<AutomationTrigger>,
}

impl Automation {
    pub fn from_toml_bytes(id: AutomationId, bytes: &[u8]) -> Result<Self, AutomationStoreError> {
        let revision = AutomationRevision::from_bytes(bytes);
        let persisted = parse_persisted(bytes, None)?;
        Self::from_persisted(id, revision, persisted).map_err(AutomationStoreError::from)
    }

    pub(crate) fn from_replace(
        id: AutomationId,
        draft: AutomationReplace,
    ) -> Result<(Self, Vec<u8>), AutomationStoreError> {
        let draft = normalize_replace(draft, true)?;
        let persisted = PersistedAutomation::from(draft.clone());
        let bytes = canonical_bytes(&persisted)?;
        let revision = AutomationRevision::from_bytes(&bytes);
        let automation = Self::from_validated_replace(id, revision, draft);
        Ok((automation, bytes))
    }

    pub(crate) fn from_stored(
        id: AutomationId,
        revision: AutomationRevision,
        value: AutomationReplace,
    ) -> Result<Self, AutomationValidationError> {
        let value = normalize_replace(value, false)?;
        Ok(Self::from_validated_replace(id, revision, value))
    }

    /// Effective overlap policy for a scheduled fire (fabro-fb16). An
    /// untagged (`None`) policy resolves to `Skip`, so an untagged
    /// automation can never fire overlapping scheduled passes; an
    /// explicit `Fire` is honored as user intent. Manual/API-triggered
    /// fires consult the same policy since work#1374 (the 2026-11-16
    /// double-merger: a manual fire landed next to a still-cooking
    /// scheduled lap) — the fire door's `force` parameter is the
    /// explicit override there.
    #[must_use]
    pub fn effective_scheduled_overlap_policy(&self) -> AutomationOverlapPolicy {
        self.effective_overlap_policy()
    }

    /// The effective overlap policy for ANY fire path: an untagged
    /// policy resolves to `Skip` (unattended runs never pile up behind
    /// a gate that is waiting for a human). The manual fire door
    /// carries `force` as the explicit escape hatch.
    #[must_use]
    pub fn effective_overlap_policy(&self) -> AutomationOverlapPolicy {
        self.on_overlap.unwrap_or(AutomationOverlapPolicy::Skip)
    }

    /// Returns the enabled API trigger if the automation has one.
    /// Returns `None` when the automation has no enabled API trigger.
    #[must_use]
    pub fn enabled_api_trigger(&self) -> Option<&ApiTrigger> {
        self.triggers.iter().find_map(|trigger| match trigger {
            AutomationTrigger::Api(trigger) if trigger.enabled => Some(trigger),
            _ => None,
        })
    }

    /// Iterate the enabled schedule triggers.
    pub fn enabled_schedule_triggers(&self) -> impl Iterator<Item = &ScheduleTrigger> {
        self.triggers
            .iter()
            .filter_map(move |trigger| match trigger {
                AutomationTrigger::Schedule(trigger) if trigger.enabled => Some(trigger),
                _ => None,
            })
    }

    pub(crate) fn schedule_triggers(&self) -> impl Iterator<Item = &ScheduleTrigger> {
        self.triggers.iter().filter_map(|trigger| match trigger {
            AutomationTrigger::Schedule(trigger) => Some(trigger),
            AutomationTrigger::Api(_) => None,
        })
    }

    pub(crate) fn api_enabled(&self) -> bool {
        self.enabled_api_trigger().is_some()
    }

    /// Returns the validated Git target owned by this automation.
    #[must_use]
    pub fn git_target(&self) -> Option<&GitRunTarget> {
        match &self.target {
            RunTarget::Git(target) => Some(target),
            RunTarget::None {} | RunTarget::Folder { .. } => None,
        }
    }

    fn from_persisted(
        id: AutomationId,
        revision: AutomationRevision,
        persisted: PersistedAutomation,
    ) -> Result<Self, AutomationValidationError> {
        let replace = normalize_replace(AutomationReplace::from(persisted), false)?;
        Ok(Self::from_validated_replace(id, revision, replace))
    }

    fn from_validated_replace(
        id: AutomationId,
        revision: AutomationRevision,
        replace: AutomationReplace,
    ) -> Self {
        Self {
            id,
            revision,
            name: replace.name,
            description: replace.description,
            environment_id: replace.environment_id,
            last_error: None,
            model_providers: None,
            target: replace.target,
            workflow: replace.workflow,
            workflow_source: replace.workflow_source,
            on_overlap: replace.on_overlap,
            work_project: replace.work_project,
            triggers: replace.triggers,
        }
    }
}

/// A Git coordinate from which an automation loads workflow files.
///
/// This deliberately reuses the run target's branch/tag/SHA model. The branch
/// is the fallback selector and audit context; it does not constrain an exact
/// SHA to be reachable from that branch.
pub type AutomationGitWorkflowSource = GitRunTarget;

/// Validate and canonicalize a saved workflow source without resolving remote
/// repository state.
///
/// # Errors
///
/// Returns an error when the repository slug, branch, tag, or exact commit
/// does not use the canonical Git-coordinate grammar.
pub fn validate_workflow_source(
    source: AutomationGitWorkflowSource,
) -> Result<AutomationGitWorkflowSource, AutomationValidationError> {
    source
        .validate()
        .map(fabro_types::ValidatedGitRunTarget::into_target)
        .map_err(|source| AutomationValidationError::InvalidWorkflowSource { source })
}

#[expect(
    clippy::large_enum_variant,
    reason = "the schedule trigger carries the read model's runtime facts (skip, breaker, \
              provider window, quiet cause, health — each optional, each named), so the size \
              difference to the leaf api trigger is the model, not a bloat smell"
)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum AutomationTrigger {
    Api(ApiTrigger),
    Schedule(ScheduleTrigger),
}

impl AutomationTrigger {
    #[must_use]
    pub fn id(&self) -> &AutomationTriggerId {
        match self {
            Self::Api(trigger) => &trigger.id,
            Self::Schedule(trigger) => &trigger.id,
        }
    }

    #[must_use]
    pub fn enabled(&self) -> bool {
        match self {
            Self::Api(trigger) => trigger.enabled,
            Self::Schedule(trigger) => trigger.enabled,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApiTrigger {
    pub id:      AutomationTriggerId,
    pub enabled: bool,
}

impl ApiTrigger {
    /// The canonical enabled API trigger. Automations store API enablement as a
    /// flag and re-materialize it as this trigger with the fixed `manual` id.
    pub(crate) fn manual() -> Self {
        Self {
            id:      AutomationTriggerId::new(MANUAL_TRIGGER_ID)
                .expect("manual automation trigger id is valid"),
            enabled: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduleTrigger {
    pub id:                AutomationTriggerId,
    pub enabled:           bool,
    pub expression:        String,
    /// Consecutive same-signature failures before the breaker pauses this
    /// trigger (fabro-3d97). `None` uses the engine default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub breaker_threshold: Option<u32>,
    /// Scheduler-maintained breaker facts. Read-only through the API; input
    /// paths strip it. `Some(..)` with `paused_at` set marks a breaker pause.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub breaker:           Option<crate::ScheduleBreakerState>,
    /// Scheduler-maintained provider window facts (fork, fabro-b869 step
    /// 5b): the providers the window gate last held this trigger's fires
    /// for. Read-only through the API; input paths strip it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_window:   Option<crate::ProviderWindowState>,
    /// The newest slot the scheduler skipped, and why (denkhaus/work#1716
    /// worklist-empty arm; the work#2064 overlap-held arm names the
    /// non-terminal lap holding the line through `held_by_run`). Runtime
    /// state, not part of the revision: the scheduler refreshes or clears
    /// it at every slot, the store re-attaches it on read, and input
    /// paths strip it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip:              Option<crate::ScheduleSkipState>,
    /// Why this schedule's line is quiet (denkhaus/work#1459): the one
    /// server-side quiet-cause verdict — held, held_by_lap, breaker,
    /// last_error, idle, drift, drift_lag, or disabled — computed by
    /// [`crate::QuietCause::stamp_automation`] where the run history
    /// meets the trigger facts. Read-only through the API; input paths
    /// strip it; the store never persists it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_cause:       Option<crate::QuietCause>,
    /// The DECLARED health policy (denkhaus/work#1931): the stall
    /// window in tick intervals, the grace window after a fresh
    /// enablement, and the lap-latency window for hung runs. Input on
    /// create/replace; part of the revision; `None` uses the engine
    /// defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_policy:     Option<crate::ScheduleHealthPolicy>,
    /// When this trigger was (last) enabled (denkhaus/work#1931): the
    /// grace arm's anchor, stamped by the store on the disabled ->
    /// enabled flip and on create. Runtime state outside the revision;
    /// input paths strip it; the store carries it across a replace
    /// that keeps the trigger enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled_at:        Option<chrono::DateTime<chrono::Utc>>,
    /// The derived health state (denkhaus/work#1931): exempt, grace,
    /// in_flight, healthy, stalled (the silent stall), or hung (a run
    /// past the lap-latency window) — evaluated by
    /// [`crate::ScheduleHealth::stamp_automation`] over the declared
    /// policy where the run history meets the trigger facts. Read-only
    /// through the API; input paths strip it; the store never persists
    /// it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health:            Option<crate::ScheduleHealth>,
}

/// Why a scheduled slot was skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, strum::Display)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum ScheduleSkipReason {
    /// The workflow's declared worklist was empty, so there was nothing
    /// to run (ADR-0052: the workflow declares the condition, the engine
    /// never names one).
    WorklistEmpty,
    /// The slot folded into the overlap holdover (work#1435): a
    /// non-terminal lap of the automation's own gear held the line, so
    /// the boundary could not start a run (denkhaus/work#2064). The
    /// catch-up contract is unchanged — one coalesced fire when the gear
    /// goes idle — this record only makes the hold durable and readable,
    /// naming the holding lap through `held_by_run`.
    OverlapHeld,
}

/// The newest slot a schedule trigger skipped (denkhaus/work#1716):
/// when, and why. Written by the scheduler tick through
/// [`crate::AutomationStore::apply_schedule_skip`]; never accepted as
/// input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduleSkipState {
    pub at:          chrono::DateTime<chrono::Utc>,
    pub reason:      ScheduleSkipReason,
    /// The run id of the non-terminal lap holding the line
    /// (denkhaus/work#2064): present only on the `overlap_held` reason —
    /// the durable marker names the holding lap so the read model says
    /// WHICH run owes the catch-up. Absent for every other reason;
    /// runtime state like the rest of the record, never accepted as
    /// input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_by_run: Option<String>,
}

/// The provider-window gate's per-trigger read model (fork, fabro-b869
/// step 5b): one fact per provider the gate held fires for, so `fabro
/// automations list/show` and the UI route can render why a schedule is
/// quiet. Written by the scheduler tick; never accepted as input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderWindowState {
    pub providers: Vec<ProviderWindowFact>,
}

/// One provider's window as the gate last observed it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderWindowFact {
    pub provider:      String,
    pub window:        ProviderWindowKind,
    /// When the provider was last probed.
    pub last_probe_at: chrono::DateTime<chrono::Utc>,
    /// When the next recheck may probe again (10-minute cadence).
    pub next_probe_at: chrono::DateTime<chrono::Utc>,
}

/// One provider the workflow's admission requires a model of (fork,
/// fabro-0611 / b869 step 3): what the create path learned from
/// `Admitted::model_requirements` at the fire's admission, persisted on the
/// automation so the window gate can consult it before any run exists.
/// `model` is the stage's model selector when the requirement states one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelProviderRequirement {
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model:    Option<String>,
}

/// Whether a provider's usage window is open (the provider answers) or
/// closed (it reported a spent window). The one enum both the gate's
/// bookkeeping and the trigger read model use, so the wire value is never
/// a bare string (AGENTS.md strum rule).
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    strum::Display,
    strum::EnumString,
    strum::IntoStaticStr,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum ProviderWindowKind {
    Open,
    Closed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutomationDraft {
    pub id:              AutomationId,
    pub name:            String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description:     Option<String>,
    #[serde(default)]
    pub environment_id:  Option<String>,
    pub target:          RunTarget,
    pub workflow:        String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_source: Option<AutomationGitWorkflowSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_overlap:      Option<AutomationOverlapPolicy>,
    /// The work project this automation's runs claim through (fabro-f1a9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_project:    Option<String>,
    pub triggers:        Vec<AutomationTrigger>,
}

impl From<AutomationDraft> for (AutomationId, AutomationReplace) {
    fn from(value: AutomationDraft) -> Self {
        (value.id, AutomationReplace {
            name:            value.name,
            description:     value.description,
            environment_id:  value.environment_id,
            target:          value.target,
            workflow:        value.workflow,
            workflow_source: value.workflow_source,
            on_overlap:      value.on_overlap,
            work_project:    value.work_project,
            triggers:        value.triggers,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutomationReplace {
    pub name:            String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description:     Option<String>,
    #[serde(default)]
    pub environment_id:  Option<String>,
    pub target:          RunTarget,
    pub workflow:        String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_source: Option<AutomationGitWorkflowSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_overlap:      Option<AutomationOverlapPolicy>,
    /// The work project this automation's runs claim through (fabro-f1a9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_project:    Option<String>,
    pub triggers:        Vec<AutomationTrigger>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PersistedAutomation {
    name:            String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    description:     Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    environment_id:  Option<String>,
    target:          RunTarget,
    workflow:        String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workflow_source: Option<AutomationGitWorkflowSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    on_overlap:      Option<AutomationOverlapPolicy>,
    /// Skipped when unset so the canonical bytes of a legacy row stay
    /// byte-identical and its stored revision keeps matching.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    work_project:    Option<String>,
    #[serde(default)]
    triggers:        Vec<AutomationTrigger>,
}

impl From<AutomationReplace> for PersistedAutomation {
    fn from(value: AutomationReplace) -> Self {
        Self {
            name:            value.name,
            description:     value.description,
            environment_id:  value.environment_id,
            target:          value.target,
            workflow:        value.workflow,
            workflow_source: value.workflow_source,
            on_overlap:      value.on_overlap,
            work_project:    value.work_project,
            triggers:        value.triggers,
        }
    }
}

impl From<PersistedAutomation> for AutomationReplace {
    fn from(value: PersistedAutomation) -> Self {
        Self {
            name:            value.name,
            description:     value.description,
            environment_id:  value.environment_id,
            on_overlap:      value.on_overlap,
            target:          value.target,
            workflow:        value.workflow,
            workflow_source: value.workflow_source,
            work_project:    value.work_project,
            triggers:        value.triggers,
        }
    }
}

pub(crate) fn canonical_bytes(
    persisted: &PersistedAutomation,
) -> Result<Vec<u8>, AutomationStoreError> {
    let toml = toml::to_string_pretty(persisted)?;
    Ok(toml.into_bytes())
}

fn parse_persisted(
    bytes: &[u8],
    path: Option<std::path::PathBuf>,
) -> Result<PersistedAutomation, AutomationStoreError> {
    let content = std::str::from_utf8(bytes).map_err(|err| match &path {
        Some(path) => AutomationStoreError::invalid_utf8(path.clone(), err),
        None => AutomationStoreError::invalid_utf8("<memory>", err),
    })?;
    toml::from_str(content).map_err(|err| match path {
        Some(path) => AutomationStoreError::parse(path, err),
        None => AutomationStoreError::parse("<memory>", err),
    })
}

fn validate_fields(
    value: &AutomationReplace,
    require_environment: bool,
) -> Result<(), AutomationValidationError> {
    if value.name.trim().is_empty() {
        return Err(AutomationValidationError::EmptyName);
    }
    if require_environment && value.environment_id.is_none() {
        return Err(AutomationValidationError::MissingEnvironment);
    }
    validate_workflow_selector(&value.workflow)?;
    validate_triggers(&value.triggers)
}

fn normalize_replace(
    mut value: AutomationReplace,
    require_environment: bool,
) -> Result<AutomationReplace, AutomationValidationError> {
    value.target = validate_target(value.target)?;
    value.environment_id = value
        .environment_id
        .map(|environment_id| environment_id.trim().to_string())
        .filter(|environment_id| !environment_id.is_empty());
    value.workflow_source = value
        .workflow_source
        .map(validate_workflow_source)
        .transpose()?;
    value.work_project = value
        .work_project
        .map(|project| project.trim().to_string())
        .filter(|project| !project.is_empty());
    validate_fields(&value, require_environment)?;

    let api_enabled = value
        .triggers
        .iter()
        .any(|trigger| matches!(trigger, AutomationTrigger::Api(trigger) if trigger.enabled));
    let mut schedules = value
        .triggers
        .into_iter()
        .filter_map(|trigger| match trigger {
            AutomationTrigger::Schedule(trigger) => Some(trigger),
            AutomationTrigger::Api(_) => None,
        })
        .collect::<Vec<_>>();
    // Breaker facts are scheduler-owned read model state; any client-supplied
    // facts on a create/replace are dropped (fabro-3d97). The provider
    // window facts ride the same rule (fork, fabro-b869 step 5b).
    for schedule in &mut schedules {
        schedule.breaker = None;
        schedule.provider_window = None;
        // The skip record rides the same rule (denkhaus/work#1716).
        schedule.skip = None;
        // The quiet-cause verdict rides the same rule (denkhaus/work#1459):
        // it is derived at read time, never accepted as input.
        schedule.quiet_cause = None;
        // The derived health state rides the same rule
        // (denkhaus/work#1931); the enablement timestamp is the store's
        // runtime fact, also never accepted as input. The declared
        // health POLICY stays: it is the trigger's own contract.
        schedule.health = None;
        schedule.enabled_at = None;
    }
    schedules.sort_by(|left, right| left.id.cmp(&right.id));

    // Canonicalization renames the enabled API trigger to `manual`, which can
    // collide with a schedule trigger id even when the input ids were unique.
    if api_enabled
        && schedules
            .iter()
            .any(|schedule| schedule.id.as_str() == MANUAL_TRIGGER_ID)
    {
        return Err(AutomationValidationError::DuplicateTriggerId {
            id: MANUAL_TRIGGER_ID.to_string(),
        });
    }

    let mut triggers = Vec::with_capacity(schedules.len() + usize::from(api_enabled));
    if api_enabled {
        triggers.push(AutomationTrigger::Api(ApiTrigger::manual()));
    }
    triggers.extend(schedules.into_iter().map(AutomationTrigger::Schedule));
    value.triggers = triggers;
    Ok(value)
}

fn validate_target(target: RunTarget) -> Result<RunTarget, AutomationValidationError> {
    if !matches!(&target, RunTarget::Git(_)) {
        return Err(AutomationValidationError::UnsupportedTarget {
            kind: target.kind_name().to_string(),
        });
    }
    target
        .validate()
        .map(|validated| validated.target)
        .map_err(|source| AutomationValidationError::InvalidTarget { source })
}

fn validate_workflow_selector(value: &str) -> Result<(), AutomationValidationError> {
    let valid = !value.is_empty()
        && value.len() <= 255
        && value.trim() == value
        && !value.starts_with(['/', '~'])
        && !value.ends_with('/')
        && !value.contains("//")
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'.' | b'_' | b'-'))
        && value
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..");
    if valid {
        Ok(())
    } else {
        Err(AutomationValidationError::InvalidWorkflowSelector {
            value: value.to_string(),
        })
    }
}

fn validate_triggers(triggers: &[AutomationTrigger]) -> Result<(), AutomationValidationError> {
    let mut seen = HashSet::new();
    let mut has_api_trigger = false;

    for trigger in triggers {
        let id = trigger.id().as_str();
        if !seen.insert(id) {
            return Err(AutomationValidationError::DuplicateTriggerId { id: id.to_string() });
        }
        match trigger {
            AutomationTrigger::Api(_) => {
                if has_api_trigger {
                    return Err(AutomationValidationError::MultipleApiTriggers);
                }
                has_api_trigger = true;
            }
            AutomationTrigger::Schedule(trigger) => {
                if let Some(threshold) = trigger.breaker_threshold {
                    if threshold == 0 {
                        return Err(AutomationValidationError::InvalidBreakerThreshold {
                            trigger_id: id.to_string(),
                        });
                    }
                }
                // The declared health policy (denkhaus/work#1931): every
                // window must be positive — a zero or negative window would
                // alarm on every evaluation.
                if trigger.health_policy.is_some_and(|policy| {
                    policy.stall_intervals.is_some_and(|value| value < 1)
                        || policy.grace_minutes.is_some_and(|value| value < 1)
                        || policy.lap_latency_minutes.is_some_and(|value| value < 1)
                }) {
                    return Err(AutomationValidationError::InvalidHealthPolicy {
                        trigger_id: id.to_string(),
                    });
                }
                if trigger.expression.split_whitespace().count() != 5 {
                    return Err(AutomationValidationError::InvalidCronFieldCount {
                        trigger_id: id.to_string(),
                        expression: trigger.expression.clone(),
                    });
                }
                parse_schedule_expression(&trigger.expression).map_err(|source| {
                    AutomationValidationError::InvalidCronExpression {
                        trigger_id: id.to_string(),
                        expression: trigger.expression.clone(),
                        source,
                    }
                })?;
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use fabro_types::{
        GitCoordinateValidationError, GitRunTarget, RunTarget, TargetValidationError,
    };

    use crate::{
        ApiTrigger, Automation, AutomationGitWorkflowSource, AutomationId, AutomationReplace,
        AutomationStoreError, AutomationTrigger, AutomationTriggerId, AutomationValidationError,
        ScheduleTrigger,
    };

    fn target() -> RunTarget {
        RunTarget::Git(GitRunTarget {
            repo:   "fabro-sh/fabro".to_string(),
            branch: "main".to_string(),
            tag:    None,
            sha:    None,
        })
    }

    fn api_trigger(id: &str) -> AutomationTrigger {
        AutomationTrigger::Api(ApiTrigger {
            id:      AutomationTriggerId::new(id).unwrap(),
            enabled: true,
        })
    }

    fn schedule_trigger(id: &str, cron: &str) -> AutomationTrigger {
        schedule_trigger_with_enabled(id, cron, true)
    }

    fn schedule_trigger_with_enabled(id: &str, cron: &str, enabled: bool) -> AutomationTrigger {
        AutomationTrigger::Schedule(ScheduleTrigger {
            id: AutomationTriggerId::new(id).unwrap(),
            enabled,
            expression: cron.to_string(),
            breaker_threshold: None,
            breaker: None,
            provider_window: None,
            skip: None,
            quiet_cause: None,
            health_policy: None,
            enabled_at: None,
            health: None,
        })
    }

    fn workflow_source(
        branch: &str,
        tag: Option<&str>,
        sha: Option<&str>,
    ) -> AutomationGitWorkflowSource {
        AutomationGitWorkflowSource {
            repo:   "fabro-sh/workflows".to_string(),
            branch: branch.to_string(),
            tag:    tag.map(str::to_string),
            sha:    sha.map(str::to_string),
        }
    }

    #[test]
    fn replace_strips_client_supplied_provider_window_facts() {
        let mut replacement = replace_with_source(None);
        let AutomationTrigger::Schedule(mut schedule) = schedule_trigger("schedule", "* * * * *")
        else {
            panic!("test trigger should be a schedule");
        };
        schedule.provider_window = Some(crate::ProviderWindowState {
            providers: vec![crate::ProviderWindowFact {
                provider:      "zai".to_string(),
                window:        crate::ProviderWindowKind::Closed,
                last_probe_at: chrono::Utc::now(),
                next_probe_at: chrono::Utc::now(),
            }],
        });
        replacement.triggers = vec![AutomationTrigger::Schedule(schedule)];

        let (automation, _) =
            Automation::from_replace(AutomationId::new("strip-window").unwrap(), replacement)
                .unwrap();
        let AutomationTrigger::Schedule(stripped) = &automation.triggers[0] else {
            panic!("stored trigger should be a schedule");
        };
        assert!(
            stripped.provider_window.is_none(),
            "client-supplied window facts must be stripped: {stripped:?}"
        );
    }

    #[test]
    fn replace_strips_a_client_supplied_skip_record() {
        let mut replacement = replace_with_source(None);
        let AutomationTrigger::Schedule(mut schedule) = schedule_trigger("schedule", "* * * * *")
        else {
            panic!("test trigger should be a schedule");
        };
        schedule.skip = Some(crate::ScheduleSkipState {
            at:          chrono::Utc::now(),
            reason:      crate::ScheduleSkipReason::WorklistEmpty,
            held_by_run: None,
        });
        replacement.triggers = vec![AutomationTrigger::Schedule(schedule)];

        let (automation, _) =
            Automation::from_replace(AutomationId::new("strip-skip").unwrap(), replacement)
                .unwrap();
        let AutomationTrigger::Schedule(stripped) = &automation.triggers[0] else {
            panic!("stored trigger should be a schedule");
        };
        assert!(
            stripped.skip.is_none(),
            "client-supplied skip records must be stripped: {stripped:?}"
        );
    }

    /// The derived health state and the enablement timestamp are runtime
    /// facts (denkhaus/work#1931): client-supplied values are stripped;
    /// the DECLARED policy survives as the trigger's own contract.
    #[test]
    fn replace_strips_client_supplied_health_state_and_enablement_but_keeps_the_policy() {
        let mut replacement = replace_with_source(None);
        let AutomationTrigger::Schedule(mut schedule) = schedule_trigger("schedule", "* * * * *")
        else {
            panic!("test trigger should be a schedule");
        };
        schedule.health = Some(crate::ScheduleHealth::Stalled);
        schedule.enabled_at = Some(chrono::Utc::now());
        schedule.health_policy = Some(crate::ScheduleHealthPolicy {
            stall_intervals:     Some(2),
            grace_minutes:       Some(10),
            lap_latency_minutes: Some(90),
        });
        replacement.triggers = vec![AutomationTrigger::Schedule(schedule)];

        let (automation, bytes) =
            Automation::from_replace(AutomationId::new("strip-health").unwrap(), replacement)
                .unwrap();
        let AutomationTrigger::Schedule(stripped) = &automation.triggers[0] else {
            panic!("stored trigger should be a schedule");
        };
        assert!(stripped.health.is_none(), "runtime health must be stripped");
        assert!(stripped.enabled_at.is_none(), "enablement must be stripped");
        assert_eq!(
            stripped.health_policy,
            Some(crate::ScheduleHealthPolicy {
                stall_intervals:     Some(2),
                grace_minutes:       Some(10),
                lap_latency_minutes: Some(90),
            }),
            "the declared policy is input, not runtime state"
        );
        // The policy rides the persisted TOML (part of the revision).
        let toml = String::from_utf8(bytes.clone()).unwrap();
        assert!(
            toml.contains("[triggers.health_policy]"),
            "the policy persists as the trigger's own sub-table: {toml}"
        );
        let decoded = Automation::from_toml_bytes(
            AutomationId::new("strip-health").unwrap(),
            bytes.as_slice(),
        )
        .unwrap();
        let AutomationTrigger::Schedule(round) = &decoded.triggers[0] else {
            panic!("decoded trigger should be a schedule");
        };
        assert_eq!(round.health_policy, stripped.health_policy);
        assert!(round.health.is_none() && round.enabled_at.is_none());
    }

    /// A declared policy with non-positive windows is rejected at the
    /// validation door (denkhaus/work#1931).
    #[test]
    fn validation_rejects_non_positive_health_policy_windows() {
        for policy in [
            crate::ScheduleHealthPolicy {
                stall_intervals:     Some(0),
                grace_minutes:       None,
                lap_latency_minutes: None,
            },
            crate::ScheduleHealthPolicy {
                stall_intervals:     None,
                grace_minutes:       Some(-1),
                lap_latency_minutes: None,
            },
            crate::ScheduleHealthPolicy {
                stall_intervals:     None,
                grace_minutes:       None,
                lap_latency_minutes: Some(0),
            },
        ] {
            let mut replacement = replace_with_source(None);
            let AutomationTrigger::Schedule(mut schedule) =
                schedule_trigger("schedule", "* * * * *")
            else {
                panic!("test trigger should be a schedule");
            };
            schedule.health_policy = Some(policy);
            replacement.triggers = vec![AutomationTrigger::Schedule(schedule)];
            let error =
                Automation::from_replace(AutomationId::new("bad-policy").unwrap(), replacement)
                    .unwrap_err();
            assert!(
                matches!(error, crate::AutomationStoreError::Validation {
                    source: AutomationValidationError::InvalidHealthPolicy { .. },
                }),
                "non-positive windows must be rejected: {error}"
            );
        }
    }

    fn replace_with_source(
        workflow_source: Option<AutomationGitWorkflowSource>,
    ) -> AutomationReplace {
        AutomationReplace {
            work_project: None,
            on_overlap: None,
            name: "Nightly".to_string(),
            description: None,
            environment_id: Some("default".to_string()),
            target: target(),
            workflow: "release".to_string(),
            workflow_source,
            triggers: vec![api_trigger("manual")],
        }
    }

    #[test]
    fn untagged_overlap_policy_resolves_to_skip_for_scheduled_fires() {
        use crate::{AutomationOverlapPolicy, AutomationRevision};

        let automation = |on_overlap: Option<AutomationOverlapPolicy>| Automation {
            work_project: None,
            id: AutomationId::new("nightly").unwrap(),
            revision: AutomationRevision::from_bytes(b"nightly"),
            name: "Nightly".to_string(),
            description: None,
            environment_id: Some("default".to_string()),
            last_error: None,
            model_providers: None,
            target: target(),
            workflow: "release".to_string(),
            workflow_source: None,
            on_overlap,
            triggers: vec![schedule_trigger("schedule", "0 9 * * *")],
        };

        // fabro-fb16: the untagged policy resolves to Skip so overlapping
        // scheduled passes are impossible by default; explicit policies are
        // honored as user intent.
        assert_eq!(
            automation(None).effective_scheduled_overlap_policy(),
            AutomationOverlapPolicy::Skip
        );
        assert_eq!(
            automation(Some(AutomationOverlapPolicy::Skip)).effective_scheduled_overlap_policy(),
            AutomationOverlapPolicy::Skip
        );
        assert_eq!(
            automation(Some(AutomationOverlapPolicy::Fire)).effective_scheduled_overlap_policy(),
            AutomationOverlapPolicy::Fire
        );
    }

    #[test]
    fn omitted_workflow_source_preserves_canonical_bytes_and_revision() {
        let expected = concat!(
            "name = \"Nightly\"\n",
            "environment_id = \"default\"\n",
            "workflow = \"release\"\n",
            "\n",
            "[target]\n",
            "kind = \"git\"\n",
            "repo = \"fabro-sh/fabro\"\n",
            "branch = \"main\"\n",
            "\n",
            "[[triggers]]\n",
            "type = \"api\"\n",
            "id = \"manual\"\n",
            "enabled = true\n",
        );

        let (automation, bytes) = Automation::from_replace(
            AutomationId::new("nightly").unwrap(),
            replace_with_source(None),
        )
        .unwrap();

        assert_eq!(automation.workflow_source, None);
        assert_eq!(bytes, expected.as_bytes());
        assert_eq!(
            automation.revision.as_str(),
            "bc26bacc9ed091f4f171c8fdaf45cd319549a50b4291a5c93205028094abf385"
        );

        let decoded =
            Automation::from_toml_bytes(AutomationId::new("nightly").unwrap(), expected.as_bytes())
                .unwrap();
        assert_eq!(decoded.workflow_source, None);
        assert_eq!(
            serde_json::to_value(decoded)
                .unwrap()
                .get("workflow_source"),
            None
        );
    }

    #[test]
    fn workflow_sources_round_trip_and_shas_are_canonicalized() {
        for (source, expected_sha) in [
            (workflow_source("main", None, None), None),
            (workflow_source("main", Some("release/v1"), None), None),
            (
                workflow_source(
                    "context-only",
                    Some("release/v1"),
                    Some("ABCDEF0123456789ABCDEF0123456789ABCDEF01"),
                ),
                Some("abcdef0123456789abcdef0123456789abcdef01"),
            ),
        ] {
            let (automation, bytes) = Automation::from_replace(
                AutomationId::new("nightly").unwrap(),
                replace_with_source(Some(source)),
            )
            .unwrap();

            let source = automation.workflow_source.as_ref().unwrap();
            assert_eq!(source.sha.as_deref(), expected_sha);
            assert!(
                String::from_utf8(bytes.clone())
                    .unwrap()
                    .contains("[workflow_source]")
            );

            let decoded =
                Automation::from_toml_bytes(AutomationId::new("nightly").unwrap(), &bytes).unwrap();
            assert_eq!(decoded.workflow_source, automation.workflow_source);
        }
    }

    #[test]
    fn explicit_workflow_source_changes_revision_and_is_never_collapsed() {
        let (omitted, _) = Automation::from_replace(
            AutomationId::new("nightly").unwrap(),
            replace_with_source(None),
        )
        .unwrap();
        let mut explicit_source = workflow_source("main", None, None);
        explicit_source.repo = "FABRO-SH/FABRO".to_string();
        let (explicit, _) = Automation::from_replace(
            AutomationId::new("nightly").unwrap(),
            replace_with_source(Some(explicit_source.clone())),
        )
        .unwrap();

        assert_ne!(explicit.revision, omitted.revision);
        assert_eq!(explicit.workflow_source, Some(explicit_source));
    }

    #[test]
    fn workflow_source_validation_reports_the_invalid_coordinate_part() {
        let cases = [
            (
                workflow_source("main", None, None),
                GitCoordinateValidationError::Repository,
            ),
            (
                workflow_source("refs/heads/main", None, None),
                GitCoordinateValidationError::Branch,
            ),
            (
                workflow_source("main", Some("tags/v1"), None),
                GitCoordinateValidationError::Tag,
            ),
            (
                workflow_source("main", None, Some("short")),
                GitCoordinateValidationError::Sha,
            ),
        ];

        for (mut source, expected) in cases {
            if expected == GitCoordinateValidationError::Repository {
                source.repo = "not/a/github/slug".to_string();
            }
            let error = Automation::from_replace(
                AutomationId::new("nightly").unwrap(),
                replace_with_source(Some(source)),
            )
            .unwrap_err();
            let AutomationStoreError::Validation { source } = error else {
                panic!("expected validation error");
            };
            assert!(matches!(
                source,
                AutomationValidationError::InvalidWorkflowSource { source }
                    if source == expected
            ));
        }
    }

    #[test]
    fn persisted_toml_applies_defaults_and_canonicalizes_without_id_or_revision() {
        let bytes = br#"
name = "Nightly"
workflow = "release"

[target]
kind = "git"
repo = "fabro-sh/fabro"
branch = "main"

[[triggers]]
type = "api"
id = "manual"
enabled = true

[[triggers]]
type = "schedule"
id = "nightly"
enabled = true
expression = "0 0 * * *"
"#;

        let automation =
            Automation::from_toml_bytes(AutomationId::new("nightly").unwrap(), bytes).unwrap();

        assert_eq!(automation.description, None);
        assert!(automation.triggers.iter().all(AutomationTrigger::enabled));

        let persisted = super::parse_persisted(bytes, None).unwrap();
        let toml = String::from_utf8(super::canonical_bytes(&persisted).unwrap()).unwrap();
        assert!(!top_level_lines(&toml).any(|line| line.starts_with("id = ")));
        assert!(!top_level_lines(&toml).any(|line| line.starts_with("revision = ")));
        assert!(!top_level_lines(&toml).any(|line| line.starts_with("enabled = ")));
        assert!(toml.contains("type = \"api\""));
    }

    #[test]
    fn persisted_toml_rejects_legacy_top_level_enabled() {
        let bytes = br#"
name = "Legacy"
enabled = false
workflow = "release"

[target]
repository = "fabro-sh/fabro"
ref = "main"
workflow = "release"

[[triggers]]
type = "api"
id = "manual"
enabled = true
"#;

        let result = Automation::from_toml_bytes(AutomationId::new("legacy").unwrap(), bytes);

        assert!(result.is_err());
    }

    #[test]
    fn enabled_schedule_triggers_returns_only_enabled_schedule_triggers() {
        let (automation, _) =
            Automation::from_replace(AutomationId::new("nightly").unwrap(), AutomationReplace {
                work_project:    None,
                on_overlap:      None,
                name:            "Nightly".to_string(),
                description:     None,
                environment_id:  Some("default".to_string()),
                target:          target(),
                workflow:        ".fabro/workflows/test/workflow.toml".to_string(),
                workflow_source: None,
                triggers:        vec![
                    api_trigger("manual"),
                    schedule_trigger_with_enabled("nightly", "0 0 * * *", true),
                    schedule_trigger_with_enabled("disabled", "0 1 * * *", false),
                ],
            })
            .unwrap();

        let trigger_ids = automation
            .enabled_schedule_triggers()
            .map(|trigger| trigger.id.as_str())
            .collect::<Vec<_>>();

        assert_eq!(trigger_ids, vec!["nightly"]);
    }

    #[test]
    fn invalid_git_target_preserves_the_shared_validation_error() {
        let error = super::validate_target(RunTarget::Git(GitRunTarget {
            repo:   "fabro-sh/fabro".to_string(),
            branch: "main;rm".to_string(),
            tag:    None,
            sha:    None,
        }))
        .unwrap_err();

        assert!(matches!(&error, AutomationValidationError::InvalidTarget {
            source: TargetValidationError::Branch,
        }));
        assert_eq!(error.to_string(), "automation Git target is invalid");
    }

    #[test]
    fn non_git_targets_are_rejected_with_their_kind() {
        let error = super::validate_target(RunTarget::None {}).unwrap_err();

        assert!(matches!(
            error,
            AutomationValidationError::UnsupportedTarget { kind } if kind == "none"
        ));
    }

    #[test]
    fn validation_rejects_invalid_inputs() {
        let cases = [
            AutomationReplace {
                work_project:    None,
                on_overlap:      None,
                name:            " ".to_string(),
                description:     None,
                environment_id:  Some("default".to_string()),
                target:          target(),
                workflow:        "release".to_string(),
                workflow_source: None,
                triggers:        vec![api_trigger("manual")],
            },
            AutomationReplace {
                work_project:    None,
                on_overlap:      None,
                name:            "Bad repo".to_string(),
                description:     None,
                environment_id:  Some("default".to_string()),
                target:          RunTarget::Git(GitRunTarget {
                    repo:   "not/github/slug".to_string(),
                    branch: "main".to_string(),
                    tag:    None,
                    sha:    None,
                }),
                workflow:        "release".to_string(),
                workflow_source: None,
                triggers:        vec![api_trigger("manual")],
            },
            AutomationReplace {
                work_project:    None,
                on_overlap:      None,
                name:            "Bad ref".to_string(),
                description:     None,
                environment_id:  Some("default".to_string()),
                target:          RunTarget::Git(GitRunTarget {
                    repo:   "fabro-sh/fabro".to_string(),
                    branch: "main;rm".to_string(),
                    tag:    None,
                    sha:    None,
                }),
                workflow:        "release".to_string(),
                workflow_source: None,
                triggers:        vec![api_trigger("manual")],
            },
            AutomationReplace {
                work_project:    None,
                on_overlap:      None,
                name:            "Bad workflow".to_string(),
                description:     None,
                environment_id:  Some("default".to_string()),
                target:          target(),
                workflow:        "../release".to_string(),
                workflow_source: None,
                triggers:        vec![api_trigger("manual")],
            },
            AutomationReplace {
                work_project:    None,
                on_overlap:      None,
                name:            "Duplicate trigger".to_string(),
                description:     None,
                environment_id:  Some("default".to_string()),
                target:          target(),
                workflow:        "release".to_string(),
                workflow_source: None,
                triggers:        vec![
                    api_trigger("manual"),
                    schedule_trigger("manual", "0 0 * * *"),
                ],
            },
            AutomationReplace {
                work_project:    None,
                on_overlap:      None,
                name:            "Two API triggers".to_string(),
                description:     None,
                environment_id:  Some("default".to_string()),
                target:          target(),
                workflow:        "release".to_string(),
                workflow_source: None,
                triggers:        vec![api_trigger("one"), api_trigger("two")],
            },
            AutomationReplace {
                work_project:    None,
                on_overlap:      None,
                name:            "Six field cron".to_string(),
                description:     None,
                environment_id:  Some("default".to_string()),
                target:          target(),
                workflow:        "release".to_string(),
                workflow_source: None,
                triggers:        vec![schedule_trigger("nightly", "0 0 0 * * *")],
            },
            AutomationReplace {
                work_project:    None,
                on_overlap:      None,
                name:            "Bad cron".to_string(),
                description:     None,
                environment_id:  Some("default".to_string()),
                target:          target(),
                workflow:        "release".to_string(),
                workflow_source: None,
                triggers:        vec![schedule_trigger("nightly", "99 0 * * *")],
            },
        ];

        for case in cases {
            assert!(Automation::from_replace(AutomationId::new("test").unwrap(), case).is_err());
        }
    }

    fn top_level_lines(toml: &str) -> impl Iterator<Item = &str> {
        toml.lines().take_while(|line| !line.starts_with('['))
    }
}
