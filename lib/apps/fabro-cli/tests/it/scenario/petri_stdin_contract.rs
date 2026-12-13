//! The stdin_source ↔ directive contract at the engine (denkhaus/work#2176,
//! the run 01M9NY44G8R0QVV357Y5GYXEFM incident): a producer stage's
//! `context_updates` reach a consumer's `stdin_source` through the run
//! context under FLAT keys — the exact pair the adjudicator's dispose
//! stage runs (`stdin_source="context.output.recommendation"`).
//!
//! Two arms pin the class:
//! - the FIXED contract: the agent's final text carries the routing envelope
//!   with the flat quoted key `"output.recommendation"` — the engine parses the
//!   directive, merges the key into the run context, and the consumer's stdin
//!   carries the recommendation JSON;
//! - the PRODUCTION failure shape: the agent nests the proposal under an
//!   `"output"` object (`context_updates: {"output": {"recommendation": ...}}`)
//!   — the engine resolves the flat key, finds nothing, and the consumer's
//!   stdin is EMPTY. The shape is pinned so the failure mode stays
//!   engine-visible: a "fix" that silently path-navigates the lookup would
//!   paper over the class instead of teaching the flat key.
//!
//! The consumer script writes its stdin to a marker file — the smoke
//! reads the file, not the stage's fate.

#![expect(
    clippy::disallowed_methods,
    reason = "these scenarios stage workspaces with sync std::fs, start a real server subprocess and poll processes"
)]

use std::path::Path;

use fabro_static::EnvVars;
use fabro_test::{TwinScenario, TwinScenarios, test_context, twin_openai};
use fabro_types::RunStatusKind;

use super::petri::{RunningServer, run_detached_with, wait_for_status, write_petri_workflow};

const MODEL: &str = "gpt-5.4";
const PROMPT: &str = "Judge the packet; write the recommendation.";

/// The workflow mirroring the adjudicator's contract pair: the agent's
/// final text is the routing directive; the consumer reads the
/// recommendation off its stdin and writes it where the test reads it.
fn stdin_contract_dot(markers: &Path) -> String {
    let sink = markers.join("stdin.json").display().to_string();
    format!(
        "digraph StdinContract {{\n  graph [goal=\"Feed the proposal through\", \
         default_max_retries=0]\n  start [shape=Mdiamond]\n  exit [shape=Msquare]\n  judge \
         [shape=box, label=\"Judge\", prompt=\"{PROMPT}\", output_schema=\"routing\", \
         max_retries=0]\n  dispose [shape=parallelogram, label=\"Dispose\", \
         script=\"cat > {sink}\", stdin_source=\"context.output.recommendation\", \
         output_schema=\"routing\", max_retries=0]\n  start -> judge\n  judge -> dispose\n  \
         dispose -> exit\n}}\n"
    )
}

/// The flat-key envelope: the fixed contract's emission — the proposal
/// rides `context_updates` under the ONE quoted key the consumer's
/// `stdin_source` names.
fn flat_envelope() -> String {
    r#"The packet is judged.

```json
{
  "outcome": "succeeded",
  "context_updates": {
    "output.recommendation": {
      "run": "01TARGETRUN0000000000000001",
      "verdict": "verified",
      "why": "the judged rationale",
      "criteria": [{"claim": "c1", "source": "tree path"}],
      "tree_checks": ["c1 PASS at src/lib.rs"]
    }
  }
}
```
"#
    .to_string()
}

/// The production failure shape (run 01M9NY44G8R0QVV357Y5GYXEFM): the
/// same proposal, nested under an `"output"` object — well-meant, and
/// invisible to the flat-key lookup.
fn nested_envelope() -> String {
    r#"The packet is judged.

```json
{
  "outcome": "succeeded",
  "context_updates": {
    "output": {
      "recommendation": {
        "run": "01TARGETRUN0000000000000001",
        "verdict": "verified",
        "why": "the judged rationale",
        "criteria": [{"claim": "c1", "source": "tree path"}],
        "tree_checks": ["c1 PASS at src/lib.rs"]
      }
    }
  }
}
```
"#
    .to_string()
}

async fn run_one_arm(
    envelope: String,
    markers: &Path,
) -> (
    String,
    RunningServer,
    &'static fabro_test::TwinOpenAi,
    String,
) {
    let context = test_context!();
    let twin = twin_openai().await;
    let namespace = format!("{}::{}::{}", module_path!(), line!(), envelope.len());
    let server = RunningServer::start_with(
        &format!(
            "\n[llm.providers.openai]\nbase_url = \"{}\"\n",
            twin.base_url
        ),
        &[(EnvVars::OPENAI_API_KEY, &namespace)],
    )
    .await;
    TwinScenarios::new(namespace.clone())
        .scenario(
            TwinScenario::responses(MODEL)
                .input_contains(PROMPT)
                .text(envelope),
        )
        .load(twin)
        .await;
    let workspace = write_petri_workflow(&context, &stdin_contract_dot(markers));
    let run_id = run_detached_with(&context, &server, &workspace, &[
        "--auto-approve",
        "--provider",
        "openai",
        "--model",
        MODEL,
    ]);
    wait_for_status(&server, &run_id, &[
        RunStatusKind::Succeeded,
        RunStatusKind::Failed,
    ])
    .await;
    (run_id, server, twin, namespace)
}

/// The fixed contract delivers; the production failure shape delivers
/// nothing. One engine path, two emissions — the class pinned at the
/// seam the incident broke.
#[tokio::test(flavor = "multi_thread")]
async fn the_recommendation_reaches_stdin_under_its_flat_key_and_the_nested_shape_does_not() {
    let context = test_context!();
    let flat_markers = context.temp_dir.join("flat");
    let nested_markers = context.temp_dir.join("nested");
    std::fs::create_dir_all(&flat_markers).expect("the marker dirs create");
    std::fs::create_dir_all(&nested_markers).expect("the marker dirs create");

    // The fixed contract: the flat quoted key — the recommendation
    // reaches the consumer's stdin verbatim.
    let (_flat_run, flat_server, twin, namespace) =
        run_one_arm(flat_envelope(), &flat_markers).await;
    let flat = std::fs::read_to_string(flat_markers.join("stdin.json"))
        .unwrap_or_else(|error| panic!("the flat-key arm writes the consumer's stdin: {error}"));
    if flat.trim().is_empty() {
        let logs = twin.request_logs(&namespace).await;
        let inputs: Vec<String> = logs["requests"]
            .as_array()
            .map(|requests| {
                requests
                    .iter()
                    .map(|request| {
                        request["input_text"]
                            .as_str()
                            .unwrap_or_default()
                            .chars()
                            .take(120)
                            .collect::<String>()
                    })
                    .collect()
            })
            .unwrap_or_default();
        panic!(
            "the flat-key arm delivered no stdin; twin requests seen: {inputs:?}\nfirst response: {logs:?}"
        );
    }
    let recommendation: serde_json::Value =
        serde_json::from_str(flat.trim()).expect("the recommendation arrives as JSON");
    assert_eq!(
        recommendation["run"], "01TARGETRUN0000000000000001",
        "the proposal rides the flat key end to end: {recommendation}"
    );
    assert_eq!(recommendation["verdict"], "verified", "{recommendation}");
    flat_server.shutdown();

    // The production failure shape: the nested object never resolves —
    // the consumer's stdin is EMPTY (the incident run's dispose read
    // exactly this). Pinned so the failure mode stays engine-visible.
    let (_nested_run, nested_server, _t, _n) =
        run_one_arm(nested_envelope(), &nested_markers).await;
    let nested = std::fs::read_to_string(nested_markers.join("stdin.json"))
        .expect("the consumer stage runs and writes its stdin file");
    assert!(
        nested.trim().is_empty(),
        "the nested `output` object must NOT reach the flat-key stdin — the incident's \
         failure mode, pinned: {nested}"
    );
    nested_server.shutdown();
}
