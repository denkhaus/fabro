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
//! - `x.kind="deadlock"` + a success-shaped finish → `Blocked { Parked }`
//!   (fabro-b907/#1072 heritage, work#1908 flip: the guard routed green work to
//!   a deadlock exit; work is preserved, a human decides — the park lands in
//!   the blocked column, the "not in order" signal).
//! - `x.kind="soft"` + a success-shaped finish → `Blocked { SoftStop }`
//!   (work#1995, operator grill 2026-12-06: a soft stop PARKS on the first
//!   strike — infrastructure could not finish, the park pins the claim, and a
//!   human reads the reason before any retry; supersedes ADR-0010's `Failed {
//!   SoftStop }` re-entry shape).

use std::collections::{BTreeMap, BTreeSet};

use fabro_types::{BlockedReason, RunStatus, SuccessReason};

use crate::fork_dot_edges;

/// One `x.kind` edge to `exit`: its kind, its DOT label (work#1418 prose)
/// and its condition as written — the sibling discriminator work#1735
/// added (a (from, to) key alone cannot tell two kind edges apart).
#[derive(Debug, Default, Clone, PartialEq)]
struct KindEdge {
    kind:      String,
    label:     Option<String>,
    condition: Option<String>,
}

/// Exit kinds by (from-node, to-node) parsed from the DOT `graph_source`.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct ExitKinds {
    /// Every `x.kind` edge per (from, to), in declaration order — sibling
    /// kind edges (the develop reviewer's deadlock guard beside its soft
    /// failure exit) stay distinguishable (work#1735).
    edges:       BTreeMap<(String, String), Vec<KindEdge>>,
    /// Edges without an `x.kind` — the plain routes a success-shaped
    /// finish takes (fabro-843d: a kind edge beside a plain one is not
    /// the exit a green conclusion used).
    plain_edges: BTreeSet<(String, String)>,
}

impl ExitKinds {
    /// Parse `x.kind="…"` edge attributes from raw DOT text through the
    /// shared edge scan ([`crate::fork_dot_edges`]), which owns the fabro
    /// files' edge syntax (`a -> b [label="…", x.kind="soft"]`,
    /// multi-line attributes and comments included).
    pub(crate) fn parse(graph_source: &str) -> Self {
        let mut edges: BTreeMap<(String, String), Vec<KindEdge>> = BTreeMap::new();
        let mut plain_edges = BTreeSet::new();
        fork_dot_edges::for_each_edge(graph_source, |from, to, attrs| {
            let key = (from.to_string(), to.to_string());
            match parse_x_kind(attrs) {
                Some(kind) => {
                    let entry = KindEdge {
                        kind:      kind.to_string(),
                        label:     parse_quoted_attr(attrs, "label").map(str::to_string),
                        condition: parse_quoted_attr(attrs, "condition").map(str::to_string),
                    };
                    edges.entry(key).or_default().push(entry);
                }
                None => {
                    plain_edges.insert(key);
                }
            }
        });
        Self { edges, plain_edges }
    }

    /// The exit kind of the edge `from -> to`, when it carries one. With
    /// sibling kind edges the key alone is ambiguous; this returns the
    /// LAST declared sibling — the legacy reading `kind_of` callers had
    /// before work#1735 (they assert single-edge shapes).
    #[cfg(test)]
    pub(crate) fn kind_of(&self, from: &str, to: &str) -> Option<&str> {
        self.siblings(from, to)
            .and_then(|siblings| siblings.last())
            .map(|edge| edge.kind.as_str())
    }

    /// The node's kind edges to `to`, in declaration order.
    fn siblings(&self, from: &str, to: &str) -> Option<&[KindEdge]> {
        self.edges
            .get(&(from.to_string(), to.to_string()))
            .map(Vec::as_slice)
    }

    /// The kind edge a conclusion's finish actually took (work#1735).
    ///
    /// Sibling kind edges share their (from, to) key, so the finish word
    /// is the discriminator: a SUCCESS-shaped finish cannot have taken an
    /// edge whose condition is exactly `outcome=failed` — that condition
    /// is false on this finish. When exactly one sibling survives, that
    /// edge fired; when the filter decides nothing (no sibling is
    /// outcome-gated, or several survive), the last declared sibling
    /// keeps the legacy reading.
    fn fired_edge(&self, from: &str, to: &str, finished: &str) -> Option<&KindEdge> {
        let siblings = self.siblings(from, to)?;
        let survivor = siblings
            .iter()
            .filter(|edge| !is_outcome_failed(edge.condition.as_deref()))
            .collect::<Vec<_>>();
        if finished == "success" && survivor.len() == 1 {
            return survivor.first().copied();
        }
        siblings.last()
    }

    /// The DOT `label` prose of the `x.kind` edge `from -> to` the
    /// finish took: the operator-facing WHY the graph's author wrote for
    /// this exit (work#1418 — the enum alone is a lossy projection).
    /// Sibling kind edges resolve through [`Self::fired_edge`], so a
    /// green finish never voices an unfired soft sibling's label
    /// (work#1735).
    pub(crate) fn label_of(&self, from: &str, to: &str, finished: &str) -> Option<&str> {
        self.fired_edge(from, to, finished)
            .and_then(|edge| edge.label.as_deref())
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
    /// unconditional reading. Sibling kind edges resolve through
    /// [`Self::fired_edge`] (work#1735: the classification carries the
    /// kind of the edge that FIRED, never an unfired sibling's).
    pub(crate) fn classify(
        &self,
        finished: &str,
        last_stage: Option<&str>,
        to_exit: &str,
    ) -> Option<RunStatus> {
        let from = last_stage?;
        let edge = self.fired_edge(from, to_exit, finished)?;
        let sole_exit_route = !self.has_plain_edge(from, to_exit);
        match (edge.kind.as_str(), finished) {
            ("boundary", "success") => None, // green needs no upgrade
            ("boundary", _) => Some(RunStatus::Succeeded {
                reason: SuccessReason::Boundary,
            }),
            ("deadlock", "success") if sole_exit_route => Some(RunStatus::Blocked {
                blocked_reason: BlockedReason::Parked,
            }),
            ("soft", "success") if sole_exit_route => Some(RunStatus::Blocked {
                blocked_reason: BlockedReason::SoftStop,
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

/// Whether a condition, as written, is exactly the `outcome=failed` test —
/// provably false on a success-shaped finish (work#1735's discriminator).
/// Compound conditions stay unread: an `&&` sibling may be true on a green
/// finish through its other arm, so only the exact spelling discriminates.
fn is_outcome_failed(condition: Option<&str>) -> bool {
    condition.is_some_and(|text| text.trim() == "outcome=failed")
}

fn parse_x_kind(block: &str) -> Option<&str> {
    parse_quoted_attr(block, "x.kind")
}

/// The value of `name="…"` inside a DOT attribute block, quotes
/// excluded. Shared by the `x.kind` classifier and the `label` prose the
/// conclusion carries (work#1418).
///
/// An occurrence counts only at an attribute boundary on BOTH sides
/// (work#1431 left, denkhaus/work#1855 right): a name with an identifier
/// glued to either end is not this attribute, and the scan skips it to
/// the next occurrence.
fn parse_quoted_attr<'a>(block: &'a str, name: &str) -> Option<&'a str> {
    block
        .match_indices(name)
        .find(|(start, _)| {
            is_attr_boundary(block, *start) && is_attr_end(block, *start + name.len())
        })
        .and_then(|(start, _)| attr_value_after(block, start + name.len()))
}

/// Whether the name occurrence at `start` begins at an attribute
/// boundary: the character before it is whitespace, `[`, or `,` — or it
/// opens the block (denkhaus/work#1431). Without the anchor, a substring
/// `label` match inside `xlabel=` / `headlabel=` would read the wrong
/// attribute's value; the same held latently for `x.kind`.
fn is_attr_boundary(block: &str, start: usize) -> bool {
    start == 0
        || block[..start]
            .chars()
            .next_back()
            .is_some_and(|before| before.is_whitespace() || before == '[' || before == ',')
}

/// Whether the name occurrence ending at `end` ends at an attribute
/// boundary: the next non-whitespace character is `=` (denkhaus/work#1855).
/// Without this anchor, `labelfoo=` passes the left check for `label`
/// and, because it has no value at that position, shadows a genuine
/// `label=` declared later in the block.
fn is_attr_end(block: &str, end: usize) -> bool {
    block[end..].trim_start().starts_with('=')
}

/// The value text after the name occurrence at `start` (quotes excluded).
fn attr_value_after(block: &str, after_name: usize) -> Option<&str> {
    let rest = block[after_name..].trim_start();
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
        assert_eq!(
            kinds.label_of("planner", "exit", "success"),
            Some("Soft exit")
        );
        assert_eq!(
            kinds.label_of("reviewer", "exit", "success"),
            Some("Deadlock")
        );
        assert_eq!(
            kinds.label_of("tester", "exit", "success"),
            Some("Boundary"),
            "plain label attributes parse beside x.kind"
        );
        assert_eq!(kinds.label_of("closeout", "exit", "success"), None);
    }

    /// denkhaus/work#1431: attribute-name matching is boundary-anchored.
    /// A substring `label` inside `xlabel=` / `headlabel=` — real Graphviz
    /// edge attributes — must not satisfy the `label` lookup, and a name
    /// glued to a preceding identifier must not satisfy `x.kind`.
    #[test]
    fn attribute_matching_is_boundary_anchored() {
        let source = r#"
            node -> exit [headlabel="Head", x.kind="deadlock", label="Body", xlabel="Tail"]
        "#;
        let kinds = ExitKinds::parse(source);
        assert_eq!(
            kinds.label_of("node", "exit", "success"),
            Some("Body"),
            "label must read the label attribute, not x/headlabel"
        );
        assert_eq!(
            parse_quoted_attr(source, "label"),
            Some("Body"),
            "a rejected substring match skips to the genuine boundary match"
        );
        assert_eq!(
            parse_quoted_attr(source, "xlabel"),
            Some("Tail"),
            "suffixed attributes still resolve through their own name"
        );
        // A kind-looking name glued to a preceding identifier is not the
        // `x.kind` attribute — the edge below is PLAIN.
        let glued = r#"node -> exit [attrs.x.kind="soft", label="Glued"]"#;
        let kinds = ExitKinds::parse(glued);
        assert_eq!(
            kinds.classify("success", Some("node"), "exit"),
            None,
            "x.kind must not match inside attrs.x.kind"
        );
        assert!(
            kinds.has_plain_edge("node", "exit"),
            "the glued edge is a plain route"
        );
    }

    /// denkhaus/work#1855: the anchor holds on BOTH sides. A name with an
    /// identifier glued on its RIGHT (`labelfoo=`) shares the name's
    /// prefix and has a boundary character before it, so the left anchor
    /// alone lets it through — the name must end where `=` begins.
    #[test]
    fn attribute_matching_is_anchored_on_the_right() {
        let right_glued = r#"node -> exit [labelfoo="Glued"]"#;
        assert_eq!(
            parse_quoted_attr(right_glued, "label"),
            None,
            "labelfoo is not the label attribute"
        );
        assert_eq!(
            ExitKinds::parse(right_glued).label_of("node", "exit", "success"),
            None,
            "a right-glued name yields no label prose"
        );
        assert_eq!(
            parse_quoted_attr(r#"node -> exit [labelfoo="Glued", label="Body"]"#, "label"),
            Some("Body"),
            "a rejected right-glued occurrence skips to the genuine attribute"
        );
        // The `=` may carry whitespace on either side.
        assert_eq!(
            parse_quoted_attr(r#"node -> exit [label = "Spaced"]"#, "label"),
            Some("Spaced"),
            "whitespace around the equals sign still resolves"
        );
        // The same holds for the kind attribute: a right-glued name makes
        // the edge PLAIN.
        let kinds = ExitKinds::parse(r#"node -> exit [x.kindfoo="soft"]"#);
        assert!(
            kinds.has_plain_edge("node", "exit"),
            "x.kind must not match inside x.kindfoo"
        );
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
        // work#1908: the deadlock exit is the PARK — the run lands as
        // `blocked(parked)`, the blocked column's "not in order" signal,
        // never as a failure.
        let source =
            "flaky -> exit [x.kind=\"deadlock\", condition=\"nodes.flaky.generation >= 2\"]";
        let kinds = ExitKinds::parse(source);
        assert_eq!(
            kinds.classify("success", Some("flaky"), "exit"),
            Some(RunStatus::Blocked {
                blocked_reason: BlockedReason::Parked,
            })
        );
    }

    /// work#1735: sibling kind edges share their (from, to) key, and the
    /// finish word discriminates. The develop reviewer's shape: a
    /// deadlock guard beside a soft `outcome=failed` exit — the incident's
    /// run took the guard edge and classified `soft_stop` with the soft
    /// sibling's label, an edge whose condition was FALSE on the finish.
    /// A success-shaped finish resolves to the survivor, kind and label
    /// both.
    #[test]
    fn a_success_finish_takes_the_sibling_the_outcome_gate_did_not_block() {
        let source = r#"
            reviewer -> exit [x.kind="deadlock", label="Review deadlock (3 cycles, needs a human)", condition="nodes.reviewer.generation >= 3"]
            reviewer -> exit [x.kind="soft", label="Reviewer failed (next run re-enters)", condition="outcome=failed"]
        "#;
        let kinds = ExitKinds::parse(source);
        assert_eq!(
            kinds.classify("success", Some("reviewer"), "exit"),
            Some(RunStatus::Blocked {
                blocked_reason: BlockedReason::Parked,
            }),
            "the guard edge fired; the soft sibling's outcome gate was false"
        );
        assert_eq!(
            kinds.label_of("reviewer", "exit", "success"),
            Some("Review deadlock (3 cycles, needs a human)"),
            "the label of the edge that fired, not the unfired soft sibling's"
        );
    }

    /// The discriminator is exact: a compound condition containing
    /// `outcome=failed` may be true on a green finish through its other
    /// arm, so it does not exclude the sibling — the legacy last-declared
    /// reading stands (work#1735 keeps the rule provable, not heuristic).
    #[test]
    fn a_compound_outcome_condition_does_not_discriminate() {
        let source = r#"
            node -> exit [x.kind="deadlock", label="Guard", condition="nodes.node.generation >= 3"]
            node -> exit [x.kind="soft", label="Soft", condition="outcome=failed && nodes.node.generation < 2"]
        "#;
        let kinds = ExitKinds::parse(source);
        assert_eq!(
            kinds.classify("success", Some("node"), "exit"),
            Some(RunStatus::Blocked {
                blocked_reason: BlockedReason::SoftStop,
            }),
            "no unique survivor: the last declared sibling keeps the legacy reading"
        );
        assert_eq!(kinds.label_of("node", "exit", "success"), Some("Soft"));
    }

    /// A failure-shaped finish never filters: the outcome-gated sibling
    /// may well have fired, and failure finishes keep the unconditional
    /// (legacy) reading (fabro-843d's failure arm).
    #[test]
    fn a_failure_finish_keeps_the_unfiltered_reading() {
        let source = r#"
            node -> exit [x.kind="soft", label="Soft", condition="outcome=failed"]
            node -> exit [x.kind="boundary", label="Guarded boundary", condition="nodes.node.generation >= 3"]
        "#;
        let kinds = ExitKinds::parse(source);
        assert_eq!(
            kinds.classify("failed", Some("node"), "exit"),
            Some(RunStatus::Succeeded {
                reason: SuccessReason::Boundary,
            }),
            "the last declared sibling classifies a failure finish as before"
        );
    }

    #[test]
    fn deadlock_success_parks_blocked_parked_and_soft_parks_blocked_soft_stop() {
        let kinds = ExitKinds::parse(SOURCE);
        assert_eq!(
            kinds.classify("success", Some("reviewer"), "exit"),
            Some(RunStatus::Blocked {
                blocked_reason: BlockedReason::Parked,
            })
        );
        assert!(matches!(
            kinds.classify("success", Some("planner"), "exit"),
            Some(RunStatus::Blocked {
                blocked_reason: BlockedReason::SoftStop,
            })
        ));
    }

    /// work#1995 (operator grill 2026-12-06, REVISED in the same session):
    /// a soft stop PARKS — always, on the first strike. The
    /// release-and-reclaim effect of `failed(soft_stop)` was the
    /// wall-running machine itself (the live treadmill, run
    /// 01M95Q192XN399QK495Y8F28E6 on work#1542); the park pins the claim
    /// so attention comes before any retry. This pin is red against the
    /// pre-work#1995 classifier.
    #[test]
    fn a_soft_stop_parks_blocked_on_the_first_strike() {
        let kinds = ExitKinds::parse(SOURCE);
        let status = kinds
            .classify("success", Some("planner"), "exit")
            .expect("the soft exit classifies");
        assert_eq!(
            status,
            RunStatus::Blocked {
                blocked_reason: BlockedReason::SoftStop,
            },
            "the first strike parks blocked(soft_stop), never failed(soft_stop)"
        );
        assert!(
            !status.is_terminal(),
            "the park is non-terminal: no breaker strike"
        );
    }

    #[test]
    fn plain_exits_and_green_boundaries_stay_untouched() {
        let kinds = ExitKinds::parse(SOURCE);
        assert_eq!(kinds.classify("success", Some("closeout"), "exit"), None);
        assert_eq!(kinds.classify("success", Some("tester"), "exit"), None);
    }

    /// work#1419 bench row (operator decision 2026-11-17): the develop
    /// graph's already-landed route parks — post-flip (work#1908) as the
    /// blocked-parked shape. The planner routes
    /// "Already landed" to the `already_landed_park` pass-through node,
    /// whose SOLE exit edge carries `x.kind="deadlock"` — the tester
    /// fallback shape — so the classifier folds that route's green finish
    /// as `HumanNeeded`. It also pins the finding that forced the park
    /// node: a kind edge on a PLANNER exit can never fire, because
    /// `sole_exit_route` (fabro-843d) refuses to classify when plain exit
    /// siblings exist — the planner keeps "Tracker empty" and "Stale
    /// basis" (and kept "Planner failed" until work#1865 routed that
    /// label through `planner_failed_exit`), so its former "Blocked"
    /// kind edge was inert until work#1586 routed that label through
    /// `blocked_park`.
    #[expect(
        clippy::disallowed_methods,
        reason = "the regression test reads the checked-in develop graph synchronously"
    )]
    #[test]
    fn the_develop_already_landed_route_parks_blocked_parked() {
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
            Some(RunStatus::Blocked {
                blocked_reason: BlockedReason::Parked,
            }),
            "the already-landed route parks a green finish in the blocked column (work#1419, work#1908)"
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
    fn the_planner_blocked_route_parks_blocked_parked() {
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
            Some(RunStatus::Blocked {
                blocked_reason: BlockedReason::Parked,
            }),
            "a planner-Blocked finish parks blocked(parked), never plain-succeeded (work#1586, work#1908)"
        );
    }

    /// The regression pin for denkhaus/work#1865, re-pointed by
    /// denkhaus/work#1995: a planner-FAILED finish must end the run
    /// blocked(soft_stop), never plain-succeeded. The incident route —
    /// `planner -> exit [label="Planner failed",
    /// condition="outcome=failed"]`, a PLAIN edge beside the planner's
    /// plain exit siblings — consumed the failure as control flow: the
    /// exit stage succeeded, the terminal fold took the exit stage's
    /// outcome, and a run whose gate was red and whose last four stage
    /// attempts were failures concluded SUCCEEDED (PR #769 was then
    /// requested from that green verdict). The fix routes "Planner
    /// failed" through the `planner_failed_exit` pass-through node —
    /// the `blocked_park` contract (work#1586) with the SOFT kind (a
    /// planner failure is the reviewer/reporter soft-exit class: work
    /// preserved) — whose sole exit edge makes `sole_exit_route`
    /// (fabro-843d) fire. work#1865 classified that finish
    /// `Failed { SoftStop }`; work#1995 parks it: the soft stop is the
    /// first-strike park, its claim pinned until the operator's
    /// disposition. This pin is red against the pre-work#1995 shapes.
    #[expect(
        clippy::disallowed_methods,
        reason = "the regression test reads the checked-in develop graph synchronously"
    )]
    #[test]
    fn the_planner_failed_route_parks_blocked_soft_stop() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../.fabro/workflows/develop/workflow.fabro");
        let source = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()));
        let kinds = ExitKinds::parse(&source);
        // The planner routes its outcome=failed exit into the hop, not
        // straight to exit.
        assert!(
            kinds
                .plain_edges
                .contains(&("planner".to_string(), "planner_failed_exit".to_string())),
            "the planner's outcome=failed exit must route through the planner_failed_exit hop (work#1865)"
        );
        // The hop node's exit edge: the sole route, soft-kind.
        assert_eq!(
            kinds.kind_of("planner_failed_exit", "exit"),
            Some("soft"),
            "the hop must carry the soft kind (work#1865): a planner failure parks blocked(soft_stop) (work#1995)"
        );
        assert!(
            !kinds.has_plain_edge("planner_failed_exit", "exit"),
            "the hop must keep its exit edge the SOLE route (fabro-843d)"
        );
        assert_eq!(
            kinds.classify("success", Some("planner_failed_exit"), "exit"),
            Some(RunStatus::Blocked {
                blocked_reason: BlockedReason::SoftStop,
            }),
            "a planner-failed finish parks blocked(soft_stop), never plain-succeeded (work#1865, work#1995)"
        );
        assert_eq!(
            kinds.label_of("planner_failed_exit", "exit", "success"),
            Some("Planner failed (next run re-enters)"),
            "the fold's reason names the failed stage (work#1418, work#1865)"
        );
    }

    /// The regression pin for denkhaus/work#1994: a planner
    /// "Verification-only" finish parks blocked(parked), never
    /// `failed(soft_stop)`. The incident route was `planner -> evidence
    /// [label="Verification-only"]`: nothing changed since the run base
    /// (the criteria were already met), so the evidence no-op guard
    /// fired `no_op_empty_diff` twice and the lap took the soft exit —
    /// item open, claim released, the treadmill burned a lap per slot
    /// and marched the gear breaker. The fix routes the label through
    /// the `already_landed_park` pass-through node (work#1419): a
    /// criteria-already-met claim is the already-landed verdict without
    /// a referencing commit, so the run parks needs-human with the
    /// claim pinned. This pin is red against the old graph shape.
    #[expect(
        clippy::disallowed_methods,
        reason = "the regression test reads the checked-in develop graph synchronously"
    )]
    #[test]
    fn the_verification_only_route_parks_blocked_parked() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../.fabro/workflows/develop/workflow.fabro");
        let source = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()));
        let kinds = ExitKinds::parse(&source);
        assert!(
            kinds
                .plain_edges
                .contains(&("planner".to_string(), "already_landed_park".to_string())),
            "the planner's park labels must route through the already_landed_park hop (work#1994)"
        );
        assert!(
            !kinds
                .plain_edges
                .contains(&("planner".to_string(), "evidence".to_string())),
            "the Verification-only route must no longer reach evidence: an empty diff there is the no-op soft exit (work#1994)"
        );
        assert_eq!(
            kinds.classify("success", Some("already_landed_park"), "exit"),
            Some(RunStatus::Blocked {
                blocked_reason: BlockedReason::Parked,
            }),
            "a verification-only finish parks blocked(parked), never failed(soft_stop) (work#1994)"
        );
    }

    /// The regression pin for denkhaus/work#1994: a planner "Stale
    /// basis" finish parks blocked(parked), never plain-succeeded. The
    /// incident route was a PLAIN edge `planner -> exit [label="Stale
    /// basis"]` beside the planner's plain exit siblings: the exit
    /// stage succeeded, the lap concluded SUCCEEDED with an empty diff,
    /// the adjudicator released the claim through merge=refused, and
    /// the next lap re-claimed the item — silent, no breaker strike,
    /// green on the board (run 01M95YRF32K6D2AFCWFH7QSPJ6 on
    /// work#1590). The fix routes the label through the new
    /// `stale_basis_park` pass-through node — the `blocked_park`
    /// contract (work#1586) — so the claim stays pinned until the
    /// operator's triage. This pin is red against the old graph shape.
    #[expect(
        clippy::disallowed_methods,
        reason = "the regression test reads the checked-in develop graph synchronously"
    )]
    #[test]
    fn the_stale_basis_route_parks_blocked_parked() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../.fabro/workflows/develop/workflow.fabro");
        let source = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()));
        let kinds = ExitKinds::parse(&source);
        assert!(
            kinds
                .plain_edges
                .contains(&("planner".to_string(), "stale_basis_park".to_string())),
            "the planner's Stale basis label must route through the stale_basis_park hop (work#1994)"
        );
        assert_eq!(
            kinds.kind_of("stale_basis_park", "exit"),
            Some("deadlock"),
            "the stale-basis hop must carry the deadlock kind (work#1994)"
        );
        assert!(
            !kinds.has_plain_edge("stale_basis_park", "exit"),
            "the stale-basis hop must keep its exit edge the SOLE route (fabro-843d)"
        );
        assert_eq!(
            kinds.classify("success", Some("stale_basis_park"), "exit"),
            Some(RunStatus::Blocked {
                blocked_reason: BlockedReason::Parked,
            }),
            "a stale-basis finish parks blocked(parked), never plain-succeeded (work#1994)"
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
