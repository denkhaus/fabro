//! Fork presence pin (denkhaus/work#1974): the `fabro_ask_operator`
//! stage tool must stay in the rebuild run-tool catalog.
//!
//! Upstream merges cannot conflict away or silently drop a fork-only
//! test file: if the operator question tool leaves the catalog (the
//! fabro-43cf migration hazard — `register_named_fabro_run_tools`
//! skips unknown names), this test reds instead of an interactive lap
//! losing its fine-detail question capability quietly.

use fabro_tool::{
    DEFAULT_OPERATOR_ASK_TIMEOUT_SECONDS, FABRO_ASK_OPERATOR_TOOL_NAME,
    MAX_OPERATOR_ASK_TIMEOUT_SECONDS, MAX_OPERATOR_OPTIONS, OPERATOR_ASK_BUDGET_PER_RUN,
    tool_definitions,
};

#[test]
fn catalog_carries_the_fabro_ask_operator_stage_tool() {
    let definition = tool_definitions()
        .iter()
        .find(|definition| definition.name == FABRO_ASK_OPERATOR_TOOL_NAME)
        .expect(
            "fabro_ask_operator must be in the run-tool catalog: a rebuild deploy without it \
             silently strips the interactive laps' operator question capability (work#1974)",
        );
    let description = definition.description;
    // The description is the contract (AGENTS.md): every hard limit the
    // door enforces is stated, formatted from the constants.
    for bound in [
        &OPERATOR_ASK_BUDGET_PER_RUN.to_string(),
        &DEFAULT_OPERATOR_ASK_TIMEOUT_SECONDS.to_string(),
        &MAX_OPERATOR_ASK_TIMEOUT_SECONDS.to_string(),
        &MAX_OPERATOR_OPTIONS.to_string(),
    ] {
        assert!(
            description.contains(bound.as_str()),
            "the catalog description must state the bound {bound} (work#1974 policy frame): \
             {description}"
        );
    }
    assert!(
        description.contains("RETURN") && description.contains("assumed X because Y"),
        "the description must state the timeout fallback contract (proceed + record the \
         assumption, never fail): {description}"
    );
    assert!(
        description.contains("interactive"),
        "the description must name the interactive gating: {description}"
    );
    let properties = &definition.parameters["properties"];
    for field in ["question", "options", "context", "timeout_seconds"] {
        assert!(
            properties[field].is_object(),
            "the schema must expose {field}: {properties}"
        );
    }
    assert_eq!(
        definition.parameters["required"],
        serde_json::json!(["question"])
    );
}
