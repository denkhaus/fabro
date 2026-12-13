//! Fork feature (fabro branch, denkhaus/work#1936): the container create
//! path resolves an existing-name collision instead of failing when the
//! name is held by a container this provider family manages.
//!
//! Upstream maps every name conflict to `invalid_spec`: a name already in
//! use is the caller's spec at fault. Petri derives sandbox names
//! deterministically from the run id and the lease or workspace, so a
//! conflict with a managed container is never a second caller picking the
//! same name — it is a stale leftover from an earlier attempt of the same
//! owner (a reap or sweep miss), and the acquire self-heals only after an
//! ERROR row. This module keeps that contract for foreign containers (an
//! unmanaged name really is taken) and retries with a distinct derived
//! name when the holder is managed, logging the collision so the leak
//! stays observable while the run proceeds.

use bollard::Docker;
use bollard::container::CreateContainerOptions;
use bollard::errors::Error as DockerApiError;
use sandbox_driver::{Error, Result};

use crate::container::inspect_container;
use crate::create::ContainerPlan;
use crate::daemon::{docker_error, is_conflict};
use crate::inspect::is_managed;

/// How many total create attempts one create call may make: the first,
/// plus retries with derived names. Bounded so a persistent leak surfaces
/// as the caller's error instead of an unbounded rename loop.
const MAX_ATTEMPTS: u8 = 3;

/// Who holds the conflicting name, as far as the daemon reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConflictOwner {
    /// A container this provider family created: a leftover, safe to
    /// route around with a distinct name.
    Managed,
    /// A container nobody in this family manages: the caller's name is
    /// genuinely taken, and the spec is at fault.
    Foreign,
    /// The holder vanished between the conflict and the inspection: the
    /// name is free again and the same name is retried.
    Freed,
}

/// Creates the planned container, retrying with a distinct name when the
/// daemon reports an existing-name collision whose holder is managed.
/// Returns the created container's id.
pub(crate) async fn create_container(docker: &Docker, plan: &ContainerPlan) -> Result<String> {
    let mut options = plan.options.clone();
    let mut attempt: u8 = 1;
    loop {
        let error = match docker
            .create_container(options.clone(), plan.config.clone())
            .await
        {
            Ok(created) => return Ok(created.id),
            Err(error) => error,
        };
        let requested = requested_name(options.as_ref());
        if !is_conflict(&error) || attempt >= MAX_ATTEMPTS {
            return Err(conflict_error(plan, error));
        }
        // An unnamed create cannot collide on a name; a conflict there is
        // some other 409 and stays a daemon error.
        let Some(requested) = requested else {
            return Err(conflict_error(plan, error));
        };
        let owner = conflict_owner(docker, &requested).await?;
        if owner == ConflictOwner::Foreign {
            return Err(Error::invalid_spec(
                "name",
                "a container with this name already exists",
            ));
        }
        // A managed holder is a leftover the caller's reap missed: retry
        // with a distinct name. A holder that vanished freed the name,
        // so the same name is retried.
        let fresh = if owner == ConflictOwner::Freed {
            requested.clone()
        } else {
            retry_name(&requested, attempt + 1)
        };
        tracing::warn!(
            provider_kind = "docker",
            requested_name = %requested,
            fresh_name = %fresh,
            attempt,
            "container name is already held; retrying the create"
        );
        options = plan.options.clone().map(|mut options| {
            options.name = fresh;
            options
        });
        attempt += 1;
    }
}

/// The error a failed create returns: a named sandbox keeps the
/// invalid-spec mapping, everything else stays a daemon error.
fn conflict_error(plan: &ContainerPlan, error: DockerApiError) -> Error {
    if is_conflict(&error) && plan.named {
        Error::invalid_spec("name", "a container with this name already exists")
    } else {
        docker_error("creating container", error)
    }
}

/// The name this attempt asks the daemon for, when it asks for one.
fn requested_name(options: Option<&CreateContainerOptions<String>>) -> Option<String> {
    options
        .map(|options| options.name.clone())
        .filter(|name| !name.is_empty())
}

/// Who holds `name` on the daemon right now.
async fn conflict_owner(docker: &Docker, name: &str) -> Result<ConflictOwner> {
    match inspect_container(docker, name).await {
        Ok(inspect) => Ok(if is_managed(&inspect) {
            ConflictOwner::Managed
        } else {
            ConflictOwner::Foreign
        }),
        Err(Error::NotFound { .. }) => Ok(ConflictOwner::Freed),
        Err(error) => Err(error),
    }
}

/// The distinct name retry `attempt` uses for `requested`.
fn retry_name(requested: &str, attempt: u8) -> String {
    format!("{requested}-r{attempt}")
}

#[cfg(test)]
mod tests {
    use bollard::container::CreateContainerOptions;

    use super::*;

    fn options(name: &str) -> CreateContainerOptions<String> {
        CreateContainerOptions {
            name:     name.to_owned(),
            platform: None,
        }
    }

    #[test]
    fn retry_names_are_distinct_and_derived_from_the_requested_one() {
        assert_eq!(retry_name("petri-run-a-ws", 2), "petri-run-a-ws-r2");
        assert_eq!(retry_name("petri-run-a-ws", 3), "petri-run-a-ws-r3");
        assert_ne!(
            retry_name("petri-run-a-ws", 2),
            retry_name("petri-run-a-ws", 3)
        );
    }

    #[test]
    fn requested_name_reads_only_real_names() {
        assert_eq!(
            requested_name(Some(&options("demo"))).as_deref(),
            Some("demo")
        );
        assert_eq!(requested_name(Some(&options(""))).as_deref(), None);
        assert_eq!(requested_name(None).as_deref(), None);
    }

    #[test]
    fn fork_name_conflict_module_is_present() {
        // Presence pin (upstream merges cannot silently drop the fork
        // feature): the module's constants and helpers exist and hold.
        assert_eq!(MAX_ATTEMPTS, 3);
        assert_eq!(ConflictOwner::Managed, ConflictOwner::Managed);
    }
}
