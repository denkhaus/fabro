//! The direction of a server-side list sort — the one direction type
//! every list door shares (denkhaus/work#1853). Lifted from the runs
//! list (`RunSummarySortDirection`, the first list with a server-side
//! sort), where it stays re-exported under its old name. Each list owns
//! its column enum and declares the direction separately: `sort=<column>`
//! plus `direction=asc|desc`.

/// Which way a sorted list runs. The default is `Desc`: the runs list's
/// established default; a list whose historical order is ascending
/// names the direction explicitly at its door.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    serde::Deserialize,
    strum::Display,
    strum::EnumString,
    strum::VariantArray,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum SortDirection {
    Asc,
    #[default]
    Desc,
}

#[cfg(test)]
mod tests {
    use std::str::FromStr as _;

    use strum::VariantArray as _;

    use super::SortDirection;

    #[test]
    fn the_wire_form_is_lowercase_and_parses_back() {
        for direction in SortDirection::VARIANTS {
            assert_eq!(
                SortDirection::from_str(direction.to_string().as_str()),
                Ok(*direction)
            );
        }
        assert_eq!(
            serde_json::from_str::<SortDirection>(r#""desc""#).unwrap(),
            SortDirection::Desc
        );
        assert!(serde_json::from_str::<SortDirection>(r#""up""#).is_err());
    }

    #[test]
    fn the_default_is_descending() {
        assert_eq!(SortDirection::default(), SortDirection::Desc);
        assert_eq!(SortDirection::VARIANTS, &[
            SortDirection::Asc,
            SortDirection::Desc
        ]);
    }
}
