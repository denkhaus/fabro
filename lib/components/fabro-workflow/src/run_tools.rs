//! The Fabro workflow and run tools as application tools a pebble coding
//! agent can call.

use std::sync::Arc;

use pebble_coding_agent::tools::{RegisteredTool, ToolError, ToolSource};
use serde::de::DeserializeOwned;

use crate::services::FabroRunToolServices;

/// The run a run-keyed read tool acts for (work#1680): the explicit
/// selector wins, the ambient anchor is the default, and neither is the
/// teaching refusal — a runless session has no anchor to default to.
fn resolve_run_scope(
    services: &FabroRunToolServices,
    selector: Option<String>,
    tool: &str,
) -> fabro_tool::ToolResult<fabro_types::RunId> {
    if let Some(selector) = selector {
        let run_id: fabro_types::RunId = selector.trim().parse().map_err(|err| {
            fabro_tool::ToolError::message(format!("run_id must be a run id: {err}"))
        })?;
        return Ok(run_id);
    }
    services.current_run_id.ok_or_else(|| {
        fabro_tool::ToolError::message(format!(
            "{tool} is keyed to a run; this session has no run anchor, so pass run_id explicitly"
        ))
    })
}

/// Every Fabro run tool, bound to `services`.
#[must_use]
pub fn register_fabro_run_tools(services: &FabroRunToolServices) -> Vec<RegisteredTool> {
    fabro_tool::tool_definitions()
        .iter()
        .map(|definition| fabro_run_tool(definition, services.clone()))
        .collect()
}

/// Only the Fabro run tools whose names appear in `names`.
///
/// Unknown names are logged as a warning and then ignored (fabro-43cf):
/// a graph requesting a catalog-missing tool loses that capability on
/// deploy, and silent loss must not recur — the workflow's `x.fabro_tools`
/// declaration should name tools that resolve.
#[must_use]
pub fn register_named_fabro_run_tools(
    services: &FabroRunToolServices,
    names: &[&str],
) -> Vec<RegisteredTool> {
    let definitions = fabro_tool::tool_definitions();
    for missing in partition_unknown_tool_names(names, definitions) {
        tracing::warn!(
            tool = missing,
            known_tools = definitions.len(),
            current_run_id = ?services.current_run_id,
            "requested run tool is not in the fabro tool catalog"
        );
    }
    definitions
        .iter()
        .filter(|definition| names.contains(&definition.name))
        .map(|definition| fabro_run_tool(definition, services.clone()))
        .collect()
}

/// The requested names that no catalog definition carries, in request
/// order. Extracted so the silent-loss guard is testable.
fn partition_unknown_tool_names<'a>(
    names: &'a [&'a str],
    definitions: &[fabro_tool::ToolDefinition],
) -> Vec<&'a str> {
    names
        .iter()
        .filter(|name| {
            !definitions
                .iter()
                .any(|definition| definition.name == **name)
        })
        .copied()
        .collect()
}

fn fabro_run_tool(
    definition: &fabro_tool::ToolDefinition,
    services: FabroRunToolServices,
) -> RegisteredTool {
    let name = definition.name.to_string();
    let services = Arc::new(services);
    RegisteredTool::function(
        name.clone(),
        definition.description.to_string(),
        definition.parameters.clone(),
        move |_context, arguments| {
            let name = name.clone();
            let services = Arc::clone(&services);
            async move {
                execute_fabro_run_tool(&name, arguments, &services)
                    .await
                    .map_err(|error| ToolError::execution(error.to_string()))
            }
        },
    )
    .with_source(ToolSource::Application)
    // A subagent spawned by a workflow stage does the same work under the
    // same run, so it keeps the same view of the run tree.
    .allow_in_subagents()
}

pub(crate) async fn execute_fabro_run_tool(
    name: &str,
    args: serde_json::Value,
    services: &FabroRunToolServices,
) -> fabro_tool::ToolResult<String> {
    match name {
        fabro_tool::FABRO_WORKFLOW_VERSION_CREATE_TOOL_NAME => {
            let params =
                parse_fabro_tool_args::<fabro_tool::FabroWorkflowVersionCreateParams>(name, args)?;
            let source = match params.files_from.as_deref() {
                // `files_from` (fabro-4b29): the closure comes from this
                // run's sandbox — the backend collects the directory and
                // the map flows through the same validation as inline
                // files. Two short strings instead of a transcribed
                // closure.
                Some(directory) => {
                    let run_id = services.current_run_id.ok_or_else(|| {
                        fabro_tool::ToolError::message(
                            "no run is anchored to this session; files_from needs a run",
                        )
                    })?;
                    let sandbox_files = services
                        .backend
                        .read_run_sandbox_files(&run_id, directory)
                        .await
                        .map_err(|err| fabro_tool::ToolError::from_anyhow(&err))?;
                    params.resolve(sandbox_files)?
                }
                None => fabro_tool::ValidatedWorkflowVersionCreate::try_from(params)?,
            };
            let result =
                fabro_tool::create_workflow_version(Arc::clone(&services.backend), source).await?;
            let summary = fabro_tool::workflow_version_create_text(&result);
            render_fabro_tool_result(&summary, &result)
        }
        fabro_tool::FABRO_RUN_CREATE_TOOL_NAME => {
            let params = parse_fabro_tool_args::<fabro_tool::FabroRunCreateParams>(name, args)?;
            let result = fabro_tool::create_runs_with_options(
                Arc::clone(&services.backend),
                params,
                fabro_tool::CreateRunOptions {
                    // A runless supervisor creates parentless runs; a
                    // run-anchored session forces its own run as parent.
                    forced_parent_id: services.current_run_id,
                },
            )
            .await?;
            let summary = fabro_tool::create_runs_text(&result);
            render_fabro_tool_result(&summary, &result)
        }
        fabro_tool::FABRO_RUN_SEARCH_TOOL_NAME => {
            let params = parse_fabro_tool_args::<fabro_tool::FabroRunSearchParams>(name, args)?;
            let result = fabro_tool::search_runs(
                Arc::clone(&services.backend),
                fabro_tool::ValidatedSearchRuns::try_from(params)?,
            )
            .await?;
            let summary = fabro_tool::search_runs_text(&result);
            render_fabro_tool_result(&summary, &result)
        }
        fabro_tool::FABRO_RUN_GET_TOOL_NAME => {
            let params = parse_fabro_tool_args::<fabro_tool::FabroRunGetParams>(name, args)?;
            let result = fabro_tool::run_get(
                Arc::clone(&services.backend),
                fabro_tool::ValidatedRunGet::try_from(params)?,
            )
            .await?;
            let summary = fabro_tool::run_get_text(&result);
            render_fabro_tool_result(&summary, &result)
        }
        fabro_tool::FABRO_RUN_INTERACT_TOOL_NAME => {
            let params = parse_fabro_tool_args::<fabro_tool::FabroRunInteractParams>(name, args)?;
            let validated = fabro_tool::ValidatedInteractRun::try_from(params)?;
            if validated.action.requires_user() {
                return Err(fabro_tool::ToolError::message(
                    "Run approval must be performed by a user through the API, CLI, web UI, or human MCP server.",
                ));
            }
            let result = fabro_tool::interact_run(Arc::clone(&services.backend), validated).await?;
            let summary = fabro_tool::interact_run_text(&result);
            render_fabro_tool_result(&summary, &result)
        }
        fabro_tool::FABRO_RUN_GATHER_TOOL_NAME => {
            let params = parse_fabro_tool_args::<fabro_tool::FabroRunGatherParams>(name, args)?;
            let result = fabro_tool::gather_runs(
                Arc::clone(&services.backend),
                fabro_tool::ValidatedGatherRuns::try_from(params)?,
            )
            .await?;
            let summary = fabro_tool::gather_runs_text(&result);
            render_fabro_tool_result(&summary, &result)
        }
        fabro_tool::FABRO_BLOB_TOOL_NAME => {
            let params = parse_fabro_tool_args::<fabro_tool::FabroBlobParams>(name, args)?;
            let selector = params.run_id.clone();
            let validated = fabro_tool::ValidatedBlob::try_from(params)?;
            // The blob store is keyed to a run (the worker-identity
            // pattern): the selector wins, the ambient anchor is the
            // default, and a runless session without a selector has
            // nothing to key it to (work#1677, widened by work#1680 for
            // the supervisor).
            let run_id = resolve_run_scope(services, selector, name)?;
            let result = fabro_tool::blob_page(&services.backend, &run_id, &validated).await?;
            let summary = fabro_tool::blob_page_text(&result);
            render_fabro_tool_result(&summary, &result)
        }
        fabro_tool::FABRO_RUN_FILES_TOOL_NAME => {
            let params = parse_fabro_tool_args::<fabro_tool::FabroRunFilesParams>(name, args)?;
            // The supervisor's server-mediated listing (work#1680): the
            // run selector is REQUIRED — the runless session has no
            // ambient anchor to default to, and a foreign read must
            // name its target.
            let result =
                fabro_tool::list_run_files(Arc::clone(&services.backend), params.validated()?)
                    .await?;
            let summary = fabro_tool::run_files_text(&result);
            render_fabro_tool_result(&summary, &result)
        }
        fabro_tool::FABRO_RUN_FILE_TOOL_NAME => {
            let params = parse_fabro_tool_args::<fabro_tool::FabroRunFileParams>(name, args)?;
            let result =
                fabro_tool::read_run_file(Arc::clone(&services.backend), params.validated()?)
                    .await?;
            let summary = fabro_tool::run_file_text(&result);
            render_fabro_tool_result(&summary, &result)
        }
        fabro_tool::FABRO_RUN_DIFFS_TOOL_NAME => {
            // The diff inventory (ADR-0051): keyed to a run — the
            // explicit selector wins, the ambient anchor is the default,
            // and neither is the teaching refusal (work#1680 widened the
            // worker-identity pattern for the runless supervisor).
            let params = parse_fabro_tool_args::<fabro_tool::FabroRunDiffsParams>(name, args)?;
            let run_id = resolve_run_scope(services, params.run_id.clone(), name)?;
            let result = fabro_tool::run_diffs(Arc::clone(&services.backend), run_id).await?;
            let summary = fabro_tool::run_diffs_text(&result);
            render_fabro_tool_result(&summary, &result)
        }
        fabro_tool::FABRO_RUN_WAIT_TOOL_NAME => {
            let params = parse_fabro_tool_args::<fabro_tool::FabroRunWaitParams>(name, args)?;
            let result =
                fabro_tool::run_wait(Arc::clone(&services.backend), params.try_into()?).await?;
            let summary = fabro_tool::run_wait_text(&result);
            render_fabro_tool_result(&summary, &result)
        }
        fabro_tool::FABRO_RUN_EVENTS_TOOL_NAME => {
            let params = parse_fabro_tool_args::<fabro_tool::FabroRunEventsParams>(name, args)?;
            let result = fabro_tool::run_events(
                Arc::clone(&services.backend),
                fabro_tool::ValidatedRunEvents::try_from(params)?,
            )
            .await?;
            let summary = fabro_tool::run_events_text(&result);
            render_fabro_tool_result(&summary, &result)
        }
        fabro_tool::FABRO_RUN_SET_TITLE_TOOL_NAME => {
            let params = parse_fabro_tool_args::<fabro_tool::FabroRunSetTitleParams>(name, args)?;
            // The planner's documented call carries no run argument, and
            // the stage-session backend is not run-scoped: resolve the
            // session's own run HERE so every backend sees an explicit
            // target (fabro-9711 spec review MUST-FIX 1).
            let params = fabro_tool::FabroRunSetTitleParams {
                run:   params
                    .run
                    .or_else(|| services.current_run_id.map(|run_id| run_id.to_string())),
                title: params.title,
            };
            let result = fabro_tool::set_run_title(
                Arc::clone(&services.backend),
                fabro_tool::ValidatedRunSetTitle::try_from(params)?,
            )
            .await?;
            let summary = fabro_tool::set_run_title_text(&result);
            render_fabro_tool_result(&summary, &result)
        }
        fabro_tool::FABRO_RUN_MARK_TOOL_NAME => {
            let params = parse_fabro_tool_args::<fabro_tool::FabroRunMarkParams>(name, args)?;
            // The target is always explicit (no own-run default): the
            // adjudicator and the merger write verdicts about OTHER
            // runs, and the door refuses a self-mark. The server's
            // workflow allowlist is the authorization (ADR-0039 stage D).
            let result = fabro_tool::mark_run(
                Arc::clone(&services.backend),
                fabro_tool::ValidatedRunMark::try_from(params)?,
            )
            .await?;
            let summary = fabro_tool::mark_run_text(&result);
            render_fabro_tool_result(&summary, &result)
        }
        fabro_tool::FABRO_RUN_QUEUE_TOOL_NAME => {
            let params = parse_fabro_tool_args::<fabro_tool::FabroRunQueueParams>(name, args)?;
            // The worklist read (ADR-0039 stage D part 2): the same
            // queue the fast-path script reads over the CLI, so the
            // agent pass verifies a packet against the door itself.
            let result = fabro_tool::run_queue(
                Arc::clone(&services.backend),
                fabro_tool::ValidatedRunQueue::try_from(params)?,
            )
            .await?;
            let summary = fabro_tool::run_queue_text(&result);
            render_fabro_tool_result(&summary, &result)
        }
        fabro_tool::FABRO_RUN_MERGE_TOOL_NAME => {
            let params = parse_fabro_tool_args::<fabro_tool::FabroRunMergeParams>(name, args)?;
            // The merge door (ADR-0039 stage E): the same merge the
            // fast-path script drives over the CLI — the agent pass
            // resolves conflicts through the same door.
            let result = fabro_tool::run_merge(
                Arc::clone(&services.backend),
                fabro_tool::ValidatedRunMerge::try_from(params)?,
            )
            .await?;
            let summary = fabro_tool::run_merge_text(&result);
            render_fabro_tool_result(&summary, &result)
        }
        fabro_tool::FABRO_RUN_PUSH_RESOLUTION_TOOL_NAME => {
            let params =
                parse_fabro_tool_args::<fabro_tool::FabroRunPushResolutionParams>(name, args)?;
            // The resolve push door (ADR-0047): the agent pass lands a
            // conflict resolution on the run's own branch — the server
            // moves the objects and holds the credentials.
            let result = fabro_tool::run_push_resolution(
                Arc::clone(&services.backend),
                fabro_tool::ValidatedRunPushResolution::try_from(params)?,
            )
            .await?;
            let summary = fabro_tool::run_push_resolution_text(&result);
            render_fabro_tool_result(&summary, &result)
        }
        fabro_tool::FABRO_PR_PUSH_RESOLUTION_TOOL_NAME => {
            let params =
                parse_fabro_tool_args::<fabro_tool::FabroPrPushResolutionParams>(name, args)?;
            // The session pull request resolve door (denkhaus/work#1869):
            // the agent pass lands a conflict resolution on a label-admitted
            // pull request's head branch — the server moves the objects and
            // holds the credentials.
            let result = fabro_tool::push_resolution(
                Arc::clone(&services.backend),
                fabro_tool::ValidatedPrPushResolution::try_from(params)?,
            )
            .await?;
            let summary = fabro_tool::push_resolution_text(&result);
            render_fabro_tool_result(&summary, &result)
        }
        fabro_tool::FABRO_RUN_PULL_REQUEST_CREATE_TOOL_NAME => {
            let params =
                parse_fabro_tool_args::<fabro_tool::FabroRunPullRequestCreateParams>(name, args)?;
            // The supervisor's PR-create door (denkhaus/work#1753): the
            // target is always explicit — the supervisor opens pull
            // requests for OTHER (completed) runs, and the door's actor
            // check (which accepts the supervisor worker token) is the
            // gate. The tool polls the creation the same way
            // fabro_run_wait polls a run.
            let result = fabro_tool::run_pull_request_create(
                Arc::clone(&services.backend),
                fabro_tool::ValidatedRunPullRequestCreate::try_from(params)?,
            )
            .await?;
            let summary = fabro_tool::run_pull_request_create_text(&result);
            render_fabro_tool_result(&summary, &result)
        }
        fabro_tool::FABRO_OBSERVATION_LIST_TOOL_NAME => {
            let params =
                parse_fabro_tool_args::<fabro_tool::FabroObservationListParams>(name, args)?;
            let result =
                fabro_tool::list_observations(Arc::clone(&services.backend), params).await?;
            let summary = fabro_tool::list_observations_text(&result);
            render_fabro_tool_result(&summary, &result)
        }
        fabro_tool::FABRO_WORK_RADIUS_TOOL_NAME => {
            let params = parse_fabro_tool_args::<fabro_tool::FabroWorkRadiusParams>(name, args)?;
            let result = fabro_tool::work_radius(
                Arc::clone(&services.backend),
                fabro_tool::ValidatedWorkItemRead::try_from(params)?,
            )
            .await?;
            let summary = fabro_tool::work_radius_text(&result);
            render_fabro_tool_result(&summary, &result)
        }
        fabro_tool::FABRO_WORK_COMMENTS_TOOL_NAME => {
            let params = parse_fabro_tool_args::<fabro_tool::FabroWorkCommentsParams>(name, args)?;
            let validated = fabro_tool::ValidatedWorkItemRead::try_from(params)?;
            // The key rides the text summary (the wire body is the
            // endpoint's own `{comments}` shape).
            let item_key = validated.item_key.clone();
            let result =
                fabro_tool::work_comments(Arc::clone(&services.backend), validated).await?;
            let summary = fabro_tool::work_comments_text(&item_key, &result.comments);
            render_fabro_tool_result(&summary, &result)
        }
        fabro_tool::FABRO_WORK_COMMENT_CREATE_TOOL_NAME => {
            let params =
                parse_fabro_tool_args::<fabro_tool::FabroWorkCommentCreateParams>(name, args)?;
            // The supervisor's comment write (denkhaus/work#1753): the
            // server stamps the mandatory provenance block — the tool
            // passes the prose, the door owns the marking.
            let result = fabro_tool::work_comment_create(
                Arc::clone(&services.backend),
                fabro_tool::ValidatedWorkCommentCreate::try_from(params)?,
            )
            .await?;
            let summary = fabro_tool::work_comment_create_text(&result);
            render_fabro_tool_result(&summary, &result)
        }
        fabro_tool::FABRO_OBSERVATION_RECORD_TOOL_NAME => {
            let params =
                parse_fabro_tool_args::<fabro_tool::FabroObservationRecordParams>(name, args)?;
            // An observation belongs to its stage: only a workflow stage
            // session can record one (ADR-0038). Ask Fabro and `fabro
            // exec` sessions have no stage and are refused with a
            // teaching error rather than writing an unattributed record.
            let Some(stage) = services.stage else {
                return Err(fabro_tool::ToolError::message(
                    "observations are recorded by workflow stages; this session serves no stage, \
                     so there is nothing to attribute the entry to",
                ));
            };
            // A stage session is always run-anchored (the observation is
            // attributed to the stage's run); the None arm is a defensive
            // teaching error, not a reachable path.
            let run_id = services.current_run_id.ok_or_else(|| {
                fabro_tool::ToolError::message(
                    "observations are recorded by workflow stages; this session has no run anchor",
                )
            })?;
            let result = fabro_tool::record_observation(
                Arc::clone(&services.backend),
                run_id,
                stage,
                fabro_tool::ValidatedObservation::try_from(params)?,
            )
            .await?;
            let summary = fabro_tool::record_observation_text(&result);
            render_fabro_tool_result(&summary, &result)
        }
        fabro_tool::FABRO_RUN_PAIR_TOOL_NAME => {
            let params = parse_fabro_tool_args::<fabro_tool::FabroRunPairParams>(name, args)?;
            let result = fabro_tool::pair_run(
                Arc::clone(&services.backend),
                fabro_tool::ValidatedPairRun::try_from(params)?,
            )
            .await?;
            let summary = fabro_tool::pair_run_text(&result);
            render_fabro_tool_result(&summary, &result)
        }
        fabro_tool::FABRO_WORK_NEXT_TOOL_NAME => {
            let params = parse_fabro_tool_args::<fabro_tool::FabroWorkNextParams>(name, args)?;
            // The planner's documented call carries no run argument; the
            // stage-session backend is not run-scoped, so THIS run is
            // injected here (same seam as fabro_run_set_title).
            let params = fabro_tool::FabroWorkNextParams {
                run: params
                    .run
                    .or_else(|| services.current_run_id.map(|run_id| run_id.to_string())),
                ..params
            };
            let result = fabro_tool::work_next(
                Arc::clone(&services.backend),
                fabro_tool::ValidatedWorkNext::try_from(params)?,
            )
            .await?;
            let summary = fabro_tool::work_next_text(&result);
            render_fabro_tool_result(&summary, &result)
        }
        fabro_tool::FABRO_WORK_SHOW_TOOL_NAME => {
            let params = parse_fabro_tool_args::<fabro_tool::FabroWorkShowParams>(name, args)?;
            let result = fabro_tool::work_show(Arc::clone(&services.backend), params).await?;
            let summary = fabro_tool::work_show_text(&result);
            render_fabro_tool_result(&summary, &result)
        }
        fabro_tool::FABRO_WORK_LIST_TOOL_NAME => {
            let params = parse_fabro_tool_args::<fabro_tool::FabroWorkListParams>(name, args)?;
            let validated: fabro_tool::ValidatedWorkList = params.try_into()?;
            let query = validated.query.clone();
            let result = fabro_tool::work_list(Arc::clone(&services.backend), validated).await?;
            let summary = fabro_tool::work_list_text(&result, query.as_deref());
            render_fabro_tool_result(&summary, &result)
        }
        fabro_tool::FABRO_WORK_CREATE_TOOL_NAME => {
            let params = parse_fabro_tool_args::<fabro_tool::FabroWorkCreateParams>(name, args)?;
            let result = fabro_tool::work_create(Arc::clone(&services.backend), params).await?;
            let summary = fabro_tool::work_create_text(&result);
            render_fabro_tool_result(&summary, &result)
        }
        fabro_tool::FABRO_OBSERVATION_MANAGE_TOOL_NAME => {
            let params =
                parse_fabro_tool_args::<fabro_tool::FabroObservationManageParams>(name, args)?;
            let result =
                fabro_tool::manage_observation(Arc::clone(&services.backend), params).await?;
            let summary = fabro_tool::manage_observation_text(&result);
            render_fabro_tool_result(&summary, &result)
        }
        fabro_tool::FABRO_OBSERVATION_FEED_TOOL_NAME => {
            let params =
                parse_fabro_tool_args::<fabro_tool::FabroObservationFeedParams>(name, args)?;
            let result =
                fabro_tool::observation_feed(Arc::clone(&services.backend), params).await?;
            let summary = fabro_tool::observation_feed_text(&result);
            render_fabro_tool_result(&summary, &result)
        }
        fabro_tool::FABRO_WORK_CLOSE_TOOL_NAME => {
            let params = parse_fabro_tool_args::<fabro_tool::FabroWorkCloseParams>(name, args)?;
            let result = fabro_tool::work_close(Arc::clone(&services.backend), params).await?;
            let summary = fabro_tool::work_close_text(&result);
            render_fabro_tool_result(&summary, &result)
        }
        fabro_tool::FABRO_WORK_UPDATE_TOOL_NAME => {
            let params = parse_fabro_tool_args::<fabro_tool::FabroWorkUpdateParams>(name, args)?;
            let result = fabro_tool::work_update(Arc::clone(&services.backend), params).await?;
            let summary = fabro_tool::work_update_text(&result);
            render_fabro_tool_result(&summary, &result)
        }
        fabro_tool::FABRO_WORK_RELEASE_TOOL_NAME => {
            let params = parse_fabro_tool_args::<fabro_tool::FabroWorkReleaseParams>(name, args)?;
            let result = fabro_tool::work_release(Arc::clone(&services.backend), params).await?;
            let summary = fabro_tool::work_release_text(&result);
            render_fabro_tool_result(&summary, &result)
        }
        fabro_tool::FABRO_WORK_RELANE_TOOL_NAME => {
            let params = parse_fabro_tool_args::<fabro_tool::FabroWorkRelaneParams>(name, args)?;
            let result = fabro_tool::work_relane(Arc::clone(&services.backend), params).await?;
            let summary = fabro_tool::work_relane_text(&result);
            render_fabro_tool_result(&summary, &result)
        }
        fabro_tool::FABRO_ASK_TOOL_NAME => {
            let params = parse_fabro_tool_args::<fabro_tool::FabroAskParams>(name, args)?;
            let result =
                fabro_tool::ask_run(Arc::clone(&services.backend), params.try_into()?).await?;
            let summary = fabro_tool::ask_run_text(&result);
            render_fabro_tool_result(&summary, &result)
        }
        fabro_tool::FABRO_ASK_OPERATOR_TOOL_NAME => {
            let params = parse_fabro_tool_args::<fabro_tool::FabroAskOperatorParams>(name, args)?;
            let result =
                fabro_tool::ask_operator(Arc::clone(&services.backend), params.try_into()?).await?;
            let summary = fabro_tool::ask_operator_text(&result);
            render_fabro_tool_result(&summary, &result)
        }
        fabro_tool::FABRO_SESSION_SEARCH_TOOL_NAME => {
            let params = parse_fabro_tool_args::<fabro_tool::FabroSessionSearchParams>(name, args)?;
            let result =
                fabro_tool::search_sessions(Arc::clone(&services.backend), params.validated()?)
                    .await?;
            let summary = fabro_tool::search_sessions_text(&result);
            render_fabro_tool_result(&summary, &result)
        }
        fabro_tool::FABRO_SESSION_READ_TOOL_NAME => {
            let params = parse_fabro_tool_args::<fabro_tool::FabroSessionReadParams>(name, args)?;
            let result = fabro_tool::read_session_transcript(
                Arc::clone(&services.backend),
                params.validated()?,
            )
            .await?;
            let summary = fabro_tool::read_session_transcript_text(&result);
            render_fabro_tool_result(&summary, &result)
        }
        _ => Err(fabro_tool::ToolError::message(format!(
            "unknown Fabro run tool `{name}`"
        ))),
    }
}

fn parse_fabro_tool_args<T>(name: &str, args: serde_json::Value) -> fabro_tool::ToolResult<T>
where
    T: DeserializeOwned,
{
    serde_json::from_value(args)
        .map_err(|err| fabro_tool::ToolError::message(format!("invalid {name} arguments: {err}")))
}

fn render_fabro_tool_result<T>(summary: &str, result: &T) -> fabro_tool::ToolResult<String>
where
    T: serde::Serialize,
{
    let json = serde_json::to_string_pretty(result).map_err(|err| {
        fabro_tool::ToolError::message(format!("failed to serialize tool result: {err}"))
    })?;
    Ok(format!("{summary}\n{json}"))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use async_trait::async_trait;
    use fabro_tool::fabro_client::ClientBackend;
    use fabro_tool::{ValidatedWorkflowVersionCreate, WorkflowVersionPackager};
    use fabro_types::{RunId, WorkflowVersion};
    use fabro_workflow_version::{CollectedWorkflowClosure, ValidatedWorkflowVersion};
    use serde_json::json;

    use super::*;

    #[tokio::test]
    async fn native_run_create_submits_intent_and_enforces_current_parent() {
        let server = httpmock::MockServer::start_async().await;
        let parent_id = fabro_types::RunId::new();
        let version_id: fabro_types::WorkflowVersionId =
            fabro_types::BlobHash::new(b"registered workflow").into();
        let create = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::POST)
                    .path("/api/v1/runs")
                    .json_body(json!({
                        "workflow_version_id": version_id,
                        "target": {"kind":"none"},
                        "parent_id": parent_id,
                        "args": {"auto_approve":false}
                    }));
                // Admission rejection proves the native dispatcher reached the
                // canonical API without registering or looking up a workflow.
                then.status(422).body("native admission rejection");
            })
            .await;
        let state = server
            .mock_async(|when, then| {
                when.path(format!("/api/v1/runs/{parent_id}/state"));
                then.status(500);
            })
            .await;
        // Fork seam (fabro-8ee1): the duplicate-child guard lists the
        // parent's children before creating — none here.
        server
            .mock_async(|when, then| {
                when.method("GET")
                    .path("/api/v1/runs")
                    .query_param("parent_id", parent_id.to_string());
                then.status(200).json_body(json!({
                    "data": [],
                    "meta": { "total": 0, "has_more": false }
                }));
            })
            .await;
        let client = fabro_client::Client::new_no_proxy(&server.url("")).unwrap();
        let services = FabroRunToolServices {
            backend:        Arc::new(ClientBackend::new(Arc::new(client))),
            current_run_id: Some(parent_id),
            stage:          None,
        };
        let name = fabro_tool::FABRO_RUN_CREATE_TOOL_NAME;
        let mut args = json!({"runs":[{
            "workflow_version_id":version_id,
            "target":{"kind":"none"},
            "args":{"auto_approve":false}
        }]});
        let error = execute_fabro_run_tool(name, args.clone(), &services)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("native admission rejection"));
        args["runs"][0]["parent_id"] = json!(fabro_types::RunId::new());
        let error = execute_fabro_run_tool(name, args, &services)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("match the current run"));
        create.assert_calls_async(1).await;
        state.assert_calls_async(0).await;
    }

    struct SingleGraphPackager;

    #[async_trait]
    impl WorkflowVersionPackager for SingleGraphPackager {
        async fn package(
            &self,
            source: ValidatedWorkflowVersionCreate,
        ) -> anyhow::Result<CollectedWorkflowClosure> {
            let version = WorkflowVersion::new(source.entrypoint, source.files, BTreeMap::new())?;
            let id = version.id()?;
            Ok(CollectedWorkflowClosure::from_dependency_order(id, vec![(
                id,
                ValidatedWorkflowVersion::new(version)?,
            )]))
        }
    }

    /// denkhaus/work#227: `fabro_run_search` forwards the in-flight slice
    /// filters to the server listing — the request pins `in_flight`,
    /// `repository` and `pull_request_state`, so the server answers with
    /// the caller's slice instead of an unfiltered inventory.
    #[tokio::test]
    async fn run_search_forwards_the_in_flight_slice_filters_to_the_server() {
        let server = httpmock::MockServer::start_async().await;
        let listing = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::GET)
                    .path("/api/v1/runs")
                    .query_param("in_flight", "true")
                    .query_param("repository", "denkhaus/seeds")
                    .query_param("pull_request_state", "open");
                then.status(200).json_body(json!({
                    "data": [],
                    "meta": { "total": 0, "has_more": false }
                }));
            })
            .await;
        let client = fabro_client::Client::new_no_proxy(&server.url("")).unwrap();
        let services = FabroRunToolServices {
            backend:        Arc::new(ClientBackend::new(Arc::new(client))),
            current_run_id: None,
            stage:          None,
        };
        let output = execute_fabro_run_tool(
            fabro_tool::FABRO_RUN_SEARCH_TOOL_NAME,
            json!({
                "in_flight": true,
                "repository": "denkhaus/seeds",
                "pull_request_state": "open",
            }),
            &services,
        )
        .await
        .expect("the tool dispatches");
        listing.assert_calls_async(1).await;
        assert!(output.contains("found 0 Fabro run(s)"), "{output}");
    }

    /// `fabro_run_set_title` (fabro-9711/ADR-0030): the dispatcher routes
    /// the call to the backend with the session's own run when no
    /// selector is given, the title arrives normalized, and the result
    /// names run and title — the planner's seed-refinement contract.
    #[tokio::test]
    async fn run_set_title_dispatches_to_the_backend_with_the_own_run() {
        use std::sync::Mutex;

        struct TitleBackend {
            current: RunId,
            seen:    Mutex<Vec<(Option<RunId>, String)>>,
        }

        #[async_trait]
        impl fabro_tool::FabroToolBackend for TitleBackend {
            async fn create_run_from_intent(
                &self,
                _intent: fabro_types::RunIntent,
            ) -> anyhow::Result<RunId> {
                unimplemented!("the pin only exercises the title arm")
            }
            async fn resolve_run(&self, _selector: &str) -> anyhow::Result<fabro_types::Run> {
                unimplemented!("no selector resolves in this pin")
            }
            async fn set_run_title(
                &self,
                run: Option<&str>,
                title: &str,
            ) -> anyhow::Result<fabro_types::Run> {
                // The dispatcher injects the session's own run when the
                // call carries none; anything else is out of contract.
                let target = match run {
                    Some(selector) => selector
                        .parse()
                        .expect("the injected selector is this session's run id"),
                    None => self.current,
                };
                self.seen
                    .lock()
                    .expect("pin state lock")
                    .push((Some(target), title.to_string()));
                let mut run = ask_target_run(target);
                run.title = title.to_string();
                Ok(run)
            }
            async fn retrieve_run(&self, _run_id: &RunId) -> anyhow::Result<fabro_types::Run> {
                unimplemented!("the pin only exercises the title arm")
            }
            async fn start_run(
                &self,
                _run_id: &RunId,
                _resume: bool,
            ) -> anyhow::Result<fabro_types::Run> {
                unimplemented!("the pin only exercises the title arm")
            }
            async fn approve_run(&self, _run_id: &RunId) -> anyhow::Result<fabro_types::Run> {
                unimplemented!("the pin only exercises the title arm")
            }
            async fn deny_run(
                &self,
                _run_id: &RunId,
                _reason: Option<String>,
            ) -> anyhow::Result<fabro_types::Run> {
                unimplemented!("the pin only exercises the title arm")
            }
            async fn cancel_run(&self, _run_id: &RunId) -> anyhow::Result<fabro_types::Run> {
                unimplemented!("the pin only exercises the title arm")
            }
            async fn interrupt_run(&self, _run_id: &RunId) -> anyhow::Result<()> {
                unimplemented!("the pin only exercises the title arm")
            }
            async fn steer_run(
                &self,
                _run_id: &RunId,
                _text: String,
                _interrupt: bool,
            ) -> anyhow::Result<()> {
                unimplemented!("the pin only exercises the title arm")
            }
            async fn archive_run(&self, _run_id: &RunId) -> anyhow::Result<fabro_types::Run> {
                unimplemented!("the pin only exercises the title arm")
            }
            async fn unarchive_run(&self, _run_id: &RunId) -> anyhow::Result<fabro_types::Run> {
                unimplemented!("the pin only exercises the title arm")
            }
            async fn list_store_runs(
                &self,
                _filter: fabro_client::StoreRunFilter,
            ) -> anyhow::Result<Vec<fabro_types::Run>> {
                unimplemented!("the pin only exercises the title arm")
            }
            async fn link_run_parent(
                &self,
                _child_id: &RunId,
                _parent_id: &RunId,
            ) -> anyhow::Result<fabro_types::Run> {
                unimplemented!("the pin only exercises the title arm")
            }
            async fn unlink_run_parent(
                &self,
                _child_id: &RunId,
            ) -> anyhow::Result<fabro_types::Run> {
                unimplemented!("the pin only exercises the title arm")
            }
            async fn get_run_state(
                &self,
                _run_id: &RunId,
            ) -> anyhow::Result<fabro_types::RunProjection> {
                unimplemented!("the pin only exercises the title arm")
            }
            async fn list_run_stream(
                &self,
                _run_id: &RunId,
                _after: u64,
                _limit: Option<usize>,
            ) -> anyhow::Result<Vec<fabro_types::RunStreamItem>> {
                unimplemented!("the pin only exercises the title arm")
            }
            async fn list_run_questions(
                &self,
                _run_id: &RunId,
            ) -> anyhow::Result<Vec<fabro_api::types::ApiQuestion>> {
                unimplemented!("the pin only exercises the title arm")
            }
            async fn submit_run_answer(
                &self,
                _run_id: &RunId,
                _question_id: &str,
                _body: fabro_api::types::SubmitAnswerRequest,
            ) -> anyhow::Result<()> {
                unimplemented!("the pin only exercises the title arm")
            }
        }

        let current: RunId = "01KRBZW4DW0000000000000002".parse().unwrap();
        let backend = Arc::new(TitleBackend {
            current,
            seen: Mutex::new(Vec::new()),
        });
        let services = FabroRunToolServices {
            backend:        backend.clone(),
            current_run_id: Some(current),
            stage:          None,
        };
        let output = execute_fabro_run_tool(
            fabro_tool::FABRO_RUN_SET_TITLE_TOOL_NAME,
            json!({"title": "  seed fabro-9711: meaningful run titles for claimed seeds  "}),
            &services,
        )
        .await
        .expect("the tool dispatches");
        let calls = backend.seen.lock().expect("pin state lock").clone();
        assert_eq!(
            calls,
            vec![(
                Some(current),
                "seed fabro-9711: meaningful run titles for claimed seeds".to_string()
            )],
            "no selector targets the session's own run; the title arrives trimmed"
        );
        assert!(
            output.contains(&current.to_string()),
            "the result names the run: {output}"
        );
        assert!(
            output.contains("seed fabro-9711: meaningful run titles"),
            "the result names the new title: {output}"
        );
    }

    /// `fabro_observation_record` (ADR-0038): an observation belongs to
    /// its stage, so a session without one — Ask Fabro, `fabro exec` — is
    /// refused with a teaching error instead of writing an unattributed
    /// record. The mock server carries no mocks: a wrongly dispatched
    /// call would fail on transport, not with the stage refusal.
    #[tokio::test]
    async fn observation_recording_refuses_a_session_without_a_stage() {
        let server = httpmock::MockServer::start_async().await;
        let client = fabro_client::Client::new_no_proxy(&server.url("")).unwrap();
        let services = FabroRunToolServices {
            backend:        Arc::new(ClientBackend::new(Arc::new(client))),
            current_run_id: Some(RunId::new()),
            stage:          None,
        };
        let error = execute_fabro_run_tool(
            fabro_tool::FABRO_OBSERVATION_RECORD_TOOL_NAME,
            json!({"category": "note", "text": "nothing durable to record"}),
            &services,
        )
        .await
        .expect_err("a session without a stage must be refused");
        let message = error.to_string();
        assert!(
            message.contains("workflow stages"),
            "the refusal teaches the stage contract: {message}"
        );
    }

    /// `fabro_observation_record` (ADR-0038) over the REAL client backend:
    /// a stage session's call reaches the platform-record append endpoint
    /// with the record tagged `observation.recorded`, the category and
    /// text as validated, and the stage position on both the request and
    /// the record payload; the result names the stored `seq`.
    #[tokio::test]
    async fn observation_recording_reaches_the_platform_record_endpoint() {
        let server = httpmock::MockServer::start_async().await;
        let run_id: RunId = "01KRBZW4DW0000000000000002".parse().unwrap();
        let position = fabro_store::platform_records::StagePosition {
            execution: 3,
            firing:    7,
        };
        let append = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::POST)
                    .path(format!("/api/v1/runs/{run_id}/petri/platform-records"))
                    .json_body(json!({
                        "execution": 3,
                        "firing": 7,
                        "record": {
                            "kind": "observation.recorded",
                            "category": "painpoint",
                            "text": "the gate refused every push because a run PR stayed open",
                            "execution": 3,
                            "firing": 7,
                        }
                    }));
                then.status(200).json_body(json!({
                    "seq": 9,
                    "recorded_at": 1_793_400_507_014_u64,
                    "record": {
                        "kind": "observation.recorded",
                        "category": "painpoint",
                        "text": "the gate refused every push because a run PR stayed open",
                        "execution": 3,
                        "firing": 7
                    },
                    "execution": 3,
                    "firing": 7
                }));
            })
            .await;
        let client = fabro_client::Client::new_no_proxy(&server.url("")).unwrap();
        let services = FabroRunToolServices {
            backend:        Arc::new(ClientBackend::new(Arc::new(client))),
            current_run_id: Some(run_id),
            stage:          Some(position),
        };
        let output = execute_fabro_run_tool(
            fabro_tool::FABRO_OBSERVATION_RECORD_TOOL_NAME,
            json!({"category": "painpoint", "text": "  the gate refused every push because a run PR stayed open  "}),
            &services,
        )
        .await
        .expect("the tool dispatches");
        assert!(
            output.contains("painpoint recorded at seq 9"),
            "the result names category and the record's seq: {output}"
        );
        append.assert_async().await;
    }

    /// `fabro_run_diffs` (ADR-0051) over the REAL client backend: the
    /// dispatcher injects the session's own run, the read reaches the
    /// platform-records endpoint for both diff kinds plus the checkpoint
    /// timeline for the node labels, and the inventory answers with the
    /// patch blob references the reviewer pages through `fabro_blob`.
    #[tokio::test]
    async fn run_diffs_reads_the_run_diff_records_over_the_real_backend() {
        let server = httpmock::MockServer::start_async().await;
        let run_id: RunId = "01KRBZW4DW0000000000000002".parse().unwrap();
        let patch: fabro_types::BlobHash = fabro_types::BlobHash::new(b"stage patch");
        let run_patch: fabro_types::BlobHash = fabro_types::BlobHash::new(b"whole run");
        let checkpoints = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::GET)
                    .path(format!("/api/v1/runs/{run_id}/petri/platform-records"))
                    .query_param("kind", "checkpoint");
                then.status(200).json_body(json!({
                    "records": [{
                        "seq": 2,
                        "recorded_at": 1_758_067_200_123_u64,
                        "record": {
                            "kind": "checkpoint",
                            "execution": 1,
                            "firing": 2,
                            "attempt": 1,
                            "git_commit_sha": "c2b0a",
                            "diff_summary": {"files_changed": 3, "additions": 12, "deletions": 4},
                            "patch_blob": patch.to_string(),
                        },
                        "execution": 1,
                        "firing": 2
                    }]
                }));
            })
            .await;
        let run_diff = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::GET)
                    .path(format!("/api/v1/runs/{run_id}/petri/platform-records"))
                    .query_param("kind", "run.diff");
                then.status(200).json_body(json!({
                    "records": [{
                        "seq": 9,
                        "recorded_at": 1_758_067_200_456_u64,
                        "record": {
                            "kind": "run.diff",
                            "base_sha": "base0",
                            "head_sha": "head9",
                            "diff_summary": {"files_changed": 9, "additions": 40, "deletions": 11},
                            "patch_blob": run_patch.to_string(),
                        }
                    }]
                }));
            })
            .await;
        let timeline = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::GET)
                    .path(format!("/api/v1/runs/{run_id}/timeline"));
                then.status(200).json_body(json!({
                    "entries": [{
                        "ordinal": 1,
                        "checkpoint_seq": 2,
                        "execution": 1,
                        "firing": 2,
                        "attempt": 1,
                        "node_name": "implement",
                        "visit": 1
                    }]
                }));
            })
            .await;
        let client = fabro_client::Client::new_no_proxy(&server.url("")).unwrap();
        let services = FabroRunToolServices {
            backend:        Arc::new(ClientBackend::new(Arc::new(client))),
            current_run_id: Some(run_id),
            stage:          None,
        };
        let output =
            execute_fabro_run_tool(fabro_tool::FABRO_RUN_DIFFS_TOOL_NAME, json!({}), &services)
                .await
                .expect("the tool dispatches over the real backend");
        checkpoints.assert_calls_async(1).await;
        run_diff.assert_calls_async(1).await;
        timeline.assert_calls_async(1).await;
        assert!(
            output.contains(&format!("2 diff record(s) on run {run_id}")),
            "the summary names count and run: {output}"
        );
        assert!(
            output.contains("checkpoint implement (execution 1, firing 2): 3 file(s), +12/-4"),
            "the checkpoint entry carries its label and summary: {output}"
        );
        assert!(
            output.contains(&format!("blob://sha256/{}", patch)),
            "the whole blob reference is served for the fabro_blob follow-up: {output}"
        );
        assert!(
            output.contains("run: 9 file(s), +40/-11"),
            "the run-level entry is last: {output}"
        );
        let (rendered, payload) = output
            .split_once("\n{\n")
            .expect("summary then JSON object");
        assert!(rendered.contains("diff record(s)"), "{rendered}");
        let body: serde_json::Value =
            serde_json::from_str(&format!("{{\n{payload}")).expect("the payload is the result");
        assert_eq!(body["run_id"], run_id.to_string());
        assert_eq!(body["diffs"][0]["node"], "implement");
        assert_eq!(body["diffs"][0]["kind"], "checkpoint");
        assert_eq!(body["diffs"][1]["kind"], "run");
        assert_eq!(body["diffs"][1]["base_sha"], "base0");
    }

    /// `fabro_run_diffs` with an EXPLICIT selector over a runless session
    /// (work#1680): the runless supervisor has no ambient anchor, so the
    /// dispatcher must route the inventory read to the run the call
    /// names — the request reaches that run's platform-records door.
    #[tokio::test]
    async fn run_diffs_resolves_an_explicit_selector_on_a_runless_session() {
        let server = httpmock::MockServer::start_async().await;
        let named_run: RunId = "01KRBZW4DW0000000000000002".parse().unwrap();
        let checkpoint = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::GET)
                    .path(format!("/api/v1/runs/{named_run}/petri/platform-records"))
                    .query_param("kind", "checkpoint");
                then.status(200).json_body(json!({ "records": [] }));
            })
            .await;
        let run_diff = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::GET)
                    .path(format!("/api/v1/runs/{named_run}/petri/platform-records"))
                    .query_param("kind", "run.diff");
                then.status(200).json_body(json!({ "records": [] }));
            })
            .await;
        let timeline = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::GET)
                    .path(format!("/api/v1/runs/{named_run}/timeline"));
                then.status(200).json_body(json!({ "entries": [] }));
            })
            .await;
        let client = fabro_client::Client::new_no_proxy(&server.url("")).unwrap();
        let services = FabroRunToolServices {
            backend:        Arc::new(ClientBackend::new(Arc::new(client))),
            current_run_id: None,
            stage:          None,
        };
        let output = execute_fabro_run_tool(
            fabro_tool::FABRO_RUN_DIFFS_TOOL_NAME,
            json!({ "run_id": named_run.to_string() }),
            &services,
        )
        .await
        .expect("an explicit selector dispatches without an anchor");
        checkpoint.assert_calls_async(1).await;
        run_diff.assert_calls_async(1).await;
        timeline.assert_calls_async(1).await;
        assert!(
            output.contains(&format!("run {named_run}")),
            "the summary names the selector's run: {output}"
        );
    }

    /// The teaching refusal when neither the call nor the session names
    /// a run (work#1680): a runless session without a selector cannot
    /// guess an inventory target.
    #[tokio::test]
    async fn run_diffs_without_an_anchor_or_selector_refuses_with_the_teaching_error() {
        let server = httpmock::MockServer::start_async().await;
        let client = fabro_client::Client::new_no_proxy(&server.url("")).unwrap();
        let services = FabroRunToolServices {
            backend:        Arc::new(ClientBackend::new(Arc::new(client))),
            current_run_id: None,
            stage:          None,
        };
        let error =
            execute_fabro_run_tool(fabro_tool::FABRO_RUN_DIFFS_TOOL_NAME, json!({}), &services)
                .await
                .expect_err("an anchor-less call without a selector refuses");
        assert!(
            error.to_string().contains("no run anchor") && error.to_string().contains("run_id"),
            "the refusal teaches the selector: {error}"
        );
    }

    /// `fabro_blob` with an EXPLICIT selector on a runless session
    /// (work#1680): the blob read reaches the NAMED run's blob door, so
    /// the supervisor can page a diff patch it discovered through
    /// `fabro_run_diffs`.
    #[tokio::test]
    async fn blob_resolves_an_explicit_selector_on_a_runless_session() {
        let server = httpmock::MockServer::start_async().await;
        let named_run: RunId = "01KRBZW4DW0000000000000002".parse().unwrap();
        let patch: fabro_types::BlobHash = fabro_types::BlobHash::new(b"supervisor patch");
        let blob = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::GET)
                    .path(format!("/api/v1/runs/{named_run}/blobs/{}", patch));
                then.status(200).body("patch line one\npatch line two\n");
            })
            .await;
        let client = fabro_client::Client::new_no_proxy(&server.url("")).unwrap();
        let services = FabroRunToolServices {
            backend:        Arc::new(ClientBackend::new(Arc::new(client))),
            current_run_id: None,
            stage:          None,
        };
        let output = execute_fabro_run_tool(
            fabro_tool::FABRO_BLOB_TOOL_NAME,
            json!({ "ref": fabro_types::format_blob_ref(&patch), "run_id": named_run.to_string() }),
            &services,
        )
        .await
        .expect("an explicit selector dispatches without an anchor");
        blob.assert_calls_async(1).await;
        assert!(
            output.contains("patch line one"),
            "the page carries the blob text: {output}"
        );
    }

    /// `fabro_run_files` end to end over the REAL client backend
    /// (work#1680): the explicit selector drives the tool listing door,
    /// and the rendering carries kinds and sizes.
    #[tokio::test]
    async fn run_files_dispatches_with_the_explicit_selector() {
        let server = httpmock::MockServer::start_async().await;
        let named_run: RunId = "01KRBZW4DW0000000000000002".parse().unwrap();
        let listing = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::GET)
                    .path(format!("/api/v1/runs/{named_run}/sandbox/tool-files"))
                    .query_param("path", "src");
                then.status(200).json_body(json!({
                    "data": [
                        { "name": "src/lib.rs", "is_dir": false, "size": 1024 },
                        { "name": "src/bin", "is_dir": true }
                    ]
                }));
            })
            .await;
        let client = fabro_client::Client::new_no_proxy(&server.url("")).unwrap();
        let services = FabroRunToolServices {
            backend:        Arc::new(ClientBackend::new(Arc::new(client))),
            current_run_id: None,
            stage:          None,
        };
        let output = execute_fabro_run_tool(
            fabro_tool::FABRO_RUN_FILES_TOOL_NAME,
            json!({ "run_id": named_run.to_string(), "path": "src" }),
            &services,
        )
        .await
        .expect("the tool dispatches over the real backend");
        listing.assert_calls_async(1).await;
        assert!(
            output.contains("2 entries under src"),
            "the summary names count and directory: {output}"
        );
        assert!(
            output.contains("lib.rs — 1024 bytes") && output.contains("bin — dir"),
            "the entries carry kinds and sizes: {output}"
        );
    }

    /// The stage-session path over the REAL client backend (fabro-9711 spec
    /// review MUST-FIX 1 pin): the backend carries no run scope, the call
    /// carries no run argument — the dispatcher must inject the session's
    /// own run so the request reaches PATCH /runs/{current} with the
    /// normalized title.
    #[tokio::test]
    async fn run_set_title_reaches_the_own_run_over_the_real_backend() {
        let server = httpmock::MockServer::start_async().await;
        let current: RunId = "01KRBZW4DW0000000000000002".parse().unwrap();
        let mut target = ask_target_run(current);
        target.title = "seed fabro-9711: meaningful run titles".to_string();
        let updated = serde_json::to_value(&target).expect("the fixture serializes");
        let patch = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::PATCH)
                    .path(format!("/api/v1/runs/{current}"))
                    .json_body(json!({"title": "seed fabro-9711: meaningful run titles"}));
                then.status(200).json_body(updated.clone());
            })
            .await;
        let get = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::GET)
                    .path("/api/v1/runs/resolve")
                    .query_param("selector", current.to_string());
                then.status(200).json_body(updated.clone());
            })
            .await;
        let client = fabro_client::Client::new_no_proxy(&server.url("")).unwrap();
        let services = FabroRunToolServices {
            backend:        Arc::new(ClientBackend::new(Arc::new(client))),
            current_run_id: Some(current),
            stage:          None,
        };
        let output = execute_fabro_run_tool(
            fabro_tool::FABRO_RUN_SET_TITLE_TOOL_NAME,
            json!({"title": "  seed fabro-9711: meaningful run titles  "}),
            &services,
        )
        .await
        .expect("the tool dispatches over the real backend");
        patch.assert_async().await;
        get.assert_calls_async(1).await;
        assert!(
            output.contains("seed fabro-9711: meaningful run titles"),
            "the result names the new title: {output}"
        );
    }

    /// `fabro_work_list` (ADR-0032): the read-only candidate/dedupe
    /// surface reaches the project-scoped API with the lane and limit the
    /// prompt passed, and renders one line per item.
    #[tokio::test]
    async fn work_list_dispatches_lane_and_limit_to_the_project_api() {
        let server = httpmock::MockServer::start_async().await;
        let listed = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::GET)
                    .path("/api/v1/projects/fabro/work-items")
                    .query_param("lane", "loop")
                    .query_param("limit", "10");
                then.status(200).json_body(json!({
                    "data": [{
                        "itemKey": "denkhaus/work#1",
                        "title": "Dry-run: verify the GitHub tracker adapter",
                        "body": "probe item",
                        "state": "open",
                        "labels": ["project:fabro-dryrun"],
                        "priority": 2,
                        "url": "https://github.com/denkhaus/work/issues/1"
                    }]
                }));
            })
            .await;
        let client = fabro_client::Client::new_no_proxy(&server.url("")).unwrap();
        let services = FabroRunToolServices {
            backend:        Arc::new(ClientBackend::new(Arc::new(client))),
            current_run_id: Some("01KRBZW4DW0000000000000002".parse().unwrap()),
            stage:          None,
        };
        let output = execute_fabro_run_tool(
            fabro_tool::FABRO_WORK_LIST_TOOL_NAME,
            json!({"project": "fabro", "lane": "loop", "limit": 10}),
            &services,
        )
        .await
        .expect("the tool dispatches over the real backend");
        listed.assert_calls_async(1).await;
        // The summary is multi-line (count line + one line per item); the
        // pretty-printed JSON array starts at its own line after it.
        let (rendered, json) = output.split_once("\n[\n").expect("summary then JSON array");
        assert!(rendered.starts_with("1 open work item(s):"), "{rendered}");
        assert!(rendered.contains("denkhaus/work#1"), "summary: {rendered}");
        let body: serde_json::Value = serde_json::from_str(&format!("[\n{json}"))
            .expect("the trailing payload is the item array");
        assert_eq!(body[0]["itemKey"], "denkhaus/work#1");
    }

    #[tokio::test]
    async fn work_list_dispatches_the_search_query_to_the_project_api() {
        let server = httpmock::MockServer::start_async().await;
        let searched = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::GET)
                    .path("/api/v1/projects/fabro/work-items")
                    .query_param("query", "watchdog")
                    .query_param("limit", "25");
                then.status(200).json_body(json!({
                    "data": [
                        {
                            "itemKey": "denkhaus/work#7",
                            "title": "Stall watchdog",
                            "body": "WARN-only watchdog",
                            "state": "closed",
                            "labels": ["project:fabro"],
                            "priority": 1,
                            "url": "https://github.com/denkhaus/work/issues/7"
                        },
                        {
                            "itemKey": "denkhaus/work#9",
                            "title": "Watchdog tuning",
                            "body": "tune the WARN threshold",
                            "state": "open",
                            "labels": ["project:fabro"],
                            "priority": 2,
                            "url": "https://github.com/denkhaus/work/issues/9"
                        }
                    ]
                }));
            })
            .await;
        let client = fabro_client::Client::new_no_proxy(&server.url("")).unwrap();
        let services = FabroRunToolServices {
            backend:        Arc::new(ClientBackend::new(Arc::new(client))),
            current_run_id: Some("01KRBZW4DW0000000000000002".parse().unwrap()),
            stage:          None,
        };
        let output = execute_fabro_run_tool(
            fabro_tool::FABRO_WORK_LIST_TOOL_NAME,
            json!({"project": "fabro", "query": " watchdog ", "limit": 25}),
            &services,
        )
        .await
        .expect("the search-mode dispatch reaches the API");
        searched.assert_calls_async(1).await;
        let (rendered, json) = output.split_once("\n[\n").expect("summary then JSON array");
        assert!(
            rendered.starts_with("2 work-item match(es) for 'watchdog' (open and closed):"),
            "{rendered}"
        );
        assert!(
            rendered.contains("denkhaus/work#7 — Stall watchdog [closed] prio 1"),
            "{rendered}"
        );
        assert!(
            rendered.contains("denkhaus/work#9 — Watchdog tuning [open] prio 2"),
            "{rendered}"
        );
        let body: serde_json::Value = serde_json::from_str(&format!("[\n{json}"))
            .expect("the trailing payload is the item array");
        assert_eq!(body.as_array().expect("the payload is an array").len(), 2);
    }

    /// `fabro_work_update` (ADR-0032 phase 3): the spec-correction edit
    /// reaches the project API with exactly the fields the prompt passed.
    #[tokio::test]
    async fn work_update_edits_the_item_over_the_project_api() {
        let server = httpmock::MockServer::start_async().await;
        let updated = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::POST)
                    .path("/api/v1/projects/fabro/work-items/update")
                    .json_body(json!({
                        "itemKey": "denkhaus/work#1",
                        "title": "Item 1 (corrected)",
                        "body": "the corrected spec"
                    }));
                then.status(200).json_body(json!({
                    "itemKey": "denkhaus/work#1",
                    "title": "Item 1 (corrected)",
                    "body": "the corrected spec",
                    "state": "open",
                    "labels": ["project:fabro"],
                    "priority": 1,
                    "url": "https://github.com/denkhaus/work/issues/1"
                }));
            })
            .await;
        let client = fabro_client::Client::new_no_proxy(&server.url("")).unwrap();
        let services = FabroRunToolServices {
            backend:        Arc::new(ClientBackend::new(Arc::new(client))),
            current_run_id: Some("01KRBZW4DW0000000000000002".parse().unwrap()),
            stage:          None,
        };
        let output = execute_fabro_run_tool(
            fabro_tool::FABRO_WORK_UPDATE_TOOL_NAME,
            json!({
                "project": "fabro",
                "itemKey": "denkhaus/work#1",
                "title": "Item 1 (corrected)",
                "body": "the corrected spec"
            }),
            &services,
        )
        .await
        .expect("the update dispatches over the real backend");
        updated.assert_calls_async(1).await;
        assert!(
            output.contains("denkhaus/work#1") && output.contains("Item 1 (corrected)"),
            "the result names the edited item: {output}"
        );
    }

    /// The goal-named fast path of `fabro_work_next`: an `itemKey` routes
    /// through the grant endpoint (exactly that item), and this run is
    /// injected when the call carries no run argument.
    #[tokio::test]
    async fn work_next_claims_a_named_item_through_the_grant_endpoint() {
        let server = httpmock::MockServer::start_async().await;
        let current: RunId = "01KRBZW4DW0000000000000002".parse().unwrap();
        let granted = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::POST)
                    .path("/api/v1/projects/fabro/claims")
                    .json_body(json!({
                        "itemKey": "denkhaus/work#2",
                        "runId": current.to_string(),
                        "lane": "loop"
                    }));
                then.status(200).json_body(json!({
                    "outcome": "granted",
                    "claim": {
                        "claimId": "0197a1b2-c1ab-7c3d-9e4f-0123456789ab",
                        "projectId": "fabro",
                        "itemKey": "denkhaus/work#2",
                        "runId": current.to_string(),
                        "lane": "loop",
                        "state": "granted",
                        "grantedAt": "2026-10-21T09:00:00Z",
                        "updatedAt": "2026-10-21T09:00:00Z"
                    },
                    "item": {
                        "itemKey": "denkhaus/work#2",
                        "title": "Item 2",
                        "body": "the spec",
                        "state": "open",
                        "labels": ["lane:loop"],
                        "priority": 2,
                        "url": "https://github.com/denkhaus/work/issues/2"
                    }
                }));
            })
            .await;
        let client = fabro_client::Client::new_no_proxy(&server.url("")).unwrap();
        let services = FabroRunToolServices {
            backend:        Arc::new(ClientBackend::new(Arc::new(client))),
            current_run_id: Some(current),
            stage:          None,
        };
        // The injected run selector resolves through the API before the
        // grant fires (the resolve_run seam, same as fabro_run_set_title).
        let mut resolved = ask_target_run(current);
        resolved.title = "Claimed run".to_string();
        let resolved = serde_json::to_value(&resolved).expect("the fixture serializes");
        let _resolve = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::GET)
                    .path("/api/v1/runs/resolve")
                    .query_param("selector", current.to_string());
                then.status(200).json_body(resolved);
            })
            .await;
        let output = execute_fabro_run_tool(
            fabro_tool::FABRO_WORK_NEXT_TOOL_NAME,
            json!({"project": "fabro", "lane": "loop", "itemKey": "denkhaus/work#2"}),
            &services,
        )
        .await
        .expect("the named-item fast path dispatches");
        granted.assert_calls_async(1).await;
        assert!(
            output.contains("denkhaus/work#2"),
            "the result names the granted item: {output}"
        );
    }

    #[tokio::test]
    async fn workflow_version_native_dispatch_registers_and_returns_version() {
        let server = httpmock::MockServer::start_async().await;
        let version = WorkflowVersion::new(
            "workflow".parse().unwrap(),
            BTreeMap::from([("workflow".parse().unwrap(), "digraph W {}".into())]),
            BTreeMap::new(),
        )
        .unwrap();
        let id = version.id().unwrap();
        let upload = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::POST)
                    .path("/api/v1/workflow-versions")
                    .json_body_obj(&version);
                then.status(201)
                    .json_body(json!({"workflow_version_id": id}));
            })
            .await;
        let client = fabro_client::Client::new_no_proxy(&server.url("")).unwrap();
        let services = FabroRunToolServices {
            backend:        Arc::new(
                ClientBackend::new(Arc::new(client))
                    .with_workflow_version_packager(Arc::new(SingleGraphPackager)),
            ),
            current_run_id: Some("01KRBZW4DW0000000000000002".parse().unwrap()),
            stage:          None,
        };
        let name = fabro_tool::FABRO_WORKFLOW_VERSION_CREATE_TOOL_NAME;
        assert_eq!(register_named_fabro_run_tools(&services, &[name]).len(), 1);
        let output = execute_fabro_run_tool(
            name,
            json!({"entrypoint":"workflow", "files":{"workflow":"digraph W {}"}}),
            &services,
        )
        .await
        .unwrap();
        let (summary, body) = output.split_once('\n').unwrap();
        assert_eq!(summary, format!("Registered workflow version {id}"));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(body).unwrap(),
            json!({"workflow_version_id": id})
        );
        let error = execute_fabro_run_tool(
            name,
            json!({"entrypoint":"missing", "files":{"workflow":"digraph W {}"}}),
            &services,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("not present"));
        upload.assert_calls_async(1).await;
    }

    /// The `files_from` half of registration (fabro-4b29): the dispatch
    /// collects the directory from the run's sandbox through the backend
    /// and the map flows through the same packaging + upload as inline
    /// files — the presence pin is that the SAME closure, inline and
    /// collected, registers the SAME content-addressed version id.
    #[tokio::test]
    async fn workflow_version_files_from_collects_and_registers_the_same_version() {
        let server = httpmock::MockServer::start_async().await;
        let run_id: RunId = "01KRBZW4DW0000000000000002".parse().unwrap();
        // The closure as the run's sandbox holds it: keys relative to the
        // directory's parent.
        let closure = json!({
            "directory": ".fabro/workflows/develop",
            "files": {
                "develop/workflow": "digraph W {}",
                "develop/prompts/planner.md": "plan"
            }
        });
        let collected = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::GET)
                    .path(format!("/api/v1/runs/{run_id}/sandbox-files"))
                    .query_param("directory", ".fabro/workflows/develop");
                then.status(200).json_body_obj(&closure);
            })
            .await;
        // The version the SingleGraphPackager derives from that exact map:
        // identical content, so an inline call with the same files must
        // produce the same id.
        let version = WorkflowVersion::new(
            "develop/workflow".parse().unwrap(),
            BTreeMap::from([
                (
                    "develop/workflow".parse().unwrap(),
                    "digraph W {}".to_string(),
                ),
                (
                    "develop/prompts/planner.md".parse().unwrap(),
                    "plan".to_string(),
                ),
            ]),
            BTreeMap::new(),
        )
        .unwrap();
        let id = version.id().unwrap();
        let upload = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::POST)
                    .path("/api/v1/workflow-versions")
                    .json_body_obj(&version);
                then.status(201)
                    .json_body(json!({"workflow_version_id": id}));
            })
            .await;
        let client = fabro_client::Client::new_no_proxy(&server.url("")).unwrap();
        let services = FabroRunToolServices {
            backend:        Arc::new(
                ClientBackend::new(Arc::new(client))
                    .with_workflow_version_packager(Arc::new(SingleGraphPackager)),
            ),
            current_run_id: Some(run_id),
            stage:          None,
        };
        let name = fabro_tool::FABRO_WORKFLOW_VERSION_CREATE_TOOL_NAME;
        let output = execute_fabro_run_tool(
            name,
            json!({
                "entrypoint": "develop/workflow",
                "files_from": ".fabro/workflows/develop"
            }),
            &services,
        )
        .await
        .unwrap();
        let (summary, _) = output.split_once('\n').unwrap();
        assert_eq!(summary, format!("Registered workflow version {id}"));
        collected.assert_calls_async(1).await;
        upload.assert_calls_async(1).await;
    }

    /// One fixture work item: every field the `WorkItem` schema
    /// requires, so a read response parses exactly like the wire's.
    fn work_item(item_key: &str, title: &str) -> serde_json::Value {
        json!({
            "itemKey": item_key,
            "title": title,
            "body": "the item body",
            "state": "open",
            "labels": ["project:fabro"],
            "priority": 2,
            "url": format!("https://github.com/denkhaus/work/issues/{item_key}"),
        })
    }

    /// `fabro_run_queue` (ADR-0039 stage D part 2, door symmetry): the
    /// tool twin reaches the SAME queue endpoint the CLI facade uses,
    /// carrying the field and the workflow filter, and renders the
    /// decorated entries — run, verdict, claim's work item.
    #[tokio::test]
    async fn run_queue_dispatch_reads_the_adjudication_queue() {
        let server = httpmock::MockServer::start_async().await;
        let target: RunId = "01KRBZW4DW0000000000000003".parse().unwrap();
        let mut pending = ask_target_run(target);
        pending.title = "queued run".to_string();
        let pending = serde_json::to_value(pending).expect("the fixture run serializes");
        let listed = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::GET)
                    .path("/api/v1/runs/queue")
                    .query_param("field", "merge")
                    .query_param("workflow", "develop");
                then.status(200).json_body(json!({
                    "data": [{
                        "run": pending,
                        "verdict": "pending",
                        "merge_verdict": "pending",
                        "closable_verdict": "pending",
                        "work_item": "denkhaus/work#7"
                    }],
                    "meta": {"has_more": false}
                }));
            })
            .await;
        let client = fabro_client::Client::new_no_proxy(&server.url("")).unwrap();
        let services = FabroRunToolServices {
            backend:        Arc::new(ClientBackend::new(Arc::new(client))),
            current_run_id: Some(RunId::new()),
            stage:          None,
        };
        let output = execute_fabro_run_tool(
            "fabro_run_queue",
            json!({"field": "merge", "workflow": "develop"}),
            &services,
        )
        .await
        .expect("the queue read dispatches");
        listed.assert_calls_async(1).await;
        let (head, body) = output.split_once('\n').expect("summary then JSON body");
        assert!(
            head.starts_with("1 run(s) queued on merge:"),
            "the summary names the field and the count: {head}"
        );
        assert!(body.contains(target.to_string().as_str()), "{body}");
        assert!(body.contains("denkhaus/work#7"), "{body}");
        assert!(body.contains("verdict=pending"), "{body}");
        assert!(
            body.contains("merge_verdict=pending closable_verdict=pending"),
            "the line carries both field-named verdicts (work#1616): {body}"
        );
    }

    /// `fabro_observation_list` (ADR-0039 stage D part 2): a run's
    /// facts, read from the same endpoint the CLI facade uses — the
    /// packet's summary verifiable against the records themselves.
    #[tokio::test]
    async fn observation_list_dispatch_reads_a_runs_facts() {
        let server = httpmock::MockServer::start_async().await;
        let run_id: RunId = "01KRBZW4DW0000000000000004".parse().unwrap();
        let listed = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::GET)
                    .path(format!("/api/v1/runs/{run_id}/observations"));
                then.status(200).json_body(json!({
                    "observations": [{
                        "seq": 1,
                        "category": "painpoint",
                        "text": "gate.refused_push\nevery push failed while a run PR stayed open",
                        // Adjacent repair (pre-existing drift, verified on
                        // the untouched tree): the spec requires the
                        // stage/linked_work_items fields
                        // (denkhaus/work#1098) and, since work#2000/work#2031,
                        // the triage read surface's state/triage required-key
                        // family the generated type carries (a painpoint with
                        // no link and no decision derives untriaged; the
                        // triage row is the all-null birth shape).
                        "stage": null,
                        "linked_work_items": [],
                        "state": "untriaged",
                        "triage": {
                            "decision": null,
                            "reason": null,
                            "decided_at": null,
                            "by_run": null
                        }
                    }]
                }));
            })
            .await;
        let client = fabro_client::Client::new_no_proxy(&server.url("")).unwrap();
        let services = FabroRunToolServices {
            backend:        Arc::new(ClientBackend::new(Arc::new(client))),
            current_run_id: Some(RunId::new()),
            stage:          None,
        };
        let output = execute_fabro_run_tool(
            "fabro_observation_list",
            json!({"run": run_id.to_string()}),
            &services,
        )
        .await
        .expect("the observation read dispatches");
        listed.assert_calls_async(1).await;
        let (head, body) = output.split_once('\n').expect("summary then JSON body");
        assert!(
            head.starts_with("1 observation record(s) on "),
            "the summary names the count and the run: {head}"
        );
        assert!(head.contains(run_id.to_string().as_str()), "{head}");
        assert!(body.contains("painpoint"), "{body}");
        assert!(body.contains("gate.refused_push"), "{body}");
    }

    /// `fabro_work_radius` (ADR-0038 read door, ADR-0039 stage D): the
    /// closure radius a verdict hinges on, read from the same endpoint
    /// the CLI facade uses.
    #[tokio::test]
    async fn work_radius_dispatch_reads_the_closure_radius() {
        let server = httpmock::MockServer::start_async().await;
        let listed = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::GET)
                    .path("/api/v1/projects/fabro/work-items/denkhaus%2Fwork%237/radius");
                then.status(200).json_body(json!({
                    "item": work_item("denkhaus/work#7", "Adjudicate the develop line"),
                    "radius": [work_item("denkhaus/work#9", "Watchdog tuning")],
                    "residualRadius": []
                }));
            })
            .await;
        let client = fabro_client::Client::new_no_proxy(&server.url("")).unwrap();
        let services = FabroRunToolServices {
            backend:        Arc::new(ClientBackend::new(Arc::new(client))),
            current_run_id: Some(RunId::new()),
            stage:          None,
        };
        let output = execute_fabro_run_tool(
            "fabro_work_radius",
            json!({"project": "fabro", "itemKey": "denkhaus/work#7"}),
            &services,
        )
        .await
        .expect("the radius read dispatches");
        listed.assert_calls_async(1).await;
        let (head, body) = output.split_once('\n').expect("summary then JSON body");
        assert!(
            head.starts_with("denkhaus/work#7 radius: 1 open work item(s)"),
            "the summary names the work item and the radius size: {head}"
        );
        assert!(body.contains("denkhaus/work#9"), "{body}");
    }

    /// `fabro_work_comments` (ADR-0039 stage D part 2): the answer
    /// channel a parked run's fork travels back on, read from the same
    /// endpoint the CLI facade uses, in the forge's chronological order.
    #[tokio::test]
    async fn work_comments_dispatch_reads_the_answer_channel() {
        let server = httpmock::MockServer::start_async().await;
        let listed = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::GET)
                    .path("/api/v1/projects/fabro/work-items/denkhaus%2Fwork%237/comments");
                then.status(200).json_body(json!({
                    "comments": [{
                        "author": "denkhaus",
                        "body": "exempt — the residual ships as-is"
                    }]
                }));
            })
            .await;
        let client = fabro_client::Client::new_no_proxy(&server.url("")).unwrap();
        let services = FabroRunToolServices {
            backend:        Arc::new(ClientBackend::new(Arc::new(client))),
            current_run_id: Some(RunId::new()),
            stage:          None,
        };
        let output = execute_fabro_run_tool(
            "fabro_work_comments",
            json!({"project": "fabro", "itemKey": "denkhaus/work#7"}),
            &services,
        )
        .await
        .expect("the comment read dispatches");
        listed.assert_calls_async(1).await;
        let (head, body) = output.split_once('\n').expect("summary then JSON body");
        assert!(
            head.starts_with("1 comment(s) on denkhaus/work#7, oldest first:"),
            "the summary names the work item and the count: {head}"
        );
        assert!(body.contains("denkhaus"), "{body}");
        assert!(body.contains("exempt"), "{body}");
    }

    /// `fabro_work_comment_create` (denkhaus/work#1753): the answer
    /// channel's supervisor voice — the dispatch reaches the SAME
    /// comment-write endpoint the door serves, and the summary names
    /// the provenance contract (the marking is the door's, so a text
    /// reader never mistakes the landed comment for unmarked prose).
    #[tokio::test]
    async fn work_comment_create_dispatch_writes_the_answer_channel() {
        let server = httpmock::MockServer::start_async().await;
        let written = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::POST)
                    .path("/api/v1/projects/fabro/work-items/denkhaus%2Fwork%237/comments")
                    .json_body(json!({"body": "exempt — the residual ships as-is"}));
                then.status(204);
            })
            .await;
        let client = fabro_client::Client::new_no_proxy(&server.url("")).unwrap();
        let services = FabroRunToolServices {
            backend:        Arc::new(ClientBackend::new(Arc::new(client))),
            current_run_id: Some(RunId::new()),
            stage:          None,
        };
        let output = execute_fabro_run_tool(
            "fabro_work_comment_create",
            json!({"project": "fabro", "itemKey": "denkhaus/work#7", "body": "exempt — \
                   the residual ships as-is"}),
            &services,
        )
        .await
        .expect("the comment write dispatches");
        written.assert_calls_async(1).await;
        let (head, body) = output.split_once('\n').expect("summary then JSON body");
        assert!(
            head.starts_with("commented on denkhaus/work#7 (provenance-marked by the door):"),
            "the summary names the item and the provenance contract: {head}"
        );
        assert!(body.contains("denkhaus/work#7"), "{body}");
        assert!(body.contains("exempt"), "{body}");
    }

    /// `fabro_run_pull_request_create` (denkhaus/work#1753): the tool
    /// twin of `fabro pr create` — the dispatch fires the SAME async
    /// door (202 + the pending creation), polls the creation record the
    /// Location header names, and answers with the created pull
    /// request's URL.
    #[tokio::test]
    async fn run_pull_request_create_dispatch_fires_and_polls_to_success() {
        let server = httpmock::MockServer::start_async().await;
        let run_id: RunId = "01KRBZW4DW0000000000000010".parse().unwrap();
        let link = json!({
            "owner": "denkhaus",
            "repo": "fabro",
            "number": 501
        });
        let pending = json!({
            "id": "01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "status": "pending",
            "model": "anthropic/claude",
            "force": false,
            "requested_at": "2026-12-07T12:00:00Z",
            "updated_at": "2026-12-07T12:00:00Z"
        });
        let fired = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::POST)
                    .path(format!("/api/v1/runs/{run_id}/pull_request"))
                    .json_body(json!({"force": false}));
                then.status(202).json_body(pending);
            })
            .await;
        let settled = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::GET)
                    .path(format!("/api/v1/runs/{run_id}/pull_request/creation"));
                then.status(200).json_body(json!({
                    "id": "01ARZ3NDEKTSV4RRFFQ69G5FAV",
                    "status": "succeeded",
                    "model": "anthropic/claude",
                    "force": false,
                    "requested_at": "2026-12-07T12:00:00Z",
                    "updated_at": "2026-12-07T12:00:05Z",
                    "pull_request": link
                }));
            })
            .await;
        let client = fabro_client::Client::new_no_proxy(&server.url("")).unwrap();
        let services = FabroRunToolServices {
            backend:        Arc::new(ClientBackend::new(Arc::new(client))),
            current_run_id: Some(RunId::new()),
            stage:          None,
        };
        let output = execute_fabro_run_tool(
            "fabro_run_pull_request_create",
            json!({"run": run_id.to_string(), "timeoutMs": 10_000}),
            &services,
        )
        .await
        .expect("the PR create dispatches");
        fired.assert_calls_async(1).await;
        settled.assert_calls_async(1).await;
        let (head, body) = output.split_once('\n').expect("summary then JSON body");
        assert!(
            head.starts_with(&format!("pull request for run {run_id}: ")),
            "the summary names the run and the pull request: {head}"
        );
        assert!(
            head.contains("https://github.com/denkhaus/fabro/pull/501"),
            "the summary carries the pull request URL: {head}"
        );
        assert!(body.contains("created"), "{body}");
    }

    struct MockAskBackend {
        run_id: RunId,
    }

    fn ask_target_run(run_id: RunId) -> fabro_types::Run {
        use chrono::TimeZone;
        fabro_types::Run {
            id: run_id,
            parent_id: None,
            children_count: 0,
            claimed_seed_id: None,
            current_work_item: None,
            current_work_item_state: None,
            observation_counts: None,
            deletable: None,
            deletion_blockers: None,
            deletion_state_stale: None,
            pull_request_creation_failed: false,
            title: "Reviewed run".to_string(),
            goal: "Reviewed run".to_string(),
            workflow: fabro_types::WorkflowRef {
                slug:       Some("develop".to_string()),
                name:       Some("Develop".to_string()),
                graph_name: None,
                node_count: 0,
                edge_count: 0,
            },
            automation: None,
            repository: None,
            created_by: fabro_types::test_support::test_principal(),
            origin: fabro_types::RunOrigin::default(),
            labels: std::collections::HashMap::new(),
            lifecycle: fabro_types::RunLifecycle::new(fabro_types::RunStatus::Pending {
                reason: fabro_types::PendingReason::ApprovalRequired,
            }),
            sandbox: None,
            workflow_version_id: None,
            models: Vec::new(),
            source_directory: None,
            timestamps: fabro_types::RunTimestamps {
                created_at:    chrono::Utc.with_ymd_and_hms(2026, 9, 22, 8, 0, 0).unwrap(),
                started_at:    None,
                last_event_at: None,
                completed_at:  None,
            },
            timing: None,
            usage: fabro_api::types::Usage::default(),
            size: fabro_types::RunSize::default(),
            ask_fabro: fabro_types::AskFabro::default(),
            diff: None,
            pull_request: None,
            current_question: None,
            superseded_by: None,
            retried_from: None,
            links: fabro_types::RunLinks { web: None },
        }
    }

    #[async_trait::async_trait]
    impl fabro_tool::FabroToolBackend for MockAskBackend {
        async fn create_run_from_intent(
            &self,
            _intent: fabro_types::RunIntent,
        ) -> anyhow::Result<RunId> {
            unreachable!("the ask test never creates runs")
        }
        async fn resolve_run(&self, selector: &str) -> anyhow::Result<fabro_types::Run> {
            assert_eq!(selector, self.run_id.to_string());
            Ok(ask_target_run(self.run_id))
        }
        async fn retrieve_run(&self, _run_id: &RunId) -> anyhow::Result<fabro_types::Run> {
            unreachable!("the ask test never retrieves runs directly")
        }
        async fn start_run(
            &self,
            _run_id: &RunId,
            _resume: bool,
        ) -> anyhow::Result<fabro_types::Run> {
            unreachable!("the ask test never starts runs")
        }
        async fn approve_run(&self, _run_id: &RunId) -> anyhow::Result<fabro_types::Run> {
            unreachable!("the ask test never approves runs")
        }
        async fn deny_run(
            &self,
            _run_id: &RunId,
            _reason: Option<String>,
        ) -> anyhow::Result<fabro_types::Run> {
            unreachable!("the ask test never denies runs")
        }
        async fn cancel_run(&self, _run_id: &RunId) -> anyhow::Result<fabro_types::Run> {
            unreachable!("the ask test never cancels runs")
        }
        async fn interrupt_run(&self, _run_id: &RunId) -> anyhow::Result<()> {
            unreachable!("the ask test never interrupts runs")
        }
        async fn steer_run(
            &self,
            _run_id: &RunId,
            _text: String,
            _interrupt: bool,
        ) -> anyhow::Result<()> {
            unreachable!("the ask test never steers runs")
        }
        async fn archive_run(&self, _run_id: &RunId) -> anyhow::Result<fabro_types::Run> {
            unreachable!("the ask test never archives runs")
        }
        async fn unarchive_run(&self, _run_id: &RunId) -> anyhow::Result<fabro_types::Run> {
            unreachable!("the ask test never unarchives runs")
        }
        async fn list_store_runs(
            &self,
            _filter: fabro_client::StoreRunFilter,
        ) -> anyhow::Result<Vec<fabro_types::Run>> {
            unreachable!("the ask test never lists runs")
        }
        async fn link_run_parent(
            &self,
            _child_id: &RunId,
            _parent_id: &RunId,
        ) -> anyhow::Result<fabro_types::Run> {
            unreachable!("the ask test never links runs")
        }
        async fn unlink_run_parent(&self, _child_id: &RunId) -> anyhow::Result<fabro_types::Run> {
            unreachable!("the ask test never unlinks runs")
        }
        async fn get_run_state(
            &self,
            _run_id: &RunId,
        ) -> anyhow::Result<fabro_types::RunProjection> {
            unreachable!("the ask test never reads run state")
        }
        async fn list_run_stream(
            &self,
            _run_id: &RunId,
            _after: u64,
            _limit: Option<usize>,
        ) -> anyhow::Result<Vec<fabro_types::RunStreamItem>> {
            unreachable!("the ask test never reads the run stream")
        }
        async fn list_run_questions(
            &self,
            _run_id: &RunId,
        ) -> anyhow::Result<Vec<fabro_api::types::ApiQuestion>> {
            unreachable!("the ask test never reads questions")
        }
        async fn submit_run_answer(
            &self,
            _run_id: &RunId,
            _question_id: &str,
            _body: fabro_api::types::SubmitAnswerRequest,
        ) -> anyhow::Result<()> {
            unreachable!("the ask test never answers questions")
        }

        async fn create_ask_session(&self, run_id: &RunId, title: &str) -> anyhow::Result<String> {
            assert_eq!(*run_id, self.run_id);
            assert_eq!(title, "why did the reviewer fail?");
            Ok("01ARZ3NDEKTSV4RRFFQ69G5FAV".to_string())
        }

        async fn submit_ask_turn(
            &self,
            run_id: &RunId,
            session_id: &str,
            question: &str,
        ) -> anyhow::Result<fabro_tool::AskTurnOutcome> {
            assert_eq!(*run_id, self.run_id);
            assert_eq!(session_id, "01ARZ3NDEKTSV4RRFFQ69G5FAV");
            assert_eq!(question, "why did the reviewer fail?");
            Ok(fabro_tool::AskTurnOutcome {
                status: fabro_tool::AskTurnStatus::Succeeded,
                answer: "the gate timed out".to_string(),
                error:  None,
            })
        }
    }

    #[tokio::test]
    async fn ask_tool_resolves_the_target_and_returns_the_analyst_answer() {
        let run_id: RunId = "01KRBZW4DW0000000000000003".parse().unwrap();
        let services = FabroRunToolServices {
            backend:        Arc::new(MockAskBackend { run_id }),
            current_run_id: Some(RunId::new()),
            stage:          None,
        };
        let output = execute_fabro_run_tool(
            fabro_tool::FABRO_ASK_TOOL_NAME,
            json!({
                "run_id": run_id.to_string(),
                "question": "  why did the reviewer fail?  "
            }),
            &services,
        )
        .await
        .unwrap();
        let (summary, body) = output.split_once('\n').unwrap();
        assert_eq!(summary, format!("asked Fabro run {run_id}"));
        let result: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(result["status"], json!("succeeded"));
        assert_eq!(result["answer"], json!("the gate timed out"));
        assert_eq!(result["session_id"], json!("01ARZ3NDEKTSV4RRFFQ69G5FAV"));
    }

    #[tokio::test]
    async fn ask_tool_reports_a_failed_analyst_turn_as_an_error() {
        struct MockFailingAskBackend {
            run_id: RunId,
        }

        #[async_trait::async_trait]
        impl fabro_tool::FabroToolBackend for MockFailingAskBackend {
            async fn create_run_from_intent(
                &self,
                _intent: fabro_types::RunIntent,
            ) -> anyhow::Result<RunId> {
                unreachable!()
            }
            async fn resolve_run(&self, _selector: &str) -> anyhow::Result<fabro_types::Run> {
                Ok(ask_target_run(self.run_id))
            }
            async fn retrieve_run(&self, _run_id: &RunId) -> anyhow::Result<fabro_types::Run> {
                unreachable!()
            }
            async fn start_run(
                &self,
                _run_id: &RunId,
                _resume: bool,
            ) -> anyhow::Result<fabro_types::Run> {
                unreachable!()
            }
            async fn approve_run(&self, _run_id: &RunId) -> anyhow::Result<fabro_types::Run> {
                unreachable!()
            }
            async fn deny_run(
                &self,
                _run_id: &RunId,
                _reason: Option<String>,
            ) -> anyhow::Result<fabro_types::Run> {
                unreachable!()
            }
            async fn cancel_run(&self, _run_id: &RunId) -> anyhow::Result<fabro_types::Run> {
                unreachable!()
            }
            async fn interrupt_run(&self, _run_id: &RunId) -> anyhow::Result<()> {
                unreachable!()
            }
            async fn steer_run(
                &self,
                _run_id: &RunId,
                _text: String,
                _interrupt: bool,
            ) -> anyhow::Result<()> {
                unreachable!()
            }
            async fn archive_run(&self, _run_id: &RunId) -> anyhow::Result<fabro_types::Run> {
                unreachable!()
            }
            async fn unarchive_run(&self, _run_id: &RunId) -> anyhow::Result<fabro_types::Run> {
                unreachable!()
            }
            async fn list_store_runs(
                &self,
                _filter: fabro_client::StoreRunFilter,
            ) -> anyhow::Result<Vec<fabro_types::Run>> {
                unreachable!()
            }
            async fn link_run_parent(
                &self,
                _child_id: &RunId,
                _parent_id: &RunId,
            ) -> anyhow::Result<fabro_types::Run> {
                unreachable!()
            }
            async fn unlink_run_parent(
                &self,
                _child_id: &RunId,
            ) -> anyhow::Result<fabro_types::Run> {
                unreachable!()
            }
            async fn get_run_state(
                &self,
                _run_id: &RunId,
            ) -> anyhow::Result<fabro_types::RunProjection> {
                unreachable!()
            }
            async fn list_run_stream(
                &self,
                _run_id: &RunId,
                _after: u64,
                _limit: Option<usize>,
            ) -> anyhow::Result<Vec<fabro_types::RunStreamItem>> {
                unreachable!()
            }
            async fn list_run_questions(
                &self,
                _run_id: &RunId,
            ) -> anyhow::Result<Vec<fabro_api::types::ApiQuestion>> {
                unreachable!()
            }
            async fn submit_run_answer(
                &self,
                _run_id: &RunId,
                _question_id: &str,
                _body: fabro_api::types::SubmitAnswerRequest,
            ) -> anyhow::Result<()> {
                unreachable!()
            }
            async fn create_ask_session(
                &self,
                _run_id: &RunId,
                _title: &str,
            ) -> anyhow::Result<String> {
                Ok("01ARZ3NDEKTSV4RRFFQ69G5FAV".to_string())
            }
            async fn submit_ask_turn(
                &self,
                _run_id: &RunId,
                _session_id: &str,
                _question: &str,
            ) -> anyhow::Result<fabro_tool::AskTurnOutcome> {
                Ok(fabro_tool::AskTurnOutcome {
                    status: fabro_tool::AskTurnStatus::Failed,
                    answer: String::new(),
                    error:  Some("llm unavailable".to_string()),
                })
            }
        }

        let run_id: RunId = "01KRBZW4DW0000000000000004".parse().unwrap();
        let services = FabroRunToolServices {
            backend:        Arc::new(MockFailingAskBackend { run_id }),
            current_run_id: Some(RunId::new()),
            stage:          None,
        };
        let error = execute_fabro_run_tool(
            fabro_tool::FABRO_ASK_TOOL_NAME,
            json!({"run_id": run_id.to_string(), "question": "why?"}),
            &services,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("llm unavailable"), "{error}");
    }

    /// The gather sweep (ADR-0016) executes through the ask dispatcher:
    /// the runless supervisor (no run anchor, no scope) resolves each
    /// child selector over the backend and fans in to terminal
    /// (work#1688). One call for N children — not N blocking waits.
    #[tokio::test]
    async fn gather_tool_fans_in_child_runs_through_the_dispatcher() {
        struct MockGatherBackend {
            child_id: RunId,
        }

        #[async_trait::async_trait]
        impl fabro_tool::FabroToolBackend for MockGatherBackend {
            async fn create_run_from_intent(
                &self,
                _intent: fabro_types::RunIntent,
            ) -> anyhow::Result<RunId> {
                unreachable!("the gather test never creates runs")
            }
            async fn resolve_run(&self, selector: &str) -> anyhow::Result<fabro_types::Run> {
                assert_eq!(selector, self.child_id.to_string());
                Ok(self.terminal_child())
            }
            async fn retrieve_run(&self, run_id: &RunId) -> anyhow::Result<fabro_types::Run> {
                assert_eq!(*run_id, self.child_id);
                Ok(self.terminal_child())
            }
            async fn start_run(
                &self,
                _run_id: &RunId,
                _resume: bool,
            ) -> anyhow::Result<fabro_types::Run> {
                unreachable!("the gather test never starts runs")
            }
            async fn approve_run(&self, _run_id: &RunId) -> anyhow::Result<fabro_types::Run> {
                unreachable!("the gather test never approves runs")
            }
            async fn deny_run(
                &self,
                _run_id: &RunId,
                _reason: Option<String>,
            ) -> anyhow::Result<fabro_types::Run> {
                unreachable!("the gather test never denies runs")
            }
            async fn cancel_run(&self, _run_id: &RunId) -> anyhow::Result<fabro_types::Run> {
                unreachable!("the gather test never cancels runs")
            }
            async fn interrupt_run(&self, _run_id: &RunId) -> anyhow::Result<()> {
                unreachable!("the gather test never interrupts runs")
            }
            async fn steer_run(
                &self,
                _run_id: &RunId,
                _text: String,
                _interrupt: bool,
            ) -> anyhow::Result<()> {
                unreachable!("the gather test never steers runs")
            }
            async fn archive_run(&self, _run_id: &RunId) -> anyhow::Result<fabro_types::Run> {
                unreachable!("the gather test never archives runs")
            }
            async fn unarchive_run(&self, _run_id: &RunId) -> anyhow::Result<fabro_types::Run> {
                unreachable!("the gather test never unarchives runs")
            }
            async fn list_store_runs(
                &self,
                _filter: fabro_client::StoreRunFilter,
            ) -> anyhow::Result<Vec<fabro_types::Run>> {
                unreachable!("the gather test never lists runs")
            }
            async fn link_run_parent(
                &self,
                _child_id: &RunId,
                _parent_id: &RunId,
            ) -> anyhow::Result<fabro_types::Run> {
                unreachable!("the gather test never links parents")
            }
            async fn unlink_run_parent(
                &self,
                _child_id: &RunId,
            ) -> anyhow::Result<fabro_types::Run> {
                unreachable!("the gather test never unlinks parents")
            }
            async fn get_run_state(
                &self,
                _run_id: &RunId,
            ) -> anyhow::Result<fabro_types::RunProjection> {
                unreachable!("the gather test never reads run state")
            }
            async fn list_run_stream(
                &self,
                _run_id: &RunId,
                _after: u64,
                _limit: Option<usize>,
            ) -> anyhow::Result<Vec<fabro_types::RunStreamItem>> {
                unreachable!("the gather test never reads the run stream")
            }
            async fn list_run_questions(
                &self,
                _run_id: &RunId,
            ) -> anyhow::Result<Vec<fabro_api::types::ApiQuestion>> {
                unreachable!("the gather test never reads questions")
            }
            async fn submit_run_answer(
                &self,
                _run_id: &RunId,
                _question_id: &str,
                _body: fabro_api::types::SubmitAnswerRequest,
            ) -> anyhow::Result<()> {
                unreachable!("the gather test never answers questions")
            }
        }

        impl MockGatherBackend {
            fn terminal_child(&self) -> fabro_types::Run {
                let mut run = ask_target_run(self.child_id);
                run.lifecycle.status = fabro_types::RunStatus::Succeeded {
                    reason: fabro_types::SuccessReason::Completed,
                };
                run
            }
        }

        let child_id: RunId = "01KRBZW4DW0000000000000005".parse().unwrap();
        let services = FabroRunToolServices {
            backend:        Arc::new(MockGatherBackend { child_id }),
            // The runless supervisor shape: no run anchor at all.
            current_run_id: None,
            stage:          None,
        };
        let output = execute_fabro_run_tool(
            fabro_tool::FABRO_RUN_GATHER_TOOL_NAME,
            json!({
                "run_ids": [child_id.to_string()],
                "timeout_seconds": 1,
                "poll_interval_seconds": 5
            }),
            &services,
        )
        .await
        .unwrap();
        let (summary, body) = output.split_once('\n').unwrap();
        assert_eq!(summary, "gathered 1 Fabro run(s), timed_out=false");
        let result: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(result["timed_out"], json!(false));
        assert_eq!(result["runs"][0]["run_id"], json!(child_id.to_string()));
        assert_eq!(result["runs"][0]["status"], json!("succeeded"));
    }

    #[test]
    fn partition_flags_requested_names_missing_from_the_catalog() {
        let definitions = fabro_tool::tool_definitions();
        assert!(
            partition_unknown_tool_names(&[fabro_tool::FABRO_ASK_TOOL_NAME], definitions,)
                .is_empty()
        );

        // `fabro_runs_list` is the pre-rebuild revisor graphs' name; the
        // rebuild catalog renamed it to `fabro_run_search`, so the old
        // declaration is exactly the silent-loss case the warning guards.
        let missing = partition_unknown_tool_names(
            &["fabro_runs_list", fabro_tool::FABRO_ASK_TOOL_NAME],
            definitions,
        );
        assert_eq!(missing, vec!["fabro_runs_list"]);
    }

    /// A backend that refuses everything: the completeness net only
    /// needs the dispatch arms to EXIST, so any refusal they produce
    /// (parse error, validation error, unavailable error) is evidence
    /// the arm ran.
    struct RefusingBackend;

    #[async_trait::async_trait]
    impl fabro_tool::FabroToolBackend for RefusingBackend {
        async fn create_run_from_intent(
            &self,
            _intent: fabro_types::RunIntent,
        ) -> anyhow::Result<RunId> {
            anyhow::bail!("refusing backend")
        }

        async fn resolve_run(&self, _selector: &str) -> anyhow::Result<fabro_types::Run> {
            anyhow::bail!("refusing backend")
        }

        async fn retrieve_run(&self, _run_id: &RunId) -> anyhow::Result<fabro_types::Run> {
            anyhow::bail!("refusing backend")
        }

        async fn start_run(
            &self,
            _run_id: &RunId,
            _start: bool,
        ) -> anyhow::Result<fabro_types::Run> {
            anyhow::bail!("refusing backend")
        }

        async fn approve_run(&self, _run_id: &RunId) -> anyhow::Result<fabro_types::Run> {
            anyhow::bail!("refusing backend")
        }

        async fn deny_run(
            &self,
            _run_id: &RunId,
            _reason: Option<String>,
        ) -> anyhow::Result<fabro_types::Run> {
            anyhow::bail!("refusing backend")
        }

        async fn cancel_run(&self, _run_id: &RunId) -> anyhow::Result<fabro_types::Run> {
            anyhow::bail!("refusing backend")
        }

        async fn interrupt_run(&self, _run_id: &RunId) -> anyhow::Result<()> {
            anyhow::bail!("refusing backend")
        }

        async fn steer_run(
            &self,
            _run_id: &RunId,
            _message: String,
            _interrupt: bool,
        ) -> anyhow::Result<()> {
            anyhow::bail!("refusing backend")
        }

        async fn archive_run(&self, _run_id: &RunId) -> anyhow::Result<fabro_types::Run> {
            anyhow::bail!("refusing backend")
        }

        async fn unarchive_run(&self, _run_id: &RunId) -> anyhow::Result<fabro_types::Run> {
            anyhow::bail!("refusing backend")
        }

        async fn list_store_runs(
            &self,
            _filter: fabro_client::StoreRunFilter,
        ) -> anyhow::Result<Vec<fabro_types::Run>> {
            anyhow::bail!("refusing backend")
        }

        async fn link_run_parent(
            &self,
            _run_id: &RunId,
            _parent: &RunId,
        ) -> anyhow::Result<fabro_types::Run> {
            anyhow::bail!("refusing backend")
        }

        async fn unlink_run_parent(&self, _run_id: &RunId) -> anyhow::Result<fabro_types::Run> {
            anyhow::bail!("refusing backend")
        }

        async fn get_run_state(
            &self,
            _run_id: &RunId,
        ) -> anyhow::Result<fabro_types::RunProjection> {
            anyhow::bail!("refusing backend")
        }

        async fn list_run_stream(
            &self,
            _run_id: &RunId,
            _cursor: u64,
            _limit: Option<usize>,
        ) -> anyhow::Result<Vec<fabro_types::RunStreamItem>> {
            anyhow::bail!("refusing backend")
        }

        async fn list_run_questions(
            &self,
            _run_id: &RunId,
        ) -> anyhow::Result<Vec<fabro_api::types::ApiQuestion>> {
            anyhow::bail!("refusing backend")
        }

        async fn submit_run_answer(
            &self,
            _run_id: &RunId,
            _question_id: &str,
            _answer: fabro_api::types::SubmitAnswerRequest,
        ) -> anyhow::Result<()> {
            anyhow::bail!("refusing backend")
        }
    }

    /// The catalog-to-dispatcher completeness net (work#1695, the
    /// sprint-102 architect's STRONG candidate): registration iterates
    /// the catalog, so a catalog entry WITHOUT a dispatch arm registers
    /// successfully and fails at CALL time with "unknown Fabro run
    /// tool" — the silent agent-capability-loss class the loop side
    /// nets through `lint-tool-grants.nu` and this net now nets on the
    /// engine side. Against a fully-refusing backend, ANY error other
    /// than the unknown-tool refusal proves the arm exists (empty
    /// arguments answer parse/validation refusals on every tool).
    #[tokio::test]
    async fn every_catalog_tool_resolves_a_dispatch_arm() {
        let services = FabroRunToolServices {
            backend:        Arc::new(RefusingBackend),
            current_run_id: None,
            stage:          None,
        };
        let mut unnetted = Vec::new();
        for definition in fabro_tool::tool_definitions() {
            match execute_fabro_run_tool(definition.name, json!({}), &services).await {
                Ok(_) => {}
                Err(error) => {
                    if error.to_string().contains("unknown Fabro run tool") {
                        unnetted.push(definition.name);
                    }
                }
            }
        }
        assert!(
            unnetted.is_empty(),
            "catalog entries without a dispatch arm (they would fail at call time, \
             not registration time): {unnetted:?}"
        );
    }
}
