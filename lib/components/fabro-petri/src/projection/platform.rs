//! The platform records folded into the view: the run's creation, its
//! lifecycle, its title and parent, the branch and identity the first
//! checkpoint recorded, every checkpoint and artifact, the run's diff, and
//! the pull request (VIEWS.md "Run", "Checkpoints", "Artifacts", "Pull
//! request").

use chrono::{DateTime, Utc};
use fabro_store::platform_records::{
    OperatorQuestionAskedRecord, PlatformRecord, RunLifecycleKind, RunLifecycleRecord,
    StoredPlatformRecord,
};
use fabro_types::{
    CheckpointRecord as ViewCheckpoint, Conclusion, FailureCategory, FailureDetail, FailureReason,
    InterviewOption, InterviewQuestionRecord, OrchestrationField, PendingInterviewRecord,
    PullRequestCreation, PullRequestCreationStatus, PullRequestLink, PullRequestState,
    QuestionType, RunApproval, RunApprovalState, RunArtifact, RunControlAction, RunDiff,
    RunFailure, RunProjection, RunSandbox, RunStatus, StageObservation, StageOutcome,
    format_blob_ref,
};
use tracing::debug;

use super::sandbox::sandbox_plan;
use super::{FiringKey, FoldState, RunView, apply_status, millis, settle_control, touch};

impl RunView {
    pub(super) fn fold_platform(&mut self, stored: &StoredPlatformRecord, stream_seq: u64) {
        let at = millis(stored.recorded_at);
        if let PlatformRecord::RunCreated(created) = &stored.record {
            let title = created
                .title
                .clone()
                .unwrap_or_else(|| fabro_types::infer_run_title(created.spec.graph.goal()));
            let mut projection = RunProjection::new(title, created.spec.clone(), at);
            projection.parent_id = created.parent_id;
            projection.retried_from = created.retried_from;
            projection.web_url.clone_from(&created.web_url);
            projection.sandbox = Some(RunSandbox::planned(sandbox_plan(
                &projection.spec.settings.run.environment,
            )));
            self.projection = Some(projection);
            return;
        }
        let Some(projection) = self.projection.as_mut() else {
            debug!(
                seq = stored.seq,
                kind = %stored.record.kind(),
                "platform record before run.created; not folded"
            );
            return;
        };
        touch(projection, at);
        match &stored.record {
            PlatformRecord::RunLifecycle(record) => {
                fold_lifecycle(&mut self.state, projection, record, at);
            }
            PlatformRecord::RunTitle(record) => projection.title.clone_from(&record.title),
            PlatformRecord::RunParent(record) => projection.parent_id = record.parent_id,
            PlatformRecord::RunArchived => projection.archived_at = Some(at),
            PlatformRecord::RunUnarchived => projection.archived_at = None,
            PlatformRecord::RunSuperseded(record) => {
                projection.superseded_by = Some(record.new_run_id);
            }
            PlatformRecord::RunCreated(_)
            | PlatformRecord::RunNotice(_)
            | PlatformRecord::NotificationSent(_)
            | PlatformRecord::RunPaired(_)
            | PlatformRecord::RunBranchPublished(_)
            | PlatformRecord::RunBranchPushed(_)
            | PlatformRecord::SessionCapability(_) => {}
            // Who answered a question, beside the answer itself. A gate
            // question is closed by Petri's own answer record; a
            // tool-asked operator question (denkhaus/work#2054) has no
            // Petri record, so this record is what closes it on the
            // pending surface — the state's `operator_questions` set
            // tells the two apart.
            PlatformRecord::InterviewAnswered(record) => {
                if self
                    .state
                    .operator_questions
                    .remove(record.question.as_str())
                {
                    projection.pending_interviews.remove(&record.question);
                }
            }
            // A question a run's agent asked its operator through the
            // `fabro_ask_operator` tool (denkhaus/work#2054): the record
            // IS the question's record. It surfaces on the pending
            // interview surface — the board's dock renders it and the
            // answer door serves it — WITHOUT the run freezing as
            // `human_needed`: the asking agent stage is still running,
            // waiting on the tool result; the question is one fine-detail
            // fork inside a live turn, not a gate the run waits behind.
            PlatformRecord::OperatorQuestionAsked(record) => {
                self.state
                    .operator_questions
                    .insert(record.question_id.clone());
                projection.pending_interviews.insert(
                    record.question_id.clone(),
                    PendingInterviewRecord {
                        question:   operator_question_record(record),
                        started_at: chrono::DateTime::from_timestamp_millis(
                            stored.recorded_at.cast_signed(),
                        )
                        .unwrap_or_default(),
                    },
                );
            }
            // The tool's timeout fallback closed an operator question
            // without an answer: it leaves the pending surface. The run
            // never froze for it, so there is no status to resume.
            PlatformRecord::OperatorQuestionClosed(record) => {
                self.state.operator_questions.remove(&record.question_id);
                projection.pending_interviews.remove(&record.question_id);
            }
            PlatformRecord::WorkClaimed(record) => {
                projection.current_work_item = Some(record.item_key.clone());
            }
            PlatformRecord::WorkReleased(_) => {
                projection.current_work_item = None;
            }
            PlatformRecord::WorkLanded(_) => {
                // Merge-complete also ends the run's claim (work#1128):
                // the land folds like the release — the item leaves the
                // run's current-work-item slot.
                projection.current_work_item = None;
            }
            PlatformRecord::RunBranch(record) => {
                self.state.run_branch.clone_from(&record.run_branch);
                self.state.base_sha.clone_from(&record.base_sha);
                if let Some(start) = projection.start.as_mut() {
                    start.run_branch.clone_from(&record.run_branch);
                    start.base_sha.clone_from(&record.base_sha);
                }
            }
            PlatformRecord::GitIdentity(record) => {
                projection.git_identity = Some(record.identity.clone());
            }
            PlatformRecord::Checkpoint(record) => {
                self.state.checkpoints = self.state.checkpoints.saturating_add(1);
                let stage = self
                    .state
                    .stages
                    .get(&FiringKey::new(record.execution, record.firing));
                let current_node = stage.map_or_else(String::new, |stage| stage.node_name.clone());
                let stage_id = stage
                    .filter(|stage| stage.shown)
                    .map(|stage| stage.stage_id.clone());
                let checkpoint = fabro_types::Checkpoint {
                    timestamp:      at,
                    current_node:   current_node.clone(),
                    git_commit_sha: record.git_commit_sha.clone(),
                };
                // The patch stays in the blob table; the view carries its
                // reference for a reader to resolve.
                let patch = record.patch_blob.as_ref().map(format_blob_ref);
                if let Some(stage) = stage_id.and_then(|stage_id| projection.stage_mut(&stage_id)) {
                    if patch.is_some() {
                        stage.diff.clone_from(&patch);
                    }
                }
                projection.checkpoints.push(ViewCheckpoint {
                    seq: u32::try_from(stream_seq).unwrap_or(u32::MAX),
                    checkpoint,
                    diff: RunDiff {
                        patch,
                        summary: record.diff_summary,
                    },
                });
            }
            PlatformRecord::ArtifactCollected(record) => {
                let stage = self
                    .state
                    .stages
                    .get(&FiringKey::new(record.execution, record.firing));
                let Some(stage_id) = stage.map(|stage| stage.stage_id.clone()) else {
                    debug!(
                        seq = stored.seq,
                        path = record.path,
                        "artifact record for an unknown firing; not folded"
                    );
                    return;
                };
                projection.artifacts.push(RunArtifact {
                    stage_id,
                    retry: record.attempt,
                    relative_path: record.path.clone(),
                    size: record.bytes,
                    blob: record.blob,
                });
            }
            PlatformRecord::ObservationRecorded(record) => {
                // ADR-0038: the entry folds onto the stage its recording
                // session ran under; `seq` is the identity the link seam
                // (stage 3) references. An unknown firing keeps the record
                // in the stream but out of the view, like an artifact.
                let stage = self
                    .state
                    .stages
                    .get(&FiringKey::new(record.execution, record.firing));
                let Some(stage_id) = stage.map(|stage| stage.stage_id.clone()) else {
                    debug!(
                        seq = stored.seq,
                        "observation record for an unknown firing; not folded"
                    );
                    return;
                };
                if let Some(stage) = projection.stage_mut(&stage_id) {
                    stage.observations.push(StageObservation {
                        seq:      stored.seq,
                        category: record.category,
                        text:     record.text.clone(),
                    });
                }
            }
            PlatformRecord::RunOrchestration(record) => {
                // ADR-0039 orchestration field: one writer per field —
                // the adjudicator names `merge`, the merger names
                // `closable`. The stream is `seq`-ordered, so a later
                // record for the same field transitions the run
                // (parked → enabled) by simply overwriting the fold.
                match record.field {
                    OrchestrationField::Merge => projection.merge = Some(record.verdict),
                    OrchestrationField::Closable => projection.closable = Some(record.verdict),
                }
            }
            PlatformRecord::RunDiff(record) => {
                let diff = RunDiff {
                    patch:   record.patch_blob.as_ref().map(format_blob_ref),
                    summary: record.diff_summary,
                };
                if let Some(conclusion) = projection.conclusion.as_mut() {
                    conclusion.diff = diff.clone();
                }
                self.state.run_diff = Some(diff);
            }
            PlatformRecord::PullRequestRequested(record) => {
                projection.pull_request_creation = Some(PullRequestCreation {
                    id:           record.creation_id,
                    status:       PullRequestCreationStatus::Pending,
                    model:        record.model.clone(),
                    force:        record.force,
                    requested_at: at,
                    updated_at:   at,
                    pull_request: None,
                    error:        None,
                });
            }
            PlatformRecord::PullRequestCreated(record) => {
                let link = PullRequestLink {
                    owner:            record.owner.clone(),
                    repo:             record.repo.clone(),
                    number:           record.number,
                    // A fresh PR's outcome is unknown to the platform;
                    // the merged/closed records name it when it settles
                    // (denkhaus/work#1173).
                    state:            None,
                    merge_commit_sha: None,
                };
                projection.pull_request = Some(link.clone());
                if let Some(creation) = projection
                    .pull_request_creation
                    .as_mut()
                    .filter(|creation| creation.is_pending())
                {
                    creation.succeed(link, at);
                }
            }
            PlatformRecord::PullRequestFailed(record) => {
                if let Some(creation) =
                    projection
                        .pull_request_creation
                        .as_mut()
                        .filter(|creation| {
                            creation.is_pending()
                                && record
                                    .creation_id
                                    .is_none_or(|creation_id| creation_id == creation.id)
                        })
                {
                    creation.fail(record.error.clone(), at);
                    // Fork seam (fabro-6655): a publish failure trailing the
                    // conclusion re-classifies the green run as
                    // PublishBlocked (records can arrive after the finish).
                    super::fork_taxonomy::reclassify_publish_blocked(projection, at);
                }
            }
            PlatformRecord::PullRequestLinked(record) => {
                let link = record.link();
                projection.pull_request = Some(link.clone());
                if let Some(creation) = projection
                    .pull_request_creation
                    .as_mut()
                    .filter(|creation| creation.is_pending())
                {
                    creation.succeed(link, at);
                }
            }
            PlatformRecord::PullRequestUnlinked(_) => {
                projection.pull_request = None;
                projection.pull_request_creation = None;
            }
            // #1299 disk clock (work#168's decided design): the retention
            // arm reaped the run's sandbox — the resources are gone, every
            // run record stays. The fold clears the instance's retained
            // flag: the cursor the reap candidates read.
            PlatformRecord::SandboxReaped(_) => {
                if let Some(sandbox) = projection.sandbox.as_mut() {
                    sandbox.set_retained(false);
                }
            }
            // The PR outcome settles on the stored link
            // (denkhaus/work#1173): the run list projection carries it
            // for the board's PR state chip. A state record ahead of any
            // link stays unfolded — there is nothing to colour. A
            // writer-observed merge commit SHA lands beside the state
            // (denkhaus/work#1933): the files-fallback door resolves a
            // deleted branch through the merge commit's second parent.
            // A record without a sha never clears one already stored.
            PlatformRecord::PullRequestMerged(record) => {
                if let Some(link) = projection.pull_request.as_mut() {
                    link.state = Some(PullRequestState::Merged);
                    if record.merge_commit_sha.is_some() {
                        link.merge_commit_sha.clone_from(&record.merge_commit_sha);
                    }
                }
            }
            PlatformRecord::PullRequestClosed => {
                if let Some(link) = projection.pull_request.as_mut() {
                    link.state = Some(PullRequestState::Closed);
                }
            }
        }
    }
}

fn fold_lifecycle(
    state: &mut FoldState,
    projection: &mut RunProjection,
    record: &RunLifecycleRecord,
    at: DateTime<Utc>,
) {
    use RunLifecycleKind as Kind;
    match record.transition {
        Kind::Submitted => apply_status(state, projection, RunStatus::Submitted, at),
        Kind::StartRequested => {}
        Kind::Unpaused => {
            apply_status(state, projection, projection.status.unpaused(), at);
            settle_control(projection, RunControlAction::Unpause);
        }
        Kind::Pending => {
            if let Some(status) = record.status {
                apply_status(state, projection, status, at);
            }
            projection.approval = Some(RunApproval {
                state:         RunApprovalState::Pending,
                requested_at:  at,
                decided_at:    None,
                denial_reason: None,
            });
        }
        Kind::Approved => {
            if let Some(approval) = projection.approval.as_mut() {
                approval.state = RunApprovalState::Approved;
                approval.decided_at = Some(at);
            }
        }
        Kind::Denied => {
            if let Some(approval) = projection.approval.as_mut() {
                approval.state = RunApprovalState::Denied;
                approval.decided_at = Some(at);
                approval.denial_reason.clone_from(&record.reason);
            }
            apply_status(
                state,
                projection,
                RunStatus::Failed {
                    reason: FailureReason::ApprovalDenied,
                },
                at,
            );
        }
        Kind::Runnable => {
            // A run left in flight by a restart goes back to the queue: the
            // resume's `runnable` steps back from wherever the run stood.
            let in_flight = matches!(
                projection.status,
                RunStatus::Starting
                    | RunStatus::Running
                    | RunStatus::Blocked { .. }
                    | RunStatus::Paused { .. }
            );
            if in_flight && record.status == Some(RunStatus::Runnable) {
                projection.status = RunStatus::Runnable;
                projection.status_updated_at = at;
            } else if let Some(status) = record.status {
                apply_status(state, projection, status, at);
            }
        }
        Kind::Blocked => {
            // A block that lands while the run is paused waits behind the
            // pause: the unpause restores it.
            match (projection.status, record.status) {
                (RunStatus::Paused { .. }, Some(RunStatus::Blocked { blocked_reason })) => {
                    apply_status(
                        state,
                        projection,
                        RunStatus::Paused {
                            prior_block: Some(blocked_reason),
                        },
                        at,
                    );
                }
                (_, Some(status)) => apply_status(state, projection, status, at),
                (_, None) => {}
            }
        }
        Kind::Unblocked => {
            let status = match projection.status {
                RunStatus::Paused { .. } => RunStatus::Paused { prior_block: None },
                _ => record.status.unwrap_or(RunStatus::Running),
            };
            apply_status(state, projection, status, at);
        }
        Kind::Starting | Kind::Running | Kind::Removing | Kind::Dead => {
            if let Some(status) = record.status {
                apply_status(state, projection, status, at);
            }
        }
        Kind::Paused => {
            apply_status(state, projection, projection.status.paused(), at);
            settle_control(projection, RunControlAction::Pause);
        }
        Kind::Succeeded | Kind::Failed => {
            if let Some(status) = record.status {
                apply_status(state, projection, status, at);
            }
            projection.pending_control = None;
            if projection.conclusion.is_none() {
                let (outcome, failure) = match record.status {
                    Some(RunStatus::Failed { reason }) => (
                        StageOutcome::Failed {
                            retry_requested: false,
                        },
                        Some(RunFailure {
                            reason,
                            detail: FailureDetail::new(
                                record
                                    .reason
                                    .clone()
                                    .unwrap_or_else(|| "the run failed".to_string()),
                                FailureCategory::Deterministic,
                            ),
                        }),
                    ),
                    _ => (StageOutcome::Succeeded, None),
                };
                projection.conclusion = Some(Conclusion::outcome_only(at, outcome, failure));
            }
        }
        Kind::CancelRequested => projection.pending_control = Some(RunControlAction::Cancel),
        Kind::PauseRequested => projection.pending_control = Some(RunControlAction::Pause),
        Kind::UnpauseRequested => projection.pending_control = Some(RunControlAction::Unpause),
    }
}

/// An operator question as the pending-interview surface shows it: the
/// same interview record shape a gate question folds into, with a choice
/// question a `multiple_choice` and a freeform question a `freeform`,
/// both freeform-answerable (the tool's answer is the chosen key or the
/// text), no review target, and the asking stage's label or `operator`
/// as the display stage.
fn operator_question_record(record: &OperatorQuestionAskedRecord) -> InterviewQuestionRecord {
    InterviewQuestionRecord {
        id:              record.question_id.clone(),
        text:            record.question.clone(),
        stage:           record
            .stage
            .clone()
            .unwrap_or_else(|| "operator".to_string()),
        question_type:   if record.options.is_empty() {
            QuestionType::Freeform
        } else {
            QuestionType::MultipleChoice
        },
        options:         record
            .options
            .iter()
            .map(|option| InterviewOption {
                key:         option.key.clone(),
                label:       option.label.clone(),
                description: option.description.clone(),
                preview:     None,
            })
            .collect(),
        allow_freeform:  true,
        timeout_seconds: Some(record.timeout_seconds as f64),
        context_display: record.context.clone(),
        review_target:   None,
    }
}

#[cfg(test)]
mod tests {
    use fabro_store::platform_records::{
        PullRequestCreatedRecord, PullRequestLinkedRecord, PullRequestMergedRecord,
        RunCreatedRecord,
    };
    use fabro_types::test_support as types_support;

    use super::*;

    fn stored(seq: u64, record: PlatformRecord) -> StoredPlatformRecord {
        StoredPlatformRecord {
            seq,
            recorded_at: seq * 1_000,
            record,
            position: None,
        }
    }

    /// A view whose run was created and now carries PR #7.
    fn view_with_pull_request() -> RunView {
        let mut view = RunView::new();
        view.fold_platform(
            &stored(
                1,
                PlatformRecord::RunCreated(RunCreatedRecord {
                    spec:         types_support::test_run_spec(),
                    title:        None,
                    parent_id:    None,
                    retried_from: None,
                    web_url:      None,
                }),
            ),
            1,
        );
        view.fold_platform(
            &stored(
                2,
                PlatformRecord::PullRequestCreated(PullRequestCreatedRecord {
                    number:    7,
                    owner:     "acme".to_string(),
                    repo:      "widgets".to_string(),
                    html_url:  "https://github.com/acme/widgets/pull/7".to_string(),
                    head_sha:  None,
                    draft:     false,
                    operation: None,
                }),
            ),
            2,
        );
        view
    }

    #[test]
    fn sandbox_reaped_clears_the_instance_retained_flag() {
        // work#1299 disk clock: the reap arm's record must fold the
        // cursor the candidate filter reads — otherwise the arm would
        // re-reap an already-reaped sandbox every tick.
        use fabro_store::platform_records::{SandboxReapReason, SandboxReapedRecord};

        use super::super::FoldState;
        let mut view = RunView {
            projection: Some(RunProjection::new(
                "reap fold".to_string(),
                types_support::test_run_spec(),
                Utc::now(),
            )),
            state:      FoldState::default(),
        };
        let projection = view.projection.as_mut().expect("the seeded view");
        projection.sandbox = Some(fabro_types::RunSandbox::ready(
            fabro_types::RunSandboxPlan {
                provider: fabro_types::SandboxProviderKind::DOCKER,
                image:    None,
                snapshot: None,
            },
            fabro_types::RunSandboxInstance {
                provider:          fabro_types::SandboxProviderKind::DOCKER,
                image:             None,
                snapshot:          None,
                runtime:           fabro_types::RunSandboxRuntime {
                    id:                "petri-env-fold".to_string(),
                    working_directory: "/workspace".to_string(),
                    repo_cloned:       None,
                    clone_origin_url:  None,
                    clone_branch:      None,
                    workspace_root:    None,
                    repos_root:        None,
                    primary_repo_link: None,
                    primary_repo_path: None,
                },
                ready_duration_ms: None,
                retained:          Some(true),
            },
        ));

        view.fold_platform(
            &stored(
                2,
                PlatformRecord::SandboxReaped(SandboxReapedRecord {
                    provider:    fabro_types::SandboxProviderKind::DOCKER,
                    provider_id: "petri-env-fold".to_string(),
                    reason:      SandboxReapReason::TerminalAge,
                }),
            ),
            2,
        );

        let retained = view
            .projection
            .as_ref()
            .and_then(|projection| projection.sandbox.as_ref())
            .and_then(fabro_types::RunSandbox::instance)
            .and_then(|instance| instance.retained);
        assert_eq!(retained, Some(false), "sandbox.reaped folds retained=false");
    }

    #[test]
    fn merged_and_closed_records_settle_the_link_state() {
        let mut view = view_with_pull_request();
        view.fold_platform(
            &stored(
                3,
                PlatformRecord::PullRequestMerged(PullRequestMergedRecord::default()),
            ),
            3,
        );
        let merged = view.projection().unwrap().pull_request.clone().unwrap();
        assert_eq!(merged.state, Some(PullRequestState::Merged));
        assert_eq!(merged.merge_commit_sha, None);
        view.fold_platform(&stored(4, PlatformRecord::PullRequestClosed), 4);
        assert_eq!(
            view.projection()
                .unwrap()
                .pull_request
                .as_ref()
                .unwrap()
                .state,
            Some(PullRequestState::Closed)
        );
    }

    #[test]
    fn a_merged_record_s_merge_commit_sha_lands_on_the_link() {
        let mut view = view_with_pull_request();
        let sha = "1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b";
        view.fold_platform(
            &stored(
                3,
                PlatformRecord::PullRequestMerged(PullRequestMergedRecord {
                    merge_commit_sha: Some(sha.to_string()),
                }),
            ),
            3,
        );
        let link = view.projection().unwrap().pull_request.clone().unwrap();
        assert_eq!(link.state, Some(PullRequestState::Merged));
        assert_eq!(link.merge_commit_sha.as_deref(), Some(sha));
    }

    #[test]
    fn a_merged_record_without_a_sha_keeps_a_stored_one() {
        let mut view = view_with_pull_request();
        let sha = "1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b";
        view.fold_platform(
            &stored(
                3,
                PlatformRecord::PullRequestMerged(PullRequestMergedRecord {
                    merge_commit_sha: Some(sha.to_string()),
                }),
            ),
            3,
        );
        view.fold_platform(
            &stored(
                4,
                PlatformRecord::PullRequestMerged(PullRequestMergedRecord::default()),
            ),
            4,
        );
        let link = view.projection().unwrap().pull_request.clone().unwrap();
        assert_eq!(
            link.merge_commit_sha.as_deref(),
            Some(sha),
            "a sha-less merged record never regresses a stored sha"
        );
    }

    #[test]
    fn a_created_link_starts_without_a_state() {
        let view = view_with_pull_request();
        assert_eq!(
            view.projection()
                .unwrap()
                .pull_request
                .as_ref()
                .unwrap()
                .state,
            None
        );
    }

    #[test]
    fn a_state_record_ahead_of_any_link_is_not_folded() {
        let mut view = RunView::new();
        view.fold_platform(
            &stored(
                1,
                PlatformRecord::RunCreated(RunCreatedRecord {
                    spec:         types_support::test_run_spec(),
                    title:        None,
                    parent_id:    None,
                    retried_from: None,
                    web_url:      None,
                }),
            ),
            1,
        );
        view.fold_platform(
            &stored(
                2,
                PlatformRecord::PullRequestMerged(PullRequestMergedRecord::default()),
            ),
            2,
        );
        assert!(view.projection().unwrap().pull_request.is_none());
    }

    #[test]
    fn a_relink_resets_the_state_to_unknown() {
        let mut view = view_with_pull_request();
        view.fold_platform(
            &stored(
                3,
                PlatformRecord::PullRequestMerged(PullRequestMergedRecord::default()),
            ),
            3,
        );
        view.fold_platform(
            &stored(
                4,
                PlatformRecord::PullRequestLinked(PullRequestLinkedRecord {
                    owner:  "acme".to_string(),
                    repo:   "widgets".to_string(),
                    number: 8,
                }),
            ),
            4,
        );
        let link = view.projection().unwrap().pull_request.as_ref().unwrap();
        assert_eq!(link.number, 8);
        assert_eq!(link.state, None);
    }

    /// THE DIVERGENCE PIN (denkhaus/work#1194): the platform froze the run
    /// at `human_needed` (the incident's 08:32Z park), and the engine's
    /// worker later appended its terminal `run.lifecycle succeeded` (the
    /// incident's seq-774 record). The fold keeps the frozen verdict — and
    /// the refusal is ON THE RECORD on the fold state, not a debug line:
    /// the stream's tail and the summary disagree, and that fact must be
    /// visible to the divergence watchdog.
    #[test]
    fn a_terminal_record_after_an_immutable_park_is_refused_and_recorded() {
        use fabro_types::{BlockedReason, SuccessReason};

        let lifecycle = |kind: RunLifecycleKind, status: RunStatus| {
            PlatformRecord::RunLifecycle(RunLifecycleRecord::new(kind).with_status(status))
        };
        let mut view = RunView::new();
        view.fold_platform(
            &stored(
                1,
                PlatformRecord::RunCreated(RunCreatedRecord {
                    spec:         types_support::test_run_spec(),
                    title:        None,
                    parent_id:    None,
                    retried_from: None,
                    web_url:      None,
                }),
            ),
            1,
        );
        // The queue ladder the real run walks: runnable, then starting.
        view.fold_platform(
            &stored(
                2,
                lifecycle(RunLifecycleKind::Runnable, RunStatus::Runnable),
            ),
            2,
        );
        view.fold_platform(
            &stored(
                3,
                lifecycle(RunLifecycleKind::Starting, RunStatus::Starting),
            ),
            3,
        );
        // The park: the platform freezes the run at human_needed.
        view.fold_platform(
            &stored(
                4,
                lifecycle(RunLifecycleKind::Blocked, RunStatus::HumanNeeded),
            ),
            4,
        );
        assert_eq!(
            view.projection().expect("the run projects").status,
            RunStatus::HumanNeeded,
            "the park holds before the late record"
        );

        // The engine's late terminal verdict arrives for the frozen run.
        view.fold_platform(
            &stored(
                5,
                lifecycle(RunLifecycleKind::Succeeded, RunStatus::Succeeded {
                    reason: SuccessReason::Completed,
                }),
            ),
            5,
        );

        // FREEZE IS TRUTH: the summary keeps the park …
        assert_eq!(
            view.projection().expect("the run projects").status,
            RunStatus::HumanNeeded,
            "the frozen verdict must not move"
        );
        // … and the refusal is recorded, naming both sides of the
        // divergence.
        let refused = view
            .state
            .status_refused
            .as_ref()
            .expect("the refused transition is on the fold state");
        assert_eq!(refused.from, RunStatus::HumanNeeded);
        assert_eq!(refused.to, RunStatus::Succeeded {
            reason: SuccessReason::Completed,
        });
        assert_eq!(refused.at, 5_000, "the refusal names when it happened");

        // A disposition the run legitimately crosses clears the marker
        // (work#1345): the owner park is the frozen run's explicit way
        // out, so the marker names the CURRENT divergence, never a
        // healed one.
        view.fold_platform(
            &stored(
                6,
                lifecycle(RunLifecycleKind::Blocked, RunStatus::Blocked {
                    blocked_reason: BlockedReason::OwnerPending,
                }),
            ),
            6,
        );
        assert!(
            view.state.status_refused.is_none(),
            "an applied transition clears the divergence marker"
        );
    }

    /// The publish-strand park still resolves to succeeded once its
    /// publish completes (denkhaus/work#1952; unchanged by the server
    /// rule of denkhaus/work#2012): a succeeded run the sweep flips to
    /// `Blocked { Parked }` is restored by the `succeeded` transition the
    /// resume writes through the publish channel. The flip and the
    /// restore are the server's own `run_records::lifecycle` writes — they
    /// never pass the two sites the rule guards (the engine's terminal
    /// record in `execute` and a worker's posted one) — so the channel
    /// must stay open for exactly this sequence.
    #[test]
    fn a_publish_park_still_resumes_to_succeeded_once_its_publish_completes() {
        use fabro_types::{BlockedReason, SuccessReason};

        let lifecycle = |kind: RunLifecycleKind, status: RunStatus| {
            PlatformRecord::RunLifecycle(RunLifecycleRecord::new(kind).with_status(status))
        };
        let completed = RunStatus::Succeeded {
            reason: SuccessReason::Completed,
        };
        let publish_parked = RunStatus::Blocked {
            blocked_reason: BlockedReason::Parked,
        };
        let mut view = RunView::new();
        view.fold_platform(
            &stored(
                1,
                PlatformRecord::RunCreated(RunCreatedRecord {
                    spec:         types_support::test_run_spec(),
                    title:        None,
                    parent_id:    None,
                    retried_from: None,
                    web_url:      None,
                }),
            ),
            1,
        );
        // The queue ladder the real run walks before it ends.
        for (offset, (kind, status)) in [
            (RunLifecycleKind::Runnable, RunStatus::Runnable),
            (RunLifecycleKind::Starting, RunStatus::Starting),
            (RunLifecycleKind::Running, RunStatus::Running),
        ]
        .into_iter()
        .enumerate()
        {
            let seq = 2 + offset as u64;
            view.fold_platform(&stored(seq, lifecycle(kind, status)), seq);
        }
        // The run succeeded: its terminal record landed.
        view.fold_platform(
            &stored(5, lifecycle(RunLifecycleKind::Succeeded, completed)),
            5,
        );
        assert_eq!(
            view.projection().expect("the run projects").status,
            completed
        );
        // The publish failed past the re-drive limit: the sweep's flip.
        view.fold_platform(
            &stored(3, lifecycle(RunLifecycleKind::Blocked, publish_parked)),
            3,
        );
        assert_eq!(
            view.projection().expect("the run projects").status,
            publish_parked,
            "the publish park holds the succeeded run"
        );
        // A later re-drive published the branch: the resume.
        view.fold_platform(
            &stored(4, lifecycle(RunLifecycleKind::Succeeded, completed)),
            4,
        );
        assert_eq!(
            view.projection().expect("the run projects").status,
            completed,
            "the publish resume restores the succeeded verdict"
        );
        assert!(
            view.state.status_refused.is_none(),
            "nothing in the publish sequence was refused"
        );
    }

    /// A blocked record carrying the human-input block keeps the fold
    /// quiet: nothing was refused, so no divergence marker appears.
    #[test]
    fn an_applied_block_records_no_refusal() {
        use fabro_types::BlockedReason;

        let mut view = RunView::new();
        view.fold_platform(
            &stored(
                1,
                PlatformRecord::RunCreated(RunCreatedRecord {
                    spec:         types_support::test_run_spec(),
                    title:        None,
                    parent_id:    None,
                    retried_from: None,
                    web_url:      None,
                }),
            ),
            1,
        );
        view.fold_platform(
            &stored(
                2,
                PlatformRecord::RunLifecycle(
                    RunLifecycleRecord::new(RunLifecycleKind::Runnable)
                        .with_status(RunStatus::Runnable),
                ),
            ),
            2,
        );
        view.fold_platform(
            &stored(
                3,
                PlatformRecord::RunLifecycle(
                    RunLifecycleRecord::new(RunLifecycleKind::Starting)
                        .with_status(RunStatus::Starting),
                ),
            ),
            3,
        );
        view.fold_platform(
            &stored(
                4,
                PlatformRecord::RunLifecycle(
                    RunLifecycleRecord::new(RunLifecycleKind::Running)
                        .with_status(RunStatus::Running),
                ),
            ),
            4,
        );
        view.fold_platform(
            &stored(
                5,
                PlatformRecord::RunLifecycle(
                    RunLifecycleRecord::new(RunLifecycleKind::Blocked).with_status(
                        RunStatus::Blocked {
                            blocked_reason: BlockedReason::HumanInputRequired,
                        },
                    ),
                ),
            ),
            5,
        );
        assert_eq!(
            view.projection().expect("the run projects").status,
            RunStatus::Blocked {
                blocked_reason: BlockedReason::HumanInputRequired,
            }
        );
        assert!(view.state.status_refused.is_none());
    }

    /// A tool-asked operator question (denkhaus/work#2054): asked surfaces
    /// it on the pending interview surface WITHOUT freezing the run, a
    /// closed record or an answer record drops it, and a gate question's
    /// `interview.answered` record does not touch it.
    #[test]
    fn operator_questions_surface_and_close_without_freezing_the_run() {
        use fabro_store::platform_records::{
            InterviewAnsweredRecord, OperatorQuestionAskedRecord, OperatorQuestionClosedRecord,
            OperatorQuestionOptionRecord,
        };

        let mut view = RunView::new();
        view.fold_platform(
            &stored(
                1,
                PlatformRecord::RunCreated(RunCreatedRecord {
                    spec:         types_support::test_run_spec(),
                    title:        None,
                    parent_id:    None,
                    retried_from: None,
                    web_url:      None,
                }),
            ),
            1,
        );
        let projection = view.projection().expect("the run projects");
        let status_before = projection.status;
        view.fold_platform(
            &stored(
                3,
                PlatformRecord::OperatorQuestionAsked(OperatorQuestionAskedRecord {
                    question_id:     "ask~1".to_string(),
                    question:        "compact cards or list rows?".to_string(),
                    options:         vec![
                        OperatorQuestionOptionRecord {
                            key:         "cards".to_string(),
                            label:       "Compact cards".to_string(),
                            description: None,
                        },
                        OperatorQuestionOptionRecord {
                            key:         "rows".to_string(),
                            label:       "List rows".to_string(),
                            description: None,
                        },
                    ],
                    context:         Some("the fork's background".to_string()),
                    stage:           None,
                    timeout_seconds: 600,
                }),
            ),
            3,
        );

        let projection = view.projection().expect("the run projects");
        let question = projection
            .pending_interviews
            .get("ask~1")
            .expect("the operator question is pending on the surface");
        assert_eq!(question.question.id, "ask~1");
        assert_eq!(question.question.stage, "operator");
        assert_eq!(
            question.question.question_type,
            QuestionType::MultipleChoice
        );
        assert_eq!(question.question.options.len(), 2);
        assert!(question.question.allow_freeform);
        assert_eq!(
            question.question.context_display.as_deref(),
            Some("the fork's background")
        );
        // The run is not frozen for the question: an operator question is
        // a fine-detail fork inside a live agent turn, not a gate the run
        // waits behind.
        assert_eq!(projection.status, status_before);
        assert_ne!(projection.status, RunStatus::HumanNeeded);

        // An answer record for a GATE question does not close the operator
        // question: the state's operator set tells the two apart.
        view.fold_platform(
            &stored(
                4,
                PlatformRecord::InterviewAnswered(InterviewAnsweredRecord {
                    question:  "gate~2".to_string(),
                    principal: None,
                    channel:   None,
                    text:      None,
                    answer:    None,
                }),
            ),
            4,
        );
        assert!(
            view.projection()
                .expect("the run projects")
                .pending_interviews
                .contains_key("ask~1")
        );

        // The answer for the operator question itself closes it.
        view.fold_platform(
            &stored(
                5,
                PlatformRecord::InterviewAnswered(InterviewAnsweredRecord {
                    question:  "ask~1".to_string(),
                    principal: None,
                    channel:   None,
                    text:      None,
                    answer:    Some("cards".to_string()),
                }),
            ),
            5,
        );
        assert!(
            !view
                .projection()
                .expect("the run projects")
                .pending_interviews
                .contains_key("ask~1")
        );

        // And the timeout fallback's closed record drops it too.
        view.fold_platform(
            &stored(
                6,
                PlatformRecord::OperatorQuestionAsked(OperatorQuestionAskedRecord {
                    question_id:     "ask~2".to_string(),
                    question:        "freeform?".to_string(),
                    options:         Vec::new(),
                    context:         None,
                    stage:           None,
                    timeout_seconds: 600,
                }),
            ),
            6,
        );
        view.fold_platform(
            &stored(
                7,
                PlatformRecord::OperatorQuestionClosed(OperatorQuestionClosedRecord {
                    question_id: "ask~2".to_string(),
                    reason:      "timeout".to_string(),
                }),
            ),
            7,
        );
        let projection = view.projection().expect("the run projects");
        assert!(projection.pending_interviews.is_empty());
        assert_eq!(projection.status, status_before);
        assert_ne!(projection.status, RunStatus::HumanNeeded);
    }
}
