//! The verdict-write transition table (denkhaus/work#2172): the ONE
//! classifier every verdict-write surface shares — today the HTTP mark
//! door (`POST /runs/{id}/orchestration`), which serves the agent tool
//! (`fabro_run_mark`), the CLI twin (`fabro run mark`), and the gears'
//! fast paths. Before the table the door was last-write-wins: any write
//! overwrote the field's latest verdict, so a principal could re-verdict
//! a settled run (the failed adjudicator lap of 2026-12-12 re-verdicted
//! one run ELEVEN times inside a lap and flipped it to refused after its
//! item had closed — work#2165), and refused verdicts overwrote
//! verified ones minutes after the settle (PR #958's operator-attention
//! section).
//!
//! The table is per FIELD (`merge` and `closable` are independent) and
//! aligned with the adjudication queue's anti-join: the verdicts the
//! queue drops ([`OrchestrationVerdict::is_settled`]) are exactly the
//! verdicts that close a field, and `parked` — the one unsettled
//! verdict — stays writable (park evidence updates, park resolution).
//! `pending` is deliberately not a verdict value (it is the absence of
//! a record), so its row is the first mark. Refusal is by
//! [`OrchestrationVerdict::is_settled`], never by name, so a verdict
//! variant added settled joins the closed set with the queue.
//!
//! Deliberately NOT a precondition: a `refused` verdict with a live
//! claim stays legal — that write IS the designed release mechanism
//! (the fabro-work hold seam's refusal arm), and the PR-creation race
//! is the queue doors' business (work#2167, pool re-admission
//! work#2115), never this table's.

use std::fmt;

use crate::{OrchestrationField, OrchestrationVerdict};

/// The refusal's stable wire code: the mark door answers a write a
/// settled field cannot take with HTTP 409 and this code (the shape the
/// `orchestration_verified_not_closable` refusal set).
pub const VERDICT_SETTLED_WIRE_CODE: &str = "verdict_settled";

/// One transition refusal: the field, the settled verdict it closed
/// under, and the proposed write. `current` is always a settled
/// verdict — the classifier refuses nothing else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerdictTransitionError {
    /// The orchestration field the write named.
    pub field:    OrchestrationField,
    /// The field's latest verdict — the settled one.
    pub current:  OrchestrationVerdict,
    /// The verdict the write proposed.
    pub proposed: OrchestrationVerdict,
}

impl fmt::Display for VerdictTransitionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the target's `{}` verdict is settled at `{}` — a settled field accepts no \
             further write, the same value included (a second mark pollutes the verdict \
             record stream). Legal writes: the first mark on a pending field, and any \
             verdict on a parked field (park evidence updates, park resolution)",
            self.field, self.current,
        )
    }
}

impl std::error::Error for VerdictTransitionError {}

/// The transition table (denkhaus/work#2172): classify one proposed
/// verdict write against the field's LATEST verdict. `current` is
/// `None` for a pending field (no verdict record exists); `Some`
/// carries the materialized latest verdict. A settled field
/// ([`OrchestrationVerdict::is_settled`]) takes nothing — the same
/// value included; pending and parked take any verdict.
///
/// # Errors
///
/// [`VerdictTransitionError`] when the field's latest verdict is
/// settled.
pub fn verdict_transition(
    field: OrchestrationField,
    current: Option<OrchestrationVerdict>,
    proposed: OrchestrationVerdict,
) -> Result<(), VerdictTransitionError> {
    match current {
        // Pending (absence) takes the first mark; parked is the open
        // escalation and takes any verdict (evidence update, park
        // resolution). Both are the anti-join's members — the queue
        // still serves them, so the door still writes them.
        None => Ok(()),
        Some(verdict) if !verdict.is_settled() => Ok(()),
        Some(settled) => Err(VerdictTransitionError {
            field,
            current: settled,
            proposed,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn classify(
        current: Option<OrchestrationVerdict>,
        proposed: OrchestrationVerdict,
    ) -> Result<(), VerdictTransitionError> {
        verdict_transition(OrchestrationField::Merge, current, proposed)
    }

    /// The full table: pending (absence) and parked take every verdict;
    /// each settled verdict takes nothing — not even its own value.
    #[test]
    fn the_table_accepts_pending_and_parked_and_closes_every_settled_verdict() {
        let all = [
            OrchestrationVerdict::Parked,
            OrchestrationVerdict::Enabled,
            OrchestrationVerdict::Refused,
            OrchestrationVerdict::Verified,
        ];

        // Pending: the first mark — any verdict is legal.
        for proposed in all {
            assert!(
                classify(None, proposed).is_ok(),
                "pending accepts the first mark ({proposed})"
            );
        }
        // Parked: the open escalation — evidence updates and park
        // resolution (the parked → verified settle of PR #958's flow is
        // the canonical legal transition).
        for proposed in all {
            assert!(
                classify(Some(OrchestrationVerdict::Parked), proposed).is_ok(),
                "parked accepts any verdict ({proposed})"
            );
        }
        // Settled: closed against everything, same value included.
        for settled in [
            OrchestrationVerdict::Enabled,
            OrchestrationVerdict::Refused,
            OrchestrationVerdict::Verified,
        ] {
            for proposed in all {
                let error = classify(Some(settled), proposed)
                    .expect_err("a settled field refuses every write");
                assert_eq!(error.current, settled);
                assert_eq!(error.proposed, proposed);
                assert_eq!(error.field, OrchestrationField::Merge);
            }
        }
    }

    /// The refusal teaches the table: it names the settled verdict the
    /// write hit and the shapes that stay legal.
    #[test]
    fn the_refusal_names_the_settled_verdict_and_the_legal_shapes() {
        let error = classify(
            Some(OrchestrationVerdict::Verified),
            OrchestrationVerdict::Refused,
        )
        .expect_err("verified is settled");
        let message = error.to_string();
        assert!(
            message.contains("settled at `verified`"),
            "the refusal names the current verdict: {message}"
        );
        assert!(
            message.contains("the same value included"),
            "the refusal teaches that re-marks refuse too: {message}"
        );
        assert!(
            message.contains("parked field"),
            "the refusal teaches the legal parked writes: {message}"
        );

        // The wire code is a named constant — the door's refusal, the
        // tool description, and the description pin read one value.
        assert_eq!(VERDICT_SETTLED_WIRE_CODE, "verdict_settled");
    }
}
