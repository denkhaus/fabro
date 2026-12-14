//! Fire-path observability (denkhaus/work#1948): every automation fire —
//! the API/manual trigger, a scheduled slot, a missed-slot catch-up, a
//! line-gate reopen — emits ONE structured INFO record naming the caller
//! (kind and subject), the fire source, the automation, the trigger and
//! the run it created. The message string is fixed ("Automation run
//! fired"), so one query over the server log answers the incident
//! question — an off-slot fire names its actor — instead of leaving the
//! caller invisible behind a run that only carries an automation ref.
//!
//! The same fire also lands an `automation.fired` PLATFORM record on the
//! created run's stream (denkhaus/work#2224): the log line dies with log
//! rotation, the stream record survives retention, so fire attribution
//! stays answerable long after the log is gone.

use chrono::{DateTime, Utc};
use fabro_automation::{AutomationId, AutomationTriggerId};
use fabro_store::platform_records::{AutomationFiredRecord, PlatformRecord};
use fabro_types::{Principal, RunId};
use strum::{Display, EnumIter};
use tracing::{info, warn};

use super::AppState;

/// The path that fired the run. The wire form is the `fire_source` log
/// field (`api`, `scheduled`, `catch_up`, `line_recovery`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Display, EnumIter)]
#[strum(serialize_all = "snake_case")]
pub(crate) enum AutomationFireSource {
    /// The automation's enabled API trigger, fired by an HTTP caller
    /// (`POST /automations/{id}/runs`) — the caller is that request's
    /// principal, possibly a run worker.
    Api,
    /// The scheduler's regular slot fire.
    Scheduled,
    /// A missed-slot catch-up fire (work#1435 holdover): the previous
    /// lap overran its slot and the slot is accounted late.
    CatchUp,
    /// A line-gate reopen fire (fabro-986b): the provider window
    /// reopened and the held schedule fires through the recovery path.
    LineRecovery,
}

/// The one structured fire record every fire path emits. Callers are:
/// - the API trigger handler — the HTTP request's principal;
/// - every scheduled-path fire — the engine system principal.
pub(crate) struct AutomationFireRecord<'a> {
    /// The automation that fired.
    pub automation_id: &'a AutomationId,
    /// The trigger that fired (the api trigger id on the manual path,
    /// the schedule trigger id otherwise).
    pub trigger_id:    &'a AutomationTriggerId,
    /// The run the fire created.
    pub run_id:        &'a RunId,
    /// Which path fired.
    pub source:        AutomationFireSource,
    /// The slot a scheduled fire was due at; `None` on the api path.
    pub due_at:        Option<DateTime<Utc>>,
    /// Who the fire answers to.
    pub caller:        &'a Principal,
}

impl AutomationFireRecord<'_> {
    /// Emit the fire record. Fixed message, structured fields — one
    /// query over the server log names source and caller of any fire.
    pub(crate) fn emit(&self) {
        // Two arms, not a collapsed match: the due slot is part of the
        // record's shape — a scheduled fire carries it, an api fire does
        // not, and the field set below is the contract.
        if let Some(due_at) = self.due_at {
            info!(
                automation_id = %self.automation_id,
                trigger_id = %self.trigger_id,
                run_id = %self.run_id,
                fire_source = %self.source,
                due_at = %due_at,
                caller_kind = %self.caller.kind(),
                caller_subject = %self.caller.display(),
                "Automation run fired"
            );
        } else {
            info!(
                automation_id = %self.automation_id,
                trigger_id = %self.trigger_id,
                run_id = %self.run_id,
                fire_source = %self.source,
                caller_kind = %self.caller.kind(),
                caller_subject = %self.caller.display(),
                "Automation run fired"
            );
        }
    }

    /// The fire as a platform record payload: the log field contract
    /// (source, caller, automation, trigger, due slot) on the run's own
    /// stream (denkhaus/work#2224). The record's run is the run the
    /// fire created.
    pub(crate) fn record(&self) -> AutomationFiredRecord {
        AutomationFiredRecord {
            automation_id:  self.automation_id.to_string(),
            trigger_id:     self.trigger_id.to_string(),
            fire_source:    self.source.to_string(),
            due_at:         self.due_at,
            caller_kind:    self.caller.kind().to_string(),
            caller_subject: self.caller.display(),
        }
    }
}

/// Emit the fire's log record AND append its platform record to the
/// fired run's stream (denkhaus/work#2224): the log line serves the
/// incident query, the stream record survives retention. An append
/// failure is logged, never propagated — the fire already succeeded
/// (the run exists); observability must not turn a green fire red.
pub(crate) async fn emit_and_record(state: &AppState, fire: &AutomationFireRecord<'_>) {
    fire.emit();
    let run_id = *fire.run_id;
    let record = PlatformRecord::AutomationFired(fire.record());
    if let Err(err) = super::run_records::append(state, run_id, record).await {
        warn!(
            run_id = %run_id,
            automation_id = %fire.automation_id,
            error = ?err,
            "Failed to append the automation.fired platform record for the fired run"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex as StdMutex, OnceLock};

    use chrono::Utc;
    use fabro_types::{AuthMethod, IdpIdentity, RunId, SystemActorKind};
    use strum::IntoEnumIterator;
    use tracing::field::{Field, Visit};
    use tracing::{Event, Subscriber};
    use tracing_subscriber::layer::{Context, SubscriberExt};
    use tracing_subscriber::util::SubscriberInitExt;
    use tracing_subscriber::{Layer, Registry};

    use super::{AutomationFireRecord, AutomationFireSource};

    /// The fire record's field set is a contract (denkhaus/work#1948):
    /// subject, source and automation id must ride the event, and
    /// nothing else may — the one-query answer depends on the shape.
    struct FieldCapture(Vec<String>);

    impl Visit for FieldCapture {
        fn record_debug(&mut self, field: &Field, _value: &dyn std::fmt::Debug) {
            self.0.push(field.name().to_string());
        }
    }

    struct FieldCaptureLayer {
        fields: Arc<StdMutex<Vec<String>>>,
    }

    impl<S: Subscriber> Layer<S> for FieldCaptureLayer {
        fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
            if event.metadata().target() != "fabro_server::server::automation_fire" {
                return;
            }
            let mut visitor = FieldCapture(Vec::new());
            event.record(&mut visitor);
            self.fields.lock().unwrap().extend(visitor.0);
        }
    }

    fn install_tracing_capture() -> Arc<StdMutex<Vec<String>>> {
        static INIT: OnceLock<Arc<StdMutex<Vec<String>>>> = OnceLock::new();
        INIT.get_or_init(|| {
            let fields = Arc::new(StdMutex::new(Vec::<String>::new()));
            let layer = FieldCaptureLayer {
                fields: Arc::clone(&fields),
            };
            let _ = Registry::default().with(layer).try_init();
            fields
        })
        .clone()
    }

    fn assert_fields(expected: &[&str]) {
        let captured = install_tracing_capture();
        captured.lock().unwrap().clear();

        let automation_id = fabro_automation::AutomationId::new("develop").unwrap();
        let trigger_id = fabro_automation::AutomationTriggerId::new("schedule").unwrap();
        let run_id = fabro_types::RunId::new();
        let caller = fabro_types::Principal::System {
            system_kind: SystemActorKind::Engine,
        };
        AutomationFireRecord {
            automation_id: &automation_id,
            trigger_id:    &trigger_id,
            run_id:        &run_id,
            source:        AutomationFireSource::Scheduled,
            due_at:        if expected.contains(&"due_at") {
                Some(Utc::now())
            } else {
                None
            },
            caller:        &caller,
        }
        .emit();

        let observed: Vec<String> = captured.lock().unwrap().clone();
        let mut expected: Vec<String> = expected.iter().map(|s| (*s).to_string()).collect();
        expected.push("message".to_string());
        expected.sort();
        let mut observed = observed;
        observed.sort();
        assert_eq!(
            observed, expected,
            "the fire record must carry exactly the contract fields"
        );
    }

    #[test]
    fn scheduled_fire_record_carries_the_contract_fields() {
        assert_fields(&[
            "automation_id",
            "trigger_id",
            "run_id",
            "fire_source",
            "due_at",
            "caller_kind",
            "caller_subject",
        ]);
    }

    #[test]
    fn api_fire_record_omits_the_due_slot() {
        assert_fields(&[
            "automation_id",
            "trigger_id",
            "run_id",
            "fire_source",
            "caller_kind",
            "caller_subject",
        ]);
    }

    /// Every source names itself in the fixed snake_case vocabulary the
    /// `fire_source` field promises.
    #[test]
    fn fire_source_strings_are_the_snake_case_vocabulary() {
        let sources: Vec<String> = AutomationFireSource::iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            sources,
            ["api", "scheduled", "catch_up", "line_recovery"]
                .iter()
                .map(|s| (*s).to_string())
                .collect::<Vec<_>>()
        );
    }

    /// The caller projection: a user principal names its login, a
    /// worker principal names the calling run — the off-slot fire's
    /// actor is the subject field, not a guess.
    #[test]
    fn caller_subject_names_the_principal() {
        let user = fabro_types::Principal::user(
            IdpIdentity::new("https://github.com", "12345").unwrap(),
            "dev".to_string(),
            AuthMethod::Github,
        );
        assert_eq!(user.kind(), "user");
        assert_eq!(user.display(), "dev");

        let worker_run_id = RunId::new();
        let worker = fabro_types::Principal::Worker {
            run_id: worker_run_id,
        };
        assert_eq!(worker.kind(), "worker");
        assert_eq!(worker.display(), worker_run_id.to_string());
    }

    /// The stream record mirrors the log record's field contract
    /// (denkhaus/work#2224): the one-query answer over the stream
    /// names source, caller, automation and trigger exactly as the
    /// log line does.
    #[test]
    fn the_platform_record_mirrors_the_log_field_contract() {
        let automation_id = fabro_automation::AutomationId::new("develop").unwrap();
        let trigger_id = fabro_automation::AutomationTriggerId::new("schedule").unwrap();
        let run_id = fabro_types::RunId::new();
        let caller = fabro_types::Principal::System {
            system_kind: SystemActorKind::Engine,
        };
        let due_at = Utc::now();
        let record = AutomationFireRecord {
            automation_id: &automation_id,
            trigger_id:    &trigger_id,
            run_id:        &run_id,
            source:        AutomationFireSource::CatchUp,
            due_at:        Some(due_at),
            caller:        &caller,
        }
        .record();
        assert_eq!(record.automation_id, "develop");
        assert_eq!(record.trigger_id, "schedule");
        assert_eq!(record.fire_source, "catch_up");
        assert_eq!(record.due_at, Some(due_at));
        assert_eq!(record.caller_kind, caller.kind());
        assert_eq!(record.caller_subject, caller.display());
    }
}
