//! Prompt-content and toolbox pins for the adjudicator's blocked review
//! in RECOMMENDATION MODE (denkhaus/work#2176, ADR-0061 decision 5):
//! the adjudicate stage JUDGES CONTENT and proposes; the deterministic
//! dispose stage validates the proposal and writes the verdict through
//! the mark door. Nothing in the engine ties the four remote artifacts
//! together, so the pins hold the seam here —
//!
//! - the adjudicate stage holds NO mark grant: `fabro_run_mark` left its
//!   `x.fabro_tools` with the verdict authorship (the LLM proposes, it never
//!   writes). The deterministic writers keep their paths (the fast path's
//!   trivial marks, the settle sweep, the run-level `[run.grants]` the stage
//!   scripts flow through);
//! - the adjudicate stage holds NO close grant either: the close vouches
//!   through a `merge=verified` verdict only, and the verdict now lands AFTER
//!   the agent's turn — the closing pass lands the close on its verified
//!   worklist (its retry became the primary path);
//! - the workflow declaration keeps the run-level grants the deterministic
//!   writers consume (`verdict_fields`, `work_item_close`, `run_resolve`);
//! - the graph declares the dispose stage between adjudicate and settle (the
//!   recommendation loop's new shape);
//! - the prompt carries the recommendation contract: the role statement, the
//!   structured proposal in `output.recommendation`, the `Recommendation ready`
//!   route, the per-criterion verify duty, the already-landed settle rule
//!   (`merge=verified`, never a repeated `parked`), and the pinned-facet
//!   re-contract rule.
//!
//! The prompt is the composite the agent sees (the file plus its
//! includes), so the pins read the checked-in files the way
//! `lint-tool-grants.nu` does. Fork-only: an upstream merge cannot drop
//! the pins together with the feature.

use std::sync::Arc;

use fabro_tool::fabro_client::ClientBackend;
use fabro_tool::{
    FABRO_BLOB_TOOL_NAME, FABRO_OBSERVATION_RECORD_TOOL_NAME, FABRO_RUN_DIFFS_TOOL_NAME,
    FABRO_RUN_MARK_TOOL_NAME, FABRO_WORK_CLOSE_TOOL_NAME, FABRO_WORK_SHOW_TOOL_NAME,
    tool_definitions,
};
use fabro_types::RunId;
use fabro_workflow::run_tools::register_named_fabro_run_tools;
use fabro_workflow::services::FabroRunToolServices;

const GRAPH: &str = include_str!("../../../../.fabro/workflows/adjudicator/workflow.fabro");
const WORKFLOW_TOML: &str = include_str!("../../../../.fabro/workflows/adjudicator/workflow.toml");
const ADJUDICATE_PROMPT: &str =
    include_str!("../../../../.fabro/workflows/adjudicator/prompts/adjudicate.md");

/// The adjudicate node's grant list: the `x.fabro_tools` attribute of
/// the node whose prompt is the adjudicate pass. Line-state parse, the
/// lint's shape: comment lines are skipped, a node block closes on a
/// bare `]`.
fn adjudicate_toolbox() -> Vec<String> {
    let mut lines = GRAPH.lines().peekable();
    while let Some(line) = lines.next() {
        let trimmed = line.trim();
        if trimmed != "prompt=\"@prompts/adjudicate.md\"," {
            continue;
        }
        for attribute in lines.by_ref() {
            let attribute = attribute.trim();
            if attribute == "]" {
                break;
            }
            if let Some(list) = attribute.strip_prefix("x.fabro_tools=\"") {
                return list
                    .trim_end_matches(',')
                    .trim_end_matches('"')
                    .split(',')
                    .map(str::trim)
                    .filter(|tool| !tool.is_empty())
                    .map(str::to_string)
                    .collect();
            }
        }
    }
    panic!("the adjudicate node must declare prompt and x.fabro_tools");
}

fn services() -> FabroRunToolServices {
    // A registry-resolution pin never dispatches: a client that cannot
    // connect is enough to build the real backend.
    let client = fabro_client::Client::new_no_proxy("http://127.0.0.1:1").expect("test client");
    FabroRunToolServices {
        backend:        Arc::new(ClientBackend::new(Arc::new(client))),
        current_run_id: Some(RunId::new()),
        stage:          None,
    }
}

/// RECOMMENDATION MODE (denkhaus/work#2176, ADR-0061 decision 5): the
/// adjudicate stage produces a RECOMMENDATION, not a mark — the verdict
/// write is the dispose stage's deterministic act. The mark and close
/// grants left the LLM toolbox; the deterministic writers (the fast
/// path's trivial marks, the settle sweep, the dispose stage itself)
/// flow through the run-level `[run.grants]` and the CLI, never through
/// this node's tool catalog.
#[test]
fn the_adjudicate_stage_holds_no_mark_grant() {
    let toolbox = adjudicate_toolbox();
    assert!(
        !toolbox.iter().any(|tool| tool == FABRO_RUN_MARK_TOOL_NAME),
        "the adjudicate stage proposes verdicts and never writes them — \
         {FABRO_RUN_MARK_TOOL_NAME} must not sit in its toolbox: {toolbox:?}"
    );
    assert!(
        !toolbox
            .iter()
            .any(|tool| tool == FABRO_WORK_CLOSE_TOOL_NAME),
        "the close vouches through a verified verdict the agent no longer \
         writes — {FABRO_WORK_CLOSE_TOOL_NAME} rides the closing pass, not \
         this toolbox: {toolbox:?}"
    );
    // The reads and the observation recorder stay: the recommendation
    // judges from the doors, and the presence contract holds.
    assert!(
        toolbox.iter().any(|tool| tool == FABRO_WORK_SHOW_TOOL_NAME),
        "the recommendation verifies per criterion through the read doors: {toolbox:?}"
    );
    assert!(
        toolbox
            .iter()
            .any(|tool| tool == FABRO_OBSERVATION_RECORD_TOOL_NAME),
        "the observation presence contract needs the recorder: {toolbox:?}"
    );
    // The blob-review pair (denkhaus/work#2326): the PR-less blob-only
    // review class is executable only with both doors' tools — the
    // discovery (the diff inventory's blob references) and the paging
    // (the patch content). Their absence made the prompt's
    // blob-pages instruction unexecutable (run 01M9XQW5M2JP).
    assert!(
        toolbox.iter().any(|tool| tool == FABRO_RUN_DIFFS_TOOL_NAME),
        "the blob-only review needs the diff inventory's discovery door: {toolbox:?}"
    );
    assert!(
        toolbox.iter().any(|tool| tool == FABRO_BLOB_TOOL_NAME),
        "the blob-only review needs the patch paging door: {toolbox:?}"
    );
}

/// The run-level declaration keeps every grant the deterministic
/// writers consume: the dispose stage and the settle sweep mark merge
/// verdicts through the CLI over the same door, the closing pass closes
/// on the verified verdict, the sweep resolves settled parks.
#[test]
fn the_declaration_keeps_the_deterministic_writers_grants() {
    assert!(
        WORKFLOW_TOML.contains("verdict_fields = [\"merge\"]"),
        "the workflow's deterministic writers mark merge verdicts (ADR-0052)"
    );
    assert!(
        WORKFLOW_TOML.contains("work_item_close = true"),
        "the closing pass lands the verified close through the run-level grant"
    );
    assert!(
        WORKFLOW_TOML.contains("run_resolve = true"),
        "the settle sweep resolves settled parks through the run-level grant"
    );
    assert!(
        WORKFLOW_TOML.contains("run_content_read = true"),
        "the adjudicate pass reads a judged run's blob pages through the \
         run-level cross-run content-read grant (denkhaus/work#2326)"
    );
}

/// The graph declares the dispose stage between adjudicate and settle:
/// the agent routes its proposal to dispose, dispose routes the
/// consumed packet to the settle filter, and the old direct edges
/// (adjudicate → settle `Next run`, adjudicate → reconcile list ends)
/// are gone — the loop's list-end detection is settle's alone now.
#[test]
fn the_graph_declares_the_dispose_stage_in_the_loop() {
    assert!(
        GRAPH.contains("adjudicate -> dispose"),
        "the adjudicate stage routes its recommendation to the dispose stage"
    );
    assert!(
        GRAPH.contains("dispose -> settle"),
        "the dispose stage hands the consumed packet to the settle filter"
    );
    assert!(
        !GRAPH.contains("adjudicate -> settle"),
        "the agent no longer advances the loop itself — every visit goes \
         through dispose"
    );
    assert!(
        !GRAPH.contains("adjudicate -> reconcile"),
        "the list-end routes are settle's alone (settle routes onward when \
         the batch empties)"
    );
    assert!(
        GRAPH.contains("scripts/dispose.nu"),
        "the dispose stage's script is the recommendation validator"
    );
}

/// The prompt carries the recommendation contract, honestly stated:
/// the agent judges content and proposes; it does not write the
/// verdict. The needles are the contract's load-bearing sentences.
#[test]
fn the_adjudicate_prompt_carries_the_recommendation_contract() {
    // Prose wraps at the column, so needles may straddle line breaks:
    // collapse every whitespace run to one space before matching (the
    // adjudicate-contract-smoke's approach).
    let prompt = ADJUDICATE_PROMPT
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    // The role statement, verbatim.
    assert!(
        prompt.contains("You judge content; you do not write the verdict."),
        "the prompt states the recommendation role honestly"
    );
    // The structured proposal surface and the route label.
    assert!(
        prompt.contains("output.recommendation"),
        "the proposal travels in the context key the dispose stage reads"
    );
    assert!(
        prompt.contains("Recommendation ready"),
        "every response routes the proposal to the dispose stage"
    );
    // The proposal grammar: proposed verdict, cited criteria, and the
    // per-verdict evidence duties.
    assert!(
        prompt.contains("criteria"),
        "the proposal cites the criteria it checked"
    );
    assert!(
        prompt.contains("tree_checks"),
        "a verified proposal carries the per-criterion tree evidence"
    );
    // The blocked review's settle rule survives unchanged (work#2165):
    // an already-landed packet proposes verified, never a repeated
    // parked.
    assert!(
        prompt
            .contains("settle verdict you propose is `merge=verified`, NEVER a repeated `parked`"),
        "the already-landed settle rule stays the agent's proposal contract"
    );
    // The pinned-facet re-contract rule (work#2022) survives unchanged.
    assert!(
        prompt.contains("The pinned-facet re-contract rule"),
        "the re-contract rule is named and findable in the prompt"
    );
    assert!(
        prompt.contains("the verdict is `merge=refused` naming the missing re-contract"),
        "the refusal arm: no re-contract in the same merge, no enable"
    );
    // The content-only refusal rule (work#2171) survives unchanged.
    assert!(
        prompt.contains("a refusal NEVER reasons from"),
        "the mechanical no-PR shape belongs to the plane, never the proposal"
    );
    // The close arm is GONE from the agent's procedure: the closing
    // pass lands it on the verified verdict.
    assert!(
        !prompt.contains("fabro_work_close"),
        "the prompt must not command a tool the toolbox no longer grants"
    );
    assert!(
        !prompt.contains("fabro_run_mark"),
        "the prompt must not command a tool the toolbox no longer grants"
    );
}

/// Door symmetry survives the reshape: every name the trimmed toolbox
/// grants resolves through the named run-tools registry and the catalog
/// (the silent-loss guard, fabro-43cf class).
#[test]
fn every_granted_tool_resolves_through_the_named_registry() {
    let toolbox = adjudicate_toolbox();
    let names: Vec<&str> = toolbox.iter().map(String::as_str).collect();
    let tools = register_named_fabro_run_tools(&services(), &names);
    assert_eq!(
        tools.len(),
        toolbox.len(),
        "every granted name must resolve through the named run-tools registry: {toolbox:?}"
    );
    let catalog = tool_definitions();
    for name in &toolbox {
        assert!(
            catalog.iter().any(|definition| definition.name == name),
            "{name} must be in the fabro tool catalog"
        );
    }
}
