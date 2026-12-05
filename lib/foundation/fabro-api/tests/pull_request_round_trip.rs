use std::any::{TypeId, type_name};

use fabro_api::types::MergeRunPullRequestRequest;
use fabro_types::settings::run::MergeStrategy;
use fabro_types::{
    PullRequest, PullRequestCreation, PullRequestCreationId, PullRequestCreationStatus,
    PullRequestLink, PullRequestResponse, PullRequestState,
};
use serde_json::json;

#[test]
fn pull_request_response_reuses_domain_types() {
    let response: PullRequestResponse = serde_json::from_value(json!({
        "data": {
            "link": {
                "owner": "fabro-sh",
                "repo": "fabro",
                "number": 123,
                "html_url": "https://github.com/fabro-sh/fabro/pull/123"
            },
            "details": null
        },
        "meta": {
            "details_status": "unavailable",
            "details_unavailable_reason": "integration_unavailable"
        }
    }))
    .expect("response should deserialize");

    assert_same_type_as_pull_request(&response.data);
    assert_same_type_as_pull_request_link(&response.data.link);
}

#[test]
fn pull_request_creation_reuses_domain_type() {
    let fixture = json!({
        "id": "01KYYK70WTZT2E551P3H5P0059",
        "status": "pending",
        "model": "kimi-k3",
        "force": true,
        "requested_at": "2026-08-01T12:00:00Z",
        "updated_at": "2026-08-01T12:00:00Z"
    });
    let creation: fabro_api::types::PullRequestCreation =
        serde_json::from_value(fixture.clone()).expect("creation should deserialize");

    assert_eq!(
        TypeId::of::<fabro_api::types::PullRequestCreation>(),
        TypeId::of::<PullRequestCreation>()
    );
    assert_eq!(
        TypeId::of::<fabro_api::types::PullRequestCreationId>(),
        TypeId::of::<PullRequestCreationId>()
    );
    assert_eq!(
        TypeId::of::<fabro_api::types::PullRequestCreationStatus>(),
        TypeId::of::<PullRequestCreationStatus>()
    );
    assert_eq!(serde_json::to_value(creation).unwrap(), fixture);
    assert_eq!(
        serde_json::to_value(PullRequestCreationStatus::Succeeded).unwrap(),
        "succeeded"
    );
    assert_eq!(
        serde_json::to_value(PullRequestCreationStatus::Failed).unwrap(),
        "failed"
    );
}

#[test]
fn merge_request_reuses_run_merge_strategy_type() {
    let request: MergeRunPullRequestRequest = serde_json::from_value(json!({ "method": "squash" }))
        .expect("merge request should deserialize");

    assert_same_type_as_merge_strategy(&request.method);
}

#[test]
fn merge_strategy_json_matches_openapi_shape() {
    assert_eq!(serde_json::to_value(MergeStrategy::Merge).unwrap(), "merge");
    assert_eq!(
        serde_json::to_value(MergeStrategy::Squash).unwrap(),
        "squash"
    );
    assert_eq!(
        serde_json::to_value(MergeStrategy::Rebase).unwrap(),
        "rebase"
    );
}

#[test]
fn pull_request_link_json_matches_openapi_shape() {
    let fixture = json!({
        "owner": "fabro-sh",
        "repo": "fabro",
        "number": 123,
        "html_url": "https://github.com/fabro-sh/fabro/pull/123"
    });

    let domain_record: PullRequestLink =
        serde_json::from_value(fixture.clone()).expect("domain link should deserialize");

    assert_eq!(serde_json::to_value(domain_record).unwrap(), fixture);
}

#[test]
fn pull_request_link_state_json_matches_openapi_shape() {
    // denkhaus/work#1173: the optional `state` (enum open|merged|closed)
    // the run list's PR chip reads. Present when the platform observed
    // the outcome, absent otherwise — both shapes round-trip.
    let merged = json!({
        "owner": "fabro-sh",
        "repo": "fabro",
        "number": 123,
        "html_url": "https://github.com/fabro-sh/fabro/pull/123",
        "state": "merged"
    });
    let link: PullRequestLink =
        serde_json::from_value(merged.clone()).expect("a merged link should deserialize");
    assert_eq!(serde_json::to_value(link).unwrap(), merged);
    assert_eq!(
        serde_json::to_value(PullRequestState::Closed).unwrap(),
        "closed"
    );
    assert_eq!(
        serde_json::to_value(PullRequestState::Open).unwrap(),
        "open"
    );
    // denkhaus/work#227: the spec names the enum (`PullRequestState`) and
    // the generation reuses the hand-written type for it — one vocabulary,
    // no parallel API enum.
    assert_eq!(
        TypeId::of::<fabro_api::types::PullRequestState>(),
        TypeId::of::<PullRequestState>()
    );
    assert_eq!(
        serde_json::to_value(PullRequestState::Merged).unwrap(),
        "merged"
    );
}

#[test]
fn pull_request_link_merge_commit_sha_json_matches_openapi_shape() {
    // denkhaus/work#1933: the optional `merge_commit_sha` (spec pattern
    // `^[0-9a-fA-F]{40}$`) the run-files fallback door resolves a deleted
    // branch through. Present once a writer observed the merge, absent
    // until then — both shapes round-trip, and the domain type is the
    // generated API type.
    let merged = json!({
        "owner": "fabro-sh",
        "repo": "fabro",
        "number": 123,
        "html_url": "https://github.com/fabro-sh/fabro/pull/123",
        "merge_commit_sha": "1A2B3C4D5E6F7A8B9C0D1E2F3A4B5C6D7E8F9A0B"
    });
    let link: PullRequestLink =
        serde_json::from_value(merged.clone()).expect("a sha-carrying link should deserialize");
    assert_eq!(
        serde_json::to_value(link).unwrap(),
        // The spec pattern accepts mixed case; the domain type
        // canonicalizes to lowercase and the wire carries that form.
        json!({
            "owner": "fabro-sh",
            "repo": "fabro",
            "number": 123,
            "html_url": "https://github.com/fabro-sh/fabro/pull/123",
            "merge_commit_sha": "1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b"
        })
    );
    assert_eq!(
        TypeId::of::<fabro_api::types::PullRequestLink>(),
        TypeId::of::<PullRequestLink>()
    );
}

#[test]
fn pull_request_response_json_matches_openapi_shape() {
    let fixture = json!({
        "data": {
            "link": {
                "owner": "fabro-sh",
                "repo": "fabro",
                "number": 123,
                "html_url": "https://github.com/fabro-sh/fabro/pull/123"
            },
            "details": {
                "title": "Move PR commands server-side",
                "body": "Detailed description",
                "state": "closed",
                "draft": false,
                "merged": true,
                "merged_at": "2026-04-23T15:45:00Z",
                "mergeable": false,
                "additions": 234,
                "deletions": 67,
                "changed_files": 5,
                "author": {
                    "login": "octocat"
                },
                "head_branch": "fabro/run/demo",
                "base_branch": "main",
                "timestamps": {
                    "created_at": "2026-04-23T15:40:00Z",
                    "updated_at": "2026-04-23T15:45:00Z"
                }
            }
        },
        "meta": {
            "details_status": "available"
        }
    });

    let detail: PullRequestResponse =
        serde_json::from_value(fixture.clone()).expect("response should deserialize");

    assert_eq!(serde_json::to_value(detail).unwrap(), fixture);
}

fn assert_same_type_as_pull_request<T: 'static>(_: &T) {
    assert_eq!(
        TypeId::of::<T>(),
        TypeId::of::<PullRequest>(),
        "{} should be the same type as {}",
        type_name::<T>(),
        type_name::<PullRequest>()
    );
}

fn assert_same_type_as_pull_request_link<T: 'static>(_: &T) {
    assert_eq!(
        TypeId::of::<T>(),
        TypeId::of::<PullRequestLink>(),
        "{} should be the same type as {}",
        type_name::<T>(),
        type_name::<PullRequestLink>()
    );
}

fn assert_same_type_as_merge_strategy<T: 'static>(_: &T) {
    assert_eq!(
        TypeId::of::<T>(),
        TypeId::of::<MergeStrategy>(),
        "{} should be the same type as {}",
        type_name::<T>(),
        type_name::<MergeStrategy>()
    );
}
