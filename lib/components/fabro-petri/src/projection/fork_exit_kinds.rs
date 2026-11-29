//! Fork exit-kind classification from the run's graph source (ADR-0010
//! rev, Option A; fabro-288d, W3).
//!
//! Petri accepts `x.`-namespaced attributes at check and drops them at
//! lowering — the admitted graph does not carry them. But every run's spec
//! carries the ORIGINAL DOT text (`graph_source`), and the fork's
//! `x.kind` edges ride it verbatim. This module parses those edges and
//! maps a conclusion's final stage to its exit kind:
//!
//! - `x.kind="boundary"` + a failed finish → `Succeeded { Boundary }`
//!   (fabro-08b4: the failure parked the loop at a boundary; green with an
//!   attached failure).
//! - `x.kind="deadlock"` + a success-shaped finish → `HumanNeeded`
//!   (fabro-b907/#1072: the guard routed green work to a deadlock exit; work is
//!   preserved, a human decides — the decision inbox, never a failure).
//! - `x.kind="soft"` + a success-shaped finish → `Failed { SoftStop }`
//!   (infrastructure could not finish; the next run re-enters).

use std::collections::{BTreeMap, BTreeSet};

use fabro_types::{FailureReason, RunStatus, SuccessReason};

use crate::fork_dot_edges;

/// Exit kinds by (from-node, to-node) parsed from the DOT `graph_source`.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct ExitKinds {
    edges:       BTreeMap<(String, String), String>,
    /// Edges without an `x.kind` — the plain routes a success-shaped
    /// finish takes (fabro-843d: a kind edge beside a plain one is not
    /// the exit a green conclusion used).
    plain_edges: BTreeSet<(String, String)>,
    /// The DOT `label` of every `x.kind` edge: the operator-facing prose
    /// the graph's author wrote for the exit ("Reviewer failed (next run
    /// re-enters)"), carried to the conclusion (work#1418).
    labels:      BTreeMap<(String, String), String>,
}

impl ExitKinds {
    /// Parse `x.kind="…"` edge attributes from raw DOT text through the
    /// shared edge scan ([`crate::fork_dot_edges`]), which owns the fabro
    /// files' edge syntax (`a -> b [label="…", x.kind="soft"]`,
    /// multi-line attributes and comments included).
    pub(crate) fn parse(graph_source: &str) -> Self {
        let mut edges = BTreeMap::new();
        let mut plain_edges = BTreeSet::new();
        let mut labels = BTreeMap::new();
        fork_dot_edges::for_each_edge(graph_source, |from, to, attrs| match parse_x_kind(attrs) {
            Some(kind) => {
                let key = (from.to_string(), to.to_string());
                if let Some(label) = parse_quoted_attr(attrs, "label") {
                    labels.insert(key.clone(), label.to_string());
                }
                edges.insert(key, kind.to_string());
            }
            None => {
                plain_edges.insert((from.to_string(), to.to_string()));
            }
        });
        Self {
            edges,
            plain_edges,
            labels,
        }
    }

    /// The exit kind of the edge `from -> to`, when it carries one.
    pub(crate) fn kind_of(&self, from: &str, to: &str) -> Option<&str> {
        self.edges
            .get(&(from.to_string(), to.to_string()))
            .map(String::as_str)
    }

    /// The DOT `label` prose of the `x.kind` edge `from -> to`: the
    /// operator-facing WHY the graph's author wrote for this exit
    /// (work#1418 — the enum alone is a lossy projection).
    pub(crate) fn label_of(&self, from: &str, to: &str) -> Option<&str> {
        self.labels
            .get(&(from.to_string(), to.to_string()))
            .map(String::as_str)
    }

    /// Classify a conclusion by its exit route (ADR-0010 rev Option A).
    /// `finished` is Petri's finish word (`success`, `cancelled`, else
    /// failure); `last_stage` names the stage that routed to `exit`.
    ///
    /// A success-shaped finish takes an `x.kind` exit only when that edge
    /// is the node's SOLE route to `exit` (fabro-843d): a node with a
    /// plain edge beside the kind edge — the mini's closeout carries
    /// `Seed closed` next to its failure-gated soft exit — left through
    /// the plain route, and the kind classification must not fire on a
    /// route the run never took. Failure-shaped finishes keep the
    /// unconditional reading.
    pub(crate) fn classify(
        &self,
        finished: &str,
        last_stage: Option<&str>,
        to_exit: &str,
    ) -> Option<RunStatus> {
        let from = last_stage?;
        let kind = self.kind_of(from, to_exit)?;
        let sole_exit_route = !self.has_plain_edge(from, to_exit);
        match (kind, finished) {
            ("boundary", "success") => None, // green needs no upgrade
            ("boundary", _) => Some(RunStatus::Succeeded {
                reason: SuccessReason::Boundary,
            }),
            ("deadlock", "success") if sole_exit_route => Some(RunStatus::HumanNeeded),
            ("soft", "success") if sole_exit_route => Some(RunStatus::Failed {
                reason: FailureReason::SoftStop,
            }),
            _ => None,
        }
    }

    /// Whether `from -> to_exit` exists WITHOUT an `x.kind` attribute:
    /// the plain route a success-shaped finish takes.
    fn has_plain_edge(&self, from: &str, to_exit: &str) -> bool {
        self.plain_edges
            .contains(&(from.to_string(), to_exit.to_string()))
    }
}

fn parse_x_kind(block: &str) -> Option<&str> {
    parse_quoted_attr(block, "x.kind")
}

/// The value of `name="…"` inside a DOT attribute block, quotes
/// excluded. Shared by the `x.kind` classifier and the `label` prose the
/// conclusion carries (work#1418).
fn parse_quoted_attr<'a>(block: &'a str, name: &str) -> Option<&'a str> {
    let marker = name;
    let start = block.find(marker)?;
    let rest = block[start + marker.len()..].trim_start();
    let rest = rest.strip_prefix('=')?;
    let rest = rest.trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(&rest[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = r#"
digraph Develop {
    start [shape=Mdiamond]
    exit  [shape=Msquare]
    planner [label="Planner"]
    planner -> exit [label="Soft exit", x.kind="soft"]
    reviewer -> exit [label="Deadlock", x.kind="deadlock"]
    tester -> exit [label="Boundary", x.kind="boundary"]
    closeout -> exit [label="Cycle complete"]
    start -> planner
}
"#;

    #[test]
    fn parses_x_kind_edges_from_graph_source() {
        let kinds = ExitKinds::parse(SOURCE);
        assert_eq!(kinds.kind_of("planner", "exit"), Some("soft"));
        assert_eq!(kinds.kind_of("reviewer", "exit"), Some("deadlock"));
        assert_eq!(kinds.kind_of("tester", "exit"), Some("boundary"));
        assert_eq!(kinds.kind_of("closeout", "exit"), None);
    }

    #[test]
    fn kind_edges_carry_their_label_prose() {
        // work#1418: the exit edge's label IS the operator-facing why —
        // the conclusion must voice it, not just the machine enum.
        let kinds = ExitKinds::parse(SOURCE);
        assert_eq!(kinds.label_of("planner", "exit"), Some("Soft exit"));
        assert_eq!(kinds.label_of("reviewer", "exit"), Some("Deadlock"));
        assert_eq!(
            kinds.label_of("tester", "exit"),
            Some("Boundary"),
            "plain label attributes parse beside x.kind"
        );
        assert_eq!(kinds.label_of("closeout", "exit"), None);
    }

    #[test]
    fn boundary_failure_upgrades_to_success_boundary() {
        let kinds = ExitKinds::parse(SOURCE);
        let status = kinds
            .classify("failed", Some("tester"), "exit")
            .expect("boundary failure upgrades");
        assert!(matches!(status, RunStatus::Succeeded {
            reason: SuccessReason::Boundary,
        }));
    }

    #[test]
    fn a_kind_edge_beside_a_plain_edge_does_not_fire_on_success() {
        // fabro-843d: the mini's closeout carries `Seed closed` (plain)
        // next to its failure-gated soft exit — a green conclusion left
        // through the plain route and must stay green.
        let source = r#"
            closeout -> exit [label="Seed closed"]
            closeout -> exit [x.kind="soft", label="Closeout failed", condition="outcome=failed"]
        "#;
        let kinds = ExitKinds::parse(source);
        assert_eq!(
            kinds.classify("success", Some("closeout"), "exit"),
            None,
            "the plain edge is the success route"
        );
    }

    #[test]
    fn a_sole_kind_exit_still_fires_on_success() {
        // probe-06's shape: the deadlock edge is the only exit route.
        // #1072: the deadlock exit is a HUMAN DECISION request — the run
        // parks as `human_needed`, never as a failure.
        let source =
            "flaky -> exit [x.kind=\"deadlock\", condition=\"nodes.flaky.generation >= 2\"]";
        let kinds = ExitKinds::parse(source);
        assert_eq!(
            kinds.classify("success", Some("flaky"), "exit"),
            Some(RunStatus::HumanNeeded)
        );
    }

    #[test]
    fn deadlock_success_parks_human_needed_and_soft_stays_soft() {
        let kinds = ExitKinds::parse(SOURCE);
        assert_eq!(
            kinds.classify("success", Some("reviewer"), "exit"),
            Some(RunStatus::HumanNeeded)
        );
        assert!(matches!(
            kinds.classify("success", Some("planner"), "exit"),
            Some(RunStatus::Failed {
                reason: FailureReason::SoftStop,
            })
        ));
    }

    #[test]
    fn plain_exits_and_green_boundaries_stay_untouched() {
        let kinds = ExitKinds::parse(SOURCE);
        assert_eq!(kinds.classify("success", Some("closeout"), "exit"), None);
        assert_eq!(kinds.classify("success", Some("tester"), "exit"), None);
    }

    /// work#1419 bench row (operator decision 2026-11-17): the develop
    /// graph's already-landed route parks needs-human. The planner routes
    /// "Already landed" to the `already_landed_park` pass-through node,
    /// whose SOLE exit edge carries `x.kind="deadlock"` — the tester
    /// fallback shape — so the classifier folds that route's green finish
    /// as `HumanNeeded`. It also pins the finding that forced the park
    /// node: a kind edge on a PLANNER exit can never fire, because
    /// `sole_exit_route` (fabro-843d) refuses to classify when plain exit
    /// siblings exist — the planner keeps "Tracker empty", "Stale basis"
    /// and "Planner failed", so its former "Blocked" kind edge was inert
    /// until work#1586 routed that label through `blocked_park`.
    #[expect(
        clippy::disallowed_methods,
        reason = "the regression test reads the checked-in develop graph synchronously"
    )]
    #[test]
    fn the_develop_already_landed_route_parks_human_needed() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../.fabro/workflows/develop/workflow.fabro");
        let source = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()));
        let kinds = ExitKinds::parse(&source);
        // The park node's exit edge: the sole route, deadlock-kind.
        assert_eq!(
            kinds.kind_of("already_landed_park", "exit"),
            Some("deadlock"),
            "the park hop must carry the deadlock kind (work#1419)"
        );
        assert!(
            !kinds.has_plain_edge("already_landed_park", "exit"),
            "the park node must keep its exit edge the SOLE route (fabro-843d)"
        );
        assert_eq!(
            kinds.classify("success", Some("already_landed_park"), "exit"),
            Some(RunStatus::HumanNeeded),
            "the already-landed route parks a green finish as a decision request (work#1419)"
        );
        // The finding that forced the pass-through shape: the planner's
        // own exit pair keeps plain siblings, so a kind edge there — the
        // "Blocked" edge — never fires, and the planner's routes stay
        // natural completions.
        assert!(
            kinds.has_plain_edge("planner", "exit"),
            "the planner's plain exit siblings are the reason a planner-edge kind cannot fire"
        );
        assert_eq!(
            kinds.classify("success", Some("planner"), "exit"),
            None,
            "a kind edge beside plain siblings stays inert (fabro-843d): the planner-edge park was impossible, the park node is the fix (work#1419)"
        );
    }

    /// The regression pin for denkhaus/work#1586: a planner-Blocked
    /// finish must classify `HumanNeeded`, never plain-succeeded. The
    /// old shape carried `x.kind="deadlock"` on the planner's own exit
    /// edge beside its plain siblings, so `sole_exit_route` (fabro-843d)
    /// refused to fire and a Blocked run finished green on the board.
    /// The fix routes "Blocked" through the `blocked_park` pass-through
    /// node — the `already_landed_park` contract (work#1419) — whose
    /// sole exit edge carries the deadlock kind. This pin is red against
    /// the old graph shape.
    #[expect(
        clippy::disallowed_methods,
        reason = "the regression test reads the checked-in develop graph synchronously"
    )]
    #[test]
    fn the_planner_blocked_route_parks_human_needed() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../.fabro/workflows/develop/workflow.fabro");
        let source = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()));
        let kinds = ExitKinds::parse(&source);
        // The planner routes its exact "Blocked" label into the park hop.
        assert!(
            kinds
                .plain_edges
                .contains(&("planner".to_string(), "blocked_park".to_string())),
            "the planner's Blocked label must route through the blocked_park hop (work#1586)"
        );
        // The park node's exit edge: the sole route, deadlock-kind.
        assert_eq!(
            kinds.kind_of("blocked_park", "exit"),
            Some("deadlock"),
            "the park hop must carry the deadlock kind (work#1586)"
        );
        assert!(
            !kinds.has_plain_edge("blocked_park", "exit"),
            "the park node must keep its exit edge the SOLE route (fabro-843d)"
        );
        assert_eq!(
            kinds.classify("success", Some("blocked_park"), "exit"),
            Some(RunStatus::HumanNeeded),
            "a planner-Blocked finish parks human_needed, never plain-succeeded (work#1586)"
        );
    }

    /// The regression pin for fabro-8615, originally on the revisor
    /// graph that exposed it, ported to the conductor graph when the
    /// revisor retired (ADR-0038 stage 4), and re-pointed to the
    /// develop graph when the conductor retired (ADR-0039 stage G):
    /// comment lines carry `->` and `]`, and bare edges sit beside
    /// them. Both shapes used to swallow plain routes, so a green pass
    /// classified as `Failed { SoftStop }` and the run showed a
    /// misleading `failed` (fabro-79ba).
    #[expect(
        clippy::disallowed_methods,
        reason = "the regression test reads the checked-in develop graph synchronously"
    )]
    #[test]
    fn the_real_develop_graph_keeps_its_plain_edges_against_comment_lines() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../.fabro/workflows/develop/workflow.fabro");
        let source = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()));
        let kinds = ExitKinds::parse(&source);
        assert!(
            kinds.has_plain_edge("start", "env_guard"),
            "the plain start edge survives the comment lines"
        );
        assert_eq!(kinds.kind_of("reporter", "exit"), Some("soft"));
        assert_eq!(
            kinds.classify("success", Some("reporter"), "exit"),
            None,
            "a green reporter pass stays green beside the soft kind edge"
        );
        assert!(
            kinds
                .edges
                .keys()
                .chain(kinds.plain_edges.iter())
                .all(|(from, to)| !from.starts_with("//")
                    && !to.starts_with("//")
                    && !from.contains(' ')
                    && !to.contains(' ')),
            "no comment fragment becomes an edge key: {:?} {:?}",
            kinds.edges,
            kinds.plain_edges
        );
    }
}
