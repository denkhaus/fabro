//! The projection of a Petri run: the view built live, as the run appends
//! its records, equals the view rebuilt from the records alone; a view that
//! missed its wake-ups catches up on the next signal; a crash between the
//! record commit and the view transaction is recovered by applying only the
//! missing suffix; a run title folds while its stage's firing still runs
//! (an unpositioned record never waits behind a held positioned one,
//! denkhaus/work#1181); two projectors over one store agree over nested
//! child executions; a torn tail holds the view where it stands; and a pass
//! over a live run costs its new records, with the cache that makes it so
//! dropped at a restart, after the idle period and at the run's finish.
//!
//! Built-in Host scopes run in process without a plugin executable.

mod support;

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use fabro_db::DbPool;
use fabro_db::test_support::fully_migrated_in_memory_pool;
use fabro_interview::ControlInterviewer;
use fabro_petri::blobs::{Blobs, RunBlobs};
use fabro_petri::check::Launch;
use fabro_petri::engine::{self, RunStatus as EngineRunStatus};
use fabro_petri::interview::{Approval, FabroInterviewer};
use fabro_petri::projector::{self, Projector};
use fabro_petri::providers::SandboxProviderConfig;
use fabro_petri::runtime::RuntimeSpec;
use fabro_petri::{SqliteRunStore, providers, test_support as petri_support};
use fabro_store::BlobStore;
use fabro_store::platform_records::{
    InterviewAnsweredRecord, ObservationRecordedRecord, OperatorQuestionAskedRecord,
    OperatorQuestionExpiredRecord, PlatformRecord, PlatformRecordStore, RunCreatedRecord,
    RunLifecycleKind, RunLifecycleRecord, RunOrchestrationRecord, RunTitleRecord, StagePosition,
};
use fabro_types::{
    BlobHash, BlockedReason, FailureReason, OrchestrationField, OrchestrationVerdict,
    PetriAdmission, PetriGraphRef, QuestionType, RunId, RunStatus, StageHandler, StageId,
    StageState, SuccessReason, test_support as types_support,
};
use petri_execution::host::{self, HostRun};
use petri_frontend_fabro::Fabro;
use petri_runtime::RunOptions;
use petri_runtime::executor::Retention;
use petri_runtime::frontend::CompileInputs;
use petri_runtime::ir::RunStatus as PetriRunStatus;
use petri_store::{Access, OwnerId, RunKey, RunStore};
use tokio::fs;
use tokio::time::sleep;

const COMMAND_WORKFLOW: &str = r#"digraph Command {
    graph [goal="Run one command"]
    start [shape=Mdiamond]
    exit [shape=Msquare]
    say [shape=parallelogram, script="echo hello from petri"]
    start -> say -> exit
}"#;

/// Two branches, each a command, joined by a fan-in.
const PARALLEL_WORKFLOW: &str = r#"digraph Parallel {
    graph [goal="Run two branches"]
    start [shape=Mdiamond]
    exit [shape=Msquare]
    fork [shape=component]
    a [shape=parallelogram, script="echo a"]
    b [shape=parallelogram, script="echo b"]
    merge [shape=tripleoctagon]
    report [shape=parallelogram, script="echo done"]
    start -> fork
    fork -> a
    fork -> b
    a -> merge
    b -> merge
    merge -> report -> exit
}"#;

const SETTINGS: &str = "_version = 1\n\n[workflow]\ngraph = \"workflow.fabro\"\n";

/// One yes/no gate whose branches leave a marker file each.
fn gate_workflow(markers: &Path, gate_attrs: &str) -> String {
    format!(
        r#"digraph Gate {{
    graph [goal="Ask once"]
    start [shape=Mdiamond]
    exit [shape=Msquare]
    gate [shape=hexagon, label="Go?", question_type="yes_no"{gate_attrs}]
    yes [shape=parallelogram, script="touch {dir}/yes"]
    no [shape=parallelogram, script="touch {dir}/no"]
    start -> gate
    gate -> yes [label="[Y] Yes"]
    gate -> no [label="[N] No"]
    yes -> exit
    no -> exit
}}"#,
        dir = markers.display()
    )
}

/// A gate after a stage with a response, whose affirmative edge says what
/// choosing it means and shows a sample: the facts the interview dock
/// shows beside the choices.
fn described_gate_workflow(markers: &Path) -> String {
    format!(
        r#"digraph Gate {{
    graph [goal="Ask with context"]
    start [shape=Mdiamond]
    exit [shape=Msquare]
    plan [shape=parallelogram, output_schema="routing", script="echo '{{\"outcome\": \"succeeded\", \"context_updates\": {{\"last_stage\": \"plan\", \"response.plan\": \"Ship the fix in one commit.\"}}}}'"]
    gate [shape=hexagon, label="Deploy?", timeout="1500ms", human.default_choice="no"]
    yes [shape=parallelogram, script="touch {dir}/yes"]
    no [shape=parallelogram, script="touch {dir}/no"]
    start -> plan -> gate
    gate -> yes [label="[Y] Yes", "human.description"="Merge and deploy to production", "human.preview"="deploy --prod"]
    gate -> no [label="[N] No"]
    yes -> exit
    no -> exit
}}"#,
        dir = markers.display()
    )
}

/// A fresh in-memory database carrying the FULL production migration set,
/// applied by the same migrator the fabro-server suite runs — the fixture
/// schema cannot drift from the production shape (work#1421).
async fn pool() -> DbPool {
    fully_migrated_in_memory_pool()
        .await
        .expect("the in-memory pool migrates")
}

fn hello_bundle() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.fabro/workflows/hello")
}

async fn install_bundle(root: &Path, name: &str, files: &[(&str, &str)]) -> PathBuf {
    let bundle = root.join(".fabro").join("workflows").join(name);
    fs::create_dir_all(&bundle)
        .await
        .expect("the bundle directory is creatable");
    for (file, text) in files {
        if let Some(parent) = Path::new(file).parent() {
            fs::create_dir_all(bundle.join(parent))
                .await
                .expect("the bundle sub-directory is creatable");
        }
        fs::write(bundle.join(file), text)
            .await
            .expect("the bundle file is writable");
    }
    bundle.join("workflow.fabro")
}

fn run_options(run_dir: &Path, run_id: RunId) -> RunOptions {
    let mut options = RunOptions::new(run_dir);
    options.grace = Duration::from_secs(2);
    options.retention = Retention::Never;
    options.echo = false;
    options.run_key = Some(RunKey::new(run_id.to_string()));
    options
}

/// The run's `run.created` platform record, as the create handler writes it,
/// and the `running` lifecycle record the execute path writes. `graph_source`
/// is the graph as the run's spec carries it: the fork's `x.kind` exit
/// classification reads it back (fabro-8615).
async fn create_run(pool: &DbPool, run_id: RunId, goal: &str, graph_source: &str) {
    let store = PlatformRecordStore::new(pool.clone());
    let mut spec = types_support::test_run_spec();
    spec.run_id = run_id;
    spec.graph_source = Some(graph_source.to_string());
    spec.admission = PetriAdmission {
        graph:    PetriGraphRef {
            blob:   BlobHash::new(b"graph"),
            digest: "digest".to_string(),
        },
        children: Vec::new(),
    };
    store
        .append(
            &run_id,
            &PlatformRecord::RunCreated(RunCreatedRecord {
                spec,
                title: Some(goal.to_string()),
                parent_id: None,
                retried_from: None,
                web_url: None,
            }),
            None,
        )
        .await
        .expect("the created record stores");
    for (transition, status) in [
        (RunLifecycleKind::Runnable, RunStatus::Runnable),
        (RunLifecycleKind::Starting, RunStatus::Starting),
        (RunLifecycleKind::Running, RunStatus::Running),
    ] {
        store
            .append(
                &run_id,
                &PlatformRecord::RunLifecycle(
                    RunLifecycleRecord::new(transition).with_status(status),
                ),
                None,
            )
            .await
            .expect("the lifecycle record stores");
    }
}

/// Run `workflow` to completion on the real registry over `store`.
async fn run_workflow(
    store: Arc<dyn RunStore>,
    blobs: Arc<dyn Blobs>,
    run_dir: &Path,
    run_id: RunId,
    workflow: &Path,
    stubs: bool,
) {
    let runtime =
        providers::standard_runtime(&SandboxProviderConfig::default()).frontend(Fabro::new());
    let runtime = if stubs {
        petri_attractor_steps::register_stubs(runtime)
    } else {
        petri_attractor_steps::register(runtime)
    };
    // A large stage value goes to Fabro's blob table, as it does under the
    // worker and the server.
    let runtime = runtime.capability(RunBlobs::output_store(blobs));
    let rt = runtime.store(store).options(run_options(run_dir, run_id));
    let lowered = rt
        .check(workflow, None, None, &CompileInputs::new())
        .expect("the workflow file loads");
    let graph = lowered
        .graph
        .unwrap_or_else(|| panic!("the workflow lowers: {:?}", lowered.diagnostics));
    let host_run = HostRun::new(graph).with_children(lowered.children);
    let report = host::run_configured(&rt, host_run, |_, _| {})
        .await
        .expect("the run completes");
    assert_eq!(
        report.status,
        PetriRunStatus::Success,
        "errors: {:?}",
        report.state.errors()
    );
}

/// A scenario: its bundle installed, its run created in the database.
struct Scenario {
    pool:     DbPool,
    run_id:   RunId,
    workflow: PathBuf,
    run_dir:  PathBuf,
    stubs:    bool,
    _root:    tempfile::TempDir,
}

async fn scenario(name: &str, files: &[(&str, &str)], stubs: bool) -> Scenario {
    let root = tempfile::tempdir().expect("a temp dir");
    let workflow = install_bundle(root.path(), name, files).await;
    let graph_source = files
        .iter()
        .find(|(file, _)| *file == "workflow.fabro")
        .map_or("", |(_, text)| *text);
    let pool = pool().await;
    let run_id = RunId::new();
    create_run(&pool, run_id, name, graph_source).await;
    Scenario {
        pool,
        run_id,
        workflow,
        run_dir: root.path().join("run"),
        stubs,
        _root: root,
    }
}

async fn hello_scenario() -> Scenario {
    let bundle = hello_bundle();
    let workflow = fs::read_to_string(bundle.join("workflow.fabro"))
        .await
        .expect("the hello workflow is checked in");
    let settings = fs::read_to_string(bundle.join("workflow.toml"))
        .await
        .expect("the hello settings are checked in");
    scenario(
        "hello",
        &[("workflow.fabro", &workflow), ("workflow.toml", &settings)],
        true,
    )
    .await
}

async fn command_scenario() -> Scenario {
    scenario(
        "command",
        &[
            ("workflow.fabro", COMMAND_WORKFLOW),
            ("workflow.toml", SETTINGS),
        ],
        false,
    )
    .await
}

/// A command whose output is above Petri's offload threshold.
/// Above Petri's 100 KiB offload threshold, and BIT-EXACT: the scenario
/// writes a payload file and the stage cats it. A generator piped into a
/// limiter (`yes … | head -n`) closes its pipe by timing, and the live fold
/// and the replay then saw different tails of the same output under load
/// (live 136000 != rebuilt 134045, fabro-b60d) — the byte count must not
/// depend on when a writer dies.
const LARGE_OUTPUT_BYTES: usize = 128 * 1024;

/// The stage's exact stdout: `LARGE_OUTPUT_BYTES` bytes of `x`, no newline.
fn large_output_payload() -> String {
    "x".repeat(LARGE_OUTPUT_BYTES)
}

fn large_output_workflow(payload: &Path) -> String {
    format!(
        r#"digraph Large {{
    graph [goal="Print a lot"]
    start [shape=Mdiamond]
    exit [shape=Msquare]
    big [shape=parallelogram, script="cat {payload}"]
    start -> big -> exit
}}"#,
        payload = payload.display()
    )
}

async fn large_output_scenario() -> Scenario {
    let root = tempfile::tempdir().expect("a temp dir");
    let payload_path = root.path().join("large-output.txt");
    fs::write(&payload_path, large_output_payload())
        .await
        .expect("the payload is writable");
    let graph = large_output_workflow(&payload_path);
    let workflow = install_bundle(root.path(), "large", &[
        ("workflow.fabro", &graph),
        ("workflow.toml", SETTINGS),
    ])
    .await;
    let pool = pool().await;
    let run_id = RunId::new();
    create_run(&pool, run_id, "large", &graph).await;
    Scenario {
        pool,
        run_id,
        workflow,
        run_dir: root.path().join("run"),
        stubs: false,
        _root: root,
    }
}

async fn parallel_scenario() -> Scenario {
    scenario(
        "parallel",
        &[
            ("workflow.fabro", PARALLEL_WORKFLOW),
            ("workflow.toml", SETTINGS),
        ],
        false,
    )
    .await
}

/// Run the scenario live: every append signals the projector, and the view
/// settles before the run is compared with its rebuild.
async fn run_live(scenario: &Scenario) -> Arc<Projector> {
    let projector = Projector::new(scenario.pool.clone(), scenario.pool.clone());
    projector.signal(scenario.run_id);
    let store = projector.observe_store(Arc::new(SqliteRunStore::new(scenario.pool.clone())));
    run_workflow(
        store,
        Arc::new(BlobStore::new(scenario.pool.clone())),
        &scenario.run_dir,
        scenario.run_id,
        &scenario.workflow,
        scenario.stubs,
    )
    .await;
    projector.settle(scenario.run_id).await;
    projector
}

/// Run the scenario with no projector attached: the records land and
/// nothing wakes the view.
async fn run_unobserved(scenario: &Scenario) {
    run_workflow(
        Arc::new(SqliteRunStore::new(scenario.pool.clone())),
        Arc::new(BlobStore::new(scenario.pool.clone())),
        &scenario.run_dir,
        scenario.run_id,
        &scenario.workflow,
        scenario.stubs,
    )
    .await;
}

/// Every path where two JSON values differ, with both sides.
fn diff_json(path: &str, left: &serde_json::Value, right: &serde_json::Value) -> Vec<String> {
    use serde_json::Value;
    match (left, right) {
        (Value::Object(left), Value::Object(right)) => {
            let keys: BTreeSet<&String> = left.keys().chain(right.keys()).collect();
            keys.into_iter()
                .flat_map(|key| {
                    diff_json(
                        &format!("{path}/{key}"),
                        left.get(key).unwrap_or(&Value::Null),
                        right.get(key).unwrap_or(&Value::Null),
                    )
                })
                .collect()
        }
        (Value::Array(left), Value::Array(right)) if left.len() == right.len() => left
            .iter()
            .zip(right)
            .enumerate()
            .flat_map(|(index, (left, right))| diff_json(&format!("{path}[{index}]"), left, right))
            .collect(),
        _ if left == right => Vec::new(),
        _ => vec![format!("{path}: live {left} != rebuilt {right}")],
    }
}

fn json<T: serde::Serialize>(value: &T) -> serde_json::Value {
    serde_json::to_value(value).expect("the value serializes")
}

/// The stored view equals the view rebuilt from the records alone: the
/// projection, the positions and the delivery sequence.
async fn assert_view_equals_rebuild(pool: &DbPool, run_id: RunId) {
    let stored = petri_support::stored_projection(pool, run_id)
        .await
        .expect("the stored projection reads")
        .expect("the run has a stored projection");
    let (stored_positions, stored_stream_seq) = petri_support::stored_positions(pool, run_id)
        .await
        .expect("the positions read")
        .expect("the run has positions");
    let (rebuilt, positions, stream_seq) = petri_support::rebuild(pool, pool, run_id)
        .await
        .expect("the run rebuilds");
    let rebuilt = rebuilt.expect("the rebuild has a projection");
    let differences = diff_json("", &json(&stored), &json(&rebuilt));
    assert!(
        differences.is_empty(),
        "live view differs from the rebuild at:\n{}",
        differences.join("\n")
    );
    let mut stored_positions = stored_positions;
    let mut positions = positions;
    stored_positions.petri.sort();
    positions.petri.sort();
    assert_eq!(stored_positions, positions);
    assert_eq!(stored_stream_seq, stream_seq);
    let stream = petri_support::stored_stream(pool, run_id)
        .await
        .expect("the stream reads");
    let seqs: Vec<u64> = stream.iter().map(|(seq, _, _)| *seq).collect();
    assert_eq!(
        seqs,
        (1..=stream_seq).collect::<Vec<_>>(),
        "contiguous stream"
    );
}

async fn stage_states(pool: &DbPool, run_id: RunId) -> Vec<(String, StageState)> {
    let stored = petri_support::stored_projection(pool, run_id)
        .await
        .expect("the stored projection reads")
        .expect("the run has a stored projection");
    stored
        .iter_stages()
        .map(|(id, stage)| (id.to_string(), stage.state))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_hello_bundle_projects_live_as_it_rebuilds() {
    let scenario = hello_scenario().await;
    run_live(&scenario).await;
    assert_view_equals_rebuild(&scenario.pool, scenario.run_id).await;
    let stored = petri_support::stored_projection(&scenario.pool, scenario.run_id)
        .await
        .expect("reads")
        .expect("stored");
    assert!(
        matches!(stored.status, RunStatus::Succeeded { .. }),
        "{:?}",
        stored.status
    );
    assert!(stored.conclusion.is_some(), "the run concluded");
    let states = stage_states(&scenario.pool, scenario.run_id).await;
    assert!(
        states
            .iter()
            .any(|(label, state)| label.starts_with("start@") && *state == StageState::Succeeded),
        "{states:?}"
    );
}

/// A command's offloaded output reaches the view as its `blob://`
/// reference, never as the bytes the live log accumulated.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_large_output_projects_as_its_blob_reference() {
    let scenario = large_output_scenario().await;
    run_live(&scenario).await;
    assert_view_equals_rebuild(&scenario.pool, scenario.run_id).await;
    let stored = petri_support::stored_projection(&scenario.pool, scenario.run_id)
        .await
        .expect("reads")
        .expect("stored");
    let big = stored
        .stage(&StageId::new("big", 1))
        .expect("the command stage is shown");
    let output = big.output.as_deref().expect("the stage has an output");
    assert!(
        fabro_types::parse_blob_ref(output).is_some(),
        "the output is a blob reference: {} bytes, {}",
        output.len(),
        &output[..output.len().min(80)]
    );
    // The fixture STATES its exact byte count (fabro-b60d): the live fold and
    // the rebuild must agree on the blob's content, not only on its
    // reference, so a timing-dependent tail can never creep back in.
    let hash = fabro_types::parse_blob_ref(output).expect("a well-formed reference");
    let table = BlobStore::new(scenario.pool.clone());
    let bytes = Blobs::read(&table, &hash)
        .await
        .expect("the blob table reads")
        .expect("the blob is in the table");
    assert_eq!(
        bytes.len(),
        LARGE_OUTPUT_BYTES,
        "the blob carries exactly the fixture's byte count"
    );
    assert!(
        bytes.iter().all(|byte| *byte == b'x'),
        "and exactly the fixture's bytes"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_workflow_projects_live_as_it_rebuilds() {
    let scenario = command_scenario().await;
    run_live(&scenario).await;
    assert_view_equals_rebuild(&scenario.pool, scenario.run_id).await;
    let stored = petri_support::stored_projection(&scenario.pool, scenario.run_id)
        .await
        .expect("reads")
        .expect("stored");
    let say = stored
        .stage(&StageId::new("say", 1))
        .expect("the command stage is shown");
    assert_eq!(say.state, StageState::Succeeded);
    assert_eq!(say.handler, Some(StageHandler::Command));
    assert!(
        say.output
            .as_deref()
            .is_some_and(|output| output.contains("hello from petri")),
        "{:?}",
        say.output
    );
    assert!(say.timing.is_some());
    let states = stage_states(&scenario.pool, scenario.run_id).await;
    assert_eq!(states.len(), 3, "start, say, exit: {states:?}");
}

/// The `say` stage's `(execution, firing)` as the engine's own rows name
/// them: the position an observation record must carry to land on the
/// stage (ADR-0038's fold key). The command fixture fires start, `say`,
/// exit in graph order, so `say` is the second started firing of the
/// first execution — the fold assertion itself proves the pair right.
async fn say_position(pool: &DbPool, run_id: RunId) -> (u64, u64) {
    let rows = petri_rows(pool, run_id).await;
    let execution = rows
        .iter()
        .find_map(|(log, _, _, json)| {
            let value = serde_json::from_str::<serde_json::Value>(json.as_str()).ok()?;
            if log != "coordinator" || value["body"]["event"] != "execution.declared" {
                return None;
            }
            value["body"]["execution"].as_u64()
        })
        .expect("the coordinator declares an execution");
    let log = format!("execution {execution}");
    let mut firings = rows.iter().filter_map(|(row_log, _, _, json)| {
        let value = serde_json::from_str::<serde_json::Value>(json.as_str()).ok()?;
        if row_log != &log || value["body"]["event"] != "step.started" {
            return None;
        }
        value["body"]["firing"].as_u64()
    });
    let _start = firings.next().expect("start fires");
    let say = firings.next().expect("say fires after start");
    (execution, say)
}

/// An `observation.recorded` platform record folds onto the stage its
/// position names — the stage view carries the entry with its record
/// `seq` (the identity the link seam references), and a record for an
/// unknown firing stays in the stream without a stage (ADR-0038).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_operator_question_surfaces_and_closes_from_platform_records() {
    let scenario = command_scenario().await;
    let projector = run_live(&scenario).await;
    let store = PlatformRecordStore::new(scenario.pool.clone());
    let append = |record: PlatformRecord| {
        let store = store.clone();
        let run_id = scenario.run_id;
        async move {
            store
                .append(&run_id, &record, None)
                .await
                .expect("the operator record stores");
        }
    };
    let settle = || async {
        projector.signal(scenario.run_id);
        projector.settle(scenario.run_id).await;
        petri_support::stored_projection(&scenario.pool, scenario.run_id)
            .await
            .expect("reads")
            .expect("stored")
    };

    // The question surfaces as a pending interview from its platform
    // record alone (denkhaus/work#2054): no Petri record exists for it.
    append(PlatformRecord::OperatorQuestionAsked(
        OperatorQuestionAskedRecord {
            question_id:     "operator~1".to_string(),
            question:        "Which layout?".to_string(),
            options:         vec![fabro_types::InterviewOption {
                key:         "compact".to_string(),
                label:       "Compact cards".to_string(),
                description: None,
                preview:     None,
            }],
            context:         Some("the fork's background".to_string()),
            timeout_seconds: 600,
        },
    ))
    .await;
    let stored = settle().await;
    let pending = stored
        .pending_interviews
        .get("operator~1")
        .expect("the operator question is pending");
    assert_eq!(pending.question.question_type, QuestionType::MultipleChoice);
    assert_eq!(pending.question.stage, "operator");
    assert!(pending.question.allow_freeform);
    // The question does NOT freeze the run as human_needed: work#1908's
    // freeze is the Petri gate's contract, and the door retires the
    // question itself by answer or expiry.
    assert_ne!(stored.status, RunStatus::HumanNeeded);

    // The answer retires it: the interview.answered record closes a
    // tool-asked question the way Petri's own answer event closes a gate.
    append(PlatformRecord::InterviewAnswered(InterviewAnsweredRecord {
        question:  "operator~1".to_string(),
        principal: None,
        channel:   None,
        text:      None,
        answer:    Some("compact".to_string()),
    }))
    .await;
    let stored = settle().await;
    assert!(
        !stored.pending_interviews.contains_key("operator~1"),
        "the answered question is retired"
    );

    // The expiry retires an unanswered one the same way.
    append(PlatformRecord::OperatorQuestionAsked(
        OperatorQuestionAskedRecord {
            question_id:     "operator~2".to_string(),
            question:        "Freeform, which layout?".to_string(),
            options:         Vec::new(),
            context:         None,
            timeout_seconds: 1,
        },
    ))
    .await;
    let stored = settle().await;
    let pending = stored
        .pending_interviews
        .get("operator~2")
        .expect("the second question is pending");
    assert_eq!(pending.question.question_type, QuestionType::Freeform);

    append(PlatformRecord::OperatorQuestionExpired(
        OperatorQuestionExpiredRecord {
            question_id: "operator~2".to_string(),
        },
    ))
    .await;
    let stored = settle().await;
    assert!(
        !stored.pending_interviews.contains_key("operator~2"),
        "the expired question is retired"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_observation_record_folds_onto_its_stage() {
    let scenario = command_scenario().await;
    let projector = run_live(&scenario).await;
    let (execution, firing) = say_position(&scenario.pool, scenario.run_id).await;
    let store = PlatformRecordStore::new(scenario.pool.clone());
    store
        .append(
            &scenario.run_id,
            &PlatformRecord::ObservationRecorded(ObservationRecordedRecord {
                category: fabro_types::ObservationCategory::Painpoint,
                text: "the gate refused every push because a run PR stayed open".to_string(),
                execution,
                firing,
            }),
            Some(StagePosition { execution, firing }),
        )
        .await
        .expect("the observation record stores");
    // A record whose position names no firing of this run: it stays in
    // the stream and never reaches a stage.
    store
        .append(
            &scenario.run_id,
            &PlatformRecord::ObservationRecorded(ObservationRecordedRecord {
                category: fabro_types::ObservationCategory::Note,
                text: "an orphaned entry".to_string(),
                execution,
                firing: firing + 9000,
            }),
            Some(StagePosition {
                execution,
                firing: firing + 9000,
            }),
        )
        .await
        .expect("the orphaned record stores");
    projector.signal(scenario.run_id);
    projector.settle(scenario.run_id).await;

    let stored = petri_support::stored_projection(&scenario.pool, scenario.run_id)
        .await
        .expect("reads")
        .expect("stored");
    let say = stored
        .stage(&StageId::new("say", 1))
        .expect("the command stage is shown");
    assert_eq!(
        say.observations,
        vec![fabro_types::StageObservation {
            seq:      5,
            category: fabro_types::ObservationCategory::Painpoint,
            text:     "the gate refused every push because a run PR stayed open".to_string(),
        }],
        "the entry folds with its record seq; the orphan does not"
    );
}

/// A run title appended while its stage's firing is still running folds
/// into the view at once (denkhaus/work#1181): the hold-back rule waits
/// only on POSITIONED records whose firing has not finished — an
/// observation of the running stage — and never cascades onto the
/// unpositioned `run.title` record `fabro_run_set_title` appends. A
/// successful set-title call must show on the very next read, not after
/// the stage's finish.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_title_folds_while_its_stages_firing_runs() {
    // The body's frames (a full row set per cut) exceed the future budget;
    // box it like the projector's own startup pass does.
    Box::pin(the_run_title_folds_while_its_stages_firing_runs()).await;
}

async fn the_run_title_folds_while_its_stages_firing_runs() {
    let scenario = command_scenario().await;
    run_unobserved(&scenario).await;
    let rows = petri_rows(&scenario.pool, scenario.run_id).await;
    let replayed = copy_run_without_records(&scenario.pool, scenario.run_id).await;
    let (execution, say) = say_position(&scenario.pool, scenario.run_id).await;
    let execution_log = format!("execution {execution}");

    // The Petri logs cut mid-run: the execution log through the say
    // firing's start (its finish is the suffix), and the coordinator log
    // short of the run's finish.
    let event = |row: &(String, i64, i64, String)| {
        serde_json::from_str::<serde_json::Value>(row.3.as_str())
            .expect("the row decodes")
            .clone()
    };
    let say_started = rows
        .iter()
        .filter(|row| row.0 == execution_log)
        .find(|row| {
            let value = event(row);
            value["body"]["event"] == "step.started" && value["body"]["firing"] == say
        })
        .expect("the say firing starts")
        .1;
    let run_finished_at = rows
        .iter()
        .filter(|row| row.0 == "coordinator")
        .find(|row| event(row)["body"]["event"] == "run.finished")
        .expect("the coordinator finishes the run")
        .1;
    for row in &rows {
        let keep = match row.0.as_str() {
            "coordinator" => row.1 < run_finished_at,
            log if log == execution_log => row.1 <= say_started,
            _ => false,
        };
        if keep {
            insert_petri_row(&replayed, scenario.run_id, row).await;
        }
    }
    let projector = Projector::new(replayed.clone(), replayed.clone());
    let pass = projector
        .project_run(scenario.run_id)
        .await
        .expect("the mid-run pass commits");
    assert!(!pass.skipped);

    // The stage records an observation of its own unfinished firing, then
    // the planner sets the run's title: exactly the order the develop
    // workflow's planner produces.
    let store = PlatformRecordStore::new(replayed.clone());
    let observation = store
        .append(
            &scenario.run_id,
            &PlatformRecord::ObservationRecorded(ObservationRecordedRecord {
                category: fabro_types::ObservationCategory::Note,
                text: "claimed the next seed".to_string(),
                execution,
                firing: say,
            }),
            Some(StagePosition {
                execution,
                firing: say,
            }),
        )
        .await
        .expect("the observation record stores");
    store
        .append(
            &scenario.run_id,
            &PlatformRecord::RunTitle(RunTitleRecord {
                title: "the planner's title".to_string(),
            }),
            None,
        )
        .await
        .expect("the title record stores");
    projector.signal(scenario.run_id);
    projector.settle(scenario.run_id).await;

    // The read the set-title response builds on: the title is already
    // folded, although the observation of the unfinished firing is held.
    let stored = petri_support::stored_projection(&replayed, scenario.run_id)
        .await
        .expect("reads")
        .expect("stored");
    assert_eq!(
        stored.title, "the planner's title",
        "an accepted set-title call shows on the next read, mid-firing"
    );
    let (positions, _) = petri_support::stored_positions(&replayed, scenario.run_id)
        .await
        .expect("reads")
        .expect("positions");
    assert_eq!(
        positions.platform_held,
        vec![observation.seq],
        "only the unfinished firing's positioned record waits"
    );

    // The firing finishes and the run completes: the held observation
    // folds onto its stage, and the whole view still equals a rebuild.
    for row in &rows {
        let insert = match row.0.as_str() {
            "coordinator" => row.1 >= run_finished_at,
            log if log == execution_log => row.1 > say_started,
            _ => false,
        };
        if insert {
            insert_petri_row(&replayed, scenario.run_id, row).await;
        }
    }
    projector.signal(scenario.run_id);
    projector.settle(scenario.run_id).await;
    let (positions, _) = petri_support::stored_positions(&replayed, scenario.run_id)
        .await
        .expect("reads")
        .expect("positions");
    assert!(positions.platform_held.is_empty(), "nothing stays held");
    assert_eq!(
        positions.platform_seq, positions.platform_seen,
        "every platform record is consumed"
    );
    let stored = petri_support::stored_projection(&replayed, scenario.run_id)
        .await
        .expect("reads")
        .expect("stored");
    let say_stage = stored
        .stage(&StageId::new("say", 1))
        .expect("the command stage is shown");
    assert_eq!(
        say_stage.observations.len(),
        1,
        "the held observation folded"
    );
    assert_view_equals_rebuild(&replayed, scenario.run_id).await;
}

/// An `run.orchestration` platform record folds onto the run's
/// orchestration fields (ADR-0039): the latest record per field wins —
/// a later verdict TRANSITIONS the run (parked → enabled) — each field
/// folds independently, and a field with no record stays absent
/// (`pending` needs no backfill row).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn orchestration_verdicts_fold_latest_per_field() {
    let scenario = command_scenario().await;
    let projector = run_live(&scenario).await;
    let store = PlatformRecordStore::new(scenario.pool.clone());

    let mark = |field, verdict| {
        PlatformRecord::RunOrchestration(RunOrchestrationRecord {
            field,
            verdict,
            by_run: Some(scenario.run_id),
        })
    };

    // The adjudicator parks the merge verdict (an operator escalation
    // is open); closable has no record yet.
    store
        .append(
            &scenario.run_id,
            &mark(OrchestrationField::Merge, OrchestrationVerdict::Parked),
            None,
        )
        .await
        .expect("the parked merge verdict stores");
    projector.signal(scenario.run_id);
    projector.settle(scenario.run_id).await;
    let stored = petri_support::stored_projection(&scenario.pool, scenario.run_id)
        .await
        .expect("reads")
        .expect("stored");
    assert_eq!(stored.merge, Some(OrchestrationVerdict::Parked));
    assert_eq!(stored.closable, None, "no closable record means pending");

    // The adjudicator resolves the escalation: the LATER merge record
    // transitions the field; the merger enables closable beside it.
    store
        .append(
            &scenario.run_id,
            &mark(OrchestrationField::Merge, OrchestrationVerdict::Enabled),
            None,
        )
        .await
        .expect("the enabled merge verdict stores");
    store
        .append(
            &scenario.run_id,
            &mark(OrchestrationField::Closable, OrchestrationVerdict::Enabled),
            None,
        )
        .await
        .expect("the enabled closable verdict stores");
    projector.signal(scenario.run_id);
    projector.settle(scenario.run_id).await;
    let stored = petri_support::stored_projection(&scenario.pool, scenario.run_id)
        .await
        .expect("reads")
        .expect("stored");
    assert_eq!(stored.merge, Some(OrchestrationVerdict::Enabled));
    assert_eq!(stored.closable, Some(OrchestrationVerdict::Enabled));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_parallel_workflow_projects_its_branches_as_child_executions() {
    let scenario = parallel_scenario().await;
    run_live(&scenario).await;
    assert_view_equals_rebuild(&scenario.pool, scenario.run_id).await;
    let stored = petri_support::stored_projection(&scenario.pool, scenario.run_id)
        .await
        .expect("reads")
        .expect("stored");
    let fork = StageId::new("fork", 1);
    for branch in ["a", "b"] {
        let stage = stored
            .stage(&StageId::new(branch, 1))
            .unwrap_or_else(|| panic!("branch {branch} is a stage"));
        assert_eq!(stage.state, StageState::Succeeded);
        let branch_id = stage
            .parallel_branch_id
            .as_ref()
            .unwrap_or_else(|| panic!("branch {branch} is grouped under the fork"));
        assert_eq!(branch_id.group(), &fork);
    }
    let fork_stage = stored.stage(&fork).expect("the fork is a stage");
    let results = fork_stage
        .parallel_results
        .as_ref()
        .expect("the fork carries its branch results");
    assert_eq!(results.len(), 2, "{results:?}");
    let labels: Vec<String> = stored.iter_stages().map(|(id, _)| id.to_string()).collect();
    assert!(
        !labels.iter().any(|label| label.contains("fan_in")),
        "synthetic nodes stay off the list: {labels:?}"
    );
}

/// The projector is not signalled for any append; one signal at the end
/// folds everything.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropped_wake_ups_are_caught_up_by_the_next_signal() {
    let scenario = command_scenario().await;
    run_unobserved(&scenario).await;
    assert!(
        petri_support::stored_projection(&scenario.pool, scenario.run_id)
            .await
            .expect("reads")
            .is_none(),
        "nothing woke the view"
    );
    let projector = Projector::new(scenario.pool.clone(), scenario.pool.clone());
    projector.signal(scenario.run_id);
    projector.settle(scenario.run_id).await;
    assert_view_equals_rebuild(&scenario.pool, scenario.run_id).await;
    let report = projector
        .project_run(scenario.run_id)
        .await
        .expect("a pass over a caught-up view");
    assert!(report.skipped, "nothing is left to fold: {report:?}");
    assert!(report.health.complete, "{:?}", report.health.incomplete);
}

/// The same, through the startup pass.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_startup_pass_catches_up_a_view_nobody_signalled() {
    let scenario = command_scenario().await;
    run_unobserved(&scenario).await;
    let projector = Projector::new(scenario.pool.clone(), scenario.pool.clone());
    let report = projector
        .startup_pass()
        .await
        .expect("the startup pass runs");
    assert_eq!((report.runs, report.projected), (1, 1));
    assert_view_equals_rebuild(&scenario.pool, scenario.run_id).await;
    let again = projector
        .startup_pass()
        .await
        .expect("a second startup pass");
    assert_eq!((again.runs, again.projected), (1, 0), "nothing left to do");
}

/// Passes over one run never interleave: the startup pass and a signalled
/// pass racing over the same run commit one stream, contiguous and without
/// a duplicate.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_passes_over_one_run_commit_one_contiguous_stream() {
    let scenario = parallel_scenario().await;
    run_unobserved(&scenario).await;
    let projector = Projector::new(scenario.pool.clone(), scenario.pool.clone());
    let mut passes = Vec::new();
    for _ in 0..4 {
        let projector = Arc::clone(&projector);
        let run_id = scenario.run_id;
        passes.push(tokio::spawn(
            async move { projector.project_run(run_id).await },
        ));
    }
    projector.signal(scenario.run_id);
    projector
        .startup_pass()
        .await
        .expect("the startup pass runs");
    for pass in passes {
        pass.await
            .expect("the pass task joins")
            .expect("a concurrent pass commits or skips");
    }
    projector.settle(scenario.run_id).await;
    assert_view_equals_rebuild(&scenario.pool, scenario.run_id).await;
}

/// Every Petri record of the run, as `(log, seq, recorded_at, record_json)`.
async fn petri_rows(pool: &DbPool, run_id: RunId) -> Vec<(String, i64, i64, String)> {
    sqlx::query_as(
        "SELECT log, seq, recorded_at, record_json FROM petri_records WHERE run_id = ? ORDER BY \
         log, seq",
    )
    .bind(run_id.to_string())
    .fetch_all(pool)
    .await
    .expect("the records read")
}

async fn insert_petri_row(pool: &DbPool, run_id: RunId, row: &(String, i64, i64, String)) {
    sqlx::query(
        "INSERT INTO petri_records (run_id, log, seq, recorded_at, record_json) VALUES (?, ?, ?, \
         ?, ?)",
    )
    .bind(run_id.to_string())
    .bind(&row.0)
    .bind(row.1)
    .bind(row.2)
    .bind(&row.3)
    .execute(pool)
    .await
    .expect("the record inserts");
}

/// A copy of the run in a fresh database: its blobs, its Petri run row and
/// its platform records, but none of its Petri records yet.
async fn copy_run_without_records(source: &DbPool, run_id: RunId) -> DbPool {
    let target = pool().await;
    let blobs: Vec<(String, Vec<u8>)> = sqlx::query_as("SELECT hash, data FROM blobs")
        .fetch_all(source)
        .await
        .expect("the blobs read");
    for (hash, data) in blobs {
        sqlx::query("INSERT INTO blobs (hash, data) VALUES (?, ?)")
            .bind(hash)
            .bind(data)
            .execute(&target)
            .await
            .expect("the blob inserts");
    }
    sqlx::query("INSERT INTO petri_runs (run_id, created_at_ms, owner_id, acquired_at_ms) VALUES (?, 0, NULL, NULL)")
        .bind(run_id.to_string())
        .execute(&target)
        .await
        .expect("the run row inserts");
    let platform: Vec<(i64, i64, String, String)> = sqlx::query_as(
        "SELECT seq, recorded_at, kind, record_json FROM platform_records WHERE run_id = ? ORDER \
         BY seq",
    )
    .bind(run_id.to_string())
    .fetch_all(source)
    .await
    .expect("the platform records read");
    for (seq, recorded_at, kind, record_json) in platform {
        sqlx::query(
            "INSERT INTO platform_records (run_id, seq, recorded_at, kind, record_json) VALUES \
             (?, ?, ?, ?, ?)",
        )
        .bind(run_id.to_string())
        .bind(seq)
        .bind(recorded_at)
        .bind(kind)
        .bind(record_json)
        .execute(&target)
        .await
        .expect("the platform record inserts");
    }
    target
}

/// The records commit in two halves and the view runs between them, then
/// the process dies before the view catches the second half: the rebuilt
/// view applies only the suffix, with the positions and the delivery
/// sequence continuing from where the committed view stood.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crash_between_the_record_commit_and_the_view_applies_only_the_suffix() {
    let scenario = parallel_scenario().await;
    run_unobserved(&scenario).await;
    let rows = petri_rows(&scenario.pool, scenario.run_id).await;
    let replayed = copy_run_without_records(&scenario.pool, scenario.run_id).await;

    // The first half of every log: a prefix per log, the coordinator log
    // short of its finish.
    let mut first: Vec<&(String, i64, i64, String)> = Vec::new();
    let mut second: Vec<&(String, i64, i64, String)> = Vec::new();
    for row in &rows {
        let head = rows
            .iter()
            .filter(|other| other.0 == row.0)
            .map(|other| other.1)
            .max()
            .expect("the log has a head");
        if row.1 <= head / 2 {
            first.push(row);
        } else {
            second.push(row);
        }
    }
    for row in &first {
        insert_petri_row(&replayed, scenario.run_id, row).await;
    }
    let before = Projector::new(replayed.clone(), replayed.clone());
    let pass = before
        .project_run(scenario.run_id)
        .await
        .expect("the first pass commits");
    assert!(!pass.skipped);
    assert!(!pass.health.complete, "the run has not finished");
    let (positions_before, stream_before) =
        petri_support::stored_positions(&replayed, scenario.run_id)
            .await
            .expect("reads")
            .expect("positions");
    assert_eq!(pass.stream_seq, stream_before);
    let stream_rows_before = petri_support::stored_stream(&replayed, scenario.run_id)
        .await
        .expect("reads")
        .len();

    // The rest of the records commit; the view transaction never runs.
    for row in &second {
        insert_petri_row(&replayed, scenario.run_id, row).await;
    }
    before.fail_before_view();
    let crashed = before.project_run(scenario.run_id).await;
    assert!(
        matches!(crashed, Err(projector::ProjectError::Injected)),
        "{crashed:?}"
    );
    assert_eq!(
        petri_support::stored_positions(&replayed, scenario.run_id)
            .await
            .expect("reads")
            .expect("positions"),
        (positions_before.clone(), stream_before),
        "the crash left the committed view alone"
    );

    // A new projector, as a restarted server builds one.
    let after = Projector::new(replayed.clone(), replayed.clone());
    let report = after.startup_pass().await.expect("the restart catches up");
    assert_eq!((report.runs, report.projected), (1, 1));
    let (positions_after, stream_after) =
        petri_support::stored_positions(&replayed, scenario.run_id)
            .await
            .expect("reads")
            .expect("positions");
    let stream_rows_after = petri_support::stored_stream(&replayed, scenario.run_id)
        .await
        .expect("reads");
    // Only the suffix was applied: the stream grew by the suffix's events,
    // numbered on from the committed sequence, and every earlier row stayed.
    assert_eq!(
        stream_rows_after.len(),
        stream_rows_before + usize::try_from(stream_after - stream_before).expect("a small count")
    );
    assert!(stream_after > stream_before);
    assert_eq!(
        stream_rows_after[stream_rows_before].0,
        stream_before + 1,
        "the suffix starts right after the committed sequence"
    );
    for held in &positions_before.petri {
        let now = positions_after
            .petri
            .iter()
            .find(|after| after.source == held.source)
            .expect("a held log is still held");
        assert!(now >= held, "{now:?} >= {held:?}");
    }
    assert_eq!(positions_after.platform_seq, positions_before.platform_seq);
    assert_view_equals_rebuild(&replayed, scenario.run_id).await;
    // And the copy agrees with the run projected in one go over the source.
    let source = Projector::new(scenario.pool.clone(), scenario.pool.clone());
    source.startup_pass().await.expect("the source projects");
    let whole = petri_support::stored_projection(&scenario.pool, scenario.run_id)
        .await
        .expect("reads")
        .expect("stored");
    let pieced = petri_support::stored_projection(&replayed, scenario.run_id)
        .await
        .expect("reads")
        .expect("stored");
    assert_eq!(json(&whole), json(&pieced));
}

/// Two projectors over one store, one after the other, over a run with
/// child executions: the second continues where the first stopped and both
/// agree with a projector that saw the run whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restarted_projector_agrees_over_nested_child_executions() {
    let scenario = parallel_scenario().await;
    run_unobserved(&scenario).await;
    let rows = petri_rows(&scenario.pool, scenario.run_id).await;
    assert!(
        rows.iter()
            .filter(|row| row.0.starts_with("execution "))
            .map(|row| &row.0)
            .collect::<BTreeSet<_>>()
            .len()
            >= 3,
        "the parallel run has child executions: {:?}",
        rows.iter().map(|row| &row.0).collect::<BTreeSet<_>>()
    );
    let staged = copy_run_without_records(&scenario.pool, scenario.run_id).await;
    let first = Projector::new(staged.clone(), staged.clone());
    // The parent execution and the coordinator log up to the first child's
    // declaration go in first; a restart then sees the children.
    let (early, late): (Vec<_>, Vec<_>) = rows
        .iter()
        .partition(|row| row.0 == "execution 0" || (row.0 == "coordinator" && row.1 < 6));
    for row in &early {
        insert_petri_row(&staged, scenario.run_id, row).await;
    }
    first
        .startup_pass()
        .await
        .expect("the first projector passes");
    for row in &late {
        insert_petri_row(&staged, scenario.run_id, row).await;
    }
    drop(first);
    let second = Projector::new(staged.clone(), staged.clone());
    second
        .startup_pass()
        .await
        .expect("the second projector passes");
    assert_view_equals_rebuild(&staged, scenario.run_id).await;

    let whole = Projector::new(scenario.pool.clone(), scenario.pool.clone());
    whole.startup_pass().await.expect("the source projects");
    let one_go = petri_support::stored_projection(&scenario.pool, scenario.run_id)
        .await
        .expect("reads")
        .expect("stored");
    let restarted = petri_support::stored_projection(&staged, scenario.run_id)
        .await
        .expect("reads")
        .expect("stored");
    assert_eq!(json(&one_go), json(&restarted));
    let states = stage_states(&staged, scenario.run_id).await;
    assert!(
        states.iter().any(|(label, _)| label == "a@1")
            && states.iter().any(|(label, _)| label == "b@1"),
        "{states:?}"
    );
}

/// A record at seq n+2 of an execution log, past a gap: Petri cannot read
/// the log, the view does not advance past what it held, and the run is
/// reported incomplete with the reason.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_torn_tail_holds_the_view_and_reports_the_run_incomplete() {
    let scenario = command_scenario().await;
    run_unobserved(&scenario).await;
    let projector = Projector::new(scenario.pool.clone(), scenario.pool.clone());
    let clean = projector
        .project_run(scenario.run_id)
        .await
        .expect("the clean pass commits");
    assert!(clean.health.complete, "{:?}", clean.health.incomplete);
    let (positions, stream_seq) = petri_support::stored_positions(&scenario.pool, scenario.run_id)
        .await
        .expect("reads")
        .expect("positions");
    let before = petri_support::stored_projection(&scenario.pool, scenario.run_id)
        .await
        .expect("reads")
        .expect("stored");

    // A record two past the head of the execution log.
    let rows = petri_rows(&scenario.pool, scenario.run_id).await;
    let last = rows
        .iter()
        .filter(|row| row.0 == "execution 0")
        .max_by_key(|row| row.1)
        .expect("the execution log has records");
    let mut torn: serde_json::Value = serde_json::from_str(&last.3).expect("the record is JSON");
    torn["seq"] = serde_json::json!(last.1 + 2);
    insert_petri_row(
        &scenario.pool,
        scenario.run_id,
        &(last.0.clone(), last.1 + 2, last.2, torn.to_string()),
    )
    .await;

    let held = projector
        .project_run(scenario.run_id)
        .await
        .expect("the pass over the torn log still commits its health");
    assert!(!held.health.complete, "the torn log is incomplete");
    assert!(
        !held.health.incomplete.is_empty(),
        "the reason is reported: {:?}",
        held.health
    );
    let (positions_after, stream_after) =
        petri_support::stored_positions(&scenario.pool, scenario.run_id)
            .await
            .expect("reads")
            .expect("positions");
    assert_eq!(
        positions_after, positions,
        "the view did not advance past the tear"
    );
    assert_eq!(stream_after, stream_seq);
    let after = petri_support::stored_projection(&scenario.pool, scenario.run_id)
        .await
        .expect("reads")
        .expect("stored");
    assert_eq!(
        json(&before),
        json(&after),
        "the projection stands where it was"
    );
}

/// A run exists the way the platform creates it — its platform records are
/// committed and Petri's run row is leased — while no worker has begun and
/// no coordinator record exists. The first pass over that create-to-start
/// window folds the platform side and reports the run as merely unfinished,
/// not as a replay failure (denkhaus/work#1050: the fresh replay's error
/// over the empty coordinator log became a warn on every run and a false
/// health reason in the stored view).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pass_over_a_run_that_has_not_started_reports_it_unfinished_not_broken() {
    let scenario = command_scenario().await;
    let store = SqliteRunStore::new(scenario.pool.clone());
    let key = RunKey::new(scenario.run_id.to_string());
    drop(
        store
            .open(&key, Access::Create {
                owner: OwnerId::new("worker"),
            })
            .await
            .expect("the run's Petri row is created"),
    );

    let projector = Projector::new(scenario.pool.clone(), scenario.pool.clone());
    let report = committed_pass(&projector, scenario.run_id).await;
    assert!(!report.skipped, "the platform records fold");
    assert!(!report.health.complete, "an unfinished run is not complete");
    assert_eq!(
        report.health.incomplete,
        ["the run has not recorded its finish".to_string()],
        "the create-to-start window is not a replay failure"
    );
}

/// The run's records the projection reads (the coordinator log and the
/// execution logs; the sandbox ledger has no events) in the order they
/// were recorded: by `recorded_at`, the coordinator log first on a tie,
/// each log's own order kept. The ledger's records are copied to `staged`
/// first, since they are no part of any batch.
async fn in_recorded_order<'a>(
    rows: &'a [(String, i64, i64, String)],
    staged: &DbPool,
    run_id: RunId,
) -> Vec<&'a (String, i64, i64, String)> {
    let (ledger, projected): (Vec<_>, Vec<_>) = rows.iter().partition(|row| row.0 == "resources");
    for row in ledger {
        insert_petri_row(staged, run_id, row).await;
    }
    let mut ordered = projected;
    ordered.sort_by_key(|row| (row.2, row.0 != "coordinator", row.0.clone(), row.1));
    ordered
}

/// One committed pass over the run, run again while a platform record
/// contends it.
async fn committed_pass(projector: &Projector, run_id: RunId) -> projector::PassReport {
    loop {
        let report = projector
            .project_run(run_id)
            .await
            .expect("the pass commits");
        if !report.contended {
            return report;
        }
    }
}

/// The records land in batches and a pass follows each: every pass feeds
/// only its batch through Petri's derivation, never the run so far, and
/// the view the batches build is the rebuild. The finished run's cache is
/// dropped, and a pass over it is skipped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pass_over_a_live_run_costs_its_new_records_not_the_run() {
    const BATCH: usize = 7;
    let scenario = parallel_scenario().await;
    run_unobserved(&scenario).await;
    let rows = petri_rows(&scenario.pool, scenario.run_id).await;
    let staged = copy_run_without_records(&scenario.pool, scenario.run_id).await;
    let ordered = in_recorded_order(&rows, &staged, scenario.run_id).await;
    assert!(
        ordered.len() > 4 * BATCH,
        "enough records for several batches: {}",
        ordered.len()
    );
    let projector = Projector::new(staged.clone(), staged.clone());
    let mut replayed = Vec::new();
    for batch in ordered.chunks(BATCH) {
        for row in batch {
            insert_petri_row(&staged, scenario.run_id, row).await;
        }
        let report = committed_pass(&projector, scenario.run_id).await;
        assert!(!report.skipped, "a batch is folded: {report:?}");
        assert!(
            report.replayed_records <= batch.len(),
            "pass {}: {} records replayed for a batch of {}",
            replayed.len(),
            report.replayed_records,
            batch.len()
        );
        replayed.push(report.replayed_records);
    }
    assert_eq!(
        replayed.iter().sum::<usize>(),
        ordered.len(),
        "every record was fed once: {replayed:?}"
    );
    assert_view_equals_rebuild(&staged, scenario.run_id).await;
    assert!(
        !petri_support::cache_held(&projector, scenario.run_id),
        "a finished run's cache is dropped"
    );
    let again = committed_pass(&projector, scenario.run_id).await;
    assert!(again.skipped, "nothing is left to fold: {again:?}");
    assert!(again.health.complete, "{:?}", again.health.incomplete);
}

/// The cache is dropped with the process and after the idle period, and
/// rebuilt by one full replay: the first pass over new records after
/// either feeds the run so far through Petri's derivation, the next only
/// its new records. Nothing is checkpointed for it, and the view it
/// continues is the rebuild.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_and_the_idle_period_drop_the_cache_and_one_full_replay_rebuilds_it() {
    const BATCH: usize = 5;
    let scenario = parallel_scenario().await;
    run_unobserved(&scenario).await;
    let rows = petri_rows(&scenario.pool, scenario.run_id).await;
    let staged = copy_run_without_records(&scenario.pool, scenario.run_id).await;
    let ordered = in_recorded_order(&rows, &staged, scenario.run_id).await;
    let half = ordered.len() / 2;
    assert!(half > 3 * BATCH, "enough records: {}", ordered.len());
    let mut fed = 0;
    let mut feed = |count: usize| {
        let rows: Vec<_> = ordered[fed..(fed + count).min(ordered.len())].to_vec();
        fed += rows.len();
        rows
    };

    for row in feed(half) {
        insert_petri_row(&staged, scenario.run_id, row).await;
    }
    let before = Projector::new(staged.clone(), staged.clone());
    let first = committed_pass(&before, scenario.run_id).await;
    assert_eq!(
        first.replayed_records, half,
        "the first pass replays the run so far"
    );
    assert!(!first.health.complete, "the run has not finished");
    assert!(
        petri_support::cache_held(&before, scenario.run_id),
        "a live run's cache is kept"
    );
    drop(before);

    // A restarted server builds a new projector: no cache, and the next
    // pass replays the run whole once.
    let after = Projector::new(staged.clone(), staged.clone());
    assert!(
        !petri_support::cache_held(&after, scenario.run_id),
        "a restart holds no cache"
    );
    for row in feed(BATCH) {
        insert_petri_row(&staged, scenario.run_id, row).await;
    }
    let rebuilt = committed_pass(&after, scenario.run_id).await;
    assert_eq!(
        rebuilt.replayed_records,
        half + BATCH,
        "the first pass after a restart replays the run so far"
    );
    assert!(petri_support::cache_held(&after, scenario.run_id));
    for row in feed(BATCH) {
        insert_petri_row(&staged, scenario.run_id, row).await;
    }
    let live = committed_pass(&after, scenario.run_id).await;
    assert_eq!(
        live.replayed_records, BATCH,
        "the next pass replays its batch"
    );

    // The idle period passes: the cache is dropped, and rebuilt the same way.
    assert_eq!(
        petri_support::drop_idle_caches(&after, Duration::ZERO),
        1,
        "the run's cache was idle"
    );
    assert!(!petri_support::cache_held(&after, scenario.run_id));
    for row in feed(BATCH) {
        insert_petri_row(&staged, scenario.run_id, row).await;
    }
    let idle = committed_pass(&after, scenario.run_id).await;
    assert_eq!(idle.replayed_records, half + 3 * BATCH);
    let rest = feed(ordered.len());
    let rest_len = rest.len();
    for row in rest {
        insert_petri_row(&staged, scenario.run_id, row).await;
    }
    let last = committed_pass(&after, scenario.run_id).await;
    assert_eq!(last.replayed_records, rest_len);
    assert!(last.health.complete, "{:?}", last.health.incomplete);
    assert_view_equals_rebuild(&staged, scenario.run_id).await;
}

/// A gate scenario runs through the engine assembly with the interview
/// adapter, as a Fabro run does, over a store that signals the projector.
struct GateRun {
    scenario:  Scenario,
    markers:   PathBuf,
    projector: Arc<Projector>,
    workflow:  String,
    _root:     tempfile::TempDir,
}

async fn gate_run(gate_attrs: &str) -> GateRun {
    gate_run_of(|markers| gate_workflow(markers, gate_attrs)).await
}

async fn gate_run_of(workflow: impl FnOnce(&Path) -> String) -> GateRun {
    let root = tempfile::tempdir().expect("a marker dir");
    let markers = root.path().join("markers");
    fs::create_dir_all(&markers)
        .await
        .expect("the marker dir creates");
    let workflow = workflow(&markers);
    let scenario = scenario(
        "gate",
        &[("workflow.fabro", &workflow), ("workflow.toml", SETTINGS)],
        false,
    )
    .await;
    let projector = Projector::new(scenario.pool.clone(), scenario.pool.clone());
    projector.signal(scenario.run_id);
    GateRun {
        scenario,
        markers,
        projector,
        workflow,
        _root: root,
    }
}

impl GateRun {
    /// Run the gate to completion through the adapter, under `approval`,
    /// with nobody answering.
    async fn run(&self, approval: Approval) {
        let runtime = RuntimeSpec::default();
        let graphs = support::admit(
            &[
                ("workflow.fabro", &self.workflow),
                ("workflow.toml", SETTINGS),
            ],
            Launch::default(),
            &runtime,
        );
        let interviewer = FabroInterviewer::new(Arc::new(ControlInterviewer::new()), approval);
        let store = self
            .projector
            .observe_store(Arc::new(SqliteRunStore::new(self.scenario.pool.clone())));
        let request = support::run_request(
            &self.scenario.run_id.to_string(),
            &self.scenario.run_dir,
            graphs,
            store,
            runtime,
            interviewer,
        );
        let outcome = engine::run(request).await.expect("the run ends");
        assert_eq!(outcome.status, EngineRunStatus::Success, "{outcome:?}");
        self.projector.settle(self.scenario.run_id).await;
    }

    /// The stored projection once a question is pending in it.
    async fn pending(&self) -> fabro_types::RunProjection {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let stored =
                petri_support::stored_projection(&self.scenario.pool, self.scenario.run_id)
                    .await
                    .expect("the stored projection reads");
            if let Some(stored) = stored.filter(|stored| !stored.pending_interviews.is_empty()) {
                return stored;
            }
            assert!(
                Instant::now() < deadline,
                "the question never showed as pending"
            );
            sleep(Duration::from_millis(10)).await;
        }
    }

    async fn stored(&self) -> fabro_types::RunProjection {
        petri_support::stored_projection(&self.scenario.pool, self.scenario.run_id)
            .await
            .expect("the stored projection reads")
            .expect("the run has a stored projection")
    }
}

/// A question Petri expires: while the gate waits, the projection shows
/// the question pending under Petri's id and the firing's label with the
/// run blocked; once `question_expired` lands and the gate takes its
/// default, the question is gone, the run runs on to success, and the view
/// rebuilds the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_expired_question_is_pending_while_the_gate_waits_and_closes_on_the_expiry() {
    let gate = Arc::new(gate_run(r#", timeout="1500ms", human.default_choice="no""#).await);
    let running = {
        let gate = Arc::clone(&gate);
        tokio::spawn(async move { gate.run(Approval::Prompt).await })
    };
    let pending = {
        let pool = gate.scenario.pool.clone();
        let run_id = gate.scenario.run_id;
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let stored = petri_support::stored_projection(&pool, run_id)
                .await
                .expect("the stored projection reads");
            if let Some(stored) = stored.filter(|stored| !stored.pending_interviews.is_empty()) {
                break stored;
            }
            assert!(
                Instant::now() < deadline,
                "the question never showed as pending"
            );
            sleep(Duration::from_millis(10)).await;
        }
    };
    let (id, record) = pending
        .pending_interviews
        .iter()
        .next()
        .expect("one pending question");
    assert!(
        id.starts_with("gate~") && !id.contains(['#', '/']),
        "Petri's id (URL-safe, work#1300 fix A): {id}"
    );
    assert_eq!(&record.question.id, id);
    assert_eq!(record.question.stage, "gate@1");
    assert_eq!(record.question.text, "Go?");
    assert_eq!(
        record
            .question
            .options
            .iter()
            .map(|option| option.key.as_str())
            .collect::<Vec<_>>(),
        vec!["Y", "N"]
    );
    assert_eq!(record.question.timeout_seconds, Some(1.5));
    assert!(
        matches!(pending.status, RunStatus::HumanNeeded),
        "the question freezes the run as the decision request (work#1908): {:?}",
        pending.status
    );

    running.await.expect("the run task ends");

    assert!(
        gate.markers.join("no").exists() && !gate.markers.join("yes").exists(),
        "the default ran"
    );
    let stored = gate.stored().await;
    assert!(
        stored.pending_interviews.is_empty(),
        "the expired question is no longer pending: {:?}",
        stored.pending_interviews
    );
    assert!(
        matches!(stored.status, RunStatus::Succeeded { .. }),
        "{:?}",
        stored.status
    );
    let gate_stage = stored
        .stage(&StageId::new("gate", 1))
        .expect("the gate is a stage");
    assert_eq!(gate_stage.state, StageState::Succeeded);
    assert_view_equals_rebuild(&gate.scenario.pool, gate.scenario.run_id).await;
}

/// A gate's choices carry what choosing them means and a sample of what
/// they would do, and the question carries the previous stage's response
/// as its context: the pending question in the projection shows all
/// three, as Petri's question record carries them, and leaves them absent
/// on a choice that has none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pending_question_carries_its_choice_descriptions_previews_and_context() {
    let gate = Arc::new(gate_run_of(described_gate_workflow).await);
    let running = {
        let gate = Arc::clone(&gate);
        tokio::spawn(async move { gate.run(Approval::Prompt).await })
    };
    let pending = gate.pending().await;
    let (_, record) = pending
        .pending_interviews
        .iter()
        .next()
        .expect("one pending question");
    let question = &record.question;
    assert_eq!(question.stage, "gate@1");
    assert_eq!(question.text, "Deploy?");
    assert_eq!(
        question.context_display.as_deref(),
        Some("Ship the fix in one commit."),
        "the context is the previous stage's response"
    );
    assert_eq!(question.options.len(), 2, "{:?}", question.options);
    assert_eq!(question.options[0].key, "Y");
    assert_eq!(
        question.options[0].description.as_deref(),
        Some("Merge and deploy to production")
    );
    assert_eq!(
        question.options[0].preview.as_deref(),
        Some("deploy --prod")
    );
    assert_eq!(question.options[1].key, "N");
    assert_eq!(question.options[1].description, None);
    assert_eq!(question.options[1].preview, None);
    assert!(question.review_target.is_none());

    running.await.expect("the run task ends");
    assert!(gate.markers.join("no").exists(), "the default ran");
    assert_view_equals_rebuild(&gate.scenario.pool, gate.scenario.run_id).await;
}

/// An auto-approved run answers its gate at once: the delivered answer
/// closes the question in the projection, the affirmative branch runs, and
/// the view rebuilds the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_auto_approved_answer_closes_the_question_in_the_projection() {
    let gate = gate_run("").await;
    gate.run(Approval::Auto).await;

    assert!(
        gate.markers.join("yes").exists() && !gate.markers.join("no").exists(),
        "the yes branch ran"
    );
    let stored = gate.stored().await;
    assert!(
        stored.pending_interviews.is_empty(),
        "the answered question is no longer pending: {:?}",
        stored.pending_interviews
    );
    assert!(
        matches!(stored.status, RunStatus::Succeeded { .. }),
        "{:?}",
        stored.status
    );
    let gate_stage = stored
        .stage(&StageId::new("gate", 1))
        .expect("the gate is a stage");
    assert_eq!(gate_stage.state, StageState::Succeeded);
    let states = stage_states(&gate.scenario.pool, gate.scenario.run_id).await;
    assert!(
        states
            .iter()
            .any(|(label, state)| label == "yes@1" && *state == StageState::Succeeded),
        "{states:?}"
    );
    assert_view_equals_rebuild(&gate.scenario.pool, gate.scenario.run_id).await;
}

/// The revisor's exit shape (fabro-8615): comment lines carrying `->` and
/// `]` sit above the bare `start -> select` edge, and the plain
/// `select -> exit` route runs beside the failure-gated soft exit. A green
/// pass leaves through the plain route and must project green; before the
/// fix the comment swallowed the plain edge, `sole_exit_route` saw the soft
/// edge alone, and the run projected `Failed { SoftStop }` (fabro-79ba).
const REVISOR_SHAPED_WORKFLOW: &str = r#"digraph Soft {
    graph [goal="Leave through the plain exit"]
    start [shape=Mdiamond]
    exit [shape=Msquare]
    select [shape=parallelogram, script="echo select"]
    // match): failed -> soft exit; budget exhausted -> natural exit
    start -> select
    select -> exit [label="Nothing to revise"]
    select -> exit [x.kind="soft", label="Selector failed", condition="outcome=failed"]
}"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plain_exit_beside_a_soft_kind_edge_projects_green() {
    let scenario = scenario(
        "soft-plain",
        &[
            ("workflow.fabro", REVISOR_SHAPED_WORKFLOW),
            ("workflow.toml", SETTINGS),
        ],
        false,
    )
    .await;
    run_live(&scenario).await;
    let stored = petri_support::stored_projection(&scenario.pool, scenario.run_id)
        .await
        .expect("reads")
        .expect("stored");
    assert!(
        matches!(stored.status, RunStatus::Succeeded { .. }),
        "a green pass left through the plain route: {:?}",
        stored.status
    );
    assert!(stored.conclusion.is_some(), "the run concluded");
}

/// A provider usage window that killed a STAGE parks the run even when an
/// EXPLICIT conditional edge consumed the failure (fabro-2e7b/6ac5 gap,
/// run 01M4NSBKV6ZBPAFFEFND65HEP9, 2026-10-11): the loop lane's
/// `planner -> exit [outcome=failed]` arm leaves the invocation-level
/// failure empty, so the park had no message and the run concluded green
/// (`succeeded/completed`, `conclusion.failure = null`). The failing
/// stage's own reason is the park's message source.
const WINDOW_CONSUMED_WORKFLOW: &str = r#"digraph WindowConsumed {
    graph [goal="Park a window a designed edge consumed"]
    start [shape=Mdiamond]
    exit [shape=Msquare]
    work [shape=parallelogram,
          script="echo 'quota exceeded: your usage will reset at 2879-05-29T07:15:00Z' >&2; exit 1"]
    green [shape=parallelogram, script="echo done"]
    start -> work
    work -> exit [label="Stage failed", condition="outcome=failed"]
    work -> green [label="Green path"]
    green -> exit
}"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_window_a_conditional_edge_consumed_still_parks_the_run() {
    let scenario = scenario(
        "window-consumed",
        &[
            ("workflow.fabro", WINDOW_CONSUMED_WORKFLOW),
            ("workflow.toml", SETTINGS),
        ],
        false,
    )
    .await;
    run_live(&scenario).await;
    let stored = petri_support::stored_projection(&scenario.pool, scenario.run_id)
        .await
        .expect("reads")
        .expect("stored");
    assert_eq!(
        stored.status,
        RunStatus::Blocked {
            blocked_reason: BlockedReason::QuotaRateLimit,
        },
        "a window a designed edge consumed parks the run: {:?}",
        stored.status
    );
    let conclusion = stored.conclusion.as_ref().expect("the run concluded");
    let failure = conclusion
        .failure
        .as_ref()
        .expect("the park names the window");
    assert_eq!(failure.reason, FailureReason::SoftStop);
    assert!(
        failure.detail.message.contains("will reset at"),
        "the failure names the window: {}",
        failure.detail.message
    );
}

/// The control for the same seam: when the soft exit is the node's SOLE
/// route to `exit`, a success-shaped finish still parks
/// `Blocked { SoftStop }` (fabro-843d; work#1995 re-shaped the soft stop
/// from a failure to the first-strike park). The comment-aware scan must
/// not disable the park itself.
const SOLE_SOFT_EXIT_WORKFLOW: &str = r#"digraph SoleSoft {
    graph [goal="Leave only through the soft exit"]
    start [shape=Mdiamond]
    exit [shape=Msquare]
    select [shape=parallelogram, script="echo select"]
    start -> select
    select -> exit [x.kind="soft", label="Unrouted select outcome"]
}"#;

const SOLE_DEADLOCK_EXIT_WORKFLOW: &str = r#"digraph SoleDeadlock {
    graph [goal="Leave only through the deadlock exit"]
    start [shape=Mdiamond]
    exit [shape=Msquare]
    select [shape=parallelogram, script="echo select"]
    start -> select
    select -> exit [x.kind="deadlock", label="Needs a human decision"]
}"#;

/// A sole `x.kind="deadlock"` exit on a green finish parks the run in the
/// blocked column (work#1908): the projection concludes
/// `Blocked { Parked }`, never `Failed { Deadlock }` — the deadlock-exit
/// family is the park signal, not a failure column.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sole_deadlock_kind_edge_parks_blocked_parked() {
    let scenario = scenario(
        "deadlock-sole",
        &[
            ("workflow.fabro", SOLE_DEADLOCK_EXIT_WORKFLOW),
            ("workflow.toml", SETTINGS),
        ],
        false,
    )
    .await;
    run_live(&scenario).await;
    let stored = petri_support::stored_projection(&scenario.pool, scenario.run_id)
        .await
        .expect("reads")
        .expect("stored");
    assert_eq!(
        stored.status,
        RunStatus::Blocked {
            blocked_reason: BlockedReason::Parked,
        },
        "the sole deadlock route parks the green finish in the blocked column"
    );
    assert_view_equals_rebuild(&scenario.pool, scenario.run_id).await;
}

/// The develop graph's already-landed park at the REAL seam (denkhaus/
/// work#1994): the routing node keeps a plain exit sibling ("Tracker
/// empty"), the park label hops through a pass-through command node
/// whose sole exit edge carries the deadlock kind — the exact node
/// shape of `.fabro/workflows/develop/workflow.fabro` (`script="true"`,
/// `timeout="30s"`, `max_retries=0`). A planner "Already landed" finish
/// must park `Blocked { Parked }` in the stored projection, the view the
/// run lifecycle is concluded from. Production (fork.49, runs
/// 01M95YRF32K6D2AFCWFH7QSPJ6 and 01M960FGKZJD741CQ96ZRA857F) concluded
/// these runs `succeeded(completed)` through this very node.
const DEVELOP_PARK_SLICE_WORKFLOW: &str = r#"digraph Develop {
    graph [goal="Park the already-landed claim", stall_timeout="63m", max_node_visits=40]
    start [shape=Mdiamond]
    exit [shape=Msquare]
    planner [
        label="Planner",
        shape=parallelogram,
        output_schema="routing",
        script="echo '{\"outcome\": \"succeeded\", \"preferred_next_label\": \"Already landed\"}'"
    ]
    already_landed_park [
        label="Already landed park (needs a human)",
        shape=parallelogram,
        script="true",
        timeout="30s",
        max_retries=0
    ]
    preflight [shape=parallelogram, script="true"]
    start -> planner
    planner -> exit [label="Tracker empty", condition="preferred_label=\"Tracker empty\""]
    planner -> already_landed_park [label="Already landed", condition="preferred_label=\"Already landed\""]
    planner -> preflight [label="Seed claimed"]
    preflight -> exit
    already_landed_park -> exit [x.kind="deadlock", label="Already landed"]
}"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_develop_already_landed_park_slice_parks_blocked_parked() {
    let scenario = scenario(
        "develop-park",
        &[
            ("workflow.fabro", DEVELOP_PARK_SLICE_WORKFLOW),
            ("workflow.toml", SETTINGS),
        ],
        false,
    )
    .await;
    run_live(&scenario).await;
    let stored = petri_support::stored_projection(&scenario.pool, scenario.run_id)
        .await
        .expect("reads")
        .expect("stored");
    assert_eq!(
        stored.status,
        RunStatus::Blocked {
            blocked_reason: BlockedReason::Parked,
        },
        "the already-landed park must park the planner's green finish in the blocked column (work#1419, work#1994)"
    );
    assert_view_equals_rebuild(&scenario.pool, scenario.run_id).await;
}

/// The CHECKED-IN develop graph at the real seam: every node, edge and
/// attribute production runs, with only the LLM planner swapped for a
/// command node emitting the "Already landed" routing directive (and the
/// toolchain guard neutralized). The planner node keeps its file output
/// schema replaced by the built-in routing kind.
#[expect(
    clippy::disallowed_methods,
    reason = "a test fixture read of a small checked-in file, off the async path"
)]
fn develop_graph_with_scripted_planner(label: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../.fabro/workflows/develop/workflow.fabro");
    let source = std::fs::read_to_string(&path).expect("the develop graph is checked in");
    let start = source.find("\n    planner [").expect("planner node");
    let end = source[start + 1..]
        .find("\n    ]")
        .map(|offset| start + 1 + offset + "\n    ]".len())
        .expect("planner node end");
    let mut planner = String::from("\n    planner [");
    let script = format!(
        "echo '{{\\\"outcome\\\": \\\"succeeded\\\", \\\"preferred_next_label\\\": \\\"{label}\\\"}}'"
    );
    let _ = write!(
        planner,
        "\n        shape=parallelogram,\n        output_schema=\"routing\",\n        script=\"{script}\"\n    ]"
    );
    let source = format!("{}{}{}", &source[..start], planner, &source[end..]);
    // Neutralize the env_guard's WHOLE script attribute, not a known
    // prefix: the guard is a chain (`toolchain-guard.sh develop &&
    // build-headroom-guard.sh` since #911) and a prefix replace left
    // the tail live — scripts that do not exist in the fixture bundle,
    // so the stage failed and the catch-all edge downgraded the run to
    // Failed. Whatever guards the graph chains, the fixture runs none.
    let anchor = "script=\"sh .fabro/scripts/toolchain-guard.sh";
    let guard_start = source.find(anchor).expect("the env_guard script");
    let guard_end = source[guard_start + anchor.len()..]
        .find('"')
        .map(|offset| guard_start + anchor.len() + offset + 1)
        .expect("the env_guard script closes");
    format!(
        "{}script=\"true\"{}",
        &source[..guard_start],
        &source[guard_end..]
    )
}

/// Guard-chain script references that stay live in a fixture graph
/// (denkhaus/work#2099). A checked-in-graph fixture neutralizes script
/// attributes whose referenced scripts do not exist in the fixture
/// bundle; the convention (docs/internal/testing-strategy.md) is to
/// neutralize the WHOLE script attribute — from the opening quote to
/// its closing quote — never a prefix. This lint lists every
/// `script="…"` value that still references `.fabro/scripts/` (the
/// guard-chain scripts a fixture bundle never carries), so a
/// prefix-only or missing neutralization fails HERE, loudly, instead
/// of as a silent downstream stage failure.
fn live_guard_script_references(graph: &str) -> Vec<String> {
    let mut live = Vec::new();
    let mut rest = graph;
    while let Some(start) = rest.find("script=\"") {
        let value_start = start + "script=\"".len();
        let end = rest[value_start..]
            .find('"')
            .expect("every script attribute in the graph closes its quote");
        let value = &rest[value_start..value_start + end];
        if value.contains(".fabro/scripts/") {
            live.push(value.to_string());
        }
        rest = &rest[value_start + end + 1..];
    }
    live
}

/// denkhaus/work#2099: checked-in-graph fixtures neutralize WHOLE
/// script attributes. The actual develop-graph fixture must carry no
/// live guard-chain script reference, and the historic prefix-only
/// neutralization (the #911 breakage: replacing the known head of the
/// env_guard script left the chained tail live) must be flagged by
/// the lint — the pin that keeps the next guard-chain extension from
/// breaking the develop-graph tests silently again.
#[test]
fn graph_fixtures_neutralize_whole_guard_script_attributes() {
    let graph = develop_graph_with_scripted_planner("Already landed");
    let live = live_guard_script_references(&graph);
    assert!(
        live.is_empty(),
        "the checked-in develop graph fixture must neutralize every whole \
         guard-chain script attribute (work#2099); still live: {live:?}"
    );

    // The historic breakage, reproduced on a synthetic chained guard: a
    // prefix replace leaves the chain's tail live inside the attribute.
    let chained = concat!(
        "digraph { env_guard [shape=parallelogram, ",
        "script=\"sh .fabro/scripts/toolchain-guard.sh develop ",
        "&& sh .fabro/scripts/build-headroom-guard.sh\"] }"
    );
    let prefix_bug = chained.replacen(
        "script=\"sh .fabro/scripts/toolchain-guard.sh develop",
        "script=\"true",
        1,
    );
    let flagged = live_guard_script_references(&prefix_bug);
    assert_eq!(
        flagged,
        vec!["true && sh .fabro/scripts/build-headroom-guard.sh".to_string()],
        "the lint must flag a prefix-only neutralization that leaves a \
         guard-chain tail live (work#2099)"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_checked_in_develop_graph_parks_an_already_landed_finish() {
    let graph = develop_graph_with_scripted_planner("Already landed");
    let scenario = scenario(
        "develop-already-landed",
        &[
            ("workflow.fabro", &graph),
            ("workflow.toml", SETTINGS),
            // The unvisited agent nodes' prompts: lowering reads every
            // referenced file.
            ("prompts/implementer.md", "unused"),
            ("prompts/reviewer.md", "unused"),
        ],
        false,
    )
    .await;
    run_live(&scenario).await;
    let stored = petri_support::stored_projection(&scenario.pool, scenario.run_id)
        .await
        .expect("reads")
        .expect("stored");
    assert_eq!(
        stored.status,
        RunStatus::Blocked {
            blocked_reason: BlockedReason::Parked,
        },
        "the checked-in develop graph must park the already-landed finish in the blocked column (work#1419, work#1994)"
    );
    // The workflow verdict rides the park cause (denkhaus/work#1929): the
    // frozen summary is the disposition surface, and its conclusion
    // failure must voice the already-landed verdict — the exit edge's own
    // DOT label — not the generic "gate deadlock" fallback. The evidence
    // half of the verdict lives in the planner's observation note; this
    // pins the verdict text the park carries.
    let failure = stored
        .conclusion
        .as_ref()
        .and_then(|conclusion| conclusion.failure.as_ref())
        .expect("the parked conclusion carries a failure record");
    assert_eq!(failure.reason, FailureReason::Deadlock);
    assert_eq!(
        failure.detail.message, "Already landed",
        "the park cause voices the exit edge's verdict label (work#1929)"
    );
    // The pin's other half (work#1929): no refused lifecycle record in the
    // lap's window. The fold state's `status_refused` marker is the
    // durable trace of a refusal (work#1194); the lap's stream never
    // attempts a transition the matrix refuses.
    let fold = petri_support::stored_fold(&scenario.pool, scenario.run_id)
        .await
        .expect("the fold state reads")
        .expect("the run has a stored fold state");
    assert!(
        fold.get("status_refused")
            .is_none_or(serde_json::Value::is_null),
        "the already-landed lap must leave no refused lifecycle record: {fold}"
    );
    assert_view_equals_rebuild(&scenario.pool, scenario.run_id).await;
}

/// The production seam (denkhaus/work#2012, pinned by work#1994; runs
/// 01M95YRF32K6D2AFCWFH7QSPJ6 and 01M960FGKZJD741CQ96ZRA857F): after the
/// fold parks the run, the server appends the terminal lifecycle record
/// it derives from the ENGINE's verdict (`petri_runs::execute` over
/// `engine::conclusion`; the worker path posts the same record), which
/// knows nothing of the `x.kind` fold. `RunStatus::can_transition_to`
/// lets `Blocked { Parked }` move to `Succeeded` — the publish-strand
/// park's channel (work#1952), keyed on the `Parked` reason the deadlock
/// park shares — so a record carrying the green verdict overwrites the
/// park. The server rule that holds the park is
/// `RunStatus::terminal_record_status`: the record's status follows the
/// folded projection. This test composes the two at the store seam: the
/// record the server writes for the green verdict, folded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_checked_in_develop_graph_stays_parked_through_the_engine_verdict_lifecycle_record() {
    let graph = develop_graph_with_scripted_planner("Already landed");
    let scenario = scenario(
        "develop-already-landed-lifecycle",
        &[
            ("workflow.fabro", &graph),
            ("workflow.toml", SETTINGS),
            ("prompts/implementer.md", "unused"),
            ("prompts/reviewer.md", "unused"),
        ],
        false,
    )
    .await;
    let projector = run_live(&scenario).await;
    let store = PlatformRecordStore::new(scenario.pool.clone());
    let folded = petri_support::stored_projection(&scenario.pool, scenario.run_id)
        .await
        .expect("reads")
        .expect("stored")
        .status;
    // What `execute` writes once `engine::run` returns a green outcome:
    // the `succeeded` transition, its status the rule derives from the
    // engine verdict and the status the fold stored.
    let status = RunStatus::terminal_record_status(
        RunStatus::Succeeded {
            reason: SuccessReason::Completed,
        },
        Some(folded),
    );
    store
        .append(
            &scenario.run_id,
            &PlatformRecord::RunLifecycle(
                RunLifecycleRecord::new(RunLifecycleKind::Succeeded).with_status(status),
            ),
            None,
        )
        .await
        .expect("the terminal lifecycle record stores");
    projector.signal(scenario.run_id);
    projector.settle(scenario.run_id).await;
    let stored = petri_support::stored_projection(&scenario.pool, scenario.run_id)
        .await
        .expect("reads")
        .expect("stored");
    assert_eq!(
        stored.status,
        RunStatus::Blocked {
            blocked_reason: BlockedReason::Parked,
        },
        "the engine-verdict lifecycle record must not un-park an x.kind park (work#2012)"
    );
    // The full window INCLUDING the verdict record (denkhaus/work#1929's
    // pin): the terminal record the server derives from the engine's green
    // verdict is the transition the matrix refused in production
    // (`blocked(parked) -> succeeded(completed)`, run
    // 01M92YXEEHF9T8JFA5T2ARGKR7); following the fold's parked status, it
    // applies cleanly and the fold state carries NO refused record — the
    // verdict transition happened, only its status is the park's.
    let fold = petri_support::stored_fold(&scenario.pool, scenario.run_id)
        .await
        .expect("the fold state reads")
        .expect("the run has a stored fold state");
    assert!(
        fold.get("status_refused")
            .is_none_or(serde_json::Value::is_null),
        "the engine-verdict terminal record must be ACCEPTED, not refused: {fold}"
    );
    assert_view_equals_rebuild(&scenario.pool, scenario.run_id).await;
}

/// The other half of the same seam, deliberately left open: the fold
/// alone does NOT hold the park. A terminal record that carries the raw
/// green verdict moves `Blocked { Parked }` to `Succeeded` through the
/// publish-strand park's channel (work#1952), because the deadlock park
/// shares the `Parked` reason. The server rule above is the guard;
/// narrowing the matrix is work#1958 demand 3 (a public wire name).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_raw_green_verdict_record_takes_the_parked_run_to_succeeded_through_the_publish_channel()
{
    let graph = develop_graph_with_scripted_planner("Already landed");
    let scenario = scenario(
        "develop-already-landed-raw-verdict",
        &[
            ("workflow.fabro", &graph),
            ("workflow.toml", SETTINGS),
            ("prompts/implementer.md", "unused"),
            ("prompts/reviewer.md", "unused"),
        ],
        false,
    )
    .await;
    let projector = run_live(&scenario).await;
    let store = PlatformRecordStore::new(scenario.pool.clone());
    store
        .append(
            &scenario.run_id,
            &PlatformRecord::RunLifecycle(
                RunLifecycleRecord::new(RunLifecycleKind::Succeeded).with_status(
                    RunStatus::Succeeded {
                        reason: SuccessReason::Completed,
                    },
                ),
            ),
            None,
        )
        .await
        .expect("the terminal lifecycle record stores");
    projector.signal(scenario.run_id);
    projector.settle(scenario.run_id).await;
    let stored = petri_support::stored_projection(&scenario.pool, scenario.run_id)
        .await
        .expect("reads")
        .expect("stored");
    assert_eq!(
        stored.status,
        RunStatus::Succeeded {
            reason: SuccessReason::Completed,
        },
        "the fold alone takes the publish channel (work#1952); the server rule is the guard (work#2012)"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sole_soft_kind_edge_parks_a_green_finish() {
    let scenario = scenario(
        "soft-sole",
        &[
            ("workflow.fabro", SOLE_SOFT_EXIT_WORKFLOW),
            ("workflow.toml", SETTINGS),
        ],
        false,
    )
    .await;
    run_live(&scenario).await;
    let stored = petri_support::stored_projection(&scenario.pool, scenario.run_id)
        .await
        .expect("reads")
        .expect("stored");
    assert_eq!(
        stored.status,
        RunStatus::Blocked {
            blocked_reason: BlockedReason::SoftStop,
        },
        "the sole soft route parks the green finish blocked(soft_stop) (work#1995)"
    );
}
