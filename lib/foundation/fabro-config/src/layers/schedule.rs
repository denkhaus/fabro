//! Sparse `[schedule]` settings layer definitions.
//!
//! `[schedule]` is the workflow definition's declaration of when a
//! scheduled fire is skipped (ADR-0052). The layer keeps every value a
//! plain string so a malformed one reaches the resolver, which reports
//! it under its `schedule.when_empty[..]` path instead of failing as an
//! anonymous TOML error.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::combine::Combine;

/// A sparse `[schedule]` layer as it appears in a single settings file.
///
/// `when_empty` replaces wholesale across layers: a layer that declares
/// the list (even empty) hides every lower layer's list.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, fabro_macros::Combine)]
#[serde(deny_unknown_fields)]
pub struct ScheduleLayer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when_empty: Option<Vec<WhenEmptyConditionLayer>>,
}

/// One `[[schedule.when_empty]]` entry before resolution.
///
/// The entry is ONE flat struct over the keys of every `kind`: which keys
/// belong together is the resolver's validation, so a key of another kind
/// is reported as unknown instead of being accepted by accident. Keys no
/// kind knows land in `rest`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WhenEmptyConditionLayer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind:     Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field:    Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict:  Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub triage:   Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lanes:    Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label:    Option<String>,
    /// Keys no kind knows; the resolver refuses them.
    #[serde(flatten)]
    pub rest:     BTreeMap<String, toml::Value>,
}

impl WhenEmptyConditionLayer {
    /// Every key the entry sets: the kind's keys and the unknown ones.
    pub(crate) fn set_keys(&self) -> impl Iterator<Item = &str> {
        let known = [
            ("kind", self.kind.is_some()),
            ("field", self.field.is_some()),
            ("verdict", self.verdict.is_some()),
            ("requires", self.requires.is_some()),
            ("workflow", self.workflow.is_some()),
            ("category", self.category.is_some()),
            ("triage", self.triage.is_some()),
            ("lanes", self.lanes.is_some()),
            ("label", self.label.is_some()),
        ];
        known
            .into_iter()
            .filter_map(|(key, set)| set.then_some(key))
            .chain(self.rest.keys().map(String::as_str))
    }

    /// The string of a typed key; `None` when the key is unset.
    pub(crate) fn text(&self, key: &str) -> Option<&str> {
        match key {
            "kind" => self.kind.as_deref(),
            "field" => self.field.as_deref(),
            "verdict" => self.verdict.as_deref(),
            "requires" => self.requires.as_deref(),
            "workflow" => self.workflow.as_deref(),
            "category" => self.category.as_deref(),
            "triage" => self.triage.as_deref(),
            "label" => self.label.as_deref(),
            _ => None,
        }
    }
}

// A condition is one declaration, not a set of independent keys: a higher
// layer's entry never inherits a key from a lower layer's entry.
impl Combine for WhenEmptyConditionLayer {
    fn combine(self, _other: Self) -> Self {
        self
    }
}

// The list replaces wholesale: an empty list is a declaration too (it
// clears a lower layer's list), so the `Option` above decides, never the
// list's length.
impl Combine for Vec<WhenEmptyConditionLayer> {
    fn combine(self, _other: Self) -> Self {
        self
    }
}
