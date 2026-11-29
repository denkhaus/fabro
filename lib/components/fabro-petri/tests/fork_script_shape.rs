//! Fork presence pin (denkhaus/work#1327): a `script` attribute on an
//! agent-shaped node is refused at Petri's check — the same lowering Fabro's
//! validate and publish run — with the shape rule as the teaching error,
//! instead of the old warning-only inert-attribute class that let the engine
//! run the node as an LLM agent while the script silently never fired.
//!
//! The lint itself lives in the vendored frontend
//! (`vendor/petri/crates/attractor/frontend/src/lower/fork_script_shape.rs`,
//! pinned red-first by `frontend/tests/fork_script_shape.rs` there); this
//! file pins the Fabro seam: `fabro_petri::check` rejects the bundle, so
//! validate and publish refuse the workflow version.

use std::collections::BTreeMap;

use fabro_petri::check::{self, Bundle, CheckError, CheckRequest, DiagnosticSeverity, Launch};
use fabro_petri::runtime::RuntimeSpec;

const SETTINGS: &str = "_version = 1\n\n[workflow]\ngraph = \"workflow.fabro\"\n";

fn workflow(stages: &str) -> String {
    format!(
        "digraph Shape {{\n  graph [goal=\"Pin the shape rule\", default_max_retries=0]\n  \
         start [shape=Mdiamond]\n  exit [shape=Msquare]\n{stages}\n  start -> work -> exit\n}}\n"
    )
}

fn request(workflow: &str) -> CheckRequest {
    CheckRequest {
        bundle:             Bundle {
            files:        BTreeMap::from([
                ("workflow.fabro".to_string(), workflow.to_string()),
                ("workflow.toml".to_string(), SETTINGS.to_string()),
            ]),
            entrypoint:   "workflow.fabro".to_string(),
            project_toml: None,
        },
        inputs:             BTreeMap::new(),
        vars:               BTreeMap::new(),
        launch:             Launch::default(),
        runtime:            RuntimeSpec::default(),
        unbound_is_warning: false,
    }
}

/// The lab specimen (sprint-87 retro): a box node with a script and no
/// prompt — the engine would run it as an agent and the script never fires.
/// The check refuses it under the frontend fork's stable code, as an error
/// whose message teaches the shape rule.
#[test]
fn a_script_on_an_agent_shaped_node_is_refused_at_check() {
    let workflow = workflow("  work [shape=box, label=\"Work\", script=\"just do it\"]\n");
    let Err(CheckError::Rejected(diagnostics)) = check::check(&request(&workflow)) else {
        panic!("an agent node carrying a script must refuse the workflow");
    };
    let finding = diagnostics
        .iter()
        .find(|diagnostic| diagnostic.code == "attractor.script_requires_command")
        .expect("the fork lint fired");
    assert_eq!(finding.severity, DiagnosticSeverity::Error, "{finding:?}");
    assert!(
        finding.message.contains("parallelogram"),
        "the error teaches the shape rule: {finding:?}"
    );
    assert!(
        finding
            .hint
            .as_deref()
            .is_some_and(|hint| hint.contains("shape=parallelogram")),
        "the hint names the fix: {finding:?}"
    );
}

/// The rule refuses every known non-command kind — a wait node's script is
/// just as dead — while a command stage keeps running its script and a
/// node inferred to be a command from the script keeps lowering.
#[test]
fn other_kinds_are_refused_and_commands_still_admit() {
    let wait = workflow("  work [shape=insulator, duration=\"1s\", script=\"ls\"]\n");
    let Err(CheckError::Rejected(diagnostics)) = check::check(&request(&wait)) else {
        panic!("a wait node carrying a script must refuse the workflow");
    };
    assert!(
        diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "attractor.script_requires_command"),
        "the wait node is refused under the same code: {diagnostics:?}"
    );

    for stages in [
        "  work [shape=parallelogram, script=\"echo hi\"]\n",
        "  work [label=\"Inferred\", script=\"echo hi\"]\n",
    ] {
        let admitted = check::check(&request(&workflow(stages)));
        assert!(admitted.is_ok(), "a command stage still admits: {stages}");
    }
}

/// Both attributes together keep the more specific conflict refusal, which
/// was already an error: the fork rule does not double-diagnose the pair.
#[test]
fn a_script_beside_a_prompt_keeps_the_conflict_refusal() {
    let workflow = workflow("  work [prompt=\"x\", script=\"ls\"]\n");
    let Err(CheckError::Rejected(diagnostics)) = check::check(&request(&workflow)) else {
        panic!("the conflict refuses the workflow");
    };
    assert!(
        diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "attractor.script_prompt_conflict"),
        "the both-attributes refusal is the specific one"
    );
    assert!(
        !diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "attractor.script_requires_command"),
        "the shape rule stays out of the conflict's way: {diagnostics:?}"
    );
}
