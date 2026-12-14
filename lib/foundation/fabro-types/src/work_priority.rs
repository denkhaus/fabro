//! The work-item priority vocabulary (denkhaus/work#2234): the one
//! owner of the `p0`-`p4` family every work door speaks — the label
//! family `prio:p0`-`prio:p4` the filing mandate checks, the
//! work-list filter enum, and the 0-4 index the priority move rides.
//! Before this type the family was spelled out three ways (the label
//! digit test, the filter gate's literal list, the move door's range),
//! and the read side was narrower than the write side (a p4 item was
//! settable but unfilterable); every spelling now formats from here so
//! the surfaces cannot drift.

use strum::{Display, EnumIter, EnumString, VariantArray};

/// One priority of the work-item `prio:p0`-`prio:p4` label family.
/// 0 is the highest priority. The write doors carry the full family;
/// the work-list filter accepts the same set (work#2234 settled the
/// read side at p4 — narrowing the write side was explicitly not the
/// direction).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Display, EnumString, EnumIter, VariantArray)]
pub enum WorkPriority {
    /// The highest priority.
    #[strum(serialize = "p0")]
    P0,
    #[strum(serialize = "p1")]
    P1,
    #[strum(serialize = "p2")]
    P2,
    #[strum(serialize = "p3")]
    P3,
    /// The lowest priority — still listable and filterable (the read
    /// side carries it since work#2234).
    #[strum(serialize = "p4")]
    P4,
}

impl WorkPriority {
    /// The canonical names joined as the doors spell them in refusal
    /// messages and specs (`p0 | p1 | p2 | p3 | p4`) — formatted from
    /// the variants so a rename can never leave a stale list behind.
    pub fn names_spelled_alternatives() -> String {
        <Self as strum::VariantArray>::VARIANTS
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(" | ")
    }

    /// The tracker label this priority rides (`prio:p3` for `p3`).
    pub fn label(self) -> String {
        format!("prio:{self}")
    }

    /// The priority carried by a `prio:p3`-shaped tracker label —
    /// `None` for anything else (`prio:p12`, `prio:px`, a foreign
    /// family). This folds the strip-prefix digit test the filing
    /// mandate used to perform by hand.
    pub fn from_label(label: &str) -> Option<Self> {
        label.strip_prefix("prio:")?.parse().ok()
    }

    /// True when the label is one of the `prio:p0`-`prio:p4` family —
    /// the filing mandate's membership check.
    pub fn is_family_label(label: &str) -> bool {
        Self::from_label(label).is_some()
    }

    /// The priority at the move door's index (0 is the highest, 4 the
    /// lowest) — `None` outside the family's 0-4 range.
    pub fn from_index(index: u8) -> Option<Self> {
        <Self as strum::VariantArray>::VARIANTS
            .iter()
            .find(|variant| variant.index() == index)
            .copied()
    }

    /// The numeric index the priority move door and the queues rank
    /// by (0 is the highest, 4 the lowest).
    pub fn index(self) -> u8 {
        u8::try_from(
            <Self as strum::VariantArray>::VARIANTS
                .iter()
                .position(|variant| *variant == self)
                .expect("the variant array carries every variant"),
        )
        .expect("the family is five members — the index always fits a u8")
    }
}

#[cfg(test)]
mod tests {
    use strum::IntoEnumIterator;

    use super::*;

    /// The family is exactly p0-p4, in order, and the canonical names
    /// parse back — declaration order is the ranking order.
    #[test]
    fn family_is_p0_through_p4_in_order() {
        assert_eq!(<WorkPriority as strum::VariantArray>::VARIANTS, &[
            WorkPriority::P0,
            WorkPriority::P1,
            WorkPriority::P2,
            WorkPriority::P3,
            WorkPriority::P4,
        ]);
        for variant in WorkPriority::iter() {
            let name = variant.to_string();
            let parsed: WorkPriority = name.parse().expect("every name parses back");
            assert_eq!(parsed, variant);
        }
    }

    /// Labels: `prio:p3` carries P3, `prio:p12`/`prio:px`/foreign
    /// families are not family members, and every variant's label
    /// round-trips.
    #[test]
    fn label_family_round_trips_and_refuses_strangers() {
        assert_eq!(WorkPriority::from_label("prio:p3"), Some(WorkPriority::P3));
        assert_eq!(WorkPriority::from_label("prio:p4"), Some(WorkPriority::P4));
        assert_eq!(WorkPriority::from_label("prio:p12"), None);
        assert_eq!(WorkPriority::from_label("prio:px"), None);
        assert_eq!(WorkPriority::from_label("lane:develop"), None);
        assert!(WorkPriority::is_family_label("prio:p0"));
        assert!(!WorkPriority::is_family_label("prio:p10"));
        for variant in WorkPriority::iter() {
            assert_eq!(
                WorkPriority::from_label(&variant.label()),
                Some(variant),
                "the label of {variant} round-trips"
            );
        }
    }

    /// The move door's index: 0-4 map to the variants in order, 5 and
    /// up are outside the family, and `index` inverts `from_index`.
    #[test]
    fn index_covers_zero_through_four_and_refuses_five() {
        assert_eq!(WorkPriority::from_index(0), Some(WorkPriority::P0));
        assert_eq!(WorkPriority::from_index(4), Some(WorkPriority::P4));
        assert_eq!(WorkPriority::from_index(5), None);
        assert_eq!(WorkPriority::from_index(255), None);
        for variant in WorkPriority::iter() {
            let index = variant.index();
            assert_eq!(WorkPriority::from_index(index), Some(variant));
        }
    }

    /// The refusal spelling is formatted from the variants, never
    /// hand-written.
    #[test]
    fn names_spelled_alternatives_lists_the_family() {
        assert_eq!(
            WorkPriority::names_spelled_alternatives(),
            "p0 | p1 | p2 | p3 | p4"
        );
    }

    /// The OpenAPI work-list filter enum and its description carry the
    /// same family (work#2234: the yaml enum is the read side; it was
    /// the p0-p3 half of the drift). The yaml line and the description
    /// phrase are formatted from the variants, so a family change
    /// fails here instead of drifting silently. The file lives at
    /// `docs/public/api-reference/fabro-api.yaml` in this repository.
    #[test]
    fn openapi_filter_enum_carries_the_full_family() {
        let yaml = include_str!("../../../../docs/public/api-reference/fabro-api.yaml");
        let names: Vec<String> = WorkPriority::iter()
            .map(|variant| variant.to_string())
            .collect();
        let enum_line = format!("enum: [{}]", names.join(", "));
        assert!(
            yaml.contains(&enum_line),
            "the work-list priority filter enum must be `{enum_line}`"
        );
        let variants = WorkPriority::iter().collect::<Vec<_>>();
        let canonical_range = format!(
            "`{}`-`{}`",
            variants.first().expect("the family is non-empty"),
            variants.last().expect("the family is non-empty")
        );
        let description = format!("canonical values {canonical_range}");
        assert!(
            yaml.contains(&description),
            "the work-list priority description must name `{description}`"
        );
    }

    /// Grep pin (work#2234 acceptance): no hand-written literal list of
    /// the family survives in the server's work handler — the gate and
    /// the refusal message format from `WorkPriority`, so the literal
    /// `matches!` arm list and the spelled-out refusal would have to
    /// come back here to exist.
    #[test]
    fn no_hand_written_family_list_survives_in_the_work_handler() {
        let handler = include_str!("../../../apps/fabro-server/src/server/handler/work/items.rs");
        assert!(
            !handler.contains("\"p0\" | \"p1\""),
            "a hand-written priority family list is back in the work handler — \
             format it from WorkPriority"
        );
        assert!(
            !handler.contains("prio:p\""),
            "a hand-written prio label strip is back in the work handler — \
             use WorkPriority::from_label"
        );
    }
}
