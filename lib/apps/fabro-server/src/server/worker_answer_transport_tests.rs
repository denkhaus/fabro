//! Split from the former `server/tests.rs` monolith (denkhaus/work#1520).
use std::sync::Arc as StdArc;

use fabro_interview::{WorkerControlEnvelope, WorkerControlMessage, WorkerControlOutcome};
use fabro_types::{SystemActorKind, fixtures};

use super::*;
use crate::test_support::*;

/// The published envelope without the request id the transport added, so
/// a test can compare it with the constructor's.
fn without_request_id(mut envelope: WorkerControlEnvelope) -> WorkerControlEnvelope {
    match &mut envelope.message {
        WorkerControlMessage::Steer { request_id, .. }
        | WorkerControlMessage::Interrupt { request_id, .. }
        | WorkerControlMessage::InterruptThenSteer { request_id, .. } => {
            *request_id = None;
        }
        _ => {}
    }
    envelope
}

#[tokio::test]
async fn worker_answer_transport_cancel_run_publishes_cancel_message() {
    let (transport, mut control_rx) = worker_transport_with_receiver(fixtures::RUN_1).await;

    transport.cancel_run().await.unwrap();

    assert_eq!(
        recv_worker_control_envelope(&mut control_rx).await,
        WorkerControlEnvelope::cancel_run()
    );
}

#[tokio::test]
async fn worker_answer_transport_steer_publishes_plain_steer_message() {
    let (transport, mut control_rx) = worker_transport_with_receiver(fixtures::RUN_1).await;
    let actor = Principal::System {
        system_kind: SystemActorKind::Engine,
    };

    // Nobody answers: the steer is pending once the wait runs out.
    let answer = transport
        .steer("try again".to_string(), None, actor.clone())
        .await
        .unwrap();
    assert_eq!(answer, RunControlAnswer::Pending);

    let envelope = recv_worker_control_envelope(&mut control_rx).await;
    assert!(envelope.request_id().is_some(), "{envelope:?}");
    assert_eq!(
        without_request_id(envelope),
        WorkerControlEnvelope::steer("try again", None, actor)
    );
}

#[tokio::test]
async fn worker_answer_transport_steer_returns_the_workers_answer() {
    let run_id = fixtures::RUN_1;
    let (transport, control_rx, acks) = worker_transport_with_acks(run_id).await;
    let actor = Principal::System {
        system_kind: SystemActorKind::Engine,
    };
    let mut seen = answering_worker(run_id, control_rx, acks, WorkerControlOutcome::Delivered {
        stage: Some("work@1".to_string()),
    });

    let answer = transport
        .steer("try again".to_string(), None, actor)
        .await
        .unwrap();
    assert_eq!(answer, RunControlAnswer::Delivered {
        stage: Some("work@1".to_string()),
    });
    let envelope = seen.recv().await.expect("the worker read the steer");
    assert!(matches!(
        envelope.message,
        WorkerControlMessage::Steer { ref text, .. } if text == "try again"
    ));
}

#[tokio::test]
async fn in_process_transport_answers_a_steer_and_an_interrupt_in_place() {
    let transport = RunAnswerTransport::InProcess {
        interviewer: StdArc::new(ControlInterviewer::new()),
        controls:    RunControls::new(),
    };
    let actor = Principal::System {
        system_kind: SystemActorKind::Engine,
    };

    // The run has no live agent stage: refused at once, no worker asked.
    let answer = transport
        .steer("try again".to_string(), None, actor.clone())
        .await
        .unwrap();
    assert_eq!(answer, RunControlAnswer::Refused {
        code:    "steer_refused".to_string(),
        message: "Steer refused: Run has no active steerable agent session.".to_string(),
    });
    let answer = transport
        .interrupt(Some("work".to_string()), None, actor)
        .await
        .unwrap();
    assert_eq!(answer, RunControlAnswer::Refused {
        code:    "no_such_stage".to_string(),
        message: "Interrupt refused: no stage named `work` is running".to_string(),
    });
}

#[tokio::test]
async fn worker_answer_transport_pause_and_unpause_publish_control_messages() {
    let (transport, mut control_rx) = worker_transport_with_receiver(fixtures::RUN_1).await;

    transport.pause_run().await.unwrap();
    transport.unpause_run().await.unwrap();

    assert_eq!(
        recv_worker_control_envelope(&mut control_rx).await,
        WorkerControlEnvelope::pause_run()
    );
    assert_eq!(
        recv_worker_control_envelope(&mut control_rx).await,
        WorkerControlEnvelope::unpause_run()
    );
}
