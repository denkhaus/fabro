//! The Slack socket-mode service: run lifecycle notifications, interview
//! question posting, and answer submission transport.
//!
//! Extracted from `server.rs` (denkhaus/work#1693, the sprint-99 cluster
//! extraction list): `server.rs` keeps the app-state wiring and the
//! socket-mode startup; this module owns everything the service itself
//! does with a run's stream.

use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use fabro_interview::AnswerSubmission;
use fabro_slack::client::{PostedMessage as SlackPostedMessage, SlackApiError, SlackClient};
use fabro_slack::payload::SlackAnswerSubmission;
use fabro_slack::threads::ThreadRegistry;
use fabro_slack::{blocks as slack_blocks, connection as slack_connection};
use fabro_store::platform_records::{
    NotificationSentRecord, PlatformRecord, PlatformRecordKind, RunLifecycleKind,
    RunLifecycleRecord,
};
use fabro_types::settings::run::NotificationRouteSettings;
use fabro_types::{
    FailureReason, PullRequestLink, QuestionType, RunId, RunStatus, RunStreamItem,
    RunStreamItemKind,
};
use futures_util::future::join_all;
use tracing::warn;

use super::{
    AppState, IntegrationConnectionKind, IntegrationConnectionState, IntegrationConnectionStatus,
    run_records,
};

struct SlackLifecycleDetails {
    kind:        slack_blocks::RunLifecycleKind,
    /// The legacy name of the lifecycle event, which the notification
    /// routes in the run's settings name: `run.started`, `run.completed`,
    /// `run.failed`.
    event_name:  &'static str,
    result:      Option<String>,
    duration_ms: Option<u64>,
}

#[derive(Debug, Clone)]
struct SlackLifecyclePullRequest {
    number: u64,
    title:  Option<String>,
    url:    Option<String>,
}

/// A question posted to Slack: the message, and the question's text for
/// the update that closes it.
#[derive(Debug, Clone)]
struct SlackPostedQuestion {
    message: SlackPostedMessage,
    text:    String,
}

#[derive(Debug, Clone)]
struct SlackConnectionRuntimeState {
    status:            IntegrationConnectionState,
    last_connected_at: Option<DateTime<Utc>>,
    last_error:        Option<String>,
}

impl Default for SlackConnectionRuntimeState {
    fn default() -> Self {
        Self {
            status:            IntegrationConnectionState::Connecting,
            last_connected_at: None,
            last_error:        None,
        }
    }
}

fn sanitize_integration_error(error: &str) -> String {
    const MAX_ERROR_CHARS: usize = 240;
    let sanitized = error.replace(['\r', '\n'], " ");
    sanitized.chars().take(MAX_ERROR_CHARS).collect()
}

#[derive(Clone)]
pub(super) struct SlackService {
    pub(super) client:          SlackClient,
    pub(super) app_token:       String,
    pub(super) default_channel: Option<String>,
    posted_messages:            Arc<Mutex<HashMap<(RunId, String), SlackPostedQuestion>>>,
    pub(super) thread_registry: Arc<ThreadRegistry>,
    connection:                 Arc<Mutex<SlackConnectionRuntimeState>>,
}

impl SlackService {
    /// Post the ONE aggregated automation-breaker pause message
    /// (fabro-3d97, fork).
    pub(crate) async fn post_breaker_message(
        &self,
        channel: &str,
        blocks: &[serde_json::Value],
    ) -> Result<(), SlackApiError> {
        self.client
            .post_message(channel, blocks, None)
            .await
            .map(|_| ())
    }

    pub(super) fn new(
        bot_token: String,
        app_token: String,
        default_channel: Option<String>,
    ) -> Self {
        Self {
            client: SlackClient::new(bot_token),
            app_token,
            default_channel,
            posted_messages: Arc::new(Mutex::new(HashMap::new())),
            thread_registry: Arc::new(ThreadRegistry::new()),
            connection: Arc::new(Mutex::new(SlackConnectionRuntimeState::default())),
        }
    }

    pub(super) fn connection_status(&self) -> IntegrationConnectionStatus {
        let state = self
            .connection
            .lock()
            .expect("slack connection state lock poisoned")
            .clone();
        IntegrationConnectionStatus {
            kind:              IntegrationConnectionKind::SocketMode,
            status:            state.status,
            last_connected_at: state.last_connected_at,
            last_error:        state.last_error,
        }
    }

    pub(super) fn status_sink(&self) -> slack_connection::ConnectionStatusSink {
        let connection = Arc::clone(&self.connection);
        Arc::new(move |update| {
            let mut state = connection
                .lock()
                .expect("slack connection state lock poisoned");
            match update {
                slack_connection::ConnectionStatusUpdate::Connecting => {
                    state.status = IntegrationConnectionState::Connecting;
                    state.last_error = None;
                }
                slack_connection::ConnectionStatusUpdate::Connected => {
                    state.status = IntegrationConnectionState::Connected;
                    state.last_connected_at = Some(Utc::now());
                    state.last_error = None;
                }
                slack_connection::ConnectionStatusUpdate::Error(error) => {
                    state.status = IntegrationConnectionState::Error;
                    state.last_error = Some(sanitize_integration_error(&error));
                }
            }
        })
    }

    /// What the run's stream says since the last look: a question asked,
    /// answered or expired, and the lifecycle transitions the notification
    /// routes name.
    pub(super) async fn observe(&self, state: &AppState, run_id: RunId, items: &[RunStreamItem]) {
        let run_web_url = state.run_web_url(&run_id);
        for item in items {
            match item.kind {
                RunStreamItemKind::Platform => {
                    let Some(record) = super::platform_record_of(item) else {
                        continue;
                    };
                    match record {
                        PlatformRecord::InterviewAnswered(answered) => {
                            self.finish_interview(
                                run_id,
                                &answered.question,
                                answered.text.as_deref().unwrap_or_default(),
                                answered.answer.as_deref().unwrap_or("Answered"),
                            )
                            .await;
                        }
                        PlatformRecord::RunLifecycle(lifecycle) => {
                            if let Some(details) = slack_lifecycle_details(run_id, &lifecycle) {
                                self.handle_lifecycle(
                                    state,
                                    run_id,
                                    &details,
                                    run_web_url.as_deref(),
                                )
                                .await;
                            }
                        }
                        _ => {}
                    }
                }
                RunStreamItemKind::Petri => {
                    let Some(parsed) = super::petri_parsed(item) else {
                        continue;
                    };
                    match parsed.get("kind").and_then(serde_json::Value::as_str) {
                        Some("question") => {
                            if let Some(question_id) = parsed
                                .get("question")
                                .and_then(|question| question.get("id"))
                                .and_then(serde_json::Value::as_str)
                            {
                                self.post_question(
                                    state,
                                    run_id,
                                    question_id,
                                    run_web_url.as_deref(),
                                )
                                .await;
                            }
                        }
                        Some("question_expired") => {
                            if let Some(question_id) =
                                parsed.get("question").and_then(serde_json::Value::as_str)
                            {
                                let text = self.posted_question_text(run_id, question_id);
                                self.finish_interview(run_id, question_id, &text, "Timed out")
                                    .await;
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    /// Post a pending question to the default channel, once.
    async fn post_question(
        &self,
        state: &AppState,
        run_id: RunId,
        question_id: &str,
        run_web_url: Option<&str>,
    ) {
        let Some(default_channel) = self.default_channel.as_deref() else {
            return;
        };
        let key = (run_id, question_id.to_string());
        if self
            .posted_messages
            .lock()
            .expect("slack posted messages lock poisoned")
            .contains_key(&key)
        {
            return;
        }
        let projection = match run_records::projection(state, run_id).await {
            Ok(Some(projection)) => projection,
            Ok(None) => return,
            Err(err) => {
                warn!(run_id = %run_id, error = %err, "Skipping Slack question: the run's projection could not be loaded");
                return;
            }
        };
        let Some(pending) = projection.pending_interviews.get(question_id) else {
            return;
        };
        let question = super::runtime_question_from_interview_record(&pending.question);
        let blocks = slack_blocks::question_to_blocks(
            &run_id.to_string(),
            question_id,
            &question,
            run_web_url,
        );
        if let Ok(posted) = self
            .client
            .post_message(default_channel, &blocks, None)
            .await
        {
            if question.allow_freeform || question.question_type == QuestionType::Freeform {
                self.thread_registry
                    .register(&posted.ts, &run_id.to_string(), question_id);
            }
            self.posted_messages
                .lock()
                .expect("slack posted messages lock poisoned")
                .insert(key, SlackPostedQuestion {
                    message: posted,
                    text:    pending.question.text.clone(),
                });
        }
    }

    fn posted_question_text(&self, run_id: RunId, question_id: &str) -> String {
        self.posted_messages
            .lock()
            .expect("slack posted messages lock poisoned")
            .get(&(run_id, question_id.to_string()))
            .map(|posted| posted.text.clone())
            .unwrap_or_default()
    }

    async fn handle_lifecycle(
        &self,
        state: &AppState,
        run_id: RunId,
        details: &SlackLifecycleDetails,
        run_web_url: Option<&str>,
    ) {
        let event_name = details.event_name;
        let projection = match run_records::projection(state, run_id).await {
            Ok(Some(projection)) => projection,
            Ok(None) => {
                warn!(
                    run_id = %run_id,
                    event = event_name,
                    "Skipping Slack lifecycle notification because run projection is missing"
                );
                return;
            }
            Err(err) => {
                warn!(
                    run_id = %run_id,
                    event = event_name,
                    error = %err,
                    "Skipping Slack lifecycle notification because run projection could not be loaded"
                );
                return;
            }
        };

        // Filter routes first; bail out before any further work if none match.
        let mut routes: Vec<_> = projection
            .spec
            .settings
            .run
            .notifications
            .iter()
            .filter(|(_, route)| {
                route.enabled
                    && route.provider.as_deref() == Some("slack")
                    && route.events.iter().any(|event| event == event_name)
            })
            .collect();
        if routes.is_empty() {
            return;
        }
        routes.sort_by_key(|(route_name, _)| *route_name);

        // A notification is sent once per route and event: the `notification.sent`
        // record is the memory that survives a restart.
        let sent = match state
            .stores
            .run_summaries
            .platform_records()
            .read_kind(&run_id, PlatformRecordKind::NotificationSent)
            .await
        {
            Ok(records) => records
                .into_iter()
                .filter_map(|stored| match stored.record {
                    PlatformRecord::NotificationSent(record) => Some((record.route, record.event)),
                    _ => None,
                })
                .collect::<HashSet<_>>(),
            Err(err) => {
                warn!(run_id = %run_id, error = %err, "Skipping Slack lifecycle notification: sent notifications could not be read");
                return;
            }
        };

        let workflow_label = slack_lifecycle_workflow_label(projection.as_ref(), None, event_name);
        let pull_request = projection
            .pull_request
            .as_ref()
            .map(slack_lifecycle_pull_request_from_link);
        let run_id_text = run_id.to_string();
        let run_url = run_web_url.or(projection.web_url.as_deref());
        let pull_request_blocks =
            pull_request
                .as_ref()
                .map(|pull_request| slack_blocks::RunLifecyclePullRequest {
                    number: pull_request.number,
                    title:  pull_request.title.as_deref(),
                    url:    pull_request.url.as_deref(),
                });
        let blocks =
            slack_blocks::run_lifecycle_blocks(details.kind, &slack_blocks::RunLifecycleBlocks {
                run_id: &run_id_text,
                run_url,
                workflow_label: &workflow_label,
                run_title: &slack_lifecycle_run_title(&projection),
                result: details.result.as_deref(),
                duration_ms: details.duration_ms,
                pull_request: pull_request_blocks,
            });

        let blocks = &blocks;
        let posts = routes.into_iter().filter_map(|(route_name, route)| {
            if sent.contains(&(route_name.clone(), event_name.to_string())) {
                return None;
            }
            let channel =
                resolve_slack_lifecycle_route_channel(run_id, route_name, route, event_name)?;
            Some(async move {
                match self.client.post_message(&channel, blocks, None).await {
                    Ok(posted) => {
                        let record = PlatformRecord::NotificationSent(NotificationSentRecord {
                            route:      route_name.clone(),
                            event:      event_name.to_string(),
                            channel:    Some(posted.channel_id.clone()),
                            thread:     None,
                            message_id: Some(posted.ts.clone()),
                            question:   None,
                            operation:  None,
                        });
                        if let Err(err) = run_records::append(state, run_id, record).await {
                            warn!(run_id = %run_id, error = %err, "the Slack notification was sent but not recorded");
                        }
                    }
                    Err(err) => {
                        warn!(
                            run_id = %run_id,
                            event = event_name,
                            notification_route = route_name.as_str(),
                            error = %err,
                            "Failed to post Slack lifecycle notification"
                        );
                    }
                }
            })
        });
        join_all(posts).await;
    }

    async fn finish_interview(
        &self,
        run_id: RunId,
        qid: &str,
        question_text: &str,
        answer_text: &str,
    ) {
        let key = (run_id, qid.to_string());
        let posted = self
            .posted_messages
            .lock()
            .expect("slack posted messages lock poisoned")
            .remove(&key);
        let Some(posted) = posted else {
            return;
        };
        let question_text = if question_text.is_empty() {
            posted.text.as_str()
        } else {
            question_text
        };

        self.thread_registry.remove(&posted.message.ts);
        let blocks = slack_blocks::answered_blocks(question_text, answer_text);
        let _ = self
            .client
            .update_message(&posted.message.channel_id, &posted.message.ts, &blocks)
            .await;
    }

    pub(super) async fn submit_answer(
        &self,
        state: Arc<AppState>,
        submission: SlackAnswerSubmission,
    ) {
        let Ok(run_id) = RunId::from_str(&submission.run_id) else {
            return;
        };

        let Ok(pending) =
            super::load_pending_interview(state.as_ref(), run_id, &submission.qid).await
        else {
            return;
        };
        let answer_submission = AnswerSubmission::new(submission.answer, submission.actor);
        let _ = super::submit_pending_interview_answer(state.as_ref(), &pending, answer_submission)
            .await;
    }
}

fn slack_lifecycle_details(
    run_id: RunId,
    record: &RunLifecycleRecord,
) -> Option<SlackLifecycleDetails> {
    match record.transition {
        RunLifecycleKind::Running => Some(SlackLifecycleDetails {
            kind:        slack_blocks::RunLifecycleKind::Started,
            event_name:  "run.started",
            result:      None,
            duration_ms: None,
        }),
        RunLifecycleKind::Succeeded => Some(SlackLifecycleDetails {
            kind:        slack_blocks::RunLifecycleKind::Completed,
            event_name:  "run.completed",
            result:      Some(match record.status {
                Some(RunStatus::Succeeded { reason }) => reason.to_string(),
                _ => "completed".to_string(),
            }),
            duration_ms: None,
        }),
        RunLifecycleKind::Failed | RunLifecycleKind::Dead => Some(SlackLifecycleDetails {
            kind:        slack_blocks::RunLifecycleKind::Failed,
            event_name:  "run.failed",
            result:      Some(slack_lifecycle_failed_result(run_id, record)),
            duration_ms: None,
        }),
        _ => None,
    }
}

pub(super) fn slack_lifecycle_failed_result(run_id: RunId, record: &RunLifecycleRecord) -> String {
    let reason = match record.status {
        Some(RunStatus::Failed { reason }) => reason.to_string(),
        Some(RunStatus::Dead) => "dead".to_string(),
        _ => "failed".to_string(),
    };
    let mut text = match record.reason.as_deref().map(str::trim) {
        Some(message) if !message.is_empty() => format!("{reason} — {message}"),
        _ => reason,
    };
    // A quota-park soft stop (ADR-0021: SoftStop + transient-infra + the
    // window reset prose in the message) is recoverable by hand: make the
    // recovery path copy-pasteable instead of leaving the operator to
    // derive it from event forensics.
    if matches!(
        record.status,
        Some(RunStatus::Failed {
            reason: FailureReason::SoftStop,
        })
    ) {
        text = format!(
            "{text} — recovery: fabro rewind {run_id} re-enters the run at the window reset"
        );
    }
    text
}
/// The run's own title for the lifecycle notification's bold line
/// (ADR-0030): agent-refined for claimed seeds, the inferred goal title
/// otherwise — never blank.
fn slack_lifecycle_run_title(projection: &std::sync::Arc<fabro_types::RunProjection>) -> String {
    projection.title().into_owned()
}

fn slack_lifecycle_workflow_label(
    projection: &fabro_store::RunProjection,
    started_event_name: Option<&str>,
    event_name: &str,
) -> String {
    [
        projection.spec.workflow_name(),
        projection.spec.workflow_slug(),
        projection.spec.graph_name(),
        started_event_name,
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .find(|value| !value.is_empty())
    .unwrap_or(event_name)
    .to_string()
}

fn slack_lifecycle_pull_request_from_link(link: &PullRequestLink) -> SlackLifecyclePullRequest {
    SlackLifecyclePullRequest {
        number: link.number,
        title:  None,
        url:    Some(link.html_url()),
    }
}

fn resolve_slack_lifecycle_route_channel(
    run_id: RunId,
    route_name: &str,
    route: &NotificationRouteSettings,
    event_name: &str,
) -> Option<String> {
    let Some(channel) = route
        .slack
        .as_ref()
        .and_then(|slack| slack.channel.as_ref())
    else {
        warn!(
            run_id = %run_id,
            notification_route = route_name,
            event = event_name,
            "Skipping Slack lifecycle notification route without channel"
        );
        return None;
    };

    // `{{ vars.* }}` is substituted at run creation, so the channel is literal
    // here; anything still unresolved skips the route rather than sending to a
    // half-rendered channel name.
    let resolved = match channel.resolve_with(&mut fabro_types::settings::ResolveCtx::new()) {
        Ok(resolved) => resolved,
        Err(err) => {
            warn!(
                run_id = %run_id,
                notification_route = route_name,
                event = event_name,
                error = %err,
                "Skipping Slack lifecycle notification route with unresolved channel"
            );
            return None;
        }
    };
    if resolved.trim().is_empty() {
        warn!(
            run_id = %run_id,
            notification_route = route_name,
            event = event_name,
            "Skipping Slack lifecycle notification route with empty channel"
        );
        return None;
    }
    Some(resolved)
}
