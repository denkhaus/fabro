//! Prompt-content and toolbox pins for the adjudicator's blocked review
//! (denkhaus/work#1968): the close arm exists only when FOUR remote
//! artifacts agree, and nothing in the engine ties them together —
//!
//! - the graph's `x.fabro_tools` grants `fabro_work_close` (without it the
//!   registry skips the name and the agent pass silently loses the close: the
//!   fabro-43cf silent-loss class);
//! - the workflow declares `work_item_close` (ADR-0052: the declaration IS the
//!   capability; a grant the lint's row does not admit is a HARD finding there,
//!   an ungranted tool here is a denial mid-stage);
//! - the named run-tools registry resolves the name (door symmetry);
//! - the prompt carries the procedure in its decided ORDER — verify per
//!   criterion, mark `merge=verified` (the claim holds), close with the
//!   citation, record the note — and the non-confirmation arm leaves the park
//!   untouched.
//!
//! The prompt is the composite the agent sees (the file plus its
//! includes), so the pins read the checked-in files the way
//! `lint-tool-grants.nu` does. Fork-only: an upstream merge cannot drop
//! the pins together with the feature.

use std::sync::Arc;

use fabro_tool::fabro_client::ClientBackend;
use fabro_tool::{FABRO_RUN_MARK_TOOL_NAME, FABRO_WORK_CLOSE_TOOL_NAME, tool_definitions};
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

/// The toolbox carries the close arm, and the declaration carries the
/// grant the door reads: the tool without the grant denies at call time
/// (`close_not_adjudicator`), the grant without the tool never reaches
/// the agent.
#[test]
fn the_adjudicate_toolbox_and_the_declaration_carry_the_close_arm() {
    let toolbox = adjudicate_toolbox();
    assert!(
        toolbox
            .iter()
            .any(|tool| tool == FABRO_WORK_CLOSE_TOOL_NAME),
        "the adjudicate node must grant {FABRO_WORK_CLOSE_TOOL_NAME}: {toolbox:?}"
    );
    assert!(
        toolbox.iter().any(|tool| tool == FABRO_RUN_MARK_TOOL_NAME),
        "the blocked review marks its verdict before the close: {toolbox:?}"
    );
    assert!(
        WORKFLOW_TOML.contains("work_item_close = true"),
        "the workflow must declare the close grant under [run.grants] (ADR-0052)"
    );
    assert!(
        WORKFLOW_TOML.contains("verdict_fields = [\"merge\"]"),
        "the blocked review's verdict is the merge verdict"
    );
}

/// Door symmetry: the granted name resolves through the named run-tools
/// registry and the catalog (the silent-loss guard).
#[test]
fn the_close_arm_resolves_through_the_named_registry() {
    let names = [FABRO_WORK_CLOSE_TOOL_NAME];
    let tools = register_named_fabro_run_tools(&services(), &names);
    assert_eq!(
        tools.len(),
        names.len(),
        "{FABRO_WORK_CLOSE_TOOL_NAME} must resolve through the named run-tools registry"
    );
    assert!(
        tool_definitions()
            .iter()
            .any(|definition| definition.name == FABRO_WORK_CLOSE_TOOL_NAME),
        "{FABRO_WORK_CLOSE_TOOL_NAME} must be in the fabro tool catalog"
    );
}

/// The procedure, in its decided order. The prompt is the only place
/// the agent reads the order, and the order is the contract: a refusal
/// first releases the claim and the close then refuses.
#[test]
fn the_adjudicate_prompt_carries_the_blocked_review_in_order() {
    assert!(
        ADJUDICATE_PROMPT.contains(FABRO_WORK_CLOSE_TOOL_NAME),
        "the prompt must name the close tool it grants"
    );
    let review = ADJUDICATE_PROMPT
        .find("**The blocked review**")
        .expect("the prompt carries the blocked review section");
    let review = &ADJUDICATE_PROMPT[review..];
    let duty = review
        .find("**The observation duty.**")
        .expect("the review section ends at the next decision");
    // Prose wraps at the column; the pins match words, never wrapping.
    let review = review[..duty]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");

    let verify = review
        .find("Verify per criterion, against the tree")
        .expect("the review verifies per criterion");
    // The confirmed arm's OWN mark sentence: the section's intro names
    // the settle rule (work#958) BEFORE the procedure, so the first
    // bare `merge=verified` sits above the verify heading — the order
    // pin reads the procedure step, not the intro.
    let mark = review[verify..]
        .find("fabro_run_mark` the run `merge=verified`")
        .map(|at| verify + at)
        .expect("the review marks the verified verdict");
    let close = review
        .find("Close the item with `fabro_work_close`")
        .expect("the review closes the item");
    let note = review
        .find("Record the resolution as a note")
        .expect("the review records its note");
    assert!(
        verify < mark && mark < close && close < note,
        "the order is verify, mark, close, note"
    );
    assert!(
        review.contains("Never mark `refused` here"),
        "the review forbids the refusal: it releases the claim before the close"
    );
    assert!(
        review.contains("HOLDS its claim through the close"),
        "the review states why the verdict holds the claim"
    );
    assert!(
        review.contains("**On non-confirmation: leave the park untouched.**"),
        "an unconfirmed park is never settled"
    );
    assert!(
        review.contains("your own journal included, authorizes nothing"),
        "the lap's own note is never the marker"
    );
}
