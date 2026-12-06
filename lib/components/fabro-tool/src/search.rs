use std::collections::HashMap;
use std::sync::Arc;

use fabro_client::StoreRunFilter;
use fabro_types::{PullRequestState, Run, RunId, RunStatusKind};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::common;
use super::common::{FabroToolBackend, RunSummaryResult, ToolError, ToolResult};

const SEARCH_GOAL_PREVIEW_CHARS: usize = 240;
/// The page ceiling and the most selectors one call may name.
pub(crate) const MAX_SEARCH_FIRST: usize = 100;
pub(crate) const MAX_SEARCH_RUN_IDS: usize = 100;

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct FabroRunSearchParams {
    pub run_ids:            Option<Vec<String>>,
    pub workflow:           Option<String>,
    pub labels:             Option<HashMap<String, String>>,
    pub status:             Option<Vec<String>>,
    pub archived:           Option<bool>,
    pub created_after:      Option<String>,
    pub created_before:     Option<String>,
    pub first:              Option<usize>,
    pub after:              Option<String>,
    pub parent_id:          Option<String>,
    /// denkhaus/work#227: `true` answers only with runs still in flight —
    /// the non-terminal statuses (submitted, pending, runnable, starting,
    /// running, blocked, paused), `removing` never among them. The filter
    /// applies server-side, before pagination.
    pub in_flight:          Option<bool>,
    /// denkhaus/work#227: exact `owner/repository` match on the run's
    /// durable repository ref, so another repository's runs never come
    /// back. The filter applies server-side, before pagination.
    pub repository:         Option<String>,
    /// denkhaus/work#227: match the run's recorded pull request outcome —
    /// `open`, `merged`, or `closed`. A run with no pull request, or whose
    /// link carries no recorded outcome, matches none. The filter applies
    /// server-side, before pagination.
    pub pull_request_state: Option<String>,
}

#[derive(Debug)]
pub struct ValidatedSearchRuns {
    pub raw:                FabroRunSearchParams,
    pub status:             Option<Vec<RunStatusKind>>,
    pub pull_request_state: Option<PullRequestState>,
}

impl TryFrom<FabroRunSearchParams> for ValidatedSearchRuns {
    type Error = ToolError;

    fn try_from(mut params: FabroRunSearchParams) -> Result<Self, Self::Error> {
        if params.first.is_some_and(|first| first > MAX_SEARCH_FIRST) {
            return Err(ToolError::message("first must be <= {MAX_SEARCH_FIRST}"));
        }
        if let Some(run_ids) = params.run_ids.as_ref() {
            common::validate_len("run_ids", run_ids.len(), 1, MAX_SEARCH_RUN_IDS)?;
        }
        let status = params
            .status
            .as_ref()
            .map(|statuses| {
                statuses
                    .iter()
                    .map(|status| {
                        status.parse::<RunStatusKind>().map_err(|_| {
                            ToolError::message(format!("unknown run status `{status}`"))
                        })
                    })
                    .collect::<ToolResult<Vec<_>>>()
            })
            .transpose()?;
        if let Some(created_after) = params.created_after.as_deref() {
            common::parse_datetime_filter("created_after", created_after)?;
        }
        if let Some(created_before) = params.created_before.as_deref() {
            common::parse_datetime_filter("created_before", created_before)?;
        }
        if let Some(parent_id) = params.parent_id.take() {
            let parent_id = parent_id.trim().to_string();
            if parent_id.is_empty() {
                return Err(ToolError::message("parent_id must not be blank"));
            }
            params.parent_id = Some(parent_id);
        }
        if let Some(repository) = params.repository.take() {
            let repository = repository.trim().to_string();
            if repository.is_empty() {
                return Err(ToolError::message("repository must not be blank"));
            }
            params.repository = Some(repository);
        }
        let pull_request_state = params
            .pull_request_state
            .as_deref()
            .map(|state| {
                state.trim().parse::<PullRequestState>().map_err(|_| {
                    ToolError::message(format!(
                        "unknown pull request state `{state}`: use open, merged, or closed"
                    ))
                })
            })
            .transpose()?;
        Ok(Self {
            raw: params,
            status,
            pull_request_state,
        })
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct SearchRunsResult {
    pub runs:            Vec<SearchRunSummaryResult>,
    pub next_cursor:     Option<String>,
    /// Requested selectors the server answered with 404 (purged or never
    /// existing; the stores cannot tell through any read door). Absent
    /// when every requested run was found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing_run_ids: Option<Vec<String>>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct SearchRunSummaryResult {
    pub run_id:              String,
    pub parent_id:           Option<String>,
    pub children_count:      u64,
    pub workflow_name:       Option<String>,
    pub workflow_graph_name: Option<String>,
    pub workflow_slug:       Option<String>,
    pub status:              String,
    pub archived:            bool,
    pub created_at:          String,
    pub started_at:          Option<String>,
    pub completed_at:        Option<String>,
    pub labels:              HashMap<String, String>,
    pub source_directory:    Option<String>,
    pub repo_origin_url:     Option<String>,
    pub workflow_version_id: Option<String>,
    pub sandbox_available:   Option<bool>,
    pub goal_preview:        String,
    pub goal_truncated:      bool,
}

pub async fn search_runs(
    backend: Arc<dyn FabroToolBackend>,
    params: ValidatedSearchRuns,
) -> ToolResult<SearchRunsResult> {
    let ValidatedSearchRuns {
        raw,
        status,
        pull_request_state,
    } = params;
    let parent_id = if let Some(parent_selector) = raw.parent_id.as_deref() {
        Some(
            backend
                .resolve_run(parent_selector)
                .await
                .map_err(|err| ToolError::from_anyhow(&err))?
                .id,
        )
    } else {
        None
    };
    let mut missing_run_ids = None;
    // The filters ride the request server-side (denkhaus/work#227): the
    // server answers with the caller's slice, the retain below is the
    // defense net, not the mechanism.
    let filter = StoreRunFilter {
        parent_id,
        in_flight: raw.in_flight.unwrap_or(false),
        repository: raw.repository.clone(),
        pull_request_state,
    };
    let runs = if let Some(run_ids) = raw.run_ids.as_ref() {
        let (runs, missing) = common::resolve_runs_partially(&backend, run_ids).await?;
        missing_run_ids = (!missing.is_empty()).then_some(missing);
        runs
    } else {
        backend
            .list_store_runs(filter)
            .await
            .map_err(|err| ToolError::from_anyhow(&err))?
    };
    let page =
        filter_sort_and_page_runs(runs, &raw, status.as_deref(), pull_request_state, parent_id)?;

    Ok(SearchRunsResult {
        runs: page.runs.iter().map(search_run_summary_result).collect(),
        next_cursor: page.next_cursor,
        missing_run_ids,
    })
}

fn search_run_summary_result(run: &Run) -> SearchRunSummaryResult {
    let RunSummaryResult {
        run_id,
        parent_id,
        children_count,
        workflow_name,
        workflow_graph_name,
        workflow_slug,
        status,
        archived,
        created_at,
        started_at,
        completed_at,
        labels,
        source_directory,
        repo_origin_url,
        workflow_version_id,
        sandbox_available,
        goal,
    } = common::run_summary_result(run);
    let (goal_preview, goal_truncated) = goal_preview(&goal);

    SearchRunSummaryResult {
        run_id,
        parent_id,
        children_count,
        workflow_name,
        workflow_graph_name,
        workflow_slug,
        status,
        archived,
        created_at,
        started_at,
        completed_at,
        labels,
        source_directory,
        repo_origin_url,
        workflow_version_id,
        sandbox_available,
        goal_preview,
        goal_truncated,
    }
}

fn goal_preview(goal: &str) -> (String, bool) {
    let mut chars = goal.chars();
    let mut preview = chars
        .by_ref()
        .take(SEARCH_GOAL_PREVIEW_CHARS)
        .collect::<String>();
    let truncated = chars.next().is_some();
    if truncated {
        preview.push_str("...");
    }
    (preview, truncated)
}

struct RunSearchPage {
    runs:        Vec<Run>,
    next_cursor: Option<String>,
}

fn filter_sort_and_page_runs(
    mut runs: Vec<Run>,
    raw: &FabroRunSearchParams,
    status: Option<&[RunStatusKind]>,
    pull_request_state: Option<PullRequestState>,
    parent_id: Option<RunId>,
) -> ToolResult<RunSearchPage> {
    if let Some(parent_id) = parent_id {
        runs.retain(|run| run.parent_id == Some(parent_id));
    }
    if let Some(workflow) = raw.workflow.as_deref() {
        runs.retain(|run| {
            run.workflow.name.as_deref() == Some(workflow)
                || run.workflow.graph_name.as_deref() == Some(workflow)
                || run.workflow.slug.as_deref() == Some(workflow)
        });
    }
    if let Some(labels) = raw.labels.as_ref() {
        runs.retain(|run| {
            labels
                .iter()
                .all(|(key, value)| run.labels.get(key) == Some(value))
        });
    }
    if let Some(status) = status {
        runs.retain(|run| {
            status
                .iter()
                .any(|status| *status == run.lifecycle.status.kind())
        });
    }
    if raw.in_flight.unwrap_or(false) {
        // denkhaus/work#227: the defense net over the server-side fold —
        // the taxonomy's own predicate, never a hand-typed list.
        runs.retain(|run| run.lifecycle.status.kind().is_in_flight());
    }
    if let Some(repository) = raw.repository.as_deref() {
        runs.retain(|run| {
            run.repository
                .as_ref()
                .is_some_and(|recorded| recorded.name == repository)
        });
    }
    if let Some(state) = pull_request_state {
        runs.retain(|run| {
            run.pull_request
                .as_ref()
                .is_some_and(|link| link.state == Some(state))
        });
    }
    let archived = raw.archived.unwrap_or(false);
    runs.retain(|run| run.lifecycle.archived == archived);
    if let Some(created_after) = raw.created_after.as_deref() {
        let cutoff = common::parse_datetime_filter("created_after", created_after)?;
        runs.retain(|run| run.timestamps.created_at >= cutoff);
    }
    if let Some(created_before) = raw.created_before.as_deref() {
        let cutoff = common::parse_datetime_filter("created_before", created_before)?;
        runs.retain(|run| run.timestamps.created_at <= cutoff);
    }

    runs.sort_by(|a, b| {
        let a_sort_time = a.timestamps.started_at.unwrap_or(a.timestamps.created_at);
        let b_sort_time = b.timestamps.started_at.unwrap_or(b.timestamps.created_at);
        b_sort_time.cmp(&a_sort_time).then_with(|| b.id.cmp(&a.id))
    });

    if let Some(after) = raw.after.as_deref() {
        if let Some(position) = runs.iter().position(|run| run.id.to_string() == after) {
            runs = runs.into_iter().skip(position + 1).collect();
        }
    }

    let first = raw.first.unwrap_or(20).min(100);
    let has_more = runs.len() > first;
    let page = runs.into_iter().take(first).collect::<Vec<_>>();
    let next_cursor = has_more
        .then(|| page.last().map(|run| run.id.to_string()))
        .flatten();
    Ok(RunSearchPage {
        runs: page,
        next_cursor,
    })
}

pub fn search_runs_text(result: &SearchRunsResult) -> String {
    match &result.missing_run_ids {
        Some(missing) => format!(
            "found {} Fabro run(s); {} requested run id(s) not found: {}",
            result.runs.len(),
            missing.len(),
            missing.join(", ")
        ),
        None => format!("found {} Fabro run(s)", result.runs.len()),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use chrono::{TimeZone, Utc};
    use fabro_api::types::Usage;
    use fabro_types::{
        RunLifecycle, RunLinks, RunOrigin, RunStatus, RunTimestamps, WorkflowRef, test_support,
    };

    use super::*;

    #[test]
    fn cursor_is_applied_after_filters() {
        let matching_newer = run("01KRBZW5C00000000000000001", "keep", 30);
        let unrelated_cursor = run("01KRBZW4DW0000000000000002", "skip", 20);
        let matching_older = run("01KRBZW3EF0000000000000003", "keep", 10);

        let result = filter_sort_and_page_runs(
            vec![
                matching_older.clone(),
                unrelated_cursor.clone(),
                matching_newer.clone(),
            ],
            &FabroRunSearchParams {
                labels: Some(HashMap::from([("group".to_string(), "keep".to_string())])),
                first: Some(10),
                after: Some(unrelated_cursor.id.to_string()),
                ..FabroRunSearchParams::default()
            },
            None,
            None,
            None,
        )
        .expect("filtering should succeed");

        let ids = result.runs.iter().map(|run| run.id).collect::<Vec<_>>();
        assert_eq!(ids, vec![matching_newer.id, matching_older.id]);
    }

    #[test]
    fn omitted_archived_filter_hides_archived_runs_by_default() {
        let active = run("01KRBZW5C00000000000000001", "keep", 30);
        let archived = archived_run("01KRBZW4DW0000000000000002", "keep", 20);

        let result = filter_sort_and_page_runs(
            vec![archived.clone(), active.clone()],
            &FabroRunSearchParams {
                first: Some(10),
                ..FabroRunSearchParams::default()
            },
            None,
            None,
            None,
        )
        .expect("filtering should succeed");

        let ids = result.runs.iter().map(|run| run.id).collect::<Vec<_>>();
        assert_eq!(ids, vec![active.id]);
    }

    #[test]
    fn search_summary_uses_bounded_goal_preview() {
        let parent_id = run_id("01KRBZW4DW0000000000000002");
        let mut run = run("01KRBZW5C00000000000000001", "keep", 30);
        run.parent_id = Some(parent_id);
        run.children_count = 4;
        run.goal = format!("{}tail-marker", "a".repeat(300));

        let summary = search_run_summary_result(&run);

        assert_eq!(summary.parent_id, Some(parent_id.to_string()));
        assert_eq!(summary.children_count, 4);
        assert_eq!(summary.workflow_name.as_deref(), Some("Simple"));
        assert_eq!(summary.workflow_graph_name.as_deref(), Some("GraphName"));
        assert!(summary.goal_truncated);
        assert!(summary.goal_preview.len() < run.goal.len());
        assert!(!summary.goal_preview.contains("tail-marker"));
    }

    #[test]
    fn parent_filter_keeps_matching_direct_children_and_composes_with_archived_default() {
        let parent_id = run_id("01KRBZW5000000000000000004");
        let other_parent_id = run_id("01KRBZW4000000000000000005");
        let mut active_child = run("01KRBZW5C00000000000000001", "keep", 30);
        active_child.parent_id = Some(parent_id);
        let mut archived_child = archived_run("01KRBZW4DW0000000000000002", "keep", 20);
        archived_child.parent_id = Some(parent_id);
        let mut unrelated_child = run("01KRBZW3EF0000000000000003", "keep", 10);
        unrelated_child.parent_id = Some(other_parent_id);

        let result = filter_sort_and_page_runs(
            vec![
                archived_child.clone(),
                unrelated_child.clone(),
                active_child.clone(),
            ],
            &FabroRunSearchParams {
                first: Some(10),
                parent_id: Some("nightly-parent".to_string()),
                ..FabroRunSearchParams::default()
            },
            None,
            None,
            Some(parent_id),
        )
        .expect("filtering should succeed");

        let ids = result.runs.iter().map(|run| run.id).collect::<Vec<_>>();
        assert_eq!(ids, vec![active_child.id]);
    }

    fn run(id: &str, group: &str, seconds: u32) -> Run {
        run_with_archived(id, group, seconds, false)
    }

    fn archived_run(id: &str, group: &str, seconds: u32) -> Run {
        run_with_archived(id, group, seconds, true)
    }

    fn run_id(raw: &str) -> fabro_types::RunId {
        raw.parse().expect("test run id should parse")
    }

    fn run_with_archived(id: &str, group: &str, seconds: u32, archived: bool) -> Run {
        let created_at = Utc.with_ymd_and_hms(2026, 5, 11, 12, 0, seconds).unwrap();
        Run {
            id: id.parse().expect("test run id should parse"),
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
            title: "test".to_string(),
            goal: "test".to_string(),
            workflow: WorkflowRef {
                slug:       Some("simple".to_string()),
                name:       Some("Simple".to_string()),
                graph_name: Some("GraphName".to_string()),
                node_count: 0,
                edge_count: 0,
            },
            automation: None,
            repository: None,
            created_by: test_support::test_principal(),
            origin: RunOrigin::default(),
            labels: HashMap::from([("group".to_string(), group.to_string())]),
            lifecycle: {
                let mut lifecycle = RunLifecycle::new(RunStatus::Submitted);
                lifecycle.archived = archived;
                lifecycle
            },
            sandbox: None,
            workflow_version_id: None,
            models: Vec::new(),
            source_directory: None,
            timestamps: RunTimestamps {
                created_at,
                started_at: None,
                last_event_at: None,
                completed_at: None,
            },
            timing: None,
            usage: Usage::default(),
            size: fabro_types::RunSize::default(),
            ask_fabro: fabro_types::AskFabro::default(),
            diff: None,
            pull_request: None,
            current_question: None,
            superseded_by: None,
            retried_from: None,
            links: RunLinks { web: None },
        }
    }

    /// denkhaus/work#227: the in-flight retain keeps exactly the
    /// non-terminal kinds — the defense net over the server-side fold.
    #[test]
    fn in_flight_retain_keeps_exactly_the_non_terminal_kinds() {
        let mut in_flight = run("01KRBZW5C00000000000000001", "keep", 30);
        in_flight.lifecycle = RunLifecycle::new(RunStatus::Running);
        let mut parked = run("01KRBZW5B00000000000000002", "keep", 25);
        parked.lifecycle = RunLifecycle::new(RunStatus::Blocked {
            // The post-flip park shape (work#1908): blocked(parked) is the
            // non-terminal park the retain keeps.
            blocked_reason: fabro_types::BlockedReason::Parked,
        });
        let mut removing = run("01KRBZW5A00000000000000003", "skip", 20);
        removing.lifecycle = RunLifecycle::new(RunStatus::Removing);
        let mut succeeded = run("01KRBZW4900000000000000004", "skip", 15);
        succeeded.lifecycle = RunLifecycle::new(RunStatus::Succeeded {
            reason: fabro_types::SuccessReason::Completed,
        });

        let result = filter_sort_and_page_runs(
            vec![succeeded, removing, parked.clone(), in_flight.clone()],
            &FabroRunSearchParams {
                in_flight: Some(true),
                ..FabroRunSearchParams::default()
            },
            None,
            None,
            None,
        )
        .expect("filtering should succeed");

        let ids = result
            .runs
            .iter()
            .map(|candidate| candidate.id)
            .collect::<Vec<_>>();
        assert_eq!(ids, vec![in_flight.id, parked.id]);
    }

    /// denkhaus/work#227: the repository retain keeps only the calling
    /// repo's runs — foreign repositories and runs recorded without a
    /// repository never come back.
    #[test]
    fn repository_retain_keeps_only_the_calling_repo() {
        let mut ours = run("01KRBZW5C00000000000000001", "keep", 30);
        ours.repository = Some(fabro_types::RepositoryRef::from_origin_and_source(
            Some("https://github.com/denkhaus/seeds.git".to_string()),
            None,
        ));
        let mut foreign = run("01KRBZW5B00000000000000002", "skip", 25);
        foreign.repository = Some(fabro_types::RepositoryRef::from_origin_and_source(
            Some("https://github.com/denkhaus/fabro.git".to_string()),
            None,
        ));
        let unrecorded = run("01KRBZW5A00000000000000003", "skip", 20);

        let result = filter_sort_and_page_runs(
            vec![foreign, unrecorded, ours.clone()],
            &FabroRunSearchParams {
                repository: Some("denkhaus/seeds".to_string()),
                ..FabroRunSearchParams::default()
            },
            None,
            None,
            None,
        )
        .expect("filtering should succeed");

        let ids = result
            .runs
            .iter()
            .map(|candidate| candidate.id)
            .collect::<Vec<_>>();
        assert_eq!(ids, vec![ours.id]);
    }

    /// denkhaus/work#227: the pull-request-state retain keeps only runs
    /// whose link carries the recorded outcome — merged, outcome-unobserved
    /// and pull-request-less runs match no state.
    #[test]
    fn pull_request_state_retain_keeps_only_recorded_matches() {
        let mut open = run("01KRBZW5C00000000000000001", "keep", 30);
        open.pull_request = Some(fabro_types::PullRequestLink {
            owner:            "denkhaus".to_string(),
            repo:             "seeds".to_string(),
            number:           53,
            state:            Some(fabro_types::PullRequestState::Open),
            merge_commit_sha: None,
        });
        let mut merged = run("01KRBZW5B00000000000000002", "skip", 25);
        merged.pull_request = Some(fabro_types::PullRequestLink {
            owner:            "denkhaus".to_string(),
            repo:             "seeds".to_string(),
            number:           52,
            state:            Some(fabro_types::PullRequestState::Merged),
            merge_commit_sha: None,
        });
        let mut unobserved = run("01KRBZW5A00000000000000003", "skip", 20);
        unobserved.pull_request = Some(fabro_types::PullRequestLink {
            owner:            "denkhaus".to_string(),
            repo:             "seeds".to_string(),
            number:           51,
            state:            None,
            merge_commit_sha: None,
        });
        let prless = run("01KRBZW4900000000000000004", "skip", 15);

        let result = filter_sort_and_page_runs(
            vec![prless, unobserved, merged, open.clone()],
            &FabroRunSearchParams {
                pull_request_state: Some("open".to_string()),
                ..FabroRunSearchParams::default()
            },
            None,
            Some(fabro_types::PullRequestState::Open),
            None,
        )
        .expect("filtering should succeed");

        let ids = result
            .runs
            .iter()
            .map(|candidate| candidate.id)
            .collect::<Vec<_>>();
        assert_eq!(ids, vec![open.id]);
    }

    /// denkhaus/work#227: an unknown pull request state is refused by
    /// naming the accepted states.
    #[test]
    fn unknown_pull_request_state_is_refused_with_the_accepted_states() {
        let error = ValidatedSearchRuns::try_from(FabroRunSearchParams {
            pull_request_state: Some("reopened".to_string()),
            ..FabroRunSearchParams::default()
        })
        .expect_err("an unknown pull request state must be refused");

        assert!(
            error.to_string().contains("open, merged, or closed"),
            "{error}"
        );
    }

    #[test]
    fn blank_repository_is_refused() {
        let error = ValidatedSearchRuns::try_from(FabroRunSearchParams {
            repository: Some("   ".to_string()),
            ..FabroRunSearchParams::default()
        })
        .expect_err("a blank repository must be refused");

        assert!(error.to_string().contains("repository"), "{error}");
    }
}
