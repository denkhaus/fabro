//! The declared fire condition (ADR-0052, denkhaus/work#1716 step 2): a
//! workflow definition says in `[[schedule.when_empty]]` which worklists
//! must all be empty for a scheduled fire to be skipped. The scheduler
//! reads the definition at the tick and asks this module "is everything
//! the workflow declared empty?".
//!
//! The engine knows no workflow by name: the conditions name generic
//! worklists (`run_queue`, `observation_feed`, `claim_pool`,
//! `labeled_pull_requests`), and only the project's definition decides
//! which of them a workflow waits on. A workflow that declares nothing
//! fires at every slot.
//!
//! Fail-open contract: the scheduler is the line's heartbeat, so an
//! UNDECIDABLE read never skips — only a positive "every declared
//! worklist is empty" does. Every read error is returned to the caller,
//! which fires and logs the arm.

use std::collections::HashSet;

use chrono::Utc;
use fabro_automation::{Automation, AutomationTriggerId, ScheduleSkipReason, ScheduleSkipState};
use fabro_github::pull_request_forge::GitHubPullRequestForge;
use fabro_store::platform_records::{ObservationTriageState, PlatformRecordKind};
use fabro_types::settings::schedule::{ScheduleNamespace, WhenEmptyCondition};
use fabro_work::{PullRequestForge, WorkItemFilter};

use super::AppState;
use crate::automation_materializer::AutomationWorkflowDefinitionInput;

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
        Err(reason) => {
            tracing::warn!(
                automation_id = %automation.id,
                workflow = %automation.workflow,
                reason = %reason,
                "The declared fire condition could not be evaluated — firing anyway (fail-open,                  ADR-0052)"
            );
            false
        }
    };
    let record = skip.then(|| ScheduleSkipState {
        at:     Utc::now(),
        reason: ScheduleSkipReason::WorklistEmpty,
    });
    if let Err(error) = state
        .automation_store()
        .apply_schedule_skip(&automation.id, trigger_id, record.as_ref())
        .await
    {
        tracing::warn!(
            automation_id = %automation.id,
            trigger_id = %trigger_id,
            error = %error,
            "The skip record of the schedule trigger could not be written"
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
async fn declared_skip(state: &AppState, automation: &Automation) -> Result<bool, String> {
    let Some(target) = automation.git_target().cloned() else {
        return Err("the automation carries no git target, so its workflow definition is                     unreadable"
            .to_owned());
    };
    let definition = state
        .read_automation_workflow_definition(AutomationWorkflowDefinitionInput {
            automation_id: automation.id.clone(),
            target,
            workflow_source: automation.workflow_source.clone(),
            workflow: automation.workflow.clone(),
        })
        .await
        .map_err(|error| format!("the workflow definition read failed: {error}"))?;
    // Only the schedule namespace is resolved: the rest of the
    // definition is admitted when a run is created, never here.
    let schedule = fabro_config::resolve_schedule_from_toml(&definition.source)
        .map_err(|error| format!("the declared fire condition does not resolve: {error:#}"))?;
    declared_worklists_empty(state, automation, &schedule)
        .await
        .inspect(|empty| {
            if *empty {
                tracing::info!(
                    automation_id = %automation.id,
                    workflow = %automation.workflow,
                    definition_sha = %definition.sha,
                    definition_path = %definition.path,
                    conditions = schedule.when_empty.len(),
                    "Every declared worklist is empty — the scheduled fire is skipped"
                );
            }
        })
}

/// One condition's answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Worklist {
    Empty,
    HoldsWork,
}

/// Whether every worklist the workflow declared is empty. A workflow
/// that declares NO condition fires at every slot: the answer is `false`
/// (denkhaus/work#1716 — the first draft answered "all zero are empty"
/// and would have silenced every undeclared workflow for good).
///
/// # Errors
///
/// Any worklist read that could not decide — a store error, an unknown
/// triage state, a tracker or forge read that failed, a lane the bound
/// project does not declare. The caller fires on every error.
pub(crate) async fn declared_worklists_empty(
    state: &AppState,
    automation: &Automation,
    schedule: &ScheduleNamespace,
) -> Result<bool, String> {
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

async fn read_worklist(
    state: &AppState,
    automation: &Automation,
    condition: &WhenEmptyCondition,
) -> Result<Worklist, String> {
    match condition {
        WhenEmptyCondition::RunQueue {
            field,
            verdict,
            requires,
            workflow,
        } => {
            let now = Utc::now();
            let runs = match (verdict, requires) {
                (None, requirement) => {
                    state
                        .stores
                        .run_summaries
                        .adjudication_queue(
                            *field,
                            requirement.map(|requirement| (requirement.field, requirement.verdict)),
                            workflow.as_deref(),
                            1,
                            now,
                        )
                        .await
                }
                (Some(verdict), _) => {
                    state
                        .stores
                        .run_summaries
                        .verdict_queue(*field, *verdict, workflow.as_deref(), 1, now)
                        .await
                }
            }
            .map_err(|error| {
                format!(
                    "the run queue read failed (field {field}, verdict {verdict:?}, requires \
                     {requires:?}, workflow {workflow:?}): {error}"
                )
            })?;
            Ok(if runs.is_empty() {
                Worklist::Empty
            } else {
                Worklist::HoldsWork
            })
        }
        WhenEmptyCondition::ObservationFeed { category, triage } => {
            let triage = match triage.as_deref() {
                None => ObservationTriageState::Untriaged,
                Some(triage) => triage
                    .parse::<ObservationTriageState>()
                    .map_err(|error| format!("unknown triage state {triage:?}: {error}"))?,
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
                .map_err(|error| {
                    format!("the observation feed read failed (category {category:?}): {error}")
                })?;
            Ok(if total == 0 {
                Worklist::Empty
            } else {
                Worklist::HoldsWork
            })
        }
        WhenEmptyCondition::ClaimPool { lanes } => {
            let project_id = automation
                .work_project
                .as_deref()
                .ok_or_else(|| "the automation is bound to no work project".to_owned())?;
            let project = state
                .work_store()
                .project(project_id)
                .await
                .map_err(|error| format!("the work project read failed: {error}"))?
                .ok_or_else(|| format!("the bound work project {project_id:?} does not exist"))?;
            let declared = project.lane_labels.keys().cloned().collect::<Vec<_>>();
            let lanes = match lanes {
                None => declared,
                Some(lanes) => {
                    let known: HashSet<&str> = declared.iter().map(String::as_str).collect();
                    for lane in lanes {
                        if !known.contains(lane.as_str()) {
                            return Err(format!(
                                "the work project {project_id:?} declares no lane {lane:?}"
                            ));
                        }
                    }
                    lanes.clone()
                }
            };
            if lanes.is_empty() {
                // No lane to drain: the pool is a wiring fact, not a
                // worklist — nothing is positively empty here.
                return Err(format!(
                    "the work project {project_id:?} declares no lane, so the claim pool is \
                     undecidable"
                ));
            }
            let tracker = state
                .work_tracker_for_project(&project)
                .await
                .map_err(|error| format!("the tracker is not available: {error}"))?;
            let claimed: HashSet<String> = state
                .work_store()
                .active_claims(&project.project_id)
                .await
                .map_err(|error| format!("the active claims read failed: {error}"))?
                .into_iter()
                .map(|claim| claim.item_key)
                .collect();
            for lane in lanes {
                let items = tracker
                    .list(&project, WorkItemFilter {
                        lane:     Some(lane.clone()),
                        limit:    super::handler::CLAIM_POOL.page,
                        query:    None,
                        label:    None,
                        priority: None,
                        page:     1,
                        state:    fabro_work::WorkItemStateFilter::Open,
                    })
                    .await
                    .map_err(|error| format!("the lane {lane:?} read failed: {error}"))?;
                if items.iter().any(|item| !claimed.contains(&item.item_key)) {
                    return Ok(Worklist::HoldsWork);
                }
            }
            Ok(Worklist::Empty)
        }
        WhenEmptyCondition::LabeledPullRequests { label } => {
            let target = automation
                .git_target()
                .ok_or_else(|| "the automation carries no git target".to_owned())?;
            let settings = state.server_settings();
            let credentials = state
                .github_credentials(&settings.server.integrations.github)
                .await
                .map_err(|error| format!("resolving GitHub credentials failed: {error}"))?;
            let Some(credentials) = credentials else {
                // No forge on this server: the label door is unavailable,
                // so the worklist truthfully holds no pull request work.
                return Ok(Worklist::Empty);
            };
            let http_client = state
                .http_client()
                .map_err(|error| format!("the HTTP client is not available: {error}"))?;
            let forge = GitHubPullRequestForge::new(
                credentials,
                state.github_api_base_url.clone(),
                http_client,
            );
            let listing = forge
                .list_pull_requests(&target.repo, "open", Some(label))
                .await
                .map_err(|error| {
                    format!("the pull request listing for label {label:?} failed: {error}")
                })?;
            Ok(if listing.is_empty() {
                Worklist::Empty
            } else {
                Worklist::HoldsWork
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use fabro_automation::{AutomationId, AutomationRevision, AutomationTrigger};
    use fabro_types::{GitRunTarget, RunTarget};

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
            target:          RunTarget::Git(GitRunTarget {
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

    fn run_queue(field: fabro_types::OrchestrationField) -> WhenEmptyCondition {
        WhenEmptyCondition::RunQueue {
            field,
            verdict: None,
            requires: None,
            workflow: None,
        }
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

    fn state_with_settings(settings: fabro_types::ServerSettings) -> std::sync::Arc<AppState> {
        crate::test_support::TestAppStateBuilder::new()
            .runtime_settings(settings, fabro_config::RunLayer::default())
            .env_lookup(|_| None)
            .vault_entries([(fabro_static::EnvVars::OPENAI_API_KEY, "test-openai-api-key")])
            .build()
    }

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
    async fn an_empty_run_queue_is_empty_and_a_settled_queue_holds_work() {
        use fabro_types::OrchestrationField;

        let state = state();
        let empty = declared_worklists_empty(
            state.as_ref(),
            &automation(),
            &schedule(&[run_queue(OrchestrationField::Merge)]),
        )
        .await
        .expect("the store read decides");
        assert!(empty, "a fresh store's merge queue is empty");

        // The same fresh store answers the settled read too: the verdict
        // condition is a different query, and it must be decidable.
        let settled = declared_worklists_empty(
            state.as_ref(),
            &automation(),
            &schedule(&[WhenEmptyCondition::RunQueue {
                field:    OrchestrationField::Closable,
                verdict:  Some(fabro_types::OrchestrationVerdict::Enabled),
                requires: None,
                workflow: None,
            }]),
        )
        .await
        .expect("the settled read decides");
        assert!(settled, "no run carries a settled closable verdict");
    }

    #[tokio::test]
    async fn an_unknown_triage_state_is_undecidable_not_empty() {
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
            result.is_err(),
            "a typo in the declaration must fire, never skip"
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
        assert!(result.is_err(), "no bound project means no opinion");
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

    #[tokio::test]
    async fn an_empty_label_listing_is_an_empty_worklist() {
        let github = httpmock::MockServer::start();
        let state = state_with_mocked_label_listing(&github, serde_json::json!([]));

        let empty =
            declared_worklists_empty(state.as_ref(), &automation(), &labeled_pull_requests())
                .await
                .expect("the label read decides");
        assert!(empty, "no labeled pull request — the worklist is empty");
    }

    #[tokio::test]
    async fn a_waiting_labeled_pull_request_holds_the_fire_back() {
        let github = httpmock::MockServer::start();
        let state = state_with_mocked_label_listing(
            &github,
            serde_json::from_str(ONE_WAITING_PULL_REQUEST).expect("fixture json"),
        );

        let empty =
            declared_worklists_empty(state.as_ref(), &automation(), &labeled_pull_requests())
                .await
                .expect("the label read decides");
        assert!(!empty, "a waiting labeled pull request is work");
    }

    #[tokio::test]
    async fn a_label_listing_without_a_configured_forge_counts_empty() {
        let state = forgeless_state();
        let empty = declared_worklists_empty(
            state.as_ref(),
            &automation(),
            &schedule(&[WhenEmptyCondition::LabeledPullRequests {
                label: "merge:enabled".to_string(),
            }]),
        )
        .await
        .expect("a server without a forge decides");
        assert!(empty, "no forge, no pull request work");
    }
}
