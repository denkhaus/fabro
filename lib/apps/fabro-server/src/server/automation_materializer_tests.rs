//! Split from the former `server/tests.rs` monolith (denkhaus/work#1520).
use std::path::PathBuf;

use fabro_automation::AutomationId;
use fabro_types::{GitRunTarget, RunId};

use super::*;
use crate::automation_materializer::{
    AutomationRunMaterializeInput, AutomationWorkflowDefinitionInput,
};
use crate::test_support::*;

#[tokio::test]
async fn fake_definition_reader_injection_captures_input_and_returns_text() {
    let fake = TestAutomationWorkflowDefinitionReader::succeed_with(
        "0123456789abcdef0123456789abcdef01234567",
        ".fabro/workflows/demo/workflow.toml",
        "_version = 1\n[schedule]\n",
    );
    let state = TestAppStateBuilder::new()
        .automation_definition_reader(fake.clone())
        .build();
    let target = GitRunTarget {
        repo:   "fabro-sh/fabro".to_string(),
        branch: "main".to_string(),
        tag:    None,
        sha:    None,
    };

    let definition = state
        .read_automation_workflow_definition(AutomationWorkflowDefinitionInput {
            automation_id:   AutomationId::new("nightly").unwrap(),
            target:          target.clone(),
            workflow_source: None,
            workflow:        "demo".to_string(),
        })
        .await
        .expect("fake definition reader should succeed");

    assert_eq!(definition.sha, "0123456789abcdef0123456789abcdef01234567");
    assert_eq!(definition.path, ".fabro/workflows/demo/workflow.toml");
    assert_eq!(definition.source, "_version = 1\n[schedule]\n");
    let captured = fake.captured_workflow_selections();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0], ("demo".to_string(), target, None));
}

/// The materializer's staging root is the storage root's automation state
/// home, never a child of the run scratch root the reap sweeps (work#1659).
#[test]
fn automation_temp_root_lives_outside_the_run_scratch_root() {
    let state = TestAppStateBuilder::new().build();
    let storage = fabro_config::Storage::new(state.server_storage_dir());

    let temp_root = state.automation_temp_root();

    assert_eq!(temp_root, storage.automation_state_dir());
    assert!(
        !temp_root.starts_with(storage.scratch_dir()),
        "the automation staging root must never sit under the run scratch root"
    );
}

#[tokio::test]
async fn fake_automation_materializer_injection_captures_input_and_returns_version() {
    let fake = TestAutomationRunMaterializer::succeed(GitRunTarget {
        repo:   "fabro-sh/fabro".to_string(),
        branch: "main".to_string(),
        tag:    None,
        sha:    Some("0123456789abcdef0123456789abcdef01234567".to_string()),
    });
    let state = TestAppStateBuilder::new()
        .automation_materializer(fake.clone())
        .build();
    let run_id = RunId::new();
    let temp_root = PathBuf::from("/tmp/fabro/automation");
    let target = GitRunTarget {
        repo:   "fabro-sh/fabro".to_string(),
        branch: "main".to_string(),
        tag:    None,
        sha:    None,
    };

    let output = state
        .materialize_automation_run(AutomationRunMaterializeInput {
            automation_id: AutomationId::new("nightly").unwrap(),
            target: target.clone(),
            workflow_source: None,
            workflow: "demo".to_string(),
            run_id,
            temp_root: temp_root.clone(),
        })
        .await
        .expect("fake materializer should succeed");

    let stored = fabro_workflow_version::WorkflowVersionStore::new(state.store_ref().blobs())
        .get(&output.workflow_version_id)
        .await
        .unwrap();
    assert!(stored.is_some());
    let captured = fake.captured_inputs();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].automation_id.as_str(), "nightly");
    assert_eq!(captured[0].target, target);
    assert_eq!(captured[0].workflow, "demo");
    assert_eq!(captured[0].run_id, run_id);
    assert_eq!(captured[0].temp_root, temp_root);
}
