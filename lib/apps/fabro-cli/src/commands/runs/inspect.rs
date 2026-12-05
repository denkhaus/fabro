use std::collections::BTreeMap;

use anyhow::Result;
use fabro_types::{DeletionBlocker, RunStatus, StageHandler, StageState};
use serde::Serialize;

use crate::args::InspectArgs;
use crate::command_context::CommandContext;
use crate::server_client::RunProjection;
use crate::server_runs::ServerRunInfo;

#[derive(Debug, Serialize)]
pub(crate) struct InspectOutput {
    pub run_id:               String,
    pub parent_id:            Option<String>,
    pub status:               RunStatus,
    /// Whether the run carries the archived overlay flag — orthogonal to
    /// the terminal status above it.
    pub archived:             bool,
    /// Whether the run may be deleted (ADR-0057). Absent when the
    /// server did not evaluate the indicator — never faked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deletable:            Option<bool>,
    /// The active deletion blockers with their human meanings, in the
    /// evaluator's fixed order. Absent beside an unevaluated indicator.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deletion_blockers:    Option<Vec<InspectDeletionBlocker>>,
    /// Whether the verdict above rests on potentially stale state (the
    /// trust layer): a linked item's view row past the mirror-freshness
    /// threshold. Absent beside an unevaluated indicator.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deletion_state_stale: Option<bool>,
    pub run_spec:             Option<serde_json::Value>,
    pub start_record:         Option<serde_json::Value>,
    pub conclusion:           Option<serde_json::Value>,
    pub checkpoint:           Option<serde_json::Value>,
    pub sandbox:              Option<serde_json::Value>,
    /// The stages by their id, with what each produced. A large output or
    /// response is a `blob://sha256/<hex>` reference into the run's blob
    /// table, as the projection holds it.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub stages:               BTreeMap<String, InspectStage>,
}

/// One active deletion blocker: the wire code plus its human meaning
/// from the [`DeletionBlocker`] vocabulary (work#1935 — the detail
/// surface names the reasons, not a raw code dump).
#[derive(Debug, Serialize)]
pub(crate) struct InspectDeletionBlocker {
    pub code:    DeletionBlocker,
    pub meaning: &'static str,
}

#[derive(Debug, Serialize)]
pub(crate) struct InspectStage {
    pub handler:  Option<StageHandler>,
    pub state:    StageState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output:   Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff:     Option<String>,
}

pub(crate) async fn run(args: &InspectArgs, base_ctx: &CommandContext) -> Result<()> {
    let ctx = base_ctx.with_target(&args.server)?;
    let printer = ctx.printer();
    let client = ctx.server().await?;
    let run = ServerRunInfo::from_run(client.resolve_run(&args.run).await?);
    let run_id = run.run_id();
    let state = client.get_run_state(&run_id).await?;
    let output = inspect_run_state(&run, state);
    let json = serde_json::to_string_pretty(&[output])?;
    fabro_util::printout!(printer, "{json}");
    Ok(())
}

fn inspect_run_state(run: &ServerRunInfo, state: RunProjection) -> InspectOutput {
    let checkpoint = state
        .current_checkpoint()
        .and_then(|record| serde_json::to_value(record).ok());
    let stages = state
        .iter_stages()
        .map(|(stage_id, stage)| {
            (stage_id.to_string(), InspectStage {
                handler:  stage.handler,
                state:    stage.state,
                output:   stage.output.clone(),
                response: stage.response.clone(),
                diff:     stage.diff.clone(),
            })
        })
        .collect();
    InspectOutput {
        run_id: run.run_id().to_string(),
        parent_id: state.parent_id.map(|parent_id| parent_id.to_string()),
        status: state.status,
        archived: run.archived(),
        deletable: run.deletable(),
        deletion_blockers: run.deletion_blockers().map(|blockers| {
            blockers
                .iter()
                .map(|blocker| InspectDeletionBlocker {
                    code:    *blocker,
                    meaning: blocker.meaning(),
                })
                .collect()
        }),
        deletion_state_stale: run.deletion_state_stale(),
        run_spec: serde_json::to_value(state.spec).ok(),
        start_record: state
            .start
            .and_then(|record| serde_json::to_value(record).ok()),
        conclusion: state
            .conclusion
            .and_then(|record| serde_json::to_value(record).ok()),
        checkpoint,
        sandbox: state
            .sandbox
            .and_then(|record| serde_json::to_value(record).ok()),
        stages,
    }
}
