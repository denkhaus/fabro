//! The adjudication-queue request grammar (denkhaus/work#2125): the ONE
//! parser every queue surface shares — the CLI (`fabro run queue`), the
//! agent tool (`fabro_run_queue`), and the HTTP handler (`GET
//! /runs/queue`). Before this module the grammar (other-field-only
//! `requires`, no-combine-with-`verdict`, settled-only values) was
//! written three times with drifting teaching refusals; now the
//! validation is this pure module over the vocabulary enums, and each
//! surface only maps [`QueueGrammarError`] into its own error shape
//! (an `anyhow` bail, a `ToolError` message, an `ApiError` code).
//!
//! The grammar is deliberately TIGHTER than wire deserialization: the
//! handler's `field`/`verdict` arrive as deserialized enums, but the
//! settled-only rule (pending and parked ARE the default anti-join,
//! not filter values) and the requirement's direction rules live HERE
//! so no surface can forget them.

use std::fmt;

use crate::{OrchestrationField, OrchestrationVerdict};

/// Which teaching refusal the grammar answered — the handler maps each
/// code onto its stable wire code (`queue_requires_*`), the CLI and the
/// tool render the message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueGrammarCode {
    /// `requires` rode a settled-verdict read — it belongs to the
    /// unsettled anti-join only.
    Conflict,
    /// The `requires` value is not a `<field>=<verdict>` pair.
    Malformed,
    /// The requirement's field half is not an orchestration field.
    UnknownField,
    /// The requirement named the queue's OWN field, not the other one.
    SameField,
    /// The requirement's verdict half is not a verdict at all.
    UnknownVerdict,
    /// The requirement's verdict is a verdict that never settles a
    /// requirement (a park).
    NotSettled,
    /// `verified` is a settled filter, never a requirement.
    VerifiedRequirement,
}

impl fmt::Display for QueueGrammarCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let code = match self {
            Self::Conflict => "conflict",
            Self::Malformed => "malformed",
            Self::UnknownField => "unknown_field",
            Self::SameField => "same_field",
            Self::UnknownVerdict => "unknown_verdict",
            Self::NotSettled => "not_settled",
            Self::VerifiedRequirement => "verified_requirement",
        };
        f.write_str(code)
    }
}

/// One grammar refusal: the machine code plus the teaching message.
/// Both travel together so a surface cannot render a message its code
/// mapping does not know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueGrammarError {
    /// The refusal's class — the handler's wire-code key.
    pub code:    QueueGrammarCode,
    /// The teaching message, verbatim across surfaces.
    pub message: String,
}

impl fmt::Display for QueueGrammarError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for QueueGrammarError {}

/// Parse the queue's `field` argument. `merge` is the adjudicator's
/// pass-one queue, `closable` the merger's.
///
/// # Errors
///
/// [`QueueGrammarError`] with [`QueueGrammarCode::UnknownField`] when
/// the value names neither field.
pub fn parse_field(raw: &str) -> Result<OrchestrationField, QueueGrammarError> {
    raw.trim()
        .parse()
        .map_err(|_| unknown_field_error(raw.trim()))
}

/// Parse the settled-verdict filter (stage E): `enabled`, `refused`, or
/// `verified` — the closing pass's two worklists. Pending and parked
/// are refused: they name the default anti-join, not a filter value.
///
/// # Errors
///
/// [`QueueGrammarError`] with [`QueueGrammarCode::UnknownVerdict`] for
/// unknown values and for `parked` (an open escalation is the queue's
/// default membership, never a filter).
pub fn parse_verdict_filter(raw: &str) -> Result<OrchestrationVerdict, QueueGrammarError> {
    let trimmed = raw.trim();
    let verdict: OrchestrationVerdict = trimmed.parse().map_err(|_| unsettled_filter(trimmed))?;
    if verdict.is_settled() {
        Ok(verdict)
    } else {
        Err(unsettled_filter(trimmed))
    }
}

/// The settled-only rule's refusal: pending and parked name the queue's
/// default anti-join, never a filter value.
fn unsettled_filter(trimmed: &str) -> QueueGrammarError {
    QueueGrammarError {
        code:    QueueGrammarCode::UnknownVerdict,
        message: format!(
            "`{trimmed}` is not a settled verdict — the filter accepts enabled, refused, or \
             verified (pending and parked runs are the queue's default anti-join)"
        ),
    }
}

/// Parse the `requires` pair (`<field>=<verdict>`, work#1126) with
/// teaching refusals: exactly one `=`, both halves known enums, the
/// OTHER field (never the queue's own), a settled verdict (`enabled`
/// or `refused`; `verified` is a filter, not a requirement), and never
/// beside a settled-verdict filter (the requirement belongs to the
/// unsettled anti-join only). An empty (or whitespace-only) value
/// reads as `None` — the requirement is optional everywhere.
///
/// # Errors
///
/// [`QueueGrammarError`] naming which rule refused.
pub fn parse_requirement(
    raw: &str,
    field: OrchestrationField,
    verdict_filter_present: bool,
) -> Result<Option<(OrchestrationField, OrchestrationVerdict)>, QueueGrammarError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if verdict_filter_present {
        return Err(QueueGrammarError {
            code:    QueueGrammarCode::Conflict,
            message: "`requires` belongs to the unsettled anti-join — it cannot combine with \
                      `verdict` (the settled read flips the join; the requirement has no meaning \
                      there)"
                .to_string(),
        });
    }
    let Some((raw_field, raw_verdict)) = trimmed.split_once('=') else {
        return Err(QueueGrammarError {
            code:    QueueGrammarCode::Malformed,
            message: format!(
                "`{trimmed}` is not a field=verdict pair — the requirement reads, for example, \
                 merge=enabled"
            ),
        });
    };
    let other_field: OrchestrationField = raw_field
        .trim()
        .parse()
        .map_err(|_| unknown_field_error(raw_field.trim()))?;
    if other_field == field {
        return Err(QueueGrammarError {
            code:    QueueGrammarCode::SameField,
            message: format!(
                "the requirement must name the OTHER field — `{}` is the queue's own field (a \
                 run settled on it has already left the anti-join)",
                raw_field.trim()
            ),
        });
    }
    let verdict_text = raw_verdict.trim();
    if verdict_text == "verified" {
        return Err(QueueGrammarError {
            code:    QueueGrammarCode::VerifiedRequirement,
            message: "`verified` is not a requirement — read it as the settled filter \
                      (--field merge --verdict verified), the closing pass's second worklist"
                .to_string(),
        });
    }
    let verdict: OrchestrationVerdict = verdict_text
        .parse()
        .map_err(|_| not_a_settled_requirement(verdict_text))?;
    if !verdict.is_settled() {
        return Err(not_a_settled_requirement(verdict_text));
    }
    Ok(Some((other_field, verdict)))
}

fn not_a_settled_requirement(raw_verdict: &str) -> QueueGrammarError {
    QueueGrammarError {
        code:    if raw_verdict.trim() == "parked" {
            QueueGrammarCode::NotSettled
        } else {
            QueueGrammarCode::UnknownVerdict
        },
        message: format!(
            "`{raw_verdict}` is not a settled verdict — the requirement accepts enabled or \
             refused (pending is absence, parked re-enters the queue by itself)"
        ),
    }
}

fn unknown_field_error(raw_field: &str) -> QueueGrammarError {
    QueueGrammarError {
        code:    QueueGrammarCode::UnknownField,
        message: format!(
            "`{raw_field}` is not an orchestration field — the fields are merge and closable"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue_grammar::QueueGrammarCode::{
        Conflict, Malformed, NotSettled, SameField, UnknownField, UnknownVerdict,
        VerifiedRequirement,
    };

    #[test]
    fn the_field_and_verdict_filters_parse_their_known_values() {
        assert_eq!(parse_field(" merge ").unwrap(), OrchestrationField::Merge);
        assert_eq!(
            parse_field("closable").unwrap(),
            OrchestrationField::Closable
        );
        assert_eq!(
            parse_field("bogus").unwrap_err().code,
            UnknownField,
            "an unknown field refuses with the fields named"
        );

        for settled in ["enabled", "refused", "verified"] {
            assert_eq!(
                parse_verdict_filter(settled).unwrap(),
                settled.parse::<OrchestrationVerdict>().unwrap()
            );
        }
        for (raw, code) in [
            ("bogus", UnknownVerdict),
            // Parked never settles a filter — it IS the queue's default.
            ("parked", UnknownVerdict),
        ] {
            assert_eq!(
                parse_verdict_filter(raw).unwrap_err().code,
                code,
                "`{raw}` refuses as a filter value"
            );
        }
        assert!(
            parse_verdict_filter("parked")
                .unwrap_err()
                .message
                .contains("default anti-join"),
            "the parked refusal teaches the default queue"
        );
    }

    /// The other-field requirement (work#1126): the pair parses into
    /// the OTHER field plus a settled verdict, and every refusal arm
    /// answers with its teaching code — the one grammar every surface
    /// shares (denkhaus/work#2125).
    #[test]
    fn the_requirement_grammar_parses_and_every_arm_refuses_with_its_code() {
        let parsed = parse_requirement("merge=enabled", OrchestrationField::Closable, false)
            .expect("the merger worklist requirement parses");
        assert_eq!(
            parsed,
            Some((OrchestrationField::Merge, OrchestrationVerdict::Enabled))
        );
        assert_eq!(
            parse_requirement("   ", OrchestrationField::Closable, false).unwrap(),
            None,
            "a blank requirement reads as absent"
        );

        for (raw, code) in [
            ("merge", Malformed),
            ("bogus=enabled", UnknownField),
            ("merge=bogus", UnknownVerdict),
            ("merge=parked", NotSettled),
            ("merge=verified", VerifiedRequirement),
            ("closable=enabled", SameField),
        ] {
            let error = parse_requirement(raw, OrchestrationField::Closable, false)
                .expect_err("the malformed requirement must refuse");
            assert_eq!(
                error.code, code,
                "`{raw}` refuses with its teaching code: {error}"
            );
        }

        let conflict = parse_requirement("merge=enabled", OrchestrationField::Closable, true)
            .expect_err("the requirement never rides a settled read");
        assert_eq!(conflict.code, Conflict);
        assert!(
            conflict.message.contains("anti-join"),
            "the conflict refusal names the unsettled anti-join: {conflict}"
        );
    }
}
