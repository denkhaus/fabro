# Substrate sandbox provider via ate-env

**Status**: accepted (provider itself experimental)

Fabro gains Agent Substrate as a sandbox provider, next to Docker (default)
and Daytona, so the engine can host runs on a zero-trust, oversubscribing
Kubernetes runtime. We bind to **agent-substrate/env (ate-env)** — its
EnvironmentService/ProcessService/FileSystemService gRPC surface maps onto
the sandbox facets — not to the raw Substrate control plane. The provider is
named `substrate`, is opt-in via a provider block in `defaults.toml`
(endpoint, atespace, actor template), and lives in the vendored
**sandbox-driver fork** like every other provider: a tonic gRPC client
against the published `ateenv/v1alpha` protos, exported through
`just vendor export` in the same change (ADR-0027).

## Why ate-env and not the raw control plane

The raw `ateapi` carries a 1.0 compatibility promise, but it only manages
actor lifecycle — process streaming, file I/O, and signals would be Fabro's
own construction on top. ate-env already is that environment-shaped API
(create/suspend/delete, processes with stdin streams and POSIX signals,
chunked file read/write) and therefore covers the `Arc<dyn Sandbox>` facets
the server drives through `sandbox_access.rs`. Its alpha status ("likely to
change until v1.0") is accepted because the provider seam isolates the
blast radius of an API break to the adapter.

## Facet mapping

- `exec`, `filesystem`: native via ProcessService/FileSystemService.
- `git`, `search`: implemented over process execution (`git …`, `rg …`)
  inside the environment; the actor template's base image must carry the
  tools.
- `pty`: approximated over ProcessService (stdin stream + signals); there is
  no true interactive terminal. This is the known functional gap.

## Lifecycle and environment image

A run's environment is created at run start and **deleted** at run end
through Petri's lease ledger, mirroring the Docker provider. Suspend /
snapshot — Substrate's hibernation feature, unavailable in Docker — is
explicitly out of scope for this decision and reserved for a follow-up
design, because it would touch run checkpoint/resume semantics.

The actor template uses a base image (git, rg, shell); the toolchain cook
and checkout run as exec steps in the freshly created environment, exactly
as today. Only the target platform changes (container → actor).

## Experimental status and the replacement criterion

Docker remains the default provider and the trusted single-tenant
deployment model. The substrate provider is validated against a local kind
cluster (Mock-based unit tests over the existing scripted-double
infrastructure, plus a kind-backed E2E test lane). Replacing Docker as the
default is a future decision that requires all facets — including the pty
approximation — to convince in real operation; this ADR records the door,
not the switch.

## Considered options rejected

- **Raw Substrate control plane (`ateapi`)**: stabler contract, but Fabro
  would own the environment-shaped layer — high build cost for the same
  result.
- **Fabro-side adapter crate** (e.g. `fabro-substrate` with a tonic
  client): would create a second sandbox seam beside pebble's
  `sandbox_driver`, violating the single-seam architecture (ADR-0034).
- **Suspend instead of delete at run end**: changes prune/retention
  semantics; deferred to its own design.
