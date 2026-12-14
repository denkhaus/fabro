//! Parity proofs for the replaced state enums (denkhaus/work#2127):
//! the wire schemas `RunQueueEntryAcceptance` and
//! `GlobalObservationState` reuse the canonical `fabro-work` /
//! `fabro-store` enums through the `with_replacement` seam, which is
//! what let the server's hand-written identity bridges
//! (`wire_acceptance` / `wire_state`) be deleted. Each proof asserts
//! type identity (the API type IS the domain enum) and JSON parity
//! (every variant serializes to the schema's own enum value, and the
//! enum sets match the OpenAPI spec verbatim, so a new state that
//! misses the spec fails here instead of drifting on the wire).

use std::any::{TypeId, type_name};
use std::path::Path;

use fabro_api::types::{GlobalObservationState, RunQueueEntryAcceptance};
use fabro_store::platform_records::ObservationState;
use fabro_work::AcceptanceState;
use serde_json::json;

fn assert_same_type<T: 'static, U: 'static>() {
    assert_eq!(
        TypeId::of::<T>(),
        TypeId::of::<U>(),
        "{} should be the same type as {}",
        type_name::<T>(),
        type_name::<U>()
    );
}

#[expect(
    clippy::disallowed_methods,
    reason = "a synchronous test reads the spec from the repository once"
)]
fn spec_enum_values(schema: &str) -> Vec<String> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .expect("fabro-api manifest dir should be nested under the repo root")
        .join("docs/public/api-reference/fabro-api.yaml");
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
    let value: serde_json::Value =
        serde_yaml::from_str(&text).expect("failed to parse the OpenAPI spec");
    value["components"]["schemas"][schema]["enum"]
        .as_array()
        .unwrap_or_else(|| panic!("schema {schema} should carry an enum"))
        .iter()
        .map(|v| {
            v.as_str()
                .unwrap_or_else(|| panic!("schema {schema} enum values should be strings"))
                .to_string()
        })
        .collect()
}

#[test]
fn acceptance_state_reuses_domain_enum_and_matches_openapi_enum() {
    assert_same_type::<RunQueueEntryAcceptance, AcceptanceState>();

    let schema_enum = [
        ("no_claim_open_item", AcceptanceState::NoClaimOpenItem),
        ("no_claim_closed_item", AcceptanceState::NoClaimClosedItem),
        (
            "waiting_for_merge_verdict",
            AcceptanceState::WaitingForMergeVerdict,
        ),
        ("merge_refused", AcceptanceState::MergeRefused),
        ("waiting_for_closable", AcceptanceState::WaitingForClosable),
        (
            "verified_awaiting_close",
            AcceptanceState::VerifiedAwaitingClose,
        ),
        ("closable_landed", AcceptanceState::ClosableLanded),
        ("closed_unlanded", AcceptanceState::ClosedUnlanded),
        ("landed_closed", AcceptanceState::LandedClosed),
    ];
    let wire: Vec<String> = schema_enum
        .iter()
        .map(|(wire, _)| wire.to_string())
        .collect();
    assert_eq!(
        wire,
        spec_enum_values("RunQueueEntryAcceptance"),
        "the AcceptanceState variants and the RunQueueEntryAcceptance \
         schema enum must stay in lockstep"
    );
    for (wire, variant) in schema_enum {
        assert_eq!(serde_json::to_value(variant).unwrap(), json!(wire));
        assert_eq!(
            serde_json::from_value::<AcceptanceState>(json!(wire)).unwrap(),
            variant
        );
    }
}

#[test]
fn observation_state_reuses_domain_enum_and_matches_openapi_enum() {
    assert_same_type::<GlobalObservationState, ObservationState>();

    let schema_enum = [
        ("none", ObservationState::None),
        ("untriaged", ObservationState::Untriaged),
        ("filed", ObservationState::Filed),
        ("in_progress", ObservationState::InProgress),
        ("closed", ObservationState::Closed),
        ("reviewed", ObservationState::Reviewed),
        ("filing_blocked", ObservationState::FilingBlocked),
        ("archived", ObservationState::Archived),
    ];
    let wire: Vec<String> = schema_enum
        .iter()
        .map(|(wire, _)| wire.to_string())
        .collect();
    assert_eq!(
        wire,
        spec_enum_values("GlobalObservationState"),
        "the ObservationState variants and the GlobalObservationState \
         schema enum must stay in lockstep"
    );
    for (wire, variant) in schema_enum {
        assert_eq!(serde_json::to_value(variant).unwrap(), json!(wire));
        assert_eq!(
            serde_json::from_value::<ObservationState>(json!(wire)).unwrap(),
            variant
        );
    }
}
