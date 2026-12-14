use fabro_api::types::{
    Automation as ApiAutomation, AutomationGitWorkflowSource as ApiAutomationGitWorkflowSource,
    AutomationModelProvider as ApiModelProvider,
    AutomationProviderWindowFact as ApiProviderWindowFact,
    AutomationProviderWindowState as ApiProviderWindowState, AutomationQuietCause as ApiQuietCause,
    AutomationScheduleBreakerState as ApiScheduleBreakerState,
    AutomationScheduleHealth as ApiScheduleHealth,
    AutomationScheduleHealthPolicy as ApiScheduleHealthPolicy,
    AutomationScheduleSkipReason as ApiScheduleSkipReason,
    AutomationScheduleSkipState as ApiScheduleSkipState, AutomationTrigger as ApiAutomationTrigger,
    CreateAutomationRequest as ApiCreateAutomationRequest,
    ReplaceAutomationRequest as ApiReplaceAutomationRequest,
};
use fabro_automation::{
    Automation, AutomationDraft, AutomationGitWorkflowSource, AutomationReplace, AutomationTrigger,
    ProviderWindowFact, ProviderWindowState, ScheduleBreakerState, ScheduleSkipReason,
    ScheduleSkipState,
};
use serde_json::json;

// Compile-time witnesses that the generated API types resolve to the same
// types as the `fabro-automation` domain types via `with_replacement(...)`.
// If progenitor stops reusing the domain type, these functions stop type-
// checking and the build fails.
const _: fn(ApiAutomation) -> Automation = |value| value;
const _: fn(ApiAutomationTrigger) -> AutomationTrigger = |value| value;
const _: fn(ApiAutomationGitWorkflowSource) -> AutomationGitWorkflowSource = |value| value;
const _: fn(ApiCreateAutomationRequest) -> AutomationDraft = |value| value;
const _: fn(ApiReplaceAutomationRequest) -> AutomationReplace = |value| value;
// Fork (fabro-b869 step 5b): the provider-window read model reuses the
// domain types, so the gate's facts and the API payload cannot drift.
const _: fn(ApiProviderWindowState) -> ProviderWindowState = |value| value;
const _: fn(ApiProviderWindowFact) -> ProviderWindowFact = |value| value;
// Fork (fabro-3d97): the breaker read model reuses the domain type, so the
// scheduler's bookkeeping and the API payload cannot drift.
const _: fn(ApiScheduleBreakerState) -> ScheduleBreakerState = |value| value;
// Fork (denkhaus/work#1716): the skip record reuses the domain types, so
// the scheduler's bookkeeping and the API payload cannot drift.
const _: fn(ApiScheduleSkipState) -> ScheduleSkipState = |value| value;
const _: fn(ApiScheduleSkipReason) -> ScheduleSkipReason = |value| value;
// Fork (fabro-0611): the admission-derived model providers reuse the domain
// type, so the gate's stored fallback and the API payload cannot drift.
const _: fn(ApiModelProvider) -> fabro_automation::ModelProviderRequirement = |value| value;
// denkhaus/work#1459: the quiet-cause verdict reuses the domain enum, so
// the door's classification and the API payload cannot drift.
const _: fn(ApiQuietCause) -> fabro_automation::QuietCause = |value| value;

#[test]
fn automation_response_round_trips_public_json_shape() {
    let value = json!({
        "id": "nightly-deps",
        "revision": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        "name": "Nightly dependency update",
        "description": null,
        "environment_id": "daytona-smoke",
        "last_error": null,
        "target": {
            "kind": "git",
            "repo": "fabro-sh/fabro",
            "branch": "main",
            "tag": "v1.2.3",
            "sha": "0123456789abcdef0123456789abcdef01234567"
        },
        "workflow": "dependency-update",
        "triggers": [
            {
                "id": "manual",
                "type": "api",
                "enabled": true
            },
            {
                "id": "nightly",
                "type": "schedule",
                "enabled": true,
                "expression": "0 3 * * *"
            }
        ]
    });

    let api: ApiAutomation = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(serde_json::to_value(api).unwrap(), value);
}

#[test]
fn create_automation_request_round_trips_public_json_shape() {
    let value = json!({
        "id": "nightly-deps",
        "name": "Nightly dependency update",
        "description": "Keep dependencies fresh",
        "environment_id": "daytona-smoke",
        "target": {
            "kind": "git",
            "repo": "fabro-sh/fabro",
            "branch": "main"
        },
        "workflow": "dependency-update",
        "triggers": [
            {
                "id": "manual",
                "type": "api",
                "enabled": false
            }
        ]
    });

    let api: ApiCreateAutomationRequest = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(serde_json::to_value(api).unwrap(), value);
}

#[test]
fn replace_automation_request_round_trips_public_json_shape() {
    let value = json!({
        "name": "Nightly dependency update",
        "description": "Keep dependencies fresh",
        "environment_id": "daytona-smoke",
        "target": {
            "kind": "git",
            "repo": "fabro-sh/fabro",
            "branch": "release",
            "tag": "v2"
        },
        "workflow": "dependency-update",
        "triggers": [
            {
                "id": "nightly",
                "type": "schedule",
                "enabled": true,
                "expression": "0 3 * * *"
            }
        ]
    });

    let api: ApiReplaceAutomationRequest = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(serde_json::to_value(api).unwrap(), value);
}

#[test]
fn automation_workflow_sources_round_trip_each_public_json_shape() {
    for source in [
        json!({"repo": "fabro-sh/workflows", "branch": "main"}),
        json!({
            "repo": "fabro-sh/workflows",
            "branch": "main",
            "tag": "release/v1"
        }),
        json!({
            "repo": "fabro-sh/workflows",
            "branch": "context-only",
            "tag": "release/v1",
            "sha": "abcdef0123456789abcdef0123456789abcdef01"
        }),
    ] {
        let value = json!({
            "id": "nightly-deps",
            "name": "Nightly dependency update",
            "environment_id": "daytona-smoke",
            "target": {
                "kind": "git",
                "repo": "fabro-sh/app",
                "branch": "main"
            },
            "workflow": "dependency-update",
            "workflow_source": source,
            "triggers": []
        });

        let api: ApiCreateAutomationRequest = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(api).unwrap(), value);
    }
}

#[test]
fn automation_workflow_source_rejects_unknown_or_incomplete_coordinates() {
    for source in [
        json!({"repo": "fabro-sh/workflows"}),
        json!({"branch": "main"}),
        json!({"repo": "fabro-sh/workflows", "branch": "main", "extra": true}),
    ] {
        assert!(serde_json::from_value::<ApiAutomationGitWorkflowSource>(source).is_err());
    }

    let invalid_commit: ApiAutomationGitWorkflowSource = serde_json::from_value(json!({
        "repo": "fabro-sh/workflows",
        "branch": "main",
        "sha": "short"
    }))
    .unwrap();
    assert!(fabro_automation::validate_workflow_source(invalid_commit).is_err());
}

#[test]
fn model_providers_round_trip_the_public_json_shape() {
    // The admission-derived set as the create path records it (fabro-0611):
    // provider always, model selector only when the requirement states one.
    let value = json!({
        "provider": "zai",
        "model": "glm-5.3"
    });
    let requirement: ApiModelProvider = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(requirement.provider, "zai");
    assert_eq!(requirement.model.as_deref(), Some("glm-5.3"));
    assert_eq!(serde_json::to_value(requirement).unwrap(), value);

    let modelless = json!({"provider": "openai"});
    let requirement: ApiModelProvider = serde_json::from_value(modelless.clone()).unwrap();
    assert_eq!(requirement.model, None);
    assert_eq!(serde_json::to_value(requirement).unwrap(), modelless);

    // The Automation payload carries the learned set read-only.
    let automation = json!({
        "id": "nightly-deps",
        "revision": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        "name": "Nightly dependency update",
        "description": null,
        "environment_id": "daytona-smoke",
        "last_error": null,
        "model_providers": [{"provider": "zai", "model": "glm-5.3"}],
        "target": {
            "kind": "git",
            "repo": "fabro-sh/fabro",
            "branch": "main"
        },
        "workflow": "dependency-update",
        "triggers": []
    });
    let api: ApiAutomation = serde_json::from_value(automation.clone()).unwrap();
    assert_eq!(api.model_providers.as_ref().unwrap()[0].provider, "zai");
    assert_eq!(serde_json::to_value(api).unwrap(), automation);
}

#[test]
fn provider_window_facts_round_trip_the_public_json_shape() {
    // The trigger read model as the fork's scheduler writes it (fabro-b869
    // step 5b): the window is the catalog-spelled lowercase value.
    let value = json!({
        "providers": [
            {
                "provider": "zai",
                "window": "closed",
                "last_probe_at": "2026-10-05T09:00:00Z",
                "next_probe_at": "2026-10-05T09:10:00Z"
            }
        ]
    });

    let state: ApiProviderWindowState = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(
        state.providers[0].window,
        fabro_automation::ProviderWindowKind::Closed
    );
    assert_eq!(serde_json::to_value(state).unwrap(), value);
}

#[test]
fn the_breaker_read_model_round_trips_the_public_json_shape() {
    // The trigger read model as the fork's scheduler writes it (fabro-3d97):
    // a tripped breaker names the signature, the count, the run and the pause.
    let value = json!({
        "signature": "api_transient|zai|rate_limited",
        "consecutive_count": 3,
        "last_run_id": "01M4KMWYRQDJ54ZSS08NJNH74N",
        "paused_at": "2026-10-11T05:04:33Z"
    });

    let breaker: ApiScheduleBreakerState = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(breaker.consecutive_count, 3);
    assert!(breaker.paused_at.is_some());
    assert_eq!(serde_json::to_value(breaker).unwrap(), value);
}

#[test]
fn the_skip_record_round_trips_the_public_json_shape() {
    // The trigger read model as the scheduler writes it
    // (denkhaus/work#1716): when the slot was skipped, and why.
    let value = json!({
        "at": "2026-11-28T09:30:00Z",
        "reason": "worklist_empty"
    });

    let skip: ApiScheduleSkipState = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(
        skip.reason,
        fabro_automation::ScheduleSkipReason::WorklistEmpty
    );
    assert_eq!(skip.reason.to_string(), "worklist_empty");
    let encoded = serde_json::to_value(&skip).unwrap();
    assert_eq!(encoded, value);

    // The overlap-held marker (denkhaus/work#2064): the same record
    // shape, the `overlap_held` reason, and the holding lap's run id —
    // the durable signal a non-terminal lap holds the line.
    let held = json!({
        "at": "2026-12-13T09:30:00Z",
        "reason": "overlap_held",
        "held_by_run": "01M9R6PEPB32W1R5GDE9H8HGNX"
    });
    let held_skip: ApiScheduleSkipState = serde_json::from_value(held.clone()).unwrap();
    assert_eq!(
        held_skip.reason,
        fabro_automation::ScheduleSkipReason::OverlapHeld
    );
    assert_eq!(held_skip.reason.to_string(), "overlap_held");
    assert_eq!(
        held_skip.held_by_run.as_deref(),
        Some("01M9R6PEPB32W1R5GDE9H8HGNX"),
        "the marker names the holding lap on the wire"
    );
    assert_eq!(serde_json::to_value(&held_skip).unwrap(), held);

    // The record is optional on the schedule trigger and absent by default.
    let automation = |trigger: serde_json::Value| {
        json!({
            "id": "merger",
            "revision": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "name": "Merger",
            "description": null,
            "environment_id": "toolchain",
            "last_error": null,
            "target": { "kind": "git", "repo": "fabro-sh/fabro", "branch": "main" },
            "workflow": "merger",
            "triggers": [trigger]
        })
    };
    let with_skip = automation(json!({
        "id": "schedule",
        "type": "schedule",
        "enabled": true,
        "expression": "*/15 * * * *",
        "skip": value
    }));
    let api: ApiAutomation = serde_json::from_value(with_skip.clone()).unwrap();
    let fabro_automation::AutomationTrigger::Schedule(schedule) = &api.triggers[0] else {
        panic!("the trigger should be a schedule");
    };
    assert_eq!(schedule.skip.as_ref(), Some(&skip));
    assert_eq!(serde_json::to_value(&schedule.skip).unwrap(), value.clone());
    assert_eq!(serde_json::to_value(api).unwrap(), with_skip);

    let without_skip = automation(json!({
        "id": "schedule",
        "type": "schedule",
        "enabled": true,
        "expression": "*/15 * * * *"
    }));
    let api: ApiAutomation = serde_json::from_value(without_skip.clone()).unwrap();
    let fabro_automation::AutomationTrigger::Schedule(schedule) = &api.triggers[0] else {
        panic!("the trigger should be a schedule");
    };
    assert!(schedule.skip.is_none());
    assert_eq!(serde_json::to_value(api).unwrap(), without_skip);
}

#[test]
fn the_quiet_cause_verdict_round_trips_the_public_json_shape() {
    // The trigger read model as the door stamps it (denkhaus/work#1459):
    // the verdict is the catalog-spelled snake_case value, optional on
    // the schedule trigger, and absent by default.
    for (wire, expected) in [
        ("disabled", fabro_automation::QuietCause::Disabled),
        ("held", fabro_automation::QuietCause::Held),
        ("held_by_lap", fabro_automation::QuietCause::HeldByLap),
        ("breaker", fabro_automation::QuietCause::Breaker),
        ("last_error", fabro_automation::QuietCause::LastError),
        ("idle", fabro_automation::QuietCause::Idle),
        ("drift_lag", fabro_automation::QuietCause::DriftLag),
        ("drift", fabro_automation::QuietCause::Drift),
    ] {
        let verdict: ApiQuietCause = serde_json::from_str(&format!("\"{wire}\"")).unwrap();
        assert_eq!(verdict, expected);
        assert_eq!(
            serde_json::to_string(&verdict).unwrap(),
            format!("\"{wire}\"")
        );
    }

    let automation = |quiet_cause: Option<&str>| {
        json!({
            "id": "merger",
            "revision": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "name": "Merger",
            "description": null,
            "environment_id": "toolchain",
            "last_error": null,
            "target": { "kind": "git", "repo": "fabro-sh/fabro", "branch": "main" },
            "workflow": "merger",
            "triggers": [json!({
                "id": "schedule",
                "type": "schedule",
                "enabled": true,
                "expression": "*/15 * * * *",
                "quiet_cause": quiet_cause,
            })]
        })
    };
    let with_verdict = automation(Some("held"));
    let api: ApiAutomation = serde_json::from_value(with_verdict.clone()).unwrap();
    let fabro_automation::AutomationTrigger::Schedule(schedule) = &api.triggers[0] else {
        panic!("the trigger should be a schedule");
    };
    assert_eq!(
        schedule.quiet_cause,
        Some(fabro_automation::QuietCause::Held)
    );
    // None stays absent (skip_serializing_if), so healthy rows keep their
    // legacy shape byte-for-byte.
    let without_verdict = automation(None);
    let api: ApiAutomation = serde_json::from_value(without_verdict.clone()).unwrap();
    let fabro_automation::AutomationTrigger::Schedule(schedule) = &api.triggers[0] else {
        panic!("the trigger should be a schedule");
    };
    assert!(schedule.quiet_cause.is_none());
    let encoded = serde_json::to_value(&api).unwrap();
    assert!(
        encoded["triggers"][0].get("quiet_cause").is_none(),
        "a absent verdict must not serialize: {encoded}"
    );
}

/// The derived health state and the declared health policy
/// (denkhaus/work#1931) round-trip the public JSON shape: the state is
/// the catalog-spelled snake_case value, optional on the schedule
/// trigger and absent by default; the policy is input with every window
/// optional; the enablement anchor is a read-only timestamp.
#[test]
fn the_health_state_and_policy_round_trip_the_public_json_shape() {
    const _: fn(ApiScheduleHealth) -> fabro_automation::ScheduleHealth = |value| value;
    const _: fn(ApiScheduleHealthPolicy) -> fabro_automation::ScheduleHealthPolicy = |value| value;

    for (wire, expected) in [
        ("exempt", fabro_automation::ScheduleHealth::Exempt),
        ("grace", fabro_automation::ScheduleHealth::Grace),
        ("in_flight", fabro_automation::ScheduleHealth::InFlight),
        ("healthy", fabro_automation::ScheduleHealth::Healthy),
        ("stalled", fabro_automation::ScheduleHealth::Stalled),
        ("hung", fabro_automation::ScheduleHealth::Hung),
    ] {
        let state: ApiScheduleHealth = serde_json::from_str(&format!("\"{wire}\"")).unwrap();
        assert_eq!(state, expected);
        assert_eq!(
            serde_json::to_string(&state).unwrap(),
            format!("\"{wire}\"")
        );
    }

    let policy = json!({
        "stall_intervals": 2,
        "grace_minutes": 15,
        "lap_latency_minutes": 90
    });
    let decoded: ApiScheduleHealthPolicy = serde_json::from_value(policy.clone()).unwrap();
    assert_eq!(decoded, fabro_automation::ScheduleHealthPolicy {
        stall_intervals:     Some(2),
        grace_minutes:       Some(15),
        lap_latency_minutes: Some(90),
    });
    assert_eq!(serde_json::to_value(decoded).unwrap(), policy);
    let defaulted: ApiScheduleHealthPolicy = serde_json::from_value(json!({})).unwrap();
    assert_eq!(defaulted.stall_intervals, None);

    let automation = json!({
        "id": "merger",
        "revision": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        "name": "Merger",
        "description": null,
        "environment_id": "toolchain",
        "last_error": null,
        "target": { "kind": "git", "repo": "fabro-sh/fabro", "branch": "main" },
        "workflow": "merger",
        "triggers": [json!({
            "id": "schedule",
            "type": "schedule",
            "enabled": true,
            "expression": "*/15 * * * *",
            "health": "hung",
            "health_policy": policy,
            "enabled_at": "2026-12-07T09:00:00Z",
        })]
    });
    let api: ApiAutomation = serde_json::from_value(automation.clone()).unwrap();
    let fabro_automation::AutomationTrigger::Schedule(schedule) = &api.triggers[0] else {
        panic!("the trigger should be a schedule");
    };
    assert_eq!(
        schedule.health,
        Some(fabro_automation::ScheduleHealth::Hung)
    );
    assert_eq!(schedule.health_policy, Some(decoded));
    assert!(schedule.enabled_at.is_some());
    assert_eq!(serde_json::to_value(&api).unwrap(), automation);
}
