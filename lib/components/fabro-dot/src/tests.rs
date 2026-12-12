use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use super::{GraphPosition, GraphReference, GraphReferenceKind, WorkflowGraph};

fn parse(text: &str) -> WorkflowGraph {
    WorkflowGraph::parse("workflow.fabro", text).unwrap_or_else(|error| panic!("{error}"))
}

fn describe(reference: &GraphReference<'_>) -> String {
    let where_ = reference
        .node
        .map_or_else(String::new, |node| format!("@{node}"));
    let what = match reference.kind {
        GraphReferenceKind::GoalFile { reference } => format!("goal-file:{reference}"),
        GraphReferenceKind::GoalInline { content } => format!("goal-inline:{content}"),
        GraphReferenceKind::ModelStylesheetInline { content } => {
            format!("stylesheet-inline:{content}")
        }
        GraphReferenceKind::Import { reference } => format!("import:{reference}"),
        GraphReferenceKind::ChildWorkflow { reference } => format!("child:{reference}"),
        GraphReferenceKind::FileInline { key, reference } => format!("file:{key}:{reference}"),
        GraphReferenceKind::InlinePrompt { content } => format!("inline:{content}"),
        GraphReferenceKind::Script { reference } => format!("script:{reference}"),
        GraphReferenceKind::ScriptArgument { reference } => {
            format!("script-argument:{reference}")
        }
    };
    format!("{what}{where_}")
}

fn describe_all(graph: &WorkflowGraph, position: GraphPosition) -> Vec<String> {
    graph
        .references(position)
        .unwrap_or_else(|error| panic!("{error}"))
        .iter()
        .map(describe)
        .collect()
}

#[test]
fn reads_the_shape_with_defaults_applied_and_chains_expanded() {
    let graph = parse(
        r#"digraph Branch {
            graph [goal="Implement and validate a feature"]
            rankdir=LR
            node [shape=box, timeout="900s"]

            start     [shape=Mdiamond, label="Start"]
            exit      [shape=Msquare, label="Exit"]
            plan      [label="Plan", prompt="Plan the implementation"]
            implement [label="Implement", prompt="Implement the plan"]
            validate  [label="Validate", prompt="Run tests"]
            gate      [shape=diamond, label="Tests passing?"]

            start -> plan -> implement -> validate -> gate
            gate -> exit      [label="Yes", condition="outcome=succeeded"]
            gate -> implement [label="No", condition="outcome!=succeeded"]
        }"#,
    );

    assert_eq!(graph.name(), "Branch");
    assert_eq!(graph.goal(), Some("Implement and validate a feature"));
    assert_eq!(graph.model_stylesheet(), None);
    assert_eq!(graph.node_count(), 6);
    assert_eq!(graph.edge_count(), 6);
}

#[test]
fn parse_errors_carry_petri_code_and_position() {
    let error = WorkflowGraph::parse("flows/bad.fabro", "digraph A { } extra stuff").unwrap_err();

    assert_eq!(error.code, "dot.syntax");
    assert_eq!(error.file, "flows/bad.fabro");
    assert_eq!((error.line, error.column), (1, 15));
    assert_eq!(
        error.to_string(),
        "flows/bad.fabro:1:15: unexpected `extra` after the graph"
    );

    let error = WorkflowGraph::parse("w.fabro", "not a graph").unwrap_err();
    assert_eq!(error.code, "dot.syntax");
}

#[test]
fn visits_every_reference_kind_once_in_declaration_order() {
    let graph = parse(
        r#"digraph Refs {
            graph [goal="@goal.md", model_stylesheet="{% include 'styles.partial' %}"]
            imported    [import="graphs/child.fabro"]
            child       [stack.child_workflow="children/check.fabro"]
            file_prompt [prompt="@prompts/task.md", output_schema="@schemas/out.json"]
            inline      [prompt="Do the {{ thing }}"]
            keyword     [output_schema="routing"]
        }"#,
    );

    assert_eq!(describe_all(&graph, GraphPosition::Entrypoint), [
        "goal-file:goal.md",
        "stylesheet-inline:{% include 'styles.partial' %}",
        "import:graphs/child.fabro@imported",
        "child:children/check.fabro@child",
        "file:output_schema:schemas/out.json@file_prompt",
        "file:prompt:prompts/task.md@file_prompt",
        "inline:Do the {{ thing }}@inline",
    ]);
}

#[test]
fn script_tokens_become_file_references() {
    let graph = parse(
        r#"digraph Scripts {
            guarded [script="sh .fabro/scripts/guard.sh develop"]
            templated [script="nu scripts/run.nu {{ inputs.mode }}"]
            absolute [script="cat /tmp/flag.txt"]
            plain [script="just qualitygate --condensed"]
            quiet [script="true"]
        }"#,
    );

    assert_eq!(describe_all(&graph, GraphPosition::Entrypoint), [
        "script-argument:.fabro/scripts/guard.sh@guarded",
        "script-argument:scripts/run.nu@templated",
    ]);
}

#[test]
fn runtime_paths_in_argument_position_are_not_references() {
    let graph = parse(
        r#"digraph Runtime {
            mkdir [script="mkdir -p assets/shared && printf one > assets/shared/report.txt"]
            test [script="test -f assets/report.txt"]
            nested [script="mkdir -p sandbox_dir/download_me/nested && printf keep > sandbox_dir/download_me/nested/child.txt"]
            quoted [script="echo 'writes to dup-run-check/prompt-lint'"]
            redirect [script="cat README.md > docs/out/summary.txt"]
        }"#,
    );

    // The walker hands every one of these on as a conditional reference:
    // whether it names a package file is the collector's question.
    assert_eq!(describe_all(&graph, GraphPosition::Entrypoint), [
        "script-argument:assets/shared@mkdir",
        "script-argument:assets/shared/report.txt@mkdir",
        "script-argument:assets/report.txt@test",
        "script-argument:sandbox_dir/download_me/nested@nested",
        "script-argument:sandbox_dir/download_me/nested/child.txt@nested",
        "script-argument:dup-run-check/prompt-lint@quoted",
        "script-argument:docs/out/summary.txt@redirect",
    ]);
}

#[test]
fn a_command_position_token_is_a_reference_even_when_missing() {
    let graph = parse(
        r#"digraph Commands {
            leading [script="scripts/run.sh --fast"]
            chained [script="true && scripts/after.sh; | scripts/piped.sh"]
            second_line [script="true
                scripts/next-line.sh"]
            quoted [script="\"scripts/quoted-command.sh\""]
            subshell [script="( scripts/in-subshell.sh )"]
            wrapped [script="env FLAG=1 scripts/wrapped.sh"]
            background [script="scripts/first.sh & scripts/second.sh"]
        }"#,
    );

    let scripts = describe_all(&graph, GraphPosition::Entrypoint);
    assert!(
        scripts.iter().all(|found| found.starts_with("script:")),
        "{scripts:?}"
    );
    assert_eq!(scripts, [
        "script:scripts/run.sh@leading",
        "script:scripts/after.sh@chained",
        "script:scripts/piped.sh@chained",
        "script:scripts/next-line.sh@second_line",
        "script:scripts/quoted-command.sh@quoted",
        "script:scripts/in-subshell.sh@subshell",
        "script:scripts/wrapped.sh@wrapped",
        "script:scripts/first.sh@background",
        "script:scripts/second.sh@background",
    ]);
}

#[test]
fn argument_position_tokens_are_conditional_references() {
    let graph = parse(
        r#"digraph Arguments {
            script [script="nu scripts/check.nu --work-item"]
            quoted [script="echo \"a/b c/d\" 'dup-run-check/prompt-lint'"]
            templated [script="nu scripts/run.nu {{ inputs.mode }}"]
            absolute [script="cat /tmp/flag.txt"]
        }"#,
    );

    assert_eq!(describe_all(&graph, GraphPosition::Entrypoint), [
        "script-argument:scripts/check.nu@script",
        "script-argument:a/b@quoted",
        "script-argument:c/d@quoted",
        "script-argument:dup-run-check/prompt-lint@quoted",
        "script-argument:scripts/run.nu@templated",
    ]);
}

#[test]
fn script_references_carry_the_line_of_their_token() {
    let graph = parse(
        "digraph L {\n  a [script=\"true\n    scripts/second-line.sh && echo out/a.txt\"]\n}",
    );

    let references = graph.references(GraphPosition::Entrypoint).unwrap();
    let lines = references
        .iter()
        .map(|found| (found.line, describe(found)))
        .collect::<Vec<_>>();
    assert_eq!(lines, [
        (3, "script:scripts/second-line.sh@a".to_owned()),
        (3, "script-argument:out/a.txt@a".to_owned()),
    ]);
}

#[test]
fn references_carry_the_attribute_position() {
    let graph = parse("digraph P {\n  a [label=\"A\",\n     prompt=\"@task.md\"]\n}");

    let references = graph.references(GraphPosition::Entrypoint).unwrap();
    assert_eq!(references.len(), 1);
    assert_eq!((references[0].line, references[0].column), (3, 6));
    assert_eq!(references[0].node, Some("a"));
}

#[test]
fn node_defaults_reach_every_node_declared_under_them() {
    let graph = parse(
        r#"digraph Defaults {
            node [prompt="@shared.md"]
            a
            b [prompt="own prompt"]
            subgraph cluster_x {
                node [output_schema="@x.json"]
                c
            }
            d
        }"#,
    );

    assert_eq!(describe_all(&graph, GraphPosition::Entrypoint), [
        "file:prompt:shared.md@a",
        "inline:own prompt@b",
        "file:output_schema:x.json@c",
        "file:prompt:shared.md@c",
        "file:prompt:shared.md@d",
    ]);
}

#[test]
fn imported_graphs_do_not_emit_model_stylesheet() {
    let graph = parse(
        r#"digraph Imported {
            graph [model_stylesheet="* { reasoning_effort: low; }"]
        }"#,
    );

    assert!(describe_all(&graph, GraphPosition::Imported).is_empty());
    assert_eq!(describe_all(&graph, GraphPosition::Entrypoint), [
        "stylesheet-inline:* { reasoning_effort: low; }"
    ]);
}

#[test]
fn empty_goal_and_non_string_attributes_are_not_references() {
    let graph = parse(
        r#"digraph Quiet {
            graph [goal=""]
            a [prompt=5, import=true]
        }"#,
    );

    assert!(describe_all(&graph, GraphPosition::Entrypoint).is_empty());
}

#[test]
fn rejects_template_syntax_in_references_before_visiting() {
    for (source, kind) in [
        (
            r#"digraph T { imported [import="graphs/{{ name }}.fabro"] }"#,
            "import reference",
        ),
        (
            r#"digraph T { child [stack.child_workflow="{{ inputs.child }}"] }"#,
            "child workflow reference",
        ),
        (
            r#"digraph T { work [prompt="@prompts/{{ lang }}.md"] }"#,
            "file inline reference",
        ),
        (
            r#"digraph T { graph [goal="@{{ goal_file }}"] }"#,
            "graph goal file reference",
        ),
    ] {
        let error = parse(source)
            .references(GraphPosition::Entrypoint)
            .expect_err("template syntax in a file reference must be refused");
        assert_eq!(error.kind().to_string(), kind, "source: {source}");
    }
}

fn repository_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .canonicalize()
        .expect("the repository root should resolve")
}

fn checked_in_workflows(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for directory in [
        ".fabro/workflows",
        "test/dot-compatibility",
        "lib/apps/fabro-cli/tests/it/workflow/fixtures",
    ] {
        for entry in walkdir::WalkDir::new(root.join(directory)).sort_by_file_name() {
            let entry = entry.expect("workflow directory entries should be readable");
            if entry.path().extension().and_then(|ext| ext.to_str()) == Some("fabro") {
                files.push(entry.into_path());
            }
        }
    }
    files
}

/// The checked-in workflow BUNDLES (`.fabro/workflows/*/workflow.fabro`):
/// the graphs whose stage files (prompts, scripts) exist beside them, the
/// only scope the stdin_source contract test can read producer files in.
fn checked_in_workflow_bundles(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in walkdir::WalkDir::new(root.join(".fabro/workflows")).sort_by_file_name() {
        let entry = entry.expect("workflow directory entries should be readable");
        if entry.path().file_name().and_then(|name| name.to_str()) == Some("workflow.fabro") {
            files.push(entry.into_path());
        }
    }
    files
}

/// The walker's output over every checked-in workflow bundle. A change here
/// means the bundler will see a different version closure for one of Fabro's
/// own workflows: read the diff as that.
#[expect(
    clippy::disallowed_methods,
    reason = "unit test reads the checked-in workflow bundles synchronously"
)]
#[test]
fn checked_in_workflows_keep_their_shape_and_references() {
    let root = repository_root();
    let mut report = String::new();
    for path in checked_in_workflows(&root) {
        let relative = path
            .strip_prefix(&root)
            .expect("workflow paths sit under the repository root");
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()));
        let graph = WorkflowGraph::parse(&relative.display().to_string(), &text)
            .unwrap_or_else(|error| panic!("{error}"));
        writeln!(
            report,
            "{}: {} nodes={} edges={}",
            relative.display(),
            graph.name(),
            graph.node_count(),
            graph.edge_count()
        )
        .expect("writing to a String cannot fail");
        for reference in graph.references(GraphPosition::Entrypoint).unwrap() {
            let description = match reference.kind {
                GraphReferenceKind::GoalInline { .. } => "goal-inline".to_string(),
                GraphReferenceKind::ModelStylesheetInline { .. } => "stylesheet-inline".to_string(),
                GraphReferenceKind::InlinePrompt { .. } => {
                    format!("inline@{}", reference.node.unwrap_or_default())
                }
                _ => describe(&reference),
            };
            writeln!(report, "  {description}").expect("writing to a String cannot fail");
        }
    }
    insta::assert_snapshot!(report);
}

/// The stdin_source ↔ output-contract class guard (denkhaus/work#2176,
/// the run 01M9NY44G8R0QVV357Y5GYXEFM incident): every checked-in node
/// that reads `stdin_source="context.<key>"` must have an UPSTREAM
/// producer that DECLARES the key, or the stage reads an empty stdin in
/// production — exactly what parked the incident run (the adjudicate
/// stage taught its proposal as a nested `output` object, the dispose
/// stage's flat `output.recommendation` key resolved to nothing, and
/// the lap soft-exited with the packet still pending).
///
/// The declaration source per producer kind — the strongest statically
/// checkable form, and its honest limit:
///
/// - a COMMAND producer (`script=`) declares the key when its script emits it:
///   an `emit-envelope` call carrying the key as the quoted second argument, or
///   the `output.<key>` literal inside a `context_updates` object (the two
///   shapes every pass script uses);
/// - an AGENT producer (`prompt=`) declares the key when its prompt (plus its
///   `{% include %}`s) teaches the ENVELOPE: the word `context_updates` and the
///   key as a QUOTED JSON key — the form the develop planner prompt has taught
///   since the preflight packet flowed (`"current_item_json": {...}` inside a
///   `context_updates` example). A path-prose mention
///   (`context_updates.output.key`, unquoted) is precisely the ambiguity that
///   produced the incident, so it does NOT count.
///
/// The limit, stated: an agent's emission is never statically provable
/// — the model can still misshape a well-taught key (the engine-side
/// declaration contract is the filed follow-up). This guard pins the
/// TEACHING: a producer whose prompt never states the flat key as a
/// context_updates key is a wiring bug waiting for its lap.
///
/// Scope: the checked-in workflow bundles (`.fabro/workflows`) — the
/// graphs whose stage files exist beside them. Producers are the node's
/// transitive ancestors (run context is run-global, but the wiring
/// convention the guard enforces is producer-feeds-consumer);
/// `parallel.results` is skipped (the fan-in's engine-internal surface,
/// never a stage-emitted key).
#[expect(
    clippy::disallowed_methods,
    reason = "unit test reads the checked-in workflow bundles and their stage files synchronously"
)]
#[test]
fn checked_in_stdin_sources_read_a_declared_output_key() {
    let root = repository_root();
    let mut findings = Vec::new();
    for path in checked_in_workflow_bundles(&root) {
        let relative = path
            .strip_prefix(&root)
            .expect("workflow paths sit under the repository root");
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()));
        let graph = WorkflowGraph::parse(&relative.display().to_string(), &text)
            .unwrap_or_else(|error| panic!("{error}"));
        let workflow_dir = path
            .parent()
            .expect("a workflow bundle sits in its directory")
            .to_path_buf();

        let edges: Vec<(String, String)> = graph
            .edge_pairs()
            .map(|(from, to)| (from.to_string(), to.to_string()))
            .collect();
        let upstream = |node: &str| {
            // Transitive ancestors over the expanded edges.
            let mut seen = std::collections::HashSet::from([node.to_string()]);
            let mut queue = vec![node.to_string()];
            let mut producers = Vec::new();
            while let Some(current) = queue.pop() {
                for (from, to) in &edges {
                    if to == &current && seen.insert(from.clone()) {
                        queue.push(from.clone());
                        producers.push(from.clone());
                    }
                }
            }
            producers
        };

        for node in graph.node_ids() {
            let node_id = node.to_string();
            let Some(source) = graph.node_attr(&node_id, "stdin_source") else {
                continue;
            };
            let key = source
                .strip_prefix("context.")
                .unwrap_or(&source)
                .trim()
                .to_string();
            if key.is_empty() || key == "parallel.results" {
                continue;
            }
            let declared = upstream(&node_id)
                .iter()
                .any(|producer| declares_output(&root, &workflow_dir, &graph, producer, &key));
            if !declared {
                findings.push(format!(
                    "{}: node `{}` reads stdin_source=\"context.{key}\" — no upstream producer \
                     declares the key (command scripts must emit it via emit-envelope or an \
                     output-key context_updates literal; agent prompts must teach the \
                     context_updates envelope with the quoted flat key)",
                    relative.display(),
                    node_id
                ));
            }
        }
    }
    assert!(
        findings.is_empty(),
        "broken stdin_source wiring (the class that parked run 01M9NY44G8R0QVV357Y5GYXEFM):\n  - {}",
        findings.join("\n  - ")
    );
}

/// Whether `producer` declares the emitted context key `key`: a command
/// producer via its script's emission shapes, an agent producer via the
/// envelope its prompt (and the prompt's includes) teaches. The files
/// come from the graph's own reference resolution (the script token and
/// the `@`-prompt), never a re-parse of the attribute text. See the
/// guard's doc comment for the forms and their limit.
#[expect(
    clippy::disallowed_methods,
    reason = "the guard reads the checked-in bundles and their stage files synchronously, like the walker test beside it"
)]
fn declares_output(
    root: &Path,
    workflow_dir: &Path,
    graph: &WorkflowGraph,
    producer: &str,
    key: &str,
) -> bool {
    // The emitted key is "output.<suffix>" (emit-envelope prefixes its
    // key argument); the declaration shapes are the quoted SUFFIX as
    // emit-envelope's key argument, or the full literal inside a
    // context_updates object.
    let suffix = key.strip_prefix("output.").unwrap_or(key).to_string();
    let quoted_suffix = format!("'{suffix}'");
    let quoted_full = format!("\"{key}\"");
    let literal_full = format!("\"output.{suffix}\"");
    let mut declared = false;
    for reference in graph
        .references(GraphPosition::Entrypoint)
        .expect("the bundle parses; its references resolve")
    {
        if reference.node != Some(producer) {
            continue;
        }
        match reference.kind {
            GraphReferenceKind::Script { reference } => {
                let text = std::fs::read_to_string(root.join(reference));
                declared |= text.is_ok_and(|text| {
                    text.contains(&quoted_suffix)
                        || text.contains(&quoted_full)
                        || text.contains(&literal_full)
                });
            }
            // An argument-position package path a pass script may emit
            // through (the shared writers live in .fabro/scripts/lib).
            GraphReferenceKind::ScriptArgument { reference } => {
                let text = std::fs::read_to_string(root.join(reference));
                declared |= text.is_ok_and(|text| {
                    text.contains(&quoted_suffix)
                        || text.contains(&quoted_full)
                        || text.contains(&literal_full)
                });
            }
            GraphReferenceKind::FileInline {
                key: "prompt",
                reference,
            } => {
                let prompt_path = workflow_dir.join(reference);
                let Ok(main) = std::fs::read_to_string(&prompt_path) else {
                    continue;
                };
                // The composite the agent sees: the prompt plus its
                // includes, one level (the lint-tool-grants walk's shape,
                // cycle-flat). Includes resolve beside the prompt file.
                let prompt_dir = prompt_path
                    .parent()
                    .map_or_else(|| workflow_dir.to_path_buf(), Path::to_path_buf);
                let mut composite = main.clone();
                for line in main.lines() {
                    let trimmed = line.trim_start();
                    let Some((head, _)) = trimmed
                        .strip_prefix("{% include \"")
                        .and_then(|rest| rest.split_once("\" %}"))
                    else {
                        continue;
                    };
                    if let Ok(included) = std::fs::read_to_string(prompt_dir.join(head)) {
                        composite.push('\n');
                        composite.push_str(&included);
                    }
                }
                // The taught envelope: the routing envelope is named and
                // the flat key appears as a QUOTED JSON key inside it.
                declared |=
                    composite.contains("context_updates") && composite.contains(&quoted_full);
            }
            GraphReferenceKind::InlinePrompt { content } => {
                declared |= content.contains("context_updates") && content.contains(&quoted_full);
            }
            _ => {}
        }
    }
    declared
}
