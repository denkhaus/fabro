//! The declared fire condition (ADR-0052, denkhaus/work#1716 step 2): a
//! workflow definition says in `[[schedule.when_empty]]` which worklists
//! must all be empty for a scheduled fire to be skipped. The scheduler
//! reads the definition at the tick and asks this module "is everything
//! the workflow declared empty?".
//!
//! The engine knows no workflow by name: the conditions name generic
//! worklists (`run_queue`, `observation_feed`, `claim_pool`,
//! `labeled_pull_requests`, `resumable_parks`), and only the project's
//! definition decides which of them a workflow waits on. A workflow that
//! declares nothing fires at every slot.
//!
//! Fail-open contract: the scheduler is the line's heartbeat, so an
//! UNDECIDABLE read never skips — only a positive "every declared
//! worklist is empty" does. Every read error is returned to the caller,
//! which fires and logs the arm. That includes a declared worklist this
//! server cannot read at all (a label door with no forge configured, a
//! claim pool with no bound project): a workflow declares a worklist
//! because it matters, so its absence is no reason to stay quiet.

use chrono::Utc;
use fabro_automation::{Automation, AutomationTriggerId, ScheduleSkipReason, ScheduleSkipState};
use fabro_github::pull_request_forge::GitHubPullRequestForge;
use fabro_store::platform_records::{ObservationState, PlatformRecordKind};
use fabro_types::SortDirection;
use fabro_types::run_projection::{OrchestrationField, OrchestrationVerdict};
use fabro_types::settings::schedule::{ScheduleNamespace, VerdictRequirement, WhenEmptyCondition};
use fabro_util::error as error_util;
use fabro_work::{PullRequestForge, WorkItemFilter};

use super::{AppState, work_claim_pool, work_pool_scan};
use crate::automation_materializer::{
    AutomationWorkflowDefinitionError, AutomationWorkflowDefinitionInput,
};

/// Why one declared worklist could not be read.
#[derive(Debug, thiserror::Error)]
pub(crate) enum WorklistError {
    #[error("the run queue read failed for field {field}")]
    RunQueue {
        field:    OrchestrationField,
        verdict:  Option<OrchestrationVerdict>,
        requires: Option<VerdictRequirement>,
        workflow: Option<String>,
        #[source]
        source:   fabro_store::Error,
    },
    #[error("the resumable park read failed for workflow {workflow:?}")]
    ResumableParks {
        workflow: Option<String>,
        #[source]
        source:   fabro_store::Error,
    },
    #[error("the observation feed read failed for category {category:?}")]
    ObservationFeed {
        category: String,
        #[source]
        source:   fabro_store::Error,
    },
    #[error("unknown triage state {triage:?}")]
    TriageState {
        triage: String,
        #[source]
        source: strum::ParseError,
    },
    #[error("the automation is bound to no work project")]
    NoBoundProject,
    #[error("the bound work project {project_id:?} could not be read")]
    WorkProjectRead {
        project_id: String,
        #[source]
        source:     fabro_work::Error,
    },
    #[error("the bound work project {project_id:?} does not exist")]
    WorkProjectMissing { project_id: String },
    #[error("the work project {project_id:?} declares no lane")]
    NoLanes { project_id: String },
    #[error("the work project {project_id:?} declares no lane {lane:?}")]
    LaneNotDeclared {
        project_id: String,
        lane:       String,
    },
    #[error("the tracker of work project {project_id:?} is not available")]
    Tracker {
        project_id: String,
        #[source]
        source:     anyhow::Error,
    },
    #[error("the pool guard scan of work project {project_id:?} failed")]
    PoolGuards {
        project_id: String,
        #[source]
        source:     fabro_work::Error,
    },
    #[error("the lane {lane:?} could not be read")]
    LaneRead {
        lane:   String,
        #[source]
        source: anyhow::Error,
    },
    #[error("the automation carries no git target")]
    NoGitTarget,
    #[error("GitHub credentials could not be resolved")]
    Credentials {
        #[source]
        source: anyhow::Error,
    },
    #[error("no forge is configured on this server")]
    ForgeNotConfigured,
    #[error("the HTTP client is not available")]
    HttpClient {
        #[source]
        source: fabro_http::HttpClientBuildError,
    },
    #[error("the pull request listing for label {label:?} failed")]
    LabelListing {
        label:  String,
        #[source]
        source: anyhow::Error,
    },
}

/// Why the workflow's declaration could not be evaluated.
#[derive(Debug, thiserror::Error)]
pub(crate) enum DeclaredSkipError {
    #[error("the automation carries no git target")]
    NoGitTarget,
    #[error("the workflow definition read failed")]
    DefinitionRead(#[from] AutomationWorkflowDefinitionError),
    #[error("the declared fire condition does not resolve")]
    DefinitionResolve {
        #[source]
        source: fabro_config::Error,
    },
    #[error(transparent)]
    Worklist(#[from] WorklistError),
}

/// What the scheduler does with one scheduled fire after reading the
/// workflow's declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FireCondition {
    /// Every declared worklist is empty: no run this slot.
    Skip,
    /// A declared worklist holds work, the workflow declares nothing, or
    /// the question could not be decided — the fire proceeds.
    Fire,
}

/// Read the workflow definition at the tick and apply its declaration.
/// The skip record on the trigger is written either way: the skip with
/// its time, the fire as a clear, so the record always names the last
/// slot the declaration was consulted.
pub(crate) async fn fire_condition(
    state: &AppState,
    automation: &Automation,
    trigger_id: &AutomationTriggerId,
) -> FireCondition {
    let skip = match declared_skip(state, automation).await {
        Ok(skip) => skip,
        Err(error) => {
            tracing::warn!(
                automation_id = %automation.id,
                trigger_id = %trigger_id,
                workflow = %automation.workflow,
                reason = %error_util::collect_chain(&error).join(": "),
                "Declared fire condition undecidable: firing (fail-open)"
            );
            false
        }
    };
    let record = skip.then(|| ScheduleSkipState {
        at:          Utc::now(),
        reason:      ScheduleSkipReason::WorklistEmpty,
        held_by_run: None,
    });
    if let Err(error) = state
        .automation_store()
        .apply_schedule_skip(&automation.id, trigger_id, record.as_ref())
        .await
    {
        tracing::warn!(
            automation_id = %automation.id,
            trigger_id = %trigger_id,
            error = ?error,
            "Schedule trigger skip record write failed"
        );
    }
    if skip {
        FireCondition::Skip
    } else {
        FireCondition::Fire
    }
}

/// `Ok(true)` when every declared worklist is empty; `Err` when the
/// definition could not be read or a worklist could not be decided.
async fn declared_skip(
    state: &AppState,
    automation: &Automation,
) -> Result<bool, DeclaredSkipError> {
    let Some(target) = automation.git_target().cloned() else {
        return Err(DeclaredSkipError::NoGitTarget);
    };
    let definition = state
        .read_automation_workflow_definition(AutomationWorkflowDefinitionInput {
            automation_id: automation.id.clone(),
            target,
            workflow_source: automation.workflow_source.clone(),
            workflow: automation.workflow.clone(),
        })
        .await?;
    let schedule = fabro_config::resolve_schedule_from_toml(&definition.source)
        .map_err(|source| DeclaredSkipError::DefinitionResolve { source })?;
    let empty = declared_worklists_empty(state, automation, &schedule).await?;
    if empty {
        tracing::info!(
            automation_id = %automation.id,
            workflow = %automation.workflow,
            definition_sha = %definition.sha,
            definition_path = %definition.path,
            conditions = schedule.when_empty.len(),
            "Scheduled fire skipped: every declared worklist is empty"
        );
    }
    Ok(empty)
}

/// Whether every worklist the workflow declared is empty. A workflow
/// that declares NO condition fires at every slot: the answer is `false`
/// (denkhaus/work#1716 — the first draft answered "all zero are empty"
/// and would have silenced every undeclared workflow for good).
///
/// # Errors
///
/// Any worklist read that could not decide.
pub(crate) async fn declared_worklists_empty(
    state: &AppState,
    automation: &Automation,
    schedule: &ScheduleNamespace,
) -> Result<bool, WorklistError> {
    if schedule.when_empty.is_empty() {
        return Ok(false);
    }
    for condition in &schedule.when_empty {
        if let Worklist::HoldsWork = read_worklist(state, automation, condition).await? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// One condition's answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Worklist {
    Empty,
    HoldsWork,
}

async fn read_worklist(
    state: &AppState,
    automation: &Automation,
    condition: &WhenEmptyCondition,
) -> Result<Worklist, WorklistError> {
    match condition {
        WhenEmptyCondition::RunQueue {
            field,
            verdict,
            requires,
            workflow,
        } => {
            let read_error = |source: fabro_store::Error| WorklistError::RunQueue {
                field: *field,
                verdict: *verdict,
                requires: *requires,
                workflow: workflow.clone(),
                source,
            };
            let runs = match (verdict, requires) {
                (None, requirement) => state
                    .stores
                    .run_summaries
                    .adjudication_queue(
                        *field,
                        requirement.map(|requirement| (requirement.field, requirement.verdict)),
                        workflow.as_deref(),
                        1,
                        Utc::now(),
                        &[],
                    )
                    .await
                    .map_err(read_error)?,
                (Some(verdict), _) => state
                    .stores
                    .run_summaries
                    .verdict_queue(*field, *verdict, workflow.as_deref(), 1, Utc::now())
                    .await
                    .map_err(read_error)?,
            };
            Ok(if runs.is_empty() {
                Worklist::Empty
            } else {
                Worklist::HoldsWork
            })
        }
        WhenEmptyCondition::ObservationFeed { category, triage } => {
            let triage = match triage.as_deref() {
                None => ObservationState::Untriaged,
                Some(triage) => triage
                    .parse()
                    .map_err(|source| WorklistError::TriageState {
                        triage: triage.to_owned(),
                        source,
                    })?,
            };
            let (_, total) = state
                .stores
                .run_summaries
                .platform_records()
                .read_kind_global(
                    PlatformRecordKind::ObservationRecorded,
                    false,
                    1,
                    0,
                    None,
                    None,
                    Some(category),
                    Some(triage),
                )
                .await
                .map_err(|source| WorklistError::ObservationFeed {
                    category: category.clone(),
                    source,
                })?;
            Ok(if total == 0 {
                Worklist::Empty
            } else {
                Worklist::HoldsWork
            })
        }
        WhenEmptyCondition::ClaimPool { lanes } => {
            read_claim_pool(state, automation, lanes.as_deref()).await
        }
        WhenEmptyCondition::LabeledPullRequests { label } => {
            read_label_door(state, automation, label).await
        }
        WhenEmptyCondition::ResumableParks { workflow } => {
            // The same store read and the same reason set the
            // run-resolve door's eligibility derives from
            // (denkhaus/work#2329): a park the door would settle holds
            // the fire, whatever verdicts the park carries.
            let runs = state
                .stores
                .run_summaries
                .resumable_parks(workflow.as_deref(), 1, Utc::now())
                .await
                .map_err(|source| WorklistError::ResumableParks {
                    workflow: workflow.clone(),
                    source,
                })?;
            Ok(if runs.is_empty() {
                Worklist::Empty
            } else {
                Worklist::HoldsWork
            })
        }
    }
}

/// Free work items of the automation's bound work project. Absent
/// `lanes`: every lane the project declares. The lane read pages through
/// the lane exactly as the claim door sees it, so claimed items in front
/// of free work never read as "empty" — and, since denkhaus/work#2169,
/// through the SAME grant guards the claim door applies: a lane whose
/// every free item fails a grant guard reads as Empty. The fail-open
/// contract is unchanged: a read error fires; only a positive
/// "nothing grantable" skips.
async fn read_claim_pool(
    state: &AppState,
    automation: &Automation,
    lanes: Option<&[String]>,
) -> Result<Worklist, WorklistError> {
    let project_id = automation
        .work_project
        .as_deref()
        .ok_or(WorklistError::NoBoundProject)?
        .to_owned();
    let project = state
        .work_store()
        .project(&project_id)
        .await
        .map_err(|source| WorklistError::WorkProjectRead {
            project_id: project_id.clone(),
            source,
        })?
        .ok_or_else(|| WorklistError::WorkProjectMissing {
            project_id: project_id.clone(),
        })?;
    let declared = project.lane_labels.keys().cloned().collect::<Vec<_>>();
    let lanes = match lanes {
        None => declared,
        Some(lanes) => {
            for lane in lanes {
                if !project.lane_labels.contains_key(lane) {
                    return Err(WorklistError::LaneNotDeclared {
                        project_id: project_id.clone(),
                        lane:       lane.clone(),
                    });
                }
            }
            lanes.to_vec()
        }
    };
    if lanes.is_empty() {
        return Err(WorklistError::NoLanes {
            project_id: project_id.clone(),
        });
    }
    let tracker = state
        .work_tracker_for_project(&project)
        .await
        .map_err(|source| WorklistError::Tracker {
            project_id: project_id.clone(),
            source,
        })?;
    let mut scan = work_pool_scan::scan_pool_guards(state, &project)
        .await
        .map_err(|source| WorklistError::PoolGuards {
            project_id: project_id.clone(),
            source,
        })?;
    for lane in lanes {
        let mut page = 1;
        loop {
            let items = tracker
                .list(&project, WorkItemFilter {
                    lane: Some(lane.clone()),
                    limit: work_claim_pool::CLAIM_POOL.page,
                    query: None,
                    label: None,
                    priority: None,
                    page,
                    state: work_claim_pool::CLAIM_POOL.state,
                    sort: None,
                    direction: SortDirection::default(),
                })
                .await
                .map_err(|source| WorklistError::LaneRead {
                    lane: lane.clone(),
                    source,
                })?;
            let page_len = items.len();
            for item in items {
                // The shared grant-guard sequence (denkhaus/work#2169):
                // the fire-time read answers the grant door's question,
                // not the narrower "unclaimed" one.
                if work_pool_scan::pool_guard_item(
                    state,
                    &project,
                    tracker.as_ref(),
                    &mut scan,
                    item,
                )
                .await
                .map_err(|source| WorklistError::LaneRead {
                    lane: lane.clone(),
                    source,
                })?
                .is_some()
                {
                    return Ok(Worklist::HoldsWork);
                }
            }
            if page_len < work_claim_pool::CLAIM_POOL.page {
                break;
            }
            page += 1;
        }
    }
    Ok(Worklist::Empty)
}

/// Open pull requests carrying `label` on the automation's git target.
async fn read_label_door(
    state: &AppState,
    automation: &Automation,
    label: &str,
) -> Result<Worklist, WorklistError> {
    let target = automation.git_target().ok_or(WorklistError::NoGitTarget)?;
    let settings = state.server_settings();
    let credentials = state
        .github_credentials(&settings.server.integrations.github)
        .await
        .map_err(|source| WorklistError::Credentials { source })?;
    let Some(credentials) = credentials else {
        return Err(WorklistError::ForgeNotConfigured);
    };
    let http_client = state
        .http_client()
        .map_err(|source| WorklistError::HttpClient { source })?;
    let forge =
        GitHubPullRequestForge::new(credentials, state.github_api_base_url.clone(), http_client);
    let listing = forge
        .list_pull_requests(&target.repo, "open", Some(label))
        .await
        .map_err(|source| WorklistError::LabelListing {
            label:  label.to_owned(),
            source: source.into(),
        })?;
    Ok(if listing.is_empty() {
        Worklist::Empty
    } else {
        Worklist::HoldsWork
    })
}

#[cfg(test)]
mod tests {
    use fabro_automation::{AutomationId, AutomationRevision, AutomationTrigger};
    use fabro_store::platform_records::{ObservationState, PlatformRecord};
    use fabro_types::settings::schedule::WhenEmptyCondition;
    use fabro_work::{TrackerProvider, WorkItem};

    use super::*;

    /// An automation of a workflow whose name no engine table ever held.
    fn automation() -> Automation {
        Automation {
            on_overlap:      None,
            id:              AutomationId::new("declared")
                .expect("test automation id should be valid"),
            revision:        AutomationRevision::from_bytes(b"declared"),
            name:            "declared".to_string(),
            description:     None,
            environment_id:  Some("default".to_string()),
            last_error:      None,
            model_providers: None,
            target:          fabro_types::RunTarget::Git(fabro_types::GitRunTarget {
                repo:   "example/example".to_string(),
                branch: "main".to_string(),
                tag:    None,
                sha:    None,
            }),
            workflow_source: None,
            workflow:        "sweeper".to_string(),
            work_project:    None,
            triggers:        Vec::<AutomationTrigger>::new(),
        }
    }

    fn schedule(conditions: &[WhenEmptyCondition]) -> ScheduleNamespace {
        ScheduleNamespace {
            when_empty: conditions.to_vec(),
        }
    }

    fn state_with_settings(settings: fabro_types::ServerSettings) -> std::sync::Arc<AppState> {
        crate::test_support::TestAppStateBuilder::new()
            .runtime_settings(settings, fabro_config::RunLayer::default())
            .env_lookup(|_| None)
            .vault_entries([(fabro_static::EnvVars::OPENAI_API_KEY, "test-openai-api-key")])
            .build()
    }

    fn state() -> std::sync::Arc<AppState> {
        state_with_settings(crate::test_support::default_test_server_settings())
    }

    /// The GitHub integration configured but resolving no credentials —
    /// a server with no forge.
    fn forgeless_state() -> std::sync::Arc<AppState> {
        let mut settings = crate::test_support::default_test_server_settings();
        settings.server.integrations.github.strategy =
            fabro_types::settings::server::GithubIntegrationStrategy::App;
        settings.server.integrations.github.app_id = None;
        state_with_settings(settings)
    }

    /// A state whose forge is the mock: the label door reads the listing
    /// `body` serves.
    fn state_with_mocked_label_listing(
        github: &httpmock::MockServer,
        body: serde_json::Value,
    ) -> std::sync::Arc<AppState> {
        github.mock(move |when, then| {
            when.method("GET")
                .path("/repos/example/example/issues")
                .query_param("state", "open")
                .query_param("labels", "merge:enabled");
            then.status(200).json_body(body);
        });
        crate::test_support::TestAppStateBuilder::new()
            .env_lookup(|_| None)
            .vault_entries([
                (fabro_static::EnvVars::OPENAI_API_KEY, "test-openai-api-key"),
                (fabro_static::EnvVars::GITHUB_TOKEN, "ghu_test"),
            ])
            .github_api_base_url(github.base_url())
            .build()
    }

    fn labeled_pull_requests() -> ScheduleNamespace {
        schedule(&[WhenEmptyCondition::LabeledPullRequests {
            label: "merge:enabled".to_string(),
        }])
    }

    const ONE_WAITING_PULL_REQUEST: &str = r#"[{
        "number": 710,
        "title": "feat: the waiting session work",
        "labels": [{"name": "merge:enabled"}],
        "html_url": "https://github.com/example/example/pull/710",
        "state": "open",
        "pull_request": {"merged_at": null}
    }]"#;

    /// No declaration, no skip: a workflow without conditions fires at
    /// every slot. "All zero worklists are empty" must never read as a
    /// reason to stay quiet.
    #[tokio::test]
    async fn a_workflow_without_conditions_is_never_skipped() {
        let state = state();
        let skip = declared_worklists_empty(state.as_ref(), &automation(), &schedule(&[]))
            .await
            .expect("no condition, no read to fail");
        assert!(!skip, "nothing declared means nothing holds the fire");
    }

    #[tokio::test]
    async fn an_empty_run_queue_is_empty() {
        let state = state();
        let skip = declared_worklists_empty(
            state.as_ref(),
            &automation(),
            &schedule(&[
                WhenEmptyCondition::RunQueue {
                    field:    OrchestrationField::Merge,
                    verdict:  None,
                    requires: None,
                    workflow: None,
                },
                WhenEmptyCondition::RunQueue {
                    field:    OrchestrationField::Closable,
                    verdict:  Some(OrchestrationVerdict::Enabled),
                    requires: None,
                    workflow: None,
                },
            ]),
        )
        .await
        .expect("the store reads decide");
        assert!(
            skip,
            "a fresh store holds no unsettled and no settled verdict"
        );
    }

    #[tokio::test]
    async fn an_unknown_triage_state_is_undecidable() {
        let state = state();
        let result = declared_worklists_empty(
            state.as_ref(),
            &automation(),
            &schedule(&[WhenEmptyCondition::ObservationFeed {
                category: "painpoint".to_string(),
                triage:   Some("no_such_state".to_string()),
            }]),
        )
        .await;
        assert!(
            matches!(result, Err(WorklistError::TriageState { .. })),
            "a typo in the declaration must fire, never skip: {result:?}"
        );
    }

    /// Seed a stored projection in `status` so a fire-time worklist read
    /// finds it.
    async fn seed_run(
        state: &AppState,
        run_id: fabro_types::RunId,
        status: fabro_types::RunStatus,
    ) {
        let now = Utc::now();
        let mut projection = fabro_types::RunProjection::new(
            "seeded run".to_string(),
            fabro_types::RunSpec {
                run_id,
                settings: fabro_types::WorkflowSettings::default(),
                graph: fabro_types::RunGraph::new("seeded"),
                graph_source: None,
                workflow_slug: Some("sweeper".to_string()),
                workflow_version_id: None,
                target: None,
                automation: None,
                source_directory: None,
                labels: std::collections::HashMap::default(),
                provenance: fabro_types::test_support::test_run_provenance(),
                definition_blob: None,
                spec_blob: None,
                git: None,
                fork_source_ref: None,
                admission: fabro_types::PetriAdmission::default(),
            },
            now,
        );
        projection.status = status;
        let pool = state.stores.run_summaries.pool();
        let mut transaction = pool.begin().await.expect("seed tx");
        fabro_store::RunSummaryStore::write_petri_run_row_on_connection(
            &mut transaction,
            &run_id,
            &projection,
        )
        .await
        .expect("seed write");
        transaction.commit().await.expect("seed commit");
    }

    /// The park worklist (denkhaus/work#2329): a resumable park holds the
    /// fire. The production shape of 2026-12-16 — 106 blocked runs, every
    /// queue empty, the gear skipping every slot — is the second half:
    /// WITHOUT the `resumable_parks` condition the same store reads every
    /// worklist empty and the fire is skipped; the declaration is what
    /// admits the lap.
    #[tokio::test]
    async fn a_resumable_park_holds_the_fire_only_when_declared() {
        use fabro_types::{BlockedReason, RunStatus};

        let state = state();
        for reason in [
            BlockedReason::Parked,
            BlockedReason::SoftStop,
            BlockedReason::QuotaRateLimit,
        ] {
            seed_run(
                state.as_ref(),
                fabro_types::RunId::new(),
                RunStatus::Blocked {
                    blocked_reason: reason,
                },
            )
            .await;
        }

        let queues_only = schedule(&[WhenEmptyCondition::RunQueue {
            field:    OrchestrationField::Closable,
            verdict:  None,
            requires: Some(VerdictRequirement {
                field:   OrchestrationField::Merge,
                verdict: OrchestrationVerdict::Enabled,
            }),
            workflow: Some("sweeper".to_string()),
        }]);
        let skip = declared_worklists_empty(state.as_ref(), &automation(), &queues_only)
            .await
            .expect("the queue read decides");
        assert!(
            skip,
            "without the park worklist the parks are invisible: every queue reads empty and \
             the slot is skipped — the 2026-12-16 blind spot"
        );

        let mut declared = queues_only.when_empty.clone();
        declared.push(WhenEmptyCondition::ResumableParks { workflow: None });
        let skip = declared_worklists_empty(state.as_ref(), &automation(), &schedule(&declared))
            .await
            .expect("the park read decides");
        assert!(
            !skip,
            "a resumable park is work: the declared park worklist holds the fire"
        );

        // The workflow filter narrows the park worklist like every other.
        let skip = declared_worklists_empty(
            state.as_ref(),
            &automation(),
            &schedule(&[WhenEmptyCondition::ResumableParks {
                workflow: Some("another-gear".to_string()),
            }]),
        )
        .await
        .expect("the park read decides");
        assert!(skip, "another workflow's parks do not hold this fire");
    }

    /// An active block is not a resumable park: a run waiting for an
    /// answer never holds the declared park worklist.
    #[tokio::test]
    async fn an_active_block_is_not_a_resumable_park() {
        use fabro_types::{BlockedReason, RunStatus};

        let state = state();
        seed_run(
            state.as_ref(),
            fabro_types::RunId::new(),
            RunStatus::Blocked {
                blocked_reason: BlockedReason::HumanInputRequired,
            },
        )
        .await;
        let skip = declared_worklists_empty(
            state.as_ref(),
            &automation(),
            &schedule(&[WhenEmptyCondition::ResumableParks { workflow: None }]),
        )
        .await
        .expect("the park read decides");
        assert!(skip, "an active block is not a park");
    }

    /// The never-stuck pin (work#1585), carried over from the retired
    /// gate: a PARKED-ONLY feed still admits. A parked painpoint must
    /// come back after its TTL, so a feed that read as empty here would
    /// never re-serve it.
    #[tokio::test]
    async fn a_parked_only_feed_holds_work() {
        use fabro_store::platform_records::ObservationRecordedRecord;
        use fabro_types::ObservationCategory;

        let state = state();
        let run = fabro_types::RunId::new();
        let records = state.stores.run_summaries.platform_records();
        let stored = records
            .append(
                &run,
                &PlatformRecord::ObservationRecorded(ObservationRecordedRecord {
                    category:  ObservationCategory::Painpoint,
                    text:      "parked-only painpoint".to_owned(),
                    execution: 1,
                    firing:    1,
                }),
                None,
            )
            .await
            .expect("observation seed");
        state
            .work_store()
            .decide_observation(&run, stored.seq, "filing_blocked", "rate-limited", None)
            .await
            .expect("park decision writes");
        records
            .materialize_observation_triage(&run, stored.seq, ObservationState::FilingBlocked)
            .await
            .expect("parked state materializes");

        let skip = declared_worklists_empty(
            state.as_ref(),
            &automation(),
            &schedule(&[WhenEmptyCondition::ObservationFeed {
                category: "painpoint".to_string(),
                triage:   Some("untriaged".to_string()),
            }]),
        )
        .await
        .expect("the feed read decides");
        assert!(
            !skip,
            "a parked-only feed is not an empty feed — the fire must proceed, or the record \
             never comes back after the TTL"
        );
    }

    #[tokio::test]
    async fn a_claim_pool_without_a_bound_project_is_undecidable() {
        let state = state();
        let result = declared_worklists_empty(
            state.as_ref(),
            &automation(),
            &schedule(&[WhenEmptyCondition::ClaimPool { lanes: None }]),
        )
        .await;
        assert!(
            matches!(result, Err(WorklistError::NoBoundProject)),
            "no bound project means no opinion: {result:?}"
        );
    }

    #[tokio::test]
    async fn an_empty_label_listing_is_an_empty_worklist() {
        let github = httpmock::MockServer::start();
        let state = state_with_mocked_label_listing(&github, serde_json::json!([]));

        let skip =
            declared_worklists_empty(state.as_ref(), &automation(), &labeled_pull_requests())
                .await
                .expect("the label read decides");
        assert!(skip, "no labeled pull request — the worklist is empty");
    }

    #[tokio::test]
    async fn a_waiting_labeled_pull_request_holds_the_fire_back() {
        let github = httpmock::MockServer::start();
        let state = state_with_mocked_label_listing(
            &github,
            serde_json::from_str(ONE_WAITING_PULL_REQUEST).expect("fixture json"),
        );

        let skip =
            declared_worklists_empty(state.as_ref(), &automation(), &labeled_pull_requests())
                .await
                .expect("the label read decides");
        assert!(!skip, "a waiting labeled pull request is work");
    }

    /// A server with no forge cannot read a declared label worklist. The
    /// answer is "undecidable" — the fire proceeds — never "empty".
    #[tokio::test]
    async fn a_label_worklist_without_a_configured_forge_is_undecidable() {
        let state = forgeless_state();
        let result =
            declared_worklists_empty(state.as_ref(), &automation(), &labeled_pull_requests()).await;
        assert!(
            matches!(result, Err(WorklistError::ForgeNotConfigured)),
            "an unreadable declared worklist must fire, never skip: {result:?}"
        );
    }

    /// The fire-time pool read (denkhaus/work#2169): the shared grant
    /// guards. An item the grant door would refuse (here: an operator
    /// lock, work#1420) must NOT hold the fire back — the pre-#2169 read
    /// knew only the claimed set, read HoldsWork, and the scheduler's
    /// gear fired a doomed lap every tick into the fully-guarded lane
    /// (the 2026-12-10/11 storm: 79 zero-work parks).
    #[tokio::test]
    async fn an_operator_locked_item_reads_the_pool_empty() {
        let state = pool_state();
        state
            .work_store()
            .upsert_project(&pool_project())
            .await
            .expect("project seed");
        state
            .work_store()
            .lock_item("pool-test", "denkhaus/work#42")
            .await
            .expect("lock seed");

        let skip = declared_worklists_empty(
            state.as_ref(),
            &automation_bound_to_pool_project(),
            &schedule(&[WhenEmptyCondition::ClaimPool {
                lanes: Some(vec!["loop".to_string()]),
            }]),
        )
        .await
        .expect("the pool read decides");
        assert!(
            skip,
            "an item behind a grant guard is not work: the fire must skip instead of \
             starting a lap work_next would refuse"
        );
    }

    /// The guard parity arm: a genuinely free, unguarded item still
    /// holds the fire — the shared scan must not over-skip.
    #[tokio::test]
    async fn a_free_unguarded_item_still_holds_the_pool_open() {
        let state = pool_state();
        state
            .work_store()
            .upsert_project(&pool_project())
            .await
            .expect("project seed");

        let skip = declared_worklists_empty(
            state.as_ref(),
            &automation_bound_to_pool_project(),
            &schedule(&[WhenEmptyCondition::ClaimPool {
                lanes: Some(vec!["loop".to_string()]),
            }]),
        )
        .await
        .expect("the pool read decides");
        assert!(
            !skip,
            "a free unguarded item is work — the guard scan must not read a grantable \
             lane as empty"
        );
    }

    /// The pool tests' automation: the same shape as [`automation`], but
    /// bound to the work project the fixtures register.
    fn automation_bound_to_pool_project() -> Automation {
        let mut automation = automation();
        automation.work_project = Some("pool-test".to_string());
        automation
    }

    fn pool_project() -> fabro_work::WorkProject {
        fabro_work::WorkProject {
            project_id:               "pool-test".to_string(),
            display_name:             "Pool Test".to_string(),
            tracker_provider:         "github".to_string(),
            tracker_repo:             "denkhaus/work".to_string(),
            target_repo:              None,
            project_label:            "project:pool-test".to_string(),
            lane_labels:              [("loop".to_string(), "lane:loop".to_string())]
                .into_iter()
                .collect(),
            claim_label_prefix:       "pool-test:run:".to_string(),
            claim_comment_enabled:    false,
            backpressure_open_pr_cap: 1,
        }
    }

    /// A state whose tracker seam serves one open item — the fire-time
    /// pool read's fixture (the tracker override seats it under the
    /// work_tracker_for_project seam; no forge is involved).
    fn pool_state() -> std::sync::Arc<AppState> {
        crate::test_support::TestAppStateBuilder::new()
            .runtime_settings(
                crate::test_support::default_test_server_settings(),
                fabro_config::RunLayer::default(),
            )
            .env_lookup(|_| None)
            .vault_entries([(fabro_static::EnvVars::OPENAI_API_KEY, "test-openai-api-key")])
            .work_tracker(std::sync::Arc::new(SingleOpenItemTracker {
                item_key: "denkhaus/work#42".to_string(),
            })
                as std::sync::Arc<dyn fabro_work::TrackerProvider>)
            .build()
    }

    /// One open item on the `loop` lane, served live. Nothing else: the
    /// pool scan's tracker reads are `list` (the lane listing) and
    /// `get_live` (the fresher item a surviving candidate hands over).
    struct SingleOpenItemTracker {
        item_key: String,
    }

    #[async_trait::async_trait]
    impl TrackerProvider for SingleOpenItemTracker {
        async fn list(
            &self,
            _project: &fabro_work::WorkProject,
            _filter: WorkItemFilter,
        ) -> anyhow::Result<Vec<WorkItem>> {
            Ok(vec![self.item()])
        }

        async fn get(
            &self,
            _project: &fabro_work::WorkProject,
            item_key: &str,
        ) -> anyhow::Result<Option<WorkItem>> {
            Ok((item_key == self.item_key).then(|| self.item()))
        }

        async fn get_live(
            &self,
            project: &fabro_work::WorkProject,
            item_key: &str,
        ) -> anyhow::Result<Option<WorkItem>> {
            self.get(project, item_key).await
        }

        async fn create(
            &self,
            _project: &fabro_work::WorkProject,
            _draft: fabro_work::WorkItemDraft,
        ) -> anyhow::Result<WorkItem> {
            anyhow::bail!("not needed")
        }

        async fn update(
            &self,
            _project: &fabro_work::WorkProject,
            _item_key: &str,
            _title: Option<&str>,
            _body: Option<&str>,
        ) -> anyhow::Result<WorkItem> {
            anyhow::bail!("not needed")
        }

        async fn close(
            &self,
            _project: &fabro_work::WorkProject,
            _item_key: &str,
            _reason: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn comment(
            &self,
            _project: &fabro_work::WorkProject,
            _item_key: &str,
            _body: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn project_claim(
            &self,
            _project: &fabro_work::WorkProject,
            _item_key: &str,
            _run_id: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn clear_claim(
            &self,
            _project: &fabro_work::WorkProject,
            _item_key: &str,
            _run_id: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    impl SingleOpenItemTracker {
        fn item(&self) -> WorkItem {
            WorkItem {
                item_key:   self.item_key.clone(),
                title:      "the guarded item".to_string(),
                body:       "the spec".to_string(),
                state:      "open".to_string(),
                labels:     vec!["lane:loop".to_string()],
                priority:   1,
                url:        "https://github.com/denkhaus/work/issues/42".to_string(),
                updated_at: Some(Utc::now()),
                created_at: None,
                closed_at:  None,
            }
        }
    }
}
