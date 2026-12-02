use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::future::try_join_all;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::time;

use super::common;
use super::common::{FabroToolBackend, RunSummaryResult, ToolError, ToolResult};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabroRunGatherParams {
    pub run_ids:               Vec<String>,
    pub timeout_seconds:       Option<u64>,
    pub poll_interval_seconds: Option<u64>,
}

#[derive(Debug)]
pub struct ValidatedGatherRuns {
    pub run_ids:               Vec<String>,
    pub timeout_seconds:       u64,
    pub poll_interval_seconds: u64,
}

/// The fan-in bounds: how many runs one call waits on, the ceiling of the
/// wait, and the floor of the poll interval. The description names them
/// from here, so prose and refusal cannot drift apart.
pub(crate) const MAX_GATHER_RUNS: usize = 50;
pub(crate) const MAX_GATHER_TIMEOUT_SECONDS: u64 = 600;
pub(crate) const MIN_GATHER_POLL_INTERVAL_SECONDS: u64 = 5;
pub(crate) const DEFAULT_GATHER_TIMEOUT_SECONDS: u64 = 300;
pub(crate) const DEFAULT_GATHER_POLL_INTERVAL_SECONDS: u64 = 15;

impl TryFrom<FabroRunGatherParams> for ValidatedGatherRuns {
    type Error = ToolError;

    fn try_from(params: FabroRunGatherParams) -> Result<Self, Self::Error> {
        common::validate_len("run_ids", params.run_ids.len(), 1, MAX_GATHER_RUNS)?;
        if params
            .timeout_seconds
            .is_some_and(|timeout| timeout > MAX_GATHER_TIMEOUT_SECONDS)
        {
            return Err(ToolError::message(
                "timeout_seconds must be <= {MAX_GATHER_TIMEOUT_SECONDS}",
            ));
        }
        if params
            .poll_interval_seconds
            .is_some_and(|interval| interval < MIN_GATHER_POLL_INTERVAL_SECONDS)
        {
            return Err(ToolError::message(
                "poll_interval_seconds must be >= {MIN_GATHER_POLL_INTERVAL_SECONDS}",
            ));
        }
        Ok(Self {
            run_ids:               params.run_ids,
            timeout_seconds:       params
                .timeout_seconds
                .unwrap_or(DEFAULT_GATHER_TIMEOUT_SECONDS),
            poll_interval_seconds: params
                .poll_interval_seconds
                .unwrap_or(DEFAULT_GATHER_POLL_INTERVAL_SECONDS),
        })
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct GatherRunsResult {
    pub runs:            Vec<RunSummaryResult>,
    pub timed_out:       bool,
    pub elapsed_seconds: u64,
    /// Requested selectors the server answered with 404 (purged or never
    /// existing; the stores cannot tell through any read door). Absent
    /// when every requested run was found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing_run_ids: Option<Vec<String>>,
}

pub async fn gather_runs(
    backend: Arc<dyn FabroToolBackend>,
    params: ValidatedGatherRuns,
) -> ToolResult<GatherRunsResult> {
    let start = Instant::now();
    let deadline = start + Duration::from_secs(params.timeout_seconds);
    let (resolved, missing) = common::resolve_runs_partially(&backend, &params.run_ids).await?;
    let missing_run_ids = (!missing.is_empty()).then_some(missing);
    let run_ids = resolved.iter().map(|run| run.id).collect::<Vec<_>>();

    loop {
        let summaries = try_join_all(run_ids.iter().map(|run_id| {
            let backend = Arc::clone(&backend);
            async move { common::retrieve_run(backend.as_ref(), run_id).await }
        }))
        .await?;
        if summaries
            .iter()
            .all(|run| run.lifecycle.status.is_terminal())
        {
            return Ok(GatherRunsResult {
                runs: summaries.iter().map(common::run_summary_result).collect(),
                timed_out: false,
                elapsed_seconds: start.elapsed().as_secs(),
                missing_run_ids,
            });
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(GatherRunsResult {
                runs: summaries.iter().map(common::run_summary_result).collect(),
                timed_out: true,
                elapsed_seconds: start.elapsed().as_secs(),
                missing_run_ids,
            });
        }
        let sleep_for = Duration::from_secs(params.poll_interval_seconds).min(deadline - now);
        time::sleep(sleep_for).await;
    }
}

pub fn gather_runs_text(result: &GatherRunsResult) -> String {
    format!(
        "gathered {} Fabro run(s), timed_out={}",
        result.runs.len(),
        result.timed_out
    ) + &match &result.missing_run_ids {
        Some(missing) => format!(
            "; {} requested run id(s) not found: {}",
            missing.len(),
            missing.join(", ")
        ),
        None => String::new(),
    }
}
