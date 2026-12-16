//! The `[schedule]` resolver: the workflow definition's declaration of
//! when a scheduled fire is skipped (ADR-0052).

use fabro_types::run_projection::{OrchestrationField, OrchestrationVerdict};
use fabro_types::settings::ScheduleNamespace;
use fabro_types::settings::schedule::{VerdictRequirement, WhenEmptyCondition};
use strum::VariantNames;

use super::ResolveError;
use crate::parse::SettingsSource;
use crate::{Error, ScheduleLayer, WhenEmptyConditionLayer, parse};

/// The condition kinds, in the dense enum's order.
#[derive(
    Clone, Copy, strum::IntoStaticStr, strum::EnumIter, strum::EnumString, strum::VariantNames,
)]
#[strum(serialize_all = "snake_case")]
enum ConditionKind {
    RunQueue,
    ObservationFeed,
    ClaimPool,
    LabeledPullRequests,
    ResumableParks,
}

impl ConditionKind {
    /// The kind of a declared name; `None` for an unknown one.
    fn from_name(name: &str) -> Option<Self> {
        name.parse().ok()
    }

    /// The declared name.
    fn name(self) -> &'static str {
        self.into()
    }

    /// The keys the kind owns besides `kind`.
    const fn keys(self) -> &'static [&'static str] {
        match self {
            Self::RunQueue => &["field", "verdict", "requires", "workflow"],
            Self::ObservationFeed => &["category", "triage"],
            Self::ClaimPool => &["lanes"],
            Self::LabeledPullRequests => &["label"],
            Self::ResumableParks => &["workflow"],
        }
    }
}

pub fn resolve_schedule(
    layer: Option<&ScheduleLayer>,
    errors: &mut Vec<ResolveError>,
) -> ScheduleNamespace {
    let Some(layer) = layer else {
        return ScheduleNamespace::default();
    };

    ScheduleNamespace {
        when_empty: layer
            .when_empty
            .iter()
            .flatten()
            .enumerate()
            .map(|(index, condition)| resolve_condition(condition, index, errors))
            .collect(),
    }
}

/// Resolve the `[schedule]` block of ONE workflow definition text — the
/// read the scheduler performs at a tick before a scheduled fire
/// (denkhaus/work#1716). Nothing else of the definition is resolved here:
/// the rest is admitted when a run is created.
///
/// # Errors
///
/// The text does not parse, or a declared condition is refused.
pub fn resolve_schedule_from_toml(source: &str) -> std::result::Result<ScheduleNamespace, Error> {
    const CONTEXT: &str = "the workflow definition's declared fire condition";
    let layer = parse::parse_settings(source).map_err(|source| Error::ParseSettings {
        context: CONTEXT,
        path: None,
        source,
    })?;
    parse::validate_settings_source(&layer, SettingsSource::Workflow).map_err(|source| {
        Error::ParseSettings {
            context: CONTEXT,
            path: None,
            source,
        }
    })?;
    let mut errors = Vec::new();
    let schedule = resolve_schedule(layer.schedule.as_ref(), &mut errors);
    if errors.is_empty() {
        Ok(schedule)
    } else {
        Err(Error::Resolve {
            context: CONTEXT,
            errors,
        })
    }
}

/// Resolve one `[[schedule.when_empty]]` entry. A refused entry still
/// yields a condition (the caller fails on the errors); that placeholder
/// is never acted on.
fn resolve_condition(
    condition: &WhenEmptyConditionLayer,
    index: usize,
    errors: &mut Vec<ResolveError>,
) -> WhenEmptyCondition {
    let path = format!("schedule.when_empty[{index}]");

    let Some(declared) = condition.kind.as_deref() else {
        invalid(errors, &path, "`kind` is required");
        return placeholder();
    };
    let Some(kind) = ConditionKind::from_name(declared) else {
        invalid(
            errors,
            &path,
            format!(
                "unknown kind {declared:?}, expected one of {}",
                ConditionKind::VARIANTS
                    .iter()
                    .map(|variant| format!("`{variant}`"))
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
        );
        return placeholder();
    };

    // A key another kind owns is a mistake the flat layer cannot see.
    for key in condition.set_keys() {
        if key != "kind" && !kind.keys().contains(&key) {
            invalid(
                errors,
                format!("{path}.{key}"),
                format!("not a key of kind `{}`", kind.name()),
            );
        }
    }

    match kind {
        ConditionKind::RunQueue => resolve_run_queue(condition, &path, errors),
        ConditionKind::ObservationFeed => WhenEmptyCondition::ObservationFeed {
            category: required(condition, "category", kind, &path, errors).to_owned(),
            triage:   condition.text("triage").map(str::to_owned),
        },
        ConditionKind::ClaimPool => resolve_claim_pool(condition, &path, errors),
        ConditionKind::LabeledPullRequests => WhenEmptyCondition::LabeledPullRequests {
            label: required(condition, "label", kind, &path, errors).to_owned(),
        },
        ConditionKind::ResumableParks => WhenEmptyCondition::ResumableParks {
            workflow: condition.text("workflow").map(str::to_owned),
        },
    }
}

fn resolve_run_queue(
    condition: &WhenEmptyConditionLayer,
    path: &str,
    errors: &mut Vec<ResolveError>,
) -> WhenEmptyCondition {
    let field = match required(condition, "field", ConditionKind::RunQueue, path, errors).parse() {
        Ok(field) => field,
        Err(error) => {
            invalid(errors, format!("{path}.field"), error);
            OrchestrationField::Merge
        }
    };
    let verdict = parse_optional(condition, "verdict", path, errors, |text| {
        text.parse::<OrchestrationVerdict>()
            .map_err(|error| error.to_string())
    });
    let requires = parse_optional(
        condition,
        "requires",
        path,
        errors,
        VerdictRequirement::parse,
    );
    if verdict.is_some() && requires.is_some() {
        invalid(
            errors,
            path,
            "`verdict` and `requires` name two different queue reads (runs settled on this \
             field, or runs unsettled on it); declare one condition per read",
        );
    }

    WhenEmptyCondition::RunQueue {
        field,
        verdict,
        requires,
        workflow: condition.text("workflow").map(str::to_owned),
    }
}

fn resolve_claim_pool(
    condition: &WhenEmptyConditionLayer,
    path: &str,
    errors: &mut Vec<ResolveError>,
) -> WhenEmptyCondition {
    let lanes = condition.lanes.clone();
    if lanes.as_ref().is_some_and(Vec::is_empty) {
        invalid(
            errors,
            format!("{path}.lanes"),
            "must name at least one lane; omit the key for every lane",
        );
    }
    WhenEmptyCondition::ClaimPool { lanes }
}

/// The string of a key the kind requires; a missing key is refused.
fn required<'a>(
    condition: &'a WhenEmptyConditionLayer,
    key: &str,
    kind: ConditionKind,
    path: &str,
    errors: &mut Vec<ResolveError>,
) -> &'a str {
    condition.text(key).unwrap_or_else(|| {
        invalid(
            errors,
            format!("{path}.{key}"),
            format!("required by kind `{}`", kind.name()),
        );
        ""
    })
}

fn parse_optional<T>(
    condition: &WhenEmptyConditionLayer,
    key: &str,
    path: &str,
    errors: &mut Vec<ResolveError>,
    parse: impl Fn(&str) -> Result<T, String>,
) -> Option<T> {
    let text = condition.text(key)?;
    match parse(text) {
        Ok(value) => Some(value),
        Err(reason) => {
            invalid(errors, format!("{path}.{key}"), reason);
            None
        }
    }
}

fn placeholder() -> WhenEmptyCondition {
    WhenEmptyCondition::ClaimPool { lanes: None }
}

fn invalid(
    errors: &mut Vec<ResolveError>,
    path: impl Into<String>,
    reason: impl std::fmt::Display,
) {
    errors.push(ResolveError::Invalid {
        path:   path.into(),
        reason: reason.to_string(),
    });
}
