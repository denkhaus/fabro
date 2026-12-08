//! Fork presence pin (denkhaus/work#1735): the reviewer cycle guard must
//! never discard a TERMINAL Approved verdict, and a guard-exited run must
//! carry the kind and label of the edge that actually fired.
//!
//! The twin embeds the develop graph's reviewer edge lines VERBATIM — read
//! from the checked-in `.fabro/workflows/develop/workflow.fabro` at test
//! time — so the pin tracks the real artifact: a graph edit that re-breaks
//! the ranking reddens here, and a graph reformat that hides the reviewer
//! edges fails loudly instead of silently passing.
//!
//! The incident (run 01M8J7ARNM933J51MMYP6962JG): every reviewer edge
//! carries a condition, so they all sit in the engine's FIRST routing
//! tier, where equal weights resolve by lexical target order — `exit`
//! sorts ahead of `reporter`, and the deadlock guard ate the Approved
//! verdict at generation 3. The projection then keyed the sibling kind
//! edges by (from, to) alone, the LAST parsed `reviewer -> exit` edge (the
//! soft one, `condition="outcome=failed"`) won, and a run whose reviewer
//! APPROVED ended `failed / soft_stop / "Reviewer failed (next run
//! re-enters)"` — the label of an edge whose condition was false.
//!
//! Stubs drive the cycle with no model: `Simulate::calls` scripts the
//! reviewer's verdict per firing (attractor's stub registry).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use fabro_db::DbPool;
use fabro_db::test_support::fully_migrated_in_memory_pool;
use fabro_petri::blobs::{Blobs, RunBlobs};
use fabro_petri::projector::Projector;
use fabro_petri::providers::{self, SandboxProviderConfig};
use fabro_petri::{SqliteRunStore, test_support as petri_support};
use fabro_store::BlobStore;
use fabro_store::platform_records::{
    PlatformRecord, PlatformRecordStore, RunCreatedRecord, RunLifecycleKind, RunLifecycleRecord,
};
use fabro_types::{
    BlobHash, BlockedReason, FailureReason, PetriAdmission, PetriGraphRef, RunId, RunStatus,
    StageId, StageState, test_support as types_support,
};
use petri_attractor_steps::{Simulate, StubScripts};
use petri_execution::host::{self, HostRun};
use petri_frontend_fabro::Fabro;
use petri_runtime::RunOptions;
use petri_runtime::executor::Retention;
use petri_runtime::frontend::CompileInputs;
use petri_runtime::ir::RunStatus as PetriRunStatus;
use petri_store::RunKey;
use tokio::fs;

const SETTINGS: &str = "_version = 1\n\n[workflow]\ngraph = \"workflow.fabro\"\n";

const MINOR: &str = "Changes requested (minor)";
const APPROVED: &str = "Approved";

/// The checked-in develop graph — the reviewer edges are copied verbatim
/// from it so this pin judges the artifact the line actually runs.
#[expect(
    clippy::disallowed_methods,
    reason = "the regression test reads the checked-in develop graph synchronously"
)]
fn develop_graph_source() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../.fabro/workflows/develop/workflow.fabro");
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()))
}

/// The develop graph's `reviewer -> …` edge lines, verbatim. Single-line
/// edges only: a reformat that spreads a reviewer edge over lines fails
/// this extraction loudly (the pin demands its own repair, never a silent
/// pass).
fn reviewer_edges(source: &str) -> Vec<String> {
    let edges: Vec<String> = source
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("reviewer -> "))
        .map(str::to_string)
        .collect();
    assert!(
        !edges.is_empty(),
        "the develop graph's reviewer edges must stay single-line `reviewer -> …` declarations"
    );
    edges
}

/// The review-cycle twin: the develop reviewer edges verbatim, with the
/// hop nodes they target and back edges that let the reviewer cycle the
/// way the real graph's re-entry edges do. The Approved verdict hops
/// `reviewer -> ts_client_regen -> reporter` in the real graph (the
/// diff-scoped regen step, #865), so the twin carries that hop too —
/// `reporter` is reachable only through it.
fn review_cycle_twin(source: &str) -> String {
    let edges = reviewer_edges(source);
    format!(
        r#"digraph ReviewCycle {{
    graph [goal="Drive a review cycle to generation 3"]
    start [shape=Mdiamond]
    exit [shape=Msquare]
    reviewer [shape=parallelogram, script="echo review"]
    reporter [shape=parallelogram, script="echo report"]
    implementer [shape=parallelogram, script="echo implement"]
    planner [shape=parallelogram, script="echo plan"]
    evidence [shape=parallelogram, script="echo evidence"]
    ts_client_regen [shape=parallelogram, script="echo regen"]
    start -> reviewer
    implementer -> reviewer
    planner -> reviewer
    evidence -> reviewer
    ts_client_regen -> reporter
    reporter -> exit
    {}
}}"#,
        edges.join("\n    ")
    )
}

/// One scripted reviewer verdict.
fn verdict(label: &str) -> Simulate {
    Simulate {
        preferred_label: Some(label.to_string()),
        ..Simulate::default()
    }
}

/// The reviewer's scripted verdicts, one per firing; the last repeats.
fn reviewer_scripts(calls: Vec<Simulate>) -> StubScripts {
    let mut scripts = BTreeMap::new();
    scripts.insert("reviewer".to_string(), Simulate {
        calls,
        ..Simulate::default()
    });
    StubScripts(scripts)
}

async fn pool() -> DbPool {
    fully_migrated_in_memory_pool()
        .await
        .expect("the in-memory pool migrates")
}

async fn install_bundle(root: &Path, name: &str, files: &[(&str, &str)]) -> PathBuf {
    let bundle = root.join(".fabro").join("workflows").join(name);
    fs::create_dir_all(&bundle)
        .await
        .expect("the bundle directory is creatable");
    for (file, text) in files {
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

/// The run's `run.created` platform record, as the create handler writes
/// it, with the twin graph as `graph_source` — the fork's `x.kind` exit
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

/// Run the twin to completion on the stub registry with the reviewer's
/// scripted verdicts, live-projected into the store.
async fn run_twin(name: &str, graph: &str, scripts: StubScripts) -> fabro_types::RunProjection {
    let root = tempfile::tempdir().expect("a temp dir");
    let workflow = install_bundle(root.path(), name, &[
        ("workflow.fabro", graph),
        ("workflow.toml", SETTINGS),
    ])
    .await;
    let pool = pool().await;
    let run_id = RunId::new();
    create_run(&pool, run_id, name, graph).await;

    let projector = Projector::new(pool.clone(), pool.clone());
    projector.signal(run_id);
    let store = projector.observe_store(Arc::new(SqliteRunStore::new(pool.clone())));
    let runtime =
        providers::standard_runtime(&SandboxProviderConfig::default()).frontend(Fabro::new());
    let blobs: Arc<dyn Blobs> = Arc::new(BlobStore::new(pool.clone()));
    let runtime = petri_attractor_steps::register_stubs(runtime)
        .capability(scripts)
        .capability(RunBlobs::output_store(blobs));
    let rt = runtime
        .store(store)
        .options(run_options(&root.path().join("run"), run_id));
    let lowered = rt
        .check(&workflow, None, None, &CompileInputs::new())
        .expect("the twin lowers");
    let graph = lowered
        .graph
        .unwrap_or_else(|| panic!("the twin lowers: {:?}", lowered.diagnostics));
    let host_run = HostRun::new(graph).with_children(lowered.children);
    let report = host::run_configured(&rt, host_run, |_, _| {})
        .await
        .expect("the twin run completes");
    assert_eq!(
        report.status,
        PetriRunStatus::Success,
        "engine errors: {:?}",
        report.state.errors()
    );
    projector.settle(run_id).await;
    petri_support::stored_projection(&pool, run_id)
        .await
        .expect("the stored projection reads")
        .expect("the run has a stored projection")
}

/// work#1735 demand 1, RED-FIRST: a terminal Approved verdict at
/// reviewer generation 3 must reach the reporter — the cycle guard must
/// never outrank it. Before the graph fix the guard edge (`reviewer ->
/// exit`, target sorts ahead of `reporter`) ate the Approved verdict and
/// the reporter never ran.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_approved_verdict_at_generation_3_routes_to_the_reporter() {
    let twin = review_cycle_twin(&develop_graph_source());
    // Three minor rounds push the reviewer to generation 3, then the
    // terminal verdict arrives AT the generation the guard watches —
    // exactly the incident's shape (one gate-red bounce + one minor round
    // on top of the first pass): both the Approved condition and the
    // guard's generation arm are true on the same firing.
    let calls = vec![
        verdict(MINOR),
        verdict(MINOR),
        verdict(MINOR),
        verdict(APPROVED),
    ];
    let stored = run_twin("approved-at-gen-3", &twin, reviewer_scripts(calls)).await;
    let reporter = stored
        .stage(&StageId::new("reporter", 1))
        .expect("the Approved verdict at generation 3 reaches the reporter (work#1735)");
    assert_eq!(reporter.state, StageState::Succeeded);
    assert!(
        matches!(stored.status, RunStatus::Succeeded { .. }),
        "the approved cycle concludes green, not parked: {:?}",
        stored.status
    );
    assert!(stored.conclusion.is_some(), "the run concluded");
}

/// work#1735 demand 2, RED-FIRST: a run the guard DID exit must carry the
/// kind and label of the edge that actually fired. The reviewer's two
/// `reviewer -> exit` kind edges (deadlock guard, soft outcome=failed)
/// collapsed onto one (from, to) key and the LAST parsed one — the soft
/// sibling whose condition was false — classified the run
/// `soft_stop / "Reviewer failed (next run re-enters)"`. The guard exit is
/// a deadlock: `Blocked { Parked }` with the guard edge's own label
/// (work#1908 flip; the cause rides the conclusion as before).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_guard_exited_run_carries_the_fired_edges_kind_and_label() {
    let twin = review_cycle_twin(&develop_graph_source());
    // Minor forever: the guard fires at generation 3 while the verdict is
    // still non-terminal — the cycle the guard exists to stop.
    let stored = run_twin("guard-fires", &twin, reviewer_scripts(vec![verdict(MINOR)])).await;
    assert_eq!(
        stored.status,
        RunStatus::Blocked {
            blocked_reason: BlockedReason::Parked,
        },
        "the deadlock-kind exit parks the run in the blocked column, never soft_stop: {:?}",
        stored.status
    );
    let conclusion = stored.conclusion.as_ref().expect("the run concluded");
    let failure = conclusion
        .failure
        .as_ref()
        .expect("the guard exit voices its why");
    assert_eq!(failure.reason, FailureReason::Deadlock);
    assert_eq!(
        failure.detail.message, "Review deadlock (3 cycles, needs a human)",
        "the label of the edge that FIRED — not the unfired soft sibling's"
    );
}
