//! Parity proofs for the queue's shared verdict column type
//! (denkhaus/work#2235): the wire schema `RunOrchestrationVerdict` is
//! the ONE schema all three `RunQueueEntry` verdict properties
//! reference, and it reuses the canonical `fabro-types` wire fold
//! (`RunOrchestrationVerdict`, with the single
//! `From<Option<&OrchestrationVerdict>>` serving every column) through
//! the `with_replacement` seam. The proofs assert type identity, JSON
//! parity with the schema's own enum values, and that the three
//! properties actually `$ref` the shared schema — so a drift back to
//! three inline enums fails here instead of minting three parallel
//! progenitor types again.

use std::any::{TypeId, type_name};
use std::path::Path;

use fabro_api::types::{RunOrchestrationVerdict as ApiRunOrchestrationVerdict, RunQueueEntry};
use fabro_types::{OrchestrationVerdict, RunOrchestrationVerdict};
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
fn spec_schema(schema: &str) -> serde_json::Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .expect("fabro-api manifest dir should be nested under the repo root")
        .join("docs/public/api-reference/fabro-api.yaml");
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
    let value: serde_json::Value =
        serde_yaml::from_str(&text).expect("failed to parse the OpenAPI spec");
    let schema_value = value["components"]["schemas"][schema].clone();
    assert!(
        !schema_value.is_null(),
        "schema {schema} should exist in the spec"
    );
    schema_value
}

/// Type-identity witness for the shared column type: the API name IS
/// the canonical `fabro_types` enum, and the generated queue entry's
/// three verdict columns are all that ONE type (this compiles only
/// when `RunQueueEntry` has no parallel generated verdict enums).
#[expect(dead_code, reason = "compile-time type-identity witness")]
fn verdict_columns_are_the_shared_type(
    entry: &RunQueueEntry,
) -> (
    ApiRunOrchestrationVerdict,
    ApiRunOrchestrationVerdict,
    ApiRunOrchestrationVerdict,
) {
    assert_same_type::<ApiRunOrchestrationVerdict, RunOrchestrationVerdict>();
    (entry.verdict, entry.merge_verdict, entry.closable_verdict)
}

#[test]
fn run_orchestration_verdict_reuses_domain_enum_and_matches_openapi_enum() {
    assert_same_type::<ApiRunOrchestrationVerdict, RunOrchestrationVerdict>();

    let schema_enum = [
        ("pending", RunOrchestrationVerdict::Pending),
        ("parked", RunOrchestrationVerdict::Parked),
        ("enabled", RunOrchestrationVerdict::Enabled),
        ("refused", RunOrchestrationVerdict::Refused),
        ("verified", RunOrchestrationVerdict::Verified),
    ];
    let wire: Vec<String> = schema_enum
        .iter()
        .map(|(wire, _)| wire.to_string())
        .collect();
    let spec_wire: Vec<String> = spec_schema("RunOrchestrationVerdict")["enum"]
        .as_array()
        .expect("RunOrchestrationVerdict should carry an enum")
        .iter()
        .map(|v| {
            v.as_str()
                .expect("RunOrchestrationVerdict enum values should be strings")
                .to_string()
        })
        .collect();
    assert_eq!(
        wire, spec_wire,
        "the RunOrchestrationVerdict variants and the schema enum must stay in lockstep"
    );
    for (wire, variant) in schema_enum {
        assert_eq!(serde_json::to_value(variant).unwrap(), json!(wire));
        assert_eq!(
            serde_json::from_value::<RunOrchestrationVerdict>(json!(wire)).unwrap(),
            variant
        );
    }
}

#[test]
fn the_one_fold_maps_every_verdict_and_the_absent_case() {
    for (input, expected) in [
        (None, RunOrchestrationVerdict::Pending),
        (
            Some(OrchestrationVerdict::Parked),
            RunOrchestrationVerdict::Parked,
        ),
        (
            Some(OrchestrationVerdict::Enabled),
            RunOrchestrationVerdict::Enabled,
        ),
        (
            Some(OrchestrationVerdict::Refused),
            RunOrchestrationVerdict::Refused,
        ),
        (
            Some(OrchestrationVerdict::Verified),
            RunOrchestrationVerdict::Verified,
        ),
    ] {
        assert_eq!(
            RunOrchestrationVerdict::from(input.as_ref()),
            expected,
            "the one fold maps {input:?} to the wire variant"
        );
    }
}

#[test]
fn all_three_queue_verdict_properties_ref_the_one_schema() {
    let entry = spec_schema("RunQueueEntry");
    let mut refs = Vec::new();
    for property in ["verdict", "merge_verdict", "closable_verdict"] {
        let schema = entry["properties"][property]
            .as_object()
            .unwrap_or_else(|| panic!("RunQueueEntry.{property} should be an object schema"));
        let all_of = schema["allOf"].as_array().unwrap_or_else(|| {
            panic!("RunQueueEntry.{property} should be an allOf of the shared schema")
        });
        let reference = all_of[0]["$ref"]
            .as_str()
            .unwrap_or_else(|| panic!("RunQueueEntry.{property} should $ref the shared schema"));
        refs.push(reference.to_string());
    }
    assert!(
        refs.iter()
            .all(|r| r == "#/components/schemas/RunOrchestrationVerdict"),
        "every verdict column must reference the one RunOrchestrationVerdict schema, got {refs:?}"
    );
}
