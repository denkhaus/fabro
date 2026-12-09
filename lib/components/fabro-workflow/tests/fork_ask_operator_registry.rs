//! Fork pins (denkhaus/work#1974): the named run-tools registry must
//! resolve `fabro_ask_operator` for stage sessions, and the tool's
//! backend seam must carry the item's answer/timeout contract.
//!
//! The interactive-lap graphs will declare
//! `x.fabro_tools="fabro_ask_operator"`; if the name stops resolving,
//! the registry skips it with only a warning and the workflow loses
//! the operator question door on deploy. The timeout-fallback pin
//! guards the item's critical design decision: a silent board must
//! not starve the run — the tool RETURNS with proceed guidance,
//! never fails, never parks. These pins live in a fork-only test file
//! so an upstream merge cannot drop them together with the feature.

use std::sync::Arc;

use async_trait::async_trait;
use fabro_api::types::{ApiQuestion, SubmitAnswerRequest};
use fabro_tool::{FabroToolBackend, ValidatedAskOperator};
use fabro_types::{Run, RunId, RunProjection, RunStreamItem};
use fabro_workflow::run_tools::register_named_fabro_run_tools;
use fabro_workflow::services::FabroRunToolServices;

struct PinBackend;

macro_rules! pin_unimplemented {
    () => {
        unimplemented!("the pin never executes tools")
    };
}

#[async_trait]
impl FabroToolBackend for PinBackend {
    async fn create_run_from_intent(
        &self,
        _intent: fabro_types::RunIntent,
    ) -> anyhow::Result<RunId> {
        pin_unimplemented!()
    }
    async fn resolve_run(&self, _selector: &str) -> anyhow::Result<Run> {
        pin_unimplemented!()
    }
    async fn retrieve_run(&self, _run_id: &RunId) -> anyhow::Result<Run> {
        pin_unimplemented!()
    }
    async fn start_run(&self, _run_id: &RunId, _resume: bool) -> anyhow::Result<Run> {
        pin_unimplemented!()
    }
    async fn approve_run(&self, _run_id: &RunId) -> anyhow::Result<Run> {
        pin_unimplemented!()
    }
    async fn deny_run(&self, _run_id: &RunId, _reason: Option<String>) -> anyhow::Result<Run> {
        pin_unimplemented!()
    }
    async fn cancel_run(&self, _run_id: &RunId) -> anyhow::Result<Run> {
        pin_unimplemented!()
    }
    async fn interrupt_run(&self, _run_id: &RunId) -> anyhow::Result<()> {
        pin_unimplemented!()
    }
    async fn steer_run(
        &self,
        _run_id: &RunId,
        _text: String,
        _interrupt: bool,
    ) -> anyhow::Result<()> {
        pin_unimplemented!()
    }
    async fn archive_run(&self, _run_id: &RunId) -> anyhow::Result<Run> {
        pin_unimplemented!()
    }
    async fn unarchive_run(&self, _run_id: &RunId) -> anyhow::Result<Run> {
        pin_unimplemented!()
    }
    async fn list_store_runs(
        &self,
        _filter: fabro_client::StoreRunFilter,
    ) -> anyhow::Result<Vec<Run>> {
        pin_unimplemented!()
    }
    async fn link_run_parent(&self, _child_id: &RunId, _parent_id: &RunId) -> anyhow::Result<Run> {
        pin_unimplemented!()
    }
    async fn unlink_run_parent(&self, _child_id: &RunId) -> anyhow::Result<Run> {
        pin_unimplemented!()
    }
    async fn get_run_state(&self, _run_id: &RunId) -> anyhow::Result<RunProjection> {
        pin_unimplemented!()
    }
    async fn list_run_stream(
        &self,
        _run_id: &RunId,
        _after: u64,
        _limit: Option<usize>,
    ) -> anyhow::Result<Vec<RunStreamItem>> {
        pin_unimplemented!()
    }
    async fn list_run_questions(&self, _run_id: &RunId) -> anyhow::Result<Vec<ApiQuestion>> {
        pin_unimplemented!()
    }
    async fn submit_run_answer(
        &self,
        _run_id: &RunId,
        _question_id: &str,
        _body: SubmitAnswerRequest,
    ) -> anyhow::Result<()> {
        pin_unimplemented!()
    }
}

/// A backend whose operator door answers at once: the answered half of
/// the seam pin.
struct AnsweringBackend;

#[async_trait]
impl FabroToolBackend for AnsweringBackend {
    async fn create_run_from_intent(
        &self,
        _intent: fabro_types::RunIntent,
    ) -> anyhow::Result<RunId> {
        pin_unimplemented!()
    }
    async fn resolve_run(&self, _selector: &str) -> anyhow::Result<Run> {
        pin_unimplemented!()
    }
    async fn retrieve_run(&self, _run_id: &RunId) -> anyhow::Result<Run> {
        pin_unimplemented!()
    }
    async fn start_run(&self, _run_id: &RunId, _resume: bool) -> anyhow::Result<Run> {
        pin_unimplemented!()
    }
    async fn approve_run(&self, _run_id: &RunId) -> anyhow::Result<Run> {
        pin_unimplemented!()
    }
    async fn deny_run(&self, _run_id: &RunId, _reason: Option<String>) -> anyhow::Result<Run> {
        pin_unimplemented!()
    }
    async fn cancel_run(&self, _run_id: &RunId) -> anyhow::Result<Run> {
        pin_unimplemented!()
    }
    async fn interrupt_run(&self, _run_id: &RunId) -> anyhow::Result<()> {
        pin_unimplemented!()
    }
    async fn steer_run(
        &self,
        _run_id: &RunId,
        _text: String,
        _interrupt: bool,
    ) -> anyhow::Result<()> {
        pin_unimplemented!()
    }
    async fn archive_run(&self, _run_id: &RunId) -> anyhow::Result<Run> {
        pin_unimplemented!()
    }
    async fn unarchive_run(&self, _run_id: &RunId) -> anyhow::Result<Run> {
        pin_unimplemented!()
    }
    async fn list_store_runs(
        &self,
        _filter: fabro_client::StoreRunFilter,
    ) -> anyhow::Result<Vec<Run>> {
        pin_unimplemented!()
    }
    async fn link_run_parent(&self, _child_id: &RunId, _parent_id: &RunId) -> anyhow::Result<Run> {
        pin_unimplemented!()
    }
    async fn unlink_run_parent(&self, _child_id: &RunId) -> anyhow::Result<Run> {
        pin_unimplemented!()
    }
    async fn get_run_state(&self, _run_id: &RunId) -> anyhow::Result<RunProjection> {
        pin_unimplemented!()
    }
    async fn list_run_stream(
        &self,
        _run_id: &RunId,
        _after: u64,
        _limit: Option<usize>,
    ) -> anyhow::Result<Vec<RunStreamItem>> {
        pin_unimplemented!()
    }
    async fn list_run_questions(&self, _run_id: &RunId) -> anyhow::Result<Vec<ApiQuestion>> {
        pin_unimplemented!()
    }
    async fn submit_run_answer(
        &self,
        _run_id: &RunId,
        _question_id: &str,
        _body: SubmitAnswerRequest,
    ) -> anyhow::Result<()> {
        pin_unimplemented!()
    }
    async fn ask_operator(
        &self,
        question: &ValidatedAskOperator,
    ) -> anyhow::Result<fabro_tool::OperatorAskOutcome> {
        Ok(fabro_tool::OperatorAskOutcome::Answered(
            fabro_tool::OperatorAnswer {
                question_id: "ask~1".to_string(),
                answer:      format!(
                    "chosen for: {}",
                    question
                        .options
                        .first()
                        .map_or_else(|| question.question.clone(), |option| option.key.clone())
                ),
                actor:       Some("operator".to_string()),
            },
        ))
    }
}

/// A backend whose operator door never answers: the timeout half of the
/// seam pin.
struct SilentBackend;

#[async_trait]
impl FabroToolBackend for SilentBackend {
    async fn create_run_from_intent(
        &self,
        _intent: fabro_types::RunIntent,
    ) -> anyhow::Result<RunId> {
        pin_unimplemented!()
    }
    async fn resolve_run(&self, _selector: &str) -> anyhow::Result<Run> {
        pin_unimplemented!()
    }
    async fn retrieve_run(&self, _run_id: &RunId) -> anyhow::Result<Run> {
        pin_unimplemented!()
    }
    async fn start_run(&self, _run_id: &RunId, _resume: bool) -> anyhow::Result<Run> {
        pin_unimplemented!()
    }
    async fn approve_run(&self, _run_id: &RunId) -> anyhow::Result<Run> {
        pin_unimplemented!()
    }
    async fn deny_run(&self, _run_id: &RunId, _reason: Option<String>) -> anyhow::Result<Run> {
        pin_unimplemented!()
    }
    async fn cancel_run(&self, _run_id: &RunId) -> anyhow::Result<Run> {
        pin_unimplemented!()
    }
    async fn interrupt_run(&self, _run_id: &RunId) -> anyhow::Result<()> {
        pin_unimplemented!()
    }
    async fn steer_run(
        &self,
        _run_id: &RunId,
        _text: String,
        _interrupt: bool,
    ) -> anyhow::Result<()> {
        pin_unimplemented!()
    }
    async fn archive_run(&self, _run_id: &RunId) -> anyhow::Result<Run> {
        pin_unimplemented!()
    }
    async fn unarchive_run(&self, _run_id: &RunId) -> anyhow::Result<Run> {
        pin_unimplemented!()
    }
    async fn list_store_runs(
        &self,
        _filter: fabro_client::StoreRunFilter,
    ) -> anyhow::Result<Vec<Run>> {
        pin_unimplemented!()
    }
    async fn link_run_parent(&self, _child_id: &RunId, _parent_id: &RunId) -> anyhow::Result<Run> {
        pin_unimplemented!()
    }
    async fn unlink_run_parent(&self, _child_id: &RunId) -> anyhow::Result<Run> {
        pin_unimplemented!()
    }
    async fn get_run_state(&self, _run_id: &RunId) -> anyhow::Result<RunProjection> {
        pin_unimplemented!()
    }
    async fn list_run_stream(
        &self,
        _run_id: &RunId,
        _after: u64,
        _limit: Option<usize>,
    ) -> anyhow::Result<Vec<RunStreamItem>> {
        pin_unimplemented!()
    }
    async fn list_run_questions(&self, _run_id: &RunId) -> anyhow::Result<Vec<ApiQuestion>> {
        pin_unimplemented!()
    }
    async fn submit_run_answer(
        &self,
        _run_id: &RunId,
        _question_id: &str,
        _body: SubmitAnswerRequest,
    ) -> anyhow::Result<()> {
        pin_unimplemented!()
    }
    async fn ask_operator(
        &self,
        _question: &ValidatedAskOperator,
    ) -> anyhow::Result<fabro_tool::OperatorAskOutcome> {
        // The board never answers and the door honors its own bound: it
        // closes the question and reports the timeout (work#2054's
        // door-owns-the-timeout contract).
        Ok(fabro_tool::OperatorAskOutcome::TimedOut {
            question_id:     "ask~1".to_string(),
            timeout_seconds: 1,
        })
    }
}

#[test]
fn named_registry_resolves_fabro_ask_operator_for_stage_sessions() {
    let services = FabroRunToolServices {
        backend:        Arc::new(PinBackend),
        current_run_id: Some(RunId::new()),
        stage:          None,
    };
    let tools =
        register_named_fabro_run_tools(&services, &[fabro_tool::FABRO_ASK_OPERATOR_TOOL_NAME]);
    assert_eq!(
        tools.len(),
        1,
        "fabro_ask_operator must resolve through the named run-tools registry (work#1974)"
    );
    assert_eq!(
        tools[0].definition().name,
        fabro_tool::FABRO_ASK_OPERATOR_TOOL_NAME
    );
}

#[tokio::test]
async fn the_operator_answer_returns_through_the_backend_seam() {
    let result = fabro_tool::ask_operator(Arc::new(AnsweringBackend), ValidatedAskOperator {
        question:        "cards or table layout?".to_string(),
        options:         Vec::new(),
        context:         None,
        timeout_seconds: 5,
    })
    .await
    .unwrap();
    assert_eq!(result.status, fabro_tool::AskOperatorStatus::Answered);
    assert_eq!(result.question_id.as_deref(), Some("ask~1"));
    assert_eq!(result.actor.as_deref(), Some("operator"));
    assert_eq!(
        result.answer.as_deref(),
        Some("chosen for: cards or table layout?")
    );
}

#[tokio::test]
async fn a_silent_board_times_out_into_guidance_not_a_failure() {
    let result = fabro_tool::ask_operator(Arc::new(SilentBackend), ValidatedAskOperator {
        question:        "cards or table layout?".to_string(),
        options:         Vec::new(),
        context:         None,
        timeout_seconds: 1,
    })
    .await
    .unwrap_or_else(|error| panic!("the timeout fallback must not fail the tool: {error}"));
    assert_eq!(result.status, fabro_tool::AskOperatorStatus::Timeout);
    let guidance = result.guidance.expect("the timeout carries guidance");
    assert!(
        guidance.contains("best judgment") && guidance.contains("assumed X because Y"),
        "the guidance names the assumption-recording contract: {guidance}"
    );
}
