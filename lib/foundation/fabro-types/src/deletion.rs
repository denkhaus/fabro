//! The deletion blocker vocabulary (ADR-0057, denkhaus/work#1842,
//! denkhaus/work#2055): the ten fixed codes a run's public contract
//! names on the wire, in the
//! order the evaluator returns them (declaration order is the wire
//! order). The EVALUATION lives in the server's delete door
//! (`fabro-server::server::handler::deletion::evaluate_deletion_blockers`)
//! — the one home for the rule; this module carries only the shared
//! vocabulary the door, the run summary and the generated API type
//! reuse, so the surfaces cannot drift.

use serde::{Deserialize, Serialize};

/// One fixed reason a run may not be deleted (ADR-0057). A run is
/// **deletable** when no blocker stands on it. The codes ride the run
/// summary's `deletion_blockers` and the delete refusal's
/// `meta.deletion_blockers` alike.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    strum::Display,
    strum::EnumString,
    strum::IntoStaticStr,
    strum::VariantArray,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum DeletionBlocker {
    /// The run is not terminal.
    RunActive,
    /// The run waits for a human answer.
    HumanNeeded,
    /// The run holds a claim in state granted or active.
    LiveClaim,
    /// A record's derived triage state is `untriaged`.
    UntriagedObservations,
    /// A record's derived triage state is `filing_blocked`.
    FilingBlocked,
    /// A directly linked item is open.
    OpenLinkedItems,
    /// A directly linked item is being worked.
    InProgressLinkedItems,
    /// The run's current work item (`current_work_item`) resolves to an
    /// open item (denkhaus/work#2055): the association the claim named
    /// survives the run's terminal state, and its work is un-landed.
    OpenCurrentWorkItem,
    /// The run's pull request is open, or its state is unknown.
    PrOpen,
    /// The run published a branch, or its pull request creation failed,
    /// and has no pull request.
    PublishWithoutPr,
}

impl DeletionBlocker {
    /// The code's human meaning: the one display-facing rendering every
    /// CLI surface shares (work#1935). This table is the canonical
    /// runtime source — the doc comments above are its human reference,
    /// kept in step by hand, and the unit test below pins every row's
    /// exact text so an accidental edit surfaces. A wording touch to a
    /// doc comment does not propagate by itself: adjust the table (and
    /// the test) in the same change.
    #[must_use]
    pub fn meaning(self) -> &'static str {
        match self {
            Self::RunActive => "The run is not terminal.",
            Self::HumanNeeded => "The run waits for a human answer.",
            Self::LiveClaim => "The run holds a claim in state granted or active.",
            Self::UntriagedObservations => "A record's derived triage state is `untriaged`.",
            Self::FilingBlocked => "A record's derived triage state is `filing_blocked`.",
            Self::OpenLinkedItems => "A directly linked item is open.",
            Self::InProgressLinkedItems => "A directly linked item is being worked.",
            Self::OpenCurrentWorkItem => "The run's current work item resolves to an open item.",
            Self::PrOpen => "The run's pull request is open, or its state is unknown.",
            Self::PublishWithoutPr => {
                "The run published a branch, or its pull request creation failed, and has no \
                 pull request."
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::DeletionBlocker;

    /// The wire names each code exactly as the design record spells it
    /// (denkhaus/work#1842): strum's Display and serde's serialization
    /// agree, so the refusal's hand-built `meta` array and the summary
    /// field can never drift apart.
    #[test]
    fn every_code_serializes_to_its_design_record_name() {
        let expected = [
            ("run_active", DeletionBlocker::RunActive),
            ("human_needed", DeletionBlocker::HumanNeeded),
            ("live_claim", DeletionBlocker::LiveClaim),
            (
                "untriaged_observations",
                DeletionBlocker::UntriagedObservations,
            ),
            ("filing_blocked", DeletionBlocker::FilingBlocked),
            ("open_linked_items", DeletionBlocker::OpenLinkedItems),
            (
                "in_progress_linked_items",
                DeletionBlocker::InProgressLinkedItems,
            ),
            (
                "open_current_work_item",
                DeletionBlocker::OpenCurrentWorkItem,
            ),
            ("pr_open", DeletionBlocker::PrOpen),
            ("publish_without_pr", DeletionBlocker::PublishWithoutPr),
        ];
        for (wire, code) in expected {
            assert_eq!(code.to_string(), wire, "Display names the wire code");
            assert_eq!(
                serde_json::to_value(code).unwrap(),
                wire,
                "serde names the wire code"
            );
            assert_eq!(
                serde_json::from_value::<DeletionBlocker>(serde_json::Value::String(
                    wire.to_string()
                ))
                .unwrap(),
                code,
                "serde parses the wire code back"
            );
        }
    }

    /// Declaration order is the wire order (ADR-0057): the ten codes
    /// stand in the design record's order, and the evaluator's fixed
    /// output order rides the same slice.
    #[test]
    fn declaration_order_is_the_wire_order() {
        assert_eq!(<DeletionBlocker as strum::VariantArray>::VARIANTS, &[
            DeletionBlocker::RunActive,
            DeletionBlocker::HumanNeeded,
            DeletionBlocker::LiveClaim,
            DeletionBlocker::UntriagedObservations,
            DeletionBlocker::FilingBlocked,
            DeletionBlocker::OpenLinkedItems,
            DeletionBlocker::InProgressLinkedItems,
            DeletionBlocker::OpenCurrentWorkItem,
            DeletionBlocker::PrOpen,
            DeletionBlocker::PublishWithoutPr,
        ]);
    }

    /// Pins every `meaning` row's exact text — the table is the
    /// canonical runtime source (work#1935), the doc comments above are
    /// its hand-kept human reference, and this test is the guard that
    /// surfaces an accidental edit to either side of that pairing.
    #[test]
    fn meaning_renders_each_doc_comment_sentence() {
        let expected = [
            (DeletionBlocker::RunActive, "The run is not terminal."),
            (
                DeletionBlocker::HumanNeeded,
                "The run waits for a human answer.",
            ),
            (
                DeletionBlocker::LiveClaim,
                "The run holds a claim in state granted or active.",
            ),
            (
                DeletionBlocker::UntriagedObservations,
                "A record's derived triage state is `untriaged`.",
            ),
            (
                DeletionBlocker::FilingBlocked,
                "A record's derived triage state is `filing_blocked`.",
            ),
            (
                DeletionBlocker::OpenLinkedItems,
                "A directly linked item is open.",
            ),
            (
                DeletionBlocker::InProgressLinkedItems,
                "A directly linked item is being worked.",
            ),
            (
                DeletionBlocker::OpenCurrentWorkItem,
                "The run's current work item resolves to an open item.",
            ),
            (
                DeletionBlocker::PrOpen,
                "The run's pull request is open, or its state is unknown.",
            ),
            (
                DeletionBlocker::PublishWithoutPr,
                "The run published a branch, or its pull request creation failed, and has no \
                 pull request.",
            ),
        ];
        for (code, meaning) in expected {
            assert_eq!(code.meaning(), meaning, "the pinned rendering of the code");
            assert!(!code.meaning().is_empty());
        }
    }
}
