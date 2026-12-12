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
             record stream). Legal writes: the first mark on a pending field, any verdict \
             on a parked field (park evidence updates, park resolution), and the pool \
             repair flip (`merge` from `refused` to `enabled`) when the run carries the \
             pool re-admission evidence shape",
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
/// The ONE exception is evidence-based, never context-based (operator
/// decision of 2026-12-12): `merge` from `refused` to `enabled` — the
/// pool re-admission repair flip (denkhaus/work#2115/#2125) — passes
/// exactly when `repair_eligible` is true. The CALLER computes that
/// flag from the run's evidence, and the evidence contract is the pool
/// re-admission shape, nothing vaguer: the run is terminal and
/// unarchived, carries an OPEN pull request, its latest claim no
/// longer holds the item, and the item folds to
/// `no_claim_open_item` (nothing landed, nothing live). The mark door
/// derives the flag with the queue's own decision
/// (`readmits_pool_run`); every other caller passes `false`, and a
/// `true` for any other (field, current, proposed) pair is ignored.
///
/// # Errors
///
/// [`VerdictTransitionError`] when the field's latest verdict is
/// settled and the write is not the evidence-gated repair flip.
pub fn verdict_transition(
    field: OrchestrationField,
    current: Option<OrchestrationVerdict>,
    proposed: OrchestrationVerdict,
    repair_eligible: bool,
) -> Result<(), VerdictTransitionError> {
    match current {
        // Pending (absence) takes the first mark; parked is the open
        // escalation and takes any verdict (evidence update, park
        // resolution). Both are the anti-join's members — the queue
        // still serves them, so the door still writes them.
        None => Ok(()),
        Some(verdict) if !verdict.is_settled() => Ok(()),
        // The pool repair flip: refused -> enabled on `merge`, gated on
        // the run's re-admission evidence the caller verified. One
        // write, one direction, one field — everything else settled
        // refuses below.
        Some(OrchestrationVerdict::Refused)
            if field == OrchestrationField::Merge
                && proposed == OrchestrationVerdict::Enabled
                && repair_eligible =>
        {
            Ok(())
        }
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
        verdict_transition(OrchestrationField::Merge, current, proposed, false)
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

    /// The pool repair flip (operator decision of 2026-12-12): refused
    /// → enabled on `merge` passes ONLY with the re-admission evidence
    /// flag, only on `merge`, and only in that direction — a caller
    /// that passes `true` for any other pair gains nothing.
    #[test]
    fn the_repair_flip_is_gated_on_the_evidence_flag_direction_and_field() {
        // The flip with the evidence verified.
        assert!(
            verdict_transition(
                OrchestrationField::Merge,
                Some(OrchestrationVerdict::Refused),
                OrchestrationVerdict::Enabled,
                true,
            )
            .is_ok(),
            "the evidence-backed repair flip is the one legal settled write"
        );
        // Without the evidence the flip is an ordinary settled write.
        let error = verdict_transition(
            OrchestrationField::Merge,
            Some(OrchestrationVerdict::Refused),
            OrchestrationVerdict::Enabled,
            false,
        )
        .expect_err("no evidence, no flip");
        assert_eq!(error.current, OrchestrationVerdict::Refused);
        // The flag opens ONE pair: other directions, other fields and
        // other settled verdicts refuse even with `true`.
        for (field, current, proposed) in [
            (
                OrchestrationField::Merge,
                OrchestrationVerdict::Refused,
                OrchestrationVerdict::Parked,
            ),
            (
                OrchestrationField::Merge,
                OrchestrationVerdict::Refused,
                OrchestrationVerdict::Verified,
            ),
            (
                OrchestrationField::Merge,
                OrchestrationVerdict::Enabled,
                OrchestrationVerdict::Refused,
            ),
            (
                OrchestrationField::Merge,
                OrchestrationVerdict::Verified,
                OrchestrationVerdict::Enabled,
            ),
            (
                OrchestrationField::Closable,
                OrchestrationVerdict::Refused,
                OrchestrationVerdict::Enabled,
            ),
        ] {
            assert!(
                verdict_transition(field, Some(current), proposed, true).is_err(),
                "the repair flag never widens {current} -> {proposed} on {field}"
            );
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
        assert!(
            message.contains("pool repair flip"),
            "the refusal names the one settled exception: {message}"
        );

        // The wire code is a named constant — the door's refusal, the
        // tool description, and the description pin read one value.
        assert_eq!(VERDICT_SETTLED_WIRE_CODE, "verdict_settled");
    }
}
