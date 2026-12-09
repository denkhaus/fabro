//! Petri's coordinator events folded into the view: the run's start, its
//! invocations and executions, pause and unpause, its finish, and the
//! release of its sandbox (VIEWS.md "Run", "Sandbox").

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use fabro_types::{
    Conclusion, FailureCategory, FailureDetail, FailureReason, RunControlAction, RunFailure,
    RunProjection, RunSandbox, RunStatus, RunTiming, StageOutcome, StartRecord, SuccessReason,
    usage_rollup,
};
use petri_execution::CoordinatorEvent;
use petri_execution::events::RunEvent;

use super::{FiringKey, InvocationRef, RunView, apply_status, settle_control};

impl RunView {
    pub(super) fn fold_coordinator(
        &mut self,
        record: &CoordinatorEvent,
        event: &RunEvent,
        at: DateTime<Utc>,
    ) {
        match record {
            CoordinatorEvent::RunStarted {
                root, forked_from, ..
            } => {
                self.state.root = Some(root.raw());
                self.state.started_at = Some(event.recorded_at);
                if let Some(projection) = self.projection.as_mut() {
                    // A fork's declaration names its source; a parse failure
                    // means the source was not a Fabro run, which the
                    // projection cannot show.
                    projection.forked_from = forked_from.as_ref().and_then(|origin| {
                        Some(fabro_types::ForkOrigin {
                            source_run_id: origin.source.as_str().parse().ok()?,
                            execution:     origin.position.execution.raw(),
                            firing:        origin.position.firing.raw(),
                            rerun_last:    origin.rerun_last,
                        })
                    });
                    apply_status(&mut self.state, projection, RunStatus::Running, at);
                    projection.start = Some(StartRecord {
                        start_time: at,
                        run_branch: self.state.run_branch.clone(),
                        base_sha:   self.state.base_sha.clone(),
                    });
                    // The scope's sandbox is acquired next; `scope.acquired`
                    // or `scope.failed` settles it.
                    if let Some(sandbox) = projection.sandbox.take() {
                        projection.sandbox = Some(RunSandbox::initializing(sandbox.plan().clone()));
                    }
                }
            }
            CoordinatorEvent::InvocationDeclared { invocation, .. } => {
                let mut info = InvocationRef::default();
                if let Some(parent) = &event.context.parent {
                    info.parent = Some((parent.execution.raw(), parent.firing.raw()));
                    if let Some((fork_firing, index)) = branch_slot(&parent.slot) {
                        let group = self
                            .state
                            .stages
                            .get(&FiringKey::new(parent.execution.raw(), fork_firing))
                            .map(|stage| stage.stage_id.clone());
                        if let Some(group) = group {
                            info.branch = Some((group, index));
                        }
                    }
                }
                self.state.invocations.insert(invocation.raw(), info);
            }
            CoordinatorEvent::ExecutionDeclared {
                execution,
                invocation,
                ..
            } => {
                self.state
                    .executions
                    .insert(execution.raw(), invocation.raw());
            }
            CoordinatorEvent::InvocationFinished { invocation, result } => {
                let info = self.state.invocations.entry(invocation.raw()).or_default();
                info.failure = result
                    .failure
                    .as_ref()
                    .map(|failure| failure.message.clone());
                info.output = Some(result.output.clone());
            }
            CoordinatorEvent::RunPaused => {
                if let Some(projection) = self.projection.as_mut() {
                    apply_status(&mut self.state, projection, projection.status.paused(), at);
                    settle_control(projection, RunControlAction::Pause);
                }
            }
            CoordinatorEvent::RunUnpaused => {
                if let Some(projection) = self.projection.as_mut() {
                    apply_status(
                        &mut self.state,
                        projection,
                        projection.status.unpaused(),
                        at,
                    );
                    settle_control(projection, RunControlAction::Unpause);
                }
            }
            CoordinatorEvent::RunFinished { status } => {
                self.state.finished = Some(status.to_string());
                self.conclude(status.to_string().as_str(), at);
            }
            // ── Sandbox: the retention outcome (VIEWS.md "Sandbox") ─────────
            // The instance stays on `Run.sandbox`: it names what ran, and
            // `retained` says whether it still exists.
            CoordinatorEvent::ScopeReleased {
                invocation,
                retained,
                ..
            } => {
                if Some(invocation.raw()) == self.state.root {
                    self.state.sandbox_retained = Some(*retained);
                    if let Some(sandbox) = self
                        .projection
                        .as_mut()
                        .and_then(|projection| projection.sandbox.as_mut())
                    {
                        sandbox.set_retained(*retained);
                    }
                }
            }
            CoordinatorEvent::GraphRegistered { .. }
            | CoordinatorEvent::ExecutionFinished { .. }
            | CoordinatorEvent::InvocationCancelRequested { .. }
            | CoordinatorEvent::RunNoteRecorded { .. } => {}
        }
    }

    /// The run's conclusion, from its recorded finish and what the stages
    /// summed to.
    fn conclude(&mut self, status: &str, at: DateTime<Utc>) {
        // Fork seam read (fabro-6655): snapshot the publish state before the
        // mutable projection borrow below.
        let pull_request_creation = self
            .projection
            .as_ref()
            .and_then(|projection| projection.pull_request_creation.clone());
        let Some(projection) = self.projection.as_mut() else {
            return;
        };
        let root = self
            .state
            .root
            .and_then(|root| self.state.invocations.get(&root));
        let failure_message = root.and_then(|root| root.failure.clone());
        let mut run_status = finished_status(status);
        // Fork seam (fabro-6655, fabro-67e5): a failed publish
        // downgrades a green conclusion to PublishBlocked, keeping
        // the run green while naming why delivery is incomplete.
        let publish_blocked_failure = if matches!(run_status, RunStatus::Succeeded { .. })
            && super::fork_taxonomy::publish_creation_failed(pull_request_creation.as_ref())
        {
            let error = pull_request_creation
                .as_ref()
                .and_then(|creation| creation.error.clone())
                .unwrap_or_else(|| "unknown error".to_string());
            run_status = RunStatus::Succeeded {
                reason: SuccessReason::PublishBlocked,
            };
            Some(super::fork_taxonomy::publish_blocked_failure(&error, at))
        } else {
            None
        };
        // Fork seam (fabro-b00c, user decision 2026-09-25 — engine-side,
        // refined 2026-09-26 option a): a green conclusion cannot stand
        // over a leg failure a CATCH-ALL (unconditional) edge consumed —
        // that is the fake-green the rule exists for. A failure an
        // EXPLICIT conditional edge routed onward is control flow, the
        // petri TerminalNode rule's own line, and stays green; a
        // retried-then-succeeded leg never counts, because the leg's
        // FINAL outcome is what the stages hold. PublishBlocked above set
        // its own success reason, and the x.kind exit edges below are an
        // explicit graph decision that consumes the failure deliberately.
        // A parent whose child died must never read as a clean success.
        let final_visits = final_visit_stages(projection);
        let catch_all_failure = catch_all_leg_failure(
            &final_visits,
            projection.spec.graph_source.as_deref().unwrap_or_default(),
            failure_message.as_deref(),
        );
        if super::fork_taxonomy::refuses_green_conclusion(&run_status, catch_all_failure.as_deref())
        {
            tracing::warn!(
                conclusion_downgraded = true,
                message = %failure_message.as_deref().unwrap_or(""),
                "recorded leg failure refuses the green conclusion (fabro-b00c)"
            );
            run_status = RunStatus::Failed {
                reason: FailureReason::WorkflowError,
            };
        }

        let (outcome, failure) = match run_status {
            RunStatus::Failed {
                reason: reason @ FailureReason::Cancelled,
            } => (
                StageOutcome::Failed {
                    retry_requested: false,
                },
                Some(RunFailure {
                    reason,
                    detail: FailureDetail::new(
                        failure_message
                            .clone()
                            .unwrap_or_else(|| "the run was cancelled".to_string()),
                        FailureCategory::Canceled,
                    ),
                }),
            ),
            RunStatus::Failed { reason } => (
                StageOutcome::Failed {
                    retry_requested: false,
                },
                Some(RunFailure {
                    reason,
                    detail: FailureDetail::new(
                        failure_message
                            .clone()
                            .or_else(|| stage_failure_tail(&final_visits))
                            .unwrap_or_else(|| "the run failed".to_string()),
                        FailureCategory::Deterministic,
                    ),
                }),
            ),
            _ => (StageOutcome::Succeeded, None),
        };
        let mut failure = failure.or(publish_blocked_failure);
        // Fork seam (fabro-288d, ADR-0010 rev Option A): the run's DOT
        // source carries the fork's `x.kind` exit edges; a boundary
        // failure upgrades to `Succeeded { Boundary }`, deadlock/soft
        // success-shapes downgrade to their park reasons.
        let mut exit_label: Option<String> = None;
        {
            let graph_source = projection.spec.graph_source.as_deref().unwrap_or_default();
            let exit_kinds = super::fork_exit_kinds::ExitKinds::parse(graph_source);
            // The kind lookup needs the stage that ROUTED to exit, not
            // the exit stage itself: `node@visit` display ids never match
            // the DOT edge names, and the exit node runs after the router
            // (fabro-51ad: a looping deadlock exit read as workflow_error
            // because `flaky@3`/`exit@1` never matched `flaky -> exit`).
            let last_stage = self
                .state
                .stages
                .iter()
                .rev()
                .map(|(_, stage)| stage.stage_id.node_id().to_string())
                .find(|node| node != "exit");
            // work#1418: the exit edge's DOT label is the prose the graph's
            // author wrote for THIS exit — captured when the classification
            // fires, voiced below after every richer failure source passed.
            if let Some(overridden) = exit_kinds.classify(status, last_stage.as_deref(), "exit") {
                // work#1735: the label rides the edge the finish actually
                // took — sibling kind edges resolve through the same
                // fired-edge rule the classification used, so an unfired
                // soft sibling never voices the conclusion.
                exit_label = last_stage
                    .as_deref()
                    .and_then(|from| exit_kinds.label_of(from, "exit", status))
                    .map(str::to_string);
                run_status = overridden;
            }
        }
        // Fork seam (fabro-2e7b, ADR-0021 rev 2 Option C — generalized by
        // fabro-6ac5): a failure message announcing a provider usage-window
        // reset parks the run resumable instead of failing OR greening it —
        // the window blocks the whole lane, so even a leg the graph routed
        // onward to a designed exit cannot claim success while it is closed,
        // and the pre-fire provider gate owns the recovery through rewind.
        // This runs AFTER the x.kind seam on purpose: a designed soft exit
        // does not outrank a closed provider window. The green arm of the
        // match above dropped the engine's recorded failure — the park
        // restores it so the conclusion names the provider window.
        // The park's message source (gap found 2026-10-11, run
        // 01M4NSBKV6ZBPAFFEFND65HEP9): the invocation-level failure alone
        // misses a window an EXPLICIT conditional edge consumed — the loop
        // lane's `planner -> exit [outcome=failed]` arm — because a routed
        // failure never sets it, so a provider window that killed the
        // stage concluded green (succeeded/completed with
        // `conclusion.failure = null`). The park's contract outranks
        // designed exits; the failing STAGE's reason is its authoritative
        // source.
        // fabro-29e3: the invocation-level message can be the echo of a
        // visit a later visit superseded (the engine records the first
        // failure), so the stages' final outcomes lead. The recorded
        // message still covers a failed final visit whose own reason is
        // empty.
        let park_message = first_failed_stage_failure(&final_visits).or_else(|| {
            final_visits
                .iter()
                .any(|visit| visit.failed)
                .then(|| failure_message.clone())
                .flatten()
        });
        if super::fork_taxonomy::parks_on_rate_limit(&run_status, park_message.as_deref()) {
            run_status = RunStatus::Blocked {
                blocked_reason: fabro_types::BlockedReason::QuotaRateLimit,
            };
            if failure.is_none() {
                failure = park_message.map(|message| RunFailure {
                    reason: FailureReason::SoftStop,
                    detail: FailureDetail::new(message, FailureCategory::TransientInfra),
                });
            }
        }
        // work#1418: the soft-exit/deadlock conclusion carries PROSE, not
        // just the machine enum — the UI verdict bar reads
        // `lifecycle.error.message` and soft exits left it empty. The exit
        // edge's DOT label is the author's own why ("Reviewer failed (next
        // run re-enters)", "Gate deadlock (3 reds or unroutable outcome,
        // needs a human)"); attached only when no richer failure recorded
        // first (the quota park above outranks the label, and a hard
        // failure already carries the stage's error tail). The soft park
        // (work#1995) carries the SoftStop failure-RECORD reason — the
        // run status parks, the recorded failure still names the class.
        if failure.is_none() {
            failure = match run_status {
                RunStatus::Blocked {
                    blocked_reason: fabro_types::BlockedReason::SoftStop,
                } => Some(RunFailure {
                    reason: FailureReason::SoftStop,
                    detail: FailureDetail::new(
                        exit_label.clone().unwrap_or_else(|| {
                            "soft stop — parked for a decision: retry, archive, or fix-forward"
                                .to_string()
                        }),
                        FailureCategory::TransientInfra,
                    ),
                }),
                RunStatus::Blocked {
                    blocked_reason: fabro_types::BlockedReason::Parked,
                } => Some(RunFailure {
                    reason: FailureReason::Deadlock,
                    detail: FailureDetail::new(
                        exit_label
                            .unwrap_or_else(|| "gate deadlock — a human is needed".to_string()),
                        FailureCategory::Structural,
                    ),
                }),
                _ => None,
            };
        }
        apply_status(&mut self.state, projection, run_status, at);
        projection.pending_control = None;
        projection.pending_interviews.clear();
        let rollup = usage_rollup::usage_rollup_from_projection(projection);
        let (stages, total_retries) = rollup.conclusion_stages(projection);
        let wall_time_ms = self.state.started_at.map_or(0, |started| {
            u64::try_from(at.timestamp_millis())
                .unwrap_or(0)
                .saturating_sub(started)
        });
        let timing = RunTiming::new(
            wall_time_ms,
            rollup.timing.inference_time_ms,
            rollup.timing.tool_time_ms,
        );
        let last_checkpoint = projection.checkpoints.last();
        projection.conclusion = Some(Conclusion {
            timestamp: at,
            status: outcome,
            timing,
            failure,
            final_git_commit_sha: last_checkpoint
                .and_then(|checkpoint| checkpoint.checkpoint.git_commit_sha.clone()),
            stages,
            usage: rollup.usage_if_present(),
            total_retries,
            diff: self
                .state
                .run_diff
                .clone()
                .or_else(|| last_checkpoint.map(|checkpoint| checkpoint.diff.clone()))
                .unwrap_or_default(),
        });
    }
}

/// The status Fabro gives a run at Petri's finish, by the status the finish
/// records (`success`, `cancelled`, or a failure).
pub(super) fn finished_status(status: &str) -> RunStatus {
    match status {
        "success" => RunStatus::Succeeded {
            reason: SuccessReason::Completed,
        },
        "cancelled" => RunStatus::Failed {
            reason: FailureReason::Cancelled,
        },
        _ => RunStatus::Failed {
            reason: FailureReason::WorkflowError,
        },
    }
}

/// The fork firing and branch index a branch child's call slot names:
/// `branch:<fork>@<firing>:<index>:<target>`.
fn branch_slot(slot: &str) -> Option<(u64, u32)> {
    let rest = slot.strip_prefix("branch:")?;
    let mut parts = rest.splitn(3, ':');
    let fork = parts.next()?;
    let index = parts.next()?.parse::<u32>().ok()?;
    let firing = fork.rsplit_once('@')?.1.parse::<u64>().ok()?;
    Some((firing, index))
}

/// One node's FINAL visit as the conclusion reads it (fabro-29e3).
pub(super) struct FinalVisit {
    seq:     u32,
    node:    String,
    /// Keyed on the stage OUTCOME, not on the reason: a failed final
    /// visit with no recorded reason still counts, and the callers'
    /// recorded-message fallback voices it.
    failed:  bool,
    failure: Option<String>,
}

/// The stages a conclusion reads (fabro-29e3): each node once, at its
/// LATEST visit, in execution order. A bounce cycle re-enters a node,
/// and the visit that follows supersedes the one before it: a failure
/// the same node's later successful visit replaced is the recovery the
/// graph designed, not a leg failure the conclusion names. `StageId`
/// orders lexicographically; the run's own order lives in each stage's
/// first event sequence, with the node name breaking ties so parallel
/// branches stay deterministic.
pub(super) fn final_visit_stages(projection: &RunProjection) -> Vec<FinalVisit> {
    let mut latest: HashMap<&str, (u32, FinalVisit)> = HashMap::new();
    for (stage_id, stage) in projection.iter_stages() {
        let visit = FinalVisit {
            seq:     stage.first_event_seq.get(),
            node:    stage_id.node_id().to_string(),
            failed:  stage
                .completion
                .as_ref()
                .is_some_and(|completion| completion.outcome.is_failure()),
            failure: stage.completion.as_ref().and_then(|completion| {
                completion
                    .outcome
                    .is_failure()
                    .then(|| completion.failure_reason.clone())
                    .flatten()
            }),
        };
        let visit_number = stage_id.visit();
        let entry = latest.entry(stage_id.node_id()).or_insert((0, FinalVisit {
            seq:     0,
            node:    String::new(),
            failed:  false,
            failure: None,
        }));
        if visit_number > entry.0 {
            *entry = (visit_number, visit);
        }
    }
    let mut stages: Vec<FinalVisit> = latest.into_iter().map(|(_, (_, visit))| visit).collect();
    stages.sort_by(|left, right| (left.seq, &left.node).cmp(&(right.seq, &right.node)));
    stages
}

/// The first leg failure a catch-all (unconditional) edge consumed, as
/// the message the downgrade names: `None` when every failed leg rode an
/// explicit conditional route — or when no leg failed at all (a
/// retried-then-succeeded leg's final outcome is success, so it never
/// appears here). The failed leg's consumer is the next stage in the
/// projection's execution order, or `exit` when the leg is last.
fn catch_all_leg_failure(
    final_visits: &[FinalVisit],
    graph_source: &str,
    recorded: Option<&str>,
) -> Option<String> {
    let Some((index, _)) = final_visits
        .iter()
        .enumerate()
        .find(|(_, visit)| visit.failed)
    else {
        // No failed leg: a recorded message without a failed stage is a
        // superseded attempt's echo — retries are invisible.
        return None;
    };
    let node = final_visits[index].node.as_str();
    let consumer = final_visits
        .get(index + 1)
        .map_or_else(|| "exit".to_string(), |next| next.node.clone());
    let edges = super::edge_conditions::EdgeConditions::parse(graph_source);
    if edges.is_conditional(node, &consumer) {
        return None;
    }
    final_visits[index]
        .failure
        .clone()
        .or_else(|| recorded.map(str::to_string))
}

/// The first failed stage's failure reason, in execution order: the quota
/// park's message source when an explicit conditional edge consumed the
/// failure (the invocation-level failure stays empty for routed
/// failures). A retried-then-succeeded leg's final outcome is success,
/// so it never appears here — the same rule `catch_all_leg_failure`
/// applies.
pub(super) fn first_failed_stage_failure(final_visits: &[FinalVisit]) -> Option<String> {
    final_visits.iter().find_map(|visit| {
        visit
            .failed
            .then(|| visit.failure.clone())
            .flatten()
            .filter(|message| !message.is_empty())
    })
}

/// The failing stage's error tail as conclusion prose: `<node>: <message>`
/// (work#1418). A hard failure whose invocation-level message stayed
/// empty still names WHERE it broke — the stage id plus the stage's own
/// failure reason — instead of the bare "the run failed".
fn stage_failure_tail(final_visits: &[FinalVisit]) -> Option<String> {
    let visit = final_visits.iter().find(|visit| visit.failed)?;
    let message = visit
        .failure
        .as_deref()
        .filter(|message| !message.is_empty())?;
    Some(format!("{}: {message}", visit.node))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_branch_slot_names_the_fork_firing_and_the_index() {
        assert_eq!(branch_slot("branch:fan@7:2:review"), Some((7, 2)));
        assert_eq!(branch_slot("branch:fan@7:x:review"), None);
        assert_eq!(branch_slot("child:0"), None);
    }

    /// work#1029 (run 01M5ZEWKAMMZ): the lane graphs' gate-red bounce
    /// must be an EXPLICIT conditional edge — a tester red routed onward
    /// as declared control flow never feeds the b00c refusal, while the
    /// unconditional bounce shape (the pre-fix graphs) made the fold
    /// downgrade a completed run to failed/workflow_error with the
    /// publish path skipped. The engine requires one unconditional
    /// fallback per node (attractor.all_conditional_edges); the deadlock
    /// exit carries it, and a failure the fallback would consume still
    /// refuses green (the unrecovered invariant).
    #[test]
    fn the_gate_red_bounce_edge_condition_decides_the_refusal() {
        let visits = [
            FinalVisit {
                seq:     1,
                node:    "start".to_string(),
                failed:  false,
                failure: None,
            },
            FinalVisit {
                seq:     2,
                node:    "tester".to_string(),
                failed:  true,
                failure: Some("script exited with status 1".to_string()),
            },
            FinalVisit {
                seq:     3,
                node:    "implementer".to_string(),
                failed:  false,
                failure: None,
            },
        ];
        let pre_fix = r#"digraph G {
    start -> tester
    tester -> implementer [label="Gate red"]
    tester -> exit [label="Gate green", condition="outcome=succeeded"]
    tester -> exit [x.kind="deadlock", label="Gate deadlock"]
}"#;
        let post_fix = r#"digraph G {
    start -> tester
    tester -> implementer [label="Gate red", condition="outcome=failed"]
    tester -> exit [label="Gate green", condition="outcome=succeeded"]
    tester -> exit [x.kind="deadlock", label="Gate deadlock"]
}"#;
        assert_eq!(
            catch_all_leg_failure(&visits, pre_fix, None),
            Some("script exited with status 1".to_string()),
            "the unconditional bounce (the pre-fix lane graphs) is a catch-all the refusal names"
        );
        assert_eq!(
            catch_all_leg_failure(&visits, post_fix, None),
            None,
            "the explicit conditional bounce is control flow and never refuses green"
        );
    }

    /// work#1418: a hard failure whose invocation-level message stayed
    /// empty still names WHERE it broke — the failing stage's id plus its
    /// own failure reason — instead of the bare "the run failed".
    #[test]
    fn the_hard_failure_tail_names_the_stage_and_its_reason() {
        let visits = [
            FinalVisit {
                seq:     1,
                node:    "planner".to_string(),
                failed:  true,
                failure: Some("model returned an empty routing body".to_string()),
            },
            FinalVisit {
                seq:     2,
                node:    "exit".to_string(),
                failed:  false,
                failure: None,
            },
        ];
        assert_eq!(
            stage_failure_tail(&visits).as_deref(),
            Some("planner: model returned an empty routing body"),
            "the conclusion prose names the stage id and its error tail"
        );
        // A failure flag without a recorded reason voices nothing — the
        // generic fallback keeps its place.
        let reasonless = [FinalVisit {
            seq:     1,
            node:    "tester".to_string(),
            failed:  true,
            failure: None,
        }];
        assert_eq!(stage_failure_tail(&reasonless), None);
    }
}
