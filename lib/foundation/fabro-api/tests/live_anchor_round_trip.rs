//! The live-anchor envelope (work#1521): the generated wrapper reuses the
//! domain `Run` (the with_replacement seam) and its JSON shape round-trips
//! the null arm the door answers when the server has no live run.

use fabro_api::types::LiveAnchorRun;
use fabro_types::Run;
use serde_json::json;

/// The envelope's `run` field IS the domain run type — the anchor door
/// carries no parallel API projection of a run.
#[test]
fn live_anchor_run_reuses_the_domain_run_type() {
    let empty: LiveAnchorRun = serde_json::from_str(r#"{"run": null}"#).unwrap();
    // Compile-level identity: the field must be Option<Run>, not a
    // generated look-alike.
    let run: Option<Run> = empty.run;
    assert!(run.is_none());
}

#[test]
fn live_anchor_run_round_trips_the_null_answer() {
    let empty: LiveAnchorRun = serde_json::from_str(r#"{"run": null}"#).unwrap();
    assert_eq!(serde_json::to_value(&empty).unwrap(), json!({"run": null}));
}
