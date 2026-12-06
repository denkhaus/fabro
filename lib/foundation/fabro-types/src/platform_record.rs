//! The platform record vocabulary: the typed payloads of Fabro's own
//! facts about a Petri run, as the run stream's wire contract carries
//! them.
//!
//! The records' persistence lives in `fabro-store` (the
//! `platform_records` table and the store around it); the vocabulary —
//! the types every consumer of the run stream reads — lives here, the
//! shared crate, so a consumer parses a record through its type instead
//! of re-matching its JSON by hand. The lifecycle vocabulary is the
//! first resident: [`RunLifecycleKind`] names every transition, and
//! [`RunStreamItem::lifecycle_record`](crate::RunStreamItem::lifecycle_record)
//! is the typed accessor every consumer reaches it through.

use serde::{Deserialize, Serialize};
use strum::{Display, EnumString, IntoStaticStr, VariantArray};

use crate::{RunControlAction, RunStatus};

/// A lifecycle transition Fabro decided before, beside or after the
/// engine: the queue, approval, a control request, the terminal status.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    Display,
    EnumString,
    IntoStaticStr,
    VariantArray,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum RunLifecycleKind {
    Submitted,
    StartRequested,
    Pending,
    Approved,
    Denied,
    Runnable,
    Starting,
    Running,
    Blocked,
    Unblocked,
    Paused,
    Unpaused,
    Removing,
    Succeeded,
    Failed,
    Dead,
    CancelRequested,
    PauseRequested,
    UnpauseRequested,
}

impl RunLifecycleKind {
    /// Whether the transition ends the run: the attached stream ends at
    /// it and the exit code follows it.
    #[must_use]
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Dead)
    }
}

/// The `run.lifecycle` platform record: a transition Fabro decided for
/// the run, with the status it leads to and why.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunLifecycleRecord {
    /// Which transition this is. Named apart from the record's `kind` tag.
    pub transition: RunLifecycleKind,
    /// The status the transition leads to, for a transition that is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status:     Option<RunStatus>,
    /// Why: a denial's reason, a failure's message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason:     Option<String>,
    /// What made the run runnable, or whether a start request is a resume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source:     Option<String>,
    /// The control a `*_requested` transition asks for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action:     Option<RunControlAction>,
}

impl RunLifecycleRecord {
    #[must_use]
    pub fn new(transition: RunLifecycleKind) -> Self {
        Self {
            transition,
            status: None,
            reason: None,
            source: None,
            action: None,
        }
    }

    #[must_use]
    pub fn with_status(mut self, status: RunStatus) -> Self {
        self.status = Some(status);
        self
    }
}

#[cfg(test)]
mod tests {
    use strum::VariantArray;

    use super::{RunLifecycleKind, RunLifecycleRecord};
    use crate::RunStatus;

    #[test]
    fn terminal_transitions_are_succeeded_failed_and_dead() {
        assert!(RunLifecycleKind::Succeeded.is_terminal());
        assert!(RunLifecycleKind::Failed.is_terminal());
        assert!(RunLifecycleKind::Dead.is_terminal());
        for kind in RunLifecycleKind::VARIANTS {
            assert_eq!(
                kind.is_terminal(),
                matches!(
                    kind,
                    RunLifecycleKind::Succeeded | RunLifecycleKind::Failed | RunLifecycleKind::Dead
                ),
                "{kind}"
            );
        }
    }

    #[test]
    fn the_record_round_trips_with_the_kind_tag_beside_it() {
        // The stored record carries the `kind` tag the platform record
        // enum adds; a standalone decode of the payload ignores it.
        let value = serde_json::json!({
            "kind": "run.lifecycle",
            "transition": "failed",
            "status": {"kind": "failed", "reason": "cancelled"},
        });
        let record: RunLifecycleRecord = serde_json::from_value(value).expect("record decodes");
        assert_eq!(record.transition, RunLifecycleKind::Failed);
        assert_eq!(
            record.status,
            Some(RunStatus::Failed {
                reason: crate::FailureReason::Cancelled,
            })
        );
        assert!(record.reason.is_none());
    }
}
