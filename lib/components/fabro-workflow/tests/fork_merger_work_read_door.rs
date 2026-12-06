//! Fork presence pin (denkhaus/work#1544): the merger graph's `x.fabro_tools`
//! grants the two work-item READ twins — `fabro_work_show` and
//! `fabro_work_list` — so a merger-pass agent can read a work item's state
//! (open/closed/archived) through the engine-mediated channel instead of
//! guessing from git history with an empty CLI auth store. Door symmetry
//! (decision 12): every orchestration surface exists as BOTH agent tool and
//! CLI facade over the same endpoint, so a graph granting a read door
//! through `x.fabro_tools` must find the name in the catalog. If a name
//! stops resolving, the registry skips it with only a warning and the
//! merger's agent pass silently loses the read on the next deploy (the
//! fabro-43cf silent-loss class). Fork-only file: an upstream merge cannot
//! drop it together with the feature.

use std::sync::Arc;

use fabro_tool::fabro_client::ClientBackend;
use fabro_tool::{FABRO_WORK_LIST_TOOL_NAME, FABRO_WORK_SHOW_TOOL_NAME, tool_definitions};
use fabro_types::RunId;
use fabro_workflow::run_tools::register_named_fabro_run_tools;
use fabro_workflow::services::FabroRunToolServices;

/// The merger's work-item read twins, as the merger graph's `resolve` node
/// grants them (work#1544). Read-only: the write doors (next/update/create/
/// close/release) stay with the planner and the adjudicator line.
const MERGER_WORK_READ_TOOLS: [&str; 2] = [FABRO_WORK_SHOW_TOOL_NAME, FABRO_WORK_LIST_TOOL_NAME];

fn services() -> FabroRunToolServices {
    // A registry-resolution pin never dispatches: a client that cannot
    // connect is enough to build the real backend.
    let client = fabro_client::Client::new_no_proxy("http://127.0.0.1:1").expect("test client");
    FabroRunToolServices {
        backend:        Arc::new(ClientBackend::new(Arc::new(client))),
        current_run_id: Some(RunId::new()),
        stage:          None,
    }
}

#[test]
fn the_named_registry_resolves_every_merger_work_read_twin() {
    let tools = register_named_fabro_run_tools(&services(), &MERGER_WORK_READ_TOOLS);
    assert_eq!(
        tools.len(),
        MERGER_WORK_READ_TOOLS.len(),
        "every merger work read twin must resolve through the named run-tools \
         registry (work#1544, the work-item read door)"
    );
    for name in MERGER_WORK_READ_TOOLS {
        assert!(
            tools.iter().any(|tool| tool.definition().name == name),
            "{name} must resolve through the named run-tools registry"
        );
    }
}

/// The wire schemas are the contract the model calls: the single-item read
/// takes the provider-stable item key, the query read takes the keyword —
/// both spelled like every other work tool.
#[test]
fn the_wire_schema_carries_each_read_doors_parameters() {
    let definitions = tool_definitions();
    let find = |name: &str| {
        definitions
            .iter()
            .find(|definition| definition.name == name)
            .unwrap_or_else(|| panic!("{name} definition present"))
    };

    let show = &find(FABRO_WORK_SHOW_TOOL_NAME).parameters;
    assert!(
        show.pointer("/properties/itemKey").is_some(),
        "the single-item read is keyed by the provider-stable item key: {show}"
    );

    let list = &find(FABRO_WORK_LIST_TOOL_NAME).parameters;
    assert!(
        list.pointer("/properties/query").is_some(),
        "the query read carries its keyword: {list}"
    );
}
