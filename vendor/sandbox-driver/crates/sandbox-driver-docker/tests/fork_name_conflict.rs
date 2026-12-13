//! Fork-only presence and behavior pin for the create path's name-conflict
//! resolution (denkhaus/work#1936, fork branch `fabro`). Upstream maps every
//! container-name conflict to `invalid_spec`; the fork retries with a
//! distinct name when the holder is a managed leftover, and keeps the
//! invalid-spec error when a foreign container owns the name. A
//! `just vendor import` from a wrong fork state rewrites
//! `vendor/PINS.toml` cleanly and would silently drop the feature;
//! this test keeps it observable.
//!
//! Requires a reachable Docker daemon; the test passes trivially
//! without one, as the conformance run does.

use std::process;

use bollard::Docker;
use bollard::container::{Config, CreateContainerOptions, RemoveContainerOptions};
use sandbox_driver::{Error, SandboxProvider, SandboxSource, SandboxSpec};
use sandbox_driver_docker::DockerProvider;

const ALPINE: &str = "ghcr.io/fabro-sh/dhi-alpine-base:3.23-dev-2026-06-17";

/// A create whose name is held by a managed container (an earlier sandbox
/// of this provider, the shape of a reaped-miss leftover) must succeed
/// with a distinct name instead of failing create.
#[tokio::test(flavor = "multi_thread")]
async fn create_retries_with_a_distinct_name_when_a_managed_container_holds_it() {
    let Ok(provider) = DockerProvider::connect().await else {
        return;
    };
    let name = format!("fork-name-conflict-{}", process::id());

    let leftover = provider
        .create(
            &SandboxSpec::new(SandboxSource::Image {
                reference: ALPINE.to_owned(),
            })
            .name(name.clone()),
            None,
        )
        .await
        .expect("leftover sandbox created");

    let sandbox = provider
        .create(
            &SandboxSpec::new(SandboxSource::Image {
                reference: ALPINE.to_owned(),
            })
            .name(name.clone()),
            None,
        )
        .await
        .expect("create retries past a managed name collision");

    let status = sandbox.describe().await.expect("describe");
    assert_ne!(
        status.name.as_deref(),
        Some(name.as_str()),
        "the retried create must not reuse the held name"
    );
    assert!(
        status
            .name
            .as_deref()
            .is_some_and(|fresh| fresh.starts_with(&format!("{name}-r"))),
        "the fresh name must derive from the requested one: {:?}",
        status.name
    );

    provider.delete(sandbox.id(), None).await.expect("delete");
    provider.delete(leftover.id(), None).await.expect("delete");
}

/// A create whose name is held by a foreign container (no managed label)
/// keeps the upstream contract: an invalid-spec error naming the field.
#[tokio::test(flavor = "multi_thread")]
async fn create_keeps_invalid_spec_when_a_foreign_container_holds_the_name() {
    let Ok(provider) = DockerProvider::connect().await else {
        return;
    };
    let docker = Docker::connect_with_local_defaults().expect("docker client");
    let name = format!("fork-name-foreign-{}", process::id());
    let foreign = docker
        .create_container(
            Some(CreateContainerOptions {
                name:     name.clone(),
                platform: None,
            }),
            Config {
                image: Some(ALPINE.to_owned()),
                ..Default::default()
            },
        )
        .await
        .expect("foreign container created");

    let Err(error) = provider
        .create(
            &SandboxSpec::new(SandboxSource::Image {
                reference: ALPINE.to_owned(),
            })
            .name(name.clone()),
            None,
        )
        .await
    else {
        panic!("a foreign name is the caller's spec at fault")
    };
    assert!(
        matches!(&error, Error::InvalidSpec { field, .. } if field == "name"),
        "expected InvalidSpec for name, got {error}"
    );

    docker
        .remove_container(
            &foreign.id,
            Some(RemoveContainerOptions {
                force: true,
                ..Default::default()
            }),
        )
        .await
        .expect("foreign container removed");
}
