//! The `[schedule]` resolver: the workflow definition's declaration of
//! when a scheduled fire is skipped (ADR-0052, denkhaus/work#1716).

use fabro_types::WorkflowSettings;
use fabro_types::run_projection::{OrchestrationField, OrchestrationVerdict};
use fabro_types::settings::ScheduleNamespace;
use fabro_types::settings::schedule::{VerdictRequirement, WhenEmptyCondition};

use crate::SettingsLayer;

/// Resolve a workflow definition, keeping a resolve failure as the bare
/// error list; a parse failure fails the test.
fn resolve(source: &str) -> std::result::Result<WorkflowSettings, crate::ResolveErrors> {
    super::workflow_settings_from_toml(source).map_err(|error| match error {
        crate::Error::Resolve { errors, .. } => errors.into(),
        other => panic!("expected a resolve error, got: {other}"),
    })
}

#[test]
fn all_five_kinds_resolve_into_the_dense_conditions() {
    let settings = resolve(
        r#"
_version = 1

[[schedule.when_empty]]
kind = "run_queue"
field = "closable"
requires = "merge=enabled"
workflow = "develop"

[[schedule.when_empty]]
kind = "labeled_pull_requests"
label = "merge:enabled"

[[schedule.when_empty]]
kind = "observation_feed"
category = "painpoint"
triage = "untriaged"

[[schedule.when_empty]]
kind = "claim_pool"
lanes = ["planner", "tester"]

[[schedule.when_empty]]
kind = "resumable_parks"

[[schedule.when_empty]]
kind = "resumable_parks"
workflow = "develop"
"#,
    )
    .expect("the schedule declaration should resolve");

    assert_eq!(settings.schedule, ScheduleNamespace {
        when_empty: vec![
            WhenEmptyCondition::RunQueue {
                field:    OrchestrationField::Closable,
                verdict:  None,
                requires: Some(VerdictRequirement {
                    field:   OrchestrationField::Merge,
                    verdict: OrchestrationVerdict::Enabled,
                }),
                workflow: Some("develop".to_string()),
            },
            WhenEmptyCondition::LabeledPullRequests {
                label: "merge:enabled".to_string(),
            },
            WhenEmptyCondition::ObservationFeed {
                category: "painpoint".to_string(),
                triage:   Some("untriaged".to_string()),
            },
            WhenEmptyCondition::ClaimPool {
                lanes: Some(vec!["planner".to_string(), "tester".to_string(),]),
            },
            WhenEmptyCondition::ResumableParks { workflow: None },
            WhenEmptyCondition::ResumableParks {
                workflow: Some("develop".to_string()),
            },
        ],
    });
}

#[test]
fn a_run_queue_condition_defaults_its_optional_keys() {
    let settings = resolve(
        r#"
_version = 1

[[schedule.when_empty]]
kind = "run_queue"
field = "merge"
"#,
    )
    .expect("the schedule declaration should resolve");

    assert_eq!(settings.schedule.when_empty, vec![
        WhenEmptyCondition::RunQueue {
            field:    OrchestrationField::Merge,
            verdict:  None,
            requires: None,
            workflow: None,
        }
    ]);
}

#[test]
fn a_definition_without_a_schedule_fires_at_every_slot() {
    let settings = resolve("_version = 1\n").expect("bare settings should resolve");

    assert_eq!(settings.schedule, ScheduleNamespace::default());
    assert!(settings.schedule.when_empty.is_empty());
}

#[test]
fn an_unknown_key_under_a_condition_is_refused() {
    let error = resolve(
        r#"
_version = 1

[[schedule.when_empty]]
kind = "run_queue"
field = "merge"
nope = true
"#,
    )
    .expect_err("an unknown condition key should be refused");

    let message = error.to_string();
    assert!(
        message.contains("schedule.when_empty[0]") && message.contains("nope"),
        "the error should name the condition and the key, got: {message}"
    );
}

#[test]
fn a_key_of_another_kind_is_refused() {
    let error = resolve(
        r#"
_version = 1

[[schedule.when_empty]]
kind = "claim_pool"
label = "merge:enabled"
"#,
    )
    .expect_err("a foreign kind's key should be refused");

    let message = error.to_string();
    assert!(
        message.contains("schedule.when_empty[0]") && message.contains("label"),
        "the error should name the condition and the key, got: {message}"
    );
}

#[test]
fn an_unknown_kind_is_refused() {
    let error = resolve(
        r#"
_version = 1

[[schedule.when_empty]]
kind = "merger"
"#,
    )
    .expect_err("an unknown kind should be refused");

    let message = error.to_string();
    assert!(
        message.contains("schedule.when_empty[0]") && message.contains("merger"),
        "the error should name the condition and the kind, got: {message}"
    );
}

#[test]
fn a_condition_without_a_kind_is_refused() {
    let error = resolve(
        r#"
_version = 1

[[schedule.when_empty]]
field = "merge"
"#,
    )
    .expect_err("a kindless condition should be refused");

    let message = error.to_string();
    assert!(
        message.contains("schedule.when_empty[0]") && message.contains("kind"),
        "the error should name the condition and the key, got: {message}"
    );
}

#[test]
fn a_malformed_verdict_requirement_is_refused() {
    let error = resolve(
        r#"
_version = 1

[[schedule.when_empty]]
kind = "run_queue"
field = "closable"
requires = "merge"
"#,
    )
    .expect_err("a requirement without a verdict should be refused");

    let message = error.to_string();
    assert!(
        message.contains("schedule.when_empty[0].requires") && message.contains("merge"),
        "the error should name the key, got: {message}"
    );
}

#[test]
fn an_unknown_verdict_requirement_side_is_refused() {
    for requires in ["nope=enabled", "merge=maybe"] {
        let error = resolve(&format!(
            r#"
_version = 1

[[schedule.when_empty]]
kind = "run_queue"
field = "closable"
requires = "{requires}"
"#
        ))
        .expect_err("an unknown field or verdict should be refused");

        assert!(
            error
                .to_string()
                .contains("schedule.when_empty[0].requires"),
            "got: {error}"
        );
    }
}

#[test]
fn an_unknown_field_and_an_unknown_verdict_are_refused() {
    let sources = [
        (
            "schedule.when_empty[0].field",
            r#"
_version = 1

[[schedule.when_empty]]
kind = "run_queue"
field = "nope"
"#,
        ),
        (
            "schedule.when_empty[0].verdict",
            r#"
_version = 1

[[schedule.when_empty]]
kind = "run_queue"
field = "merge"
verdict = "maybe"
"#,
        ),
    ];

    for (path, source) in sources {
        let error = resolve(source).expect_err("an unknown value should be refused");
        assert!(
            error.to_string().contains(path),
            "expected {path}, got: {error}"
        );
    }
}

#[test]
fn a_settled_verdict_and_a_requirement_are_not_combined() {
    // The store reads a queue EITHER as the unsettled anti-join (optionally
    // narrowed by a settled requirement on another field) OR as the runs
    // settled on exactly one verdict. No read takes both.
    let error = resolve(
        r#"
_version = 1

[[schedule.when_empty]]
kind = "run_queue"
field = "closable"
verdict = "enabled"
requires = "merge=enabled"
"#,
    )
    .expect_err("verdict and requires have no store read");

    let message = error.to_string();
    assert!(
        message.contains("schedule.when_empty[0]") && message.contains("verdict"),
        "the error should name the combination, got: {message}"
    );
}

#[test]
fn a_settled_verdict_alone_resolves() {
    let settings = resolve(
        r#"
_version = 1

[[schedule.when_empty]]
kind = "run_queue"
field = "closable"
verdict = "enabled"
workflow = "develop"
"#,
    )
    .expect("a settled verdict read should resolve");

    assert_eq!(settings.schedule.when_empty, vec![
        WhenEmptyCondition::RunQueue {
            field:    OrchestrationField::Closable,
            verdict:  Some(OrchestrationVerdict::Enabled),
            requires: None,
            workflow: Some("develop".to_string()),
        }
    ]);
}

#[test]
fn missing_required_keys_are_refused() {
    let sources = [
        (
            "schedule.when_empty[0].field",
            r#"
_version = 1

[[schedule.when_empty]]
kind = "run_queue"
"#,
        ),
        (
            "schedule.when_empty[0].category",
            r#"
_version = 1

[[schedule.when_empty]]
kind = "observation_feed"
"#,
        ),
        (
            "schedule.when_empty[0].label",
            r#"
_version = 1

[[schedule.when_empty]]
kind = "labeled_pull_requests"
"#,
        ),
    ];

    for (path, source) in sources {
        let error = resolve(source).expect_err("a required key is missing");
        assert!(
            error.to_string().contains(path),
            "expected {path} in the error, got: {error}"
        );
    }
}

/// The park worklist (denkhaus/work#2329) owns `workflow` only: a key
/// another kind owns is refused at the park's path.
#[test]
fn a_resumable_parks_condition_refuses_a_foreign_key() {
    let error = resolve(
        r#"
_version = 1

[[schedule.when_empty]]
kind = "resumable_parks"
label = "merge:enabled"
"#,
    )
    .expect_err("a foreign key is refused");
    assert!(
        error.to_string().contains("schedule.when_empty[0].label"),
        "expected the foreign key's path in the error, got: {error}"
    );
}

#[test]
fn an_empty_lane_list_is_refused() {
    let error = resolve(
        r#"
_version = 1

[[schedule.when_empty]]
kind = "claim_pool"
lanes = []
"#,
    )
    .expect_err("an empty lane list should be refused");

    assert!(
        error.to_string().contains("schedule.when_empty[0].lanes"),
        "got: {error}"
    );
}

#[test]
fn a_lane_less_claim_pool_resolves() {
    let settings = resolve(
        r#"
_version = 1

[[schedule.when_empty]]
kind = "claim_pool"
"#,
    )
    .expect("a claim pool without lanes should resolve");

    assert_eq!(settings.schedule.when_empty, vec![
        WhenEmptyCondition::ClaimPool { lanes: None }
    ]);
}

#[test]
fn a_higher_layer_replaces_a_lower_layers_conditions() {
    let lower: SettingsLayer = r#"
[[schedule.when_empty]]
kind = "claim_pool"
"#
    .parse()
    .expect("lower layer should parse");
    let higher: SettingsLayer = r#"
[[schedule.when_empty]]
kind = "observation_feed"
category = "painpoint"
"#
    .parse()
    .expect("higher layer should parse");

    let settings = super::workflow_settings_from_layer(higher.clone())
        .expect("the higher layer alone should resolve");
    assert!(
        matches!(settings.schedule.when_empty.as_slice(), [
            WhenEmptyCondition::ObservationFeed { .. }
        ]),
        "sanity: the higher layer declares the observation feed"
    );

    let layered = crate::WorkflowSettingsBuilder::new()
        .project_layer(lower)
        .workflow_layer(higher)
        .server_manifest_defaults(
            crate::RunLayer::default(),
            super::seeded_environment_catalog(),
        )
        .build()
        .expect("the layered settings should resolve");

    assert_eq!(
        layered.schedule.when_empty,
        vec![WhenEmptyCondition::ObservationFeed {
            category: "painpoint".to_string(),
            triage:   None,
        }],
        "a higher layer's list replaces the lower layer's list; it never appends"
    );
}

#[test]
fn an_empty_list_in_a_higher_layer_clears_a_lower_layers_conditions() {
    let lower: SettingsLayer = r#"
[[schedule.when_empty]]
kind = "claim_pool"
"#
    .parse()
    .expect("lower layer should parse");
    let higher: SettingsLayer = "schedule = { when_empty = [] }"
        .parse()
        .expect("higher layer should parse");

    let cleared = crate::WorkflowSettingsBuilder::new()
        .project_layer(lower)
        .workflow_layer(higher)
        .server_manifest_defaults(
            crate::RunLayer::default(),
            super::seeded_environment_catalog(),
        )
        .build()
        .expect("the layered settings should resolve");

    assert!(
        cleared.schedule.when_empty.is_empty(),
        "an explicit empty list clears the lower layer's conditions"
    );
}

#[test]
fn the_schedule_block_is_refused_outside_a_workflow_definition() {
    let source = r#"
_version = 1

[[schedule.when_empty]]
kind = "claim_pool"
"#;

    let user = crate::UserSettingsBuilder::from_toml(source)
        .expect_err("user settings must not declare a schedule");
    assert!(
        user.to_string().contains("schedule"),
        "the refusal should name the block, got: {user}"
    );

    let project = crate::WorkflowSettingsBuilder::new()
        .project_toml(source)
        .expect_err("project settings must not declare a schedule");
    assert!(
        project.to_string().contains("schedule"),
        "the refusal should name the block, got: {project}"
    );

    let server = crate::ServerSettingsBuilder::from_toml(source)
        .expect_err("server settings must not declare a schedule");
    assert!(
        server.to_string().contains("schedule"),
        "the refusal should name the block, got: {server}"
    );
}
