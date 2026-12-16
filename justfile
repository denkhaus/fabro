# Local build + deploy pipeline for the fabro server.
#
# `just up` does the whole loop:
#   1. refresh the embedded SPA (host bun, cached node_modules)
#   2. build the release CLI binary inside docker (cargo-zigbuild,
#      musl static — same binary as the release image)
#   3. build the local docker image
#   4. install the fresh binary as the user CLI at ~/.fabro/bin/fabro
#   5. docker compose up -d and wait for /health
#
# Caching (the slow parts survive repeated runs):
#   - cargo registry + build cache: docker volumes
#     fabro-docker-cargo-registry / fabro-docker-cargo-target-<arch>
#     (incremental rebuilds only recompile changed crates)
#   - zig + cargo-zigbuild + rustup target: docker volumes
#     fabro-docker-zig-<arch> / fabro-docker-cargo-tools-<arch>
#   - docker image layers: BuildKit content cache (unchanged binary
#     => cached COPY layers, image build is near-instant)
#   - CLI install is skipped when the staged binary is byte-identical
#
# Requires: mise toolchain (.mise.toml), docker, and docker compose.
#
# Config persistence across image refreshes (fabro-b03f): the server's
# settings live in the `fabro_fabro-storage` compose volume
# (/storage/.home/settings.toml inside the container). Both compose files
# pin `name: fabro`, so the volume identity is stable no matter which
# directory the stack is brought up from — a routine `just up` refresh
# reuses the configured storage. If the stack ever comes up UNCONFIGURED
# anyway (genuinely fresh volume / first boot / `docker compose down -v`),
# `just smoke` fails with an install-mode alarm; recover with
# `just install-url`, finish the browser wizard, and the container's
# restart policy reboots it configured.
#
# Headless shells (no logind session): /run/user/$UID may not exist,
# which breaks just's runtime dir. Export a writable one:
#   export XDG_RUNTIME_DIR="$HOME/.cache/just-run"

set shell := ["bash", "-euo", "pipefail", "-c"]

arch := if arch() == "x86_64" { "amd64" } else if arch() == "aarch64" { "arm64" } else { error("unsupported host arch: " + arch()) }
image := "ghcr.io/fabro-sh/fabro:local"
port := env("FABRO_PORT", "32276")
staged := "tmp/docker-context/" + arch + "/fabro"
cli_bin := env("HOME") + "/.fabro/bin/fabro"

# List available recipes
default:
    @just --list

# One-shot clone bootstrap: mise itself (installed when absent), every
# tool .mise.toml pins, and the lefthook git hooks. Idempotent.
# Rust/rustup stays out (AGENTS.md owns the toolchain); the true cold
# start (no mise, no just) is in CONTRIBUTING.md.
bootstrap:
    nu scripts/bootstrap.nu

# Full pipeline: build binary + image, install CLI, start compose, wait for
# health, smoke-test the routes a user hits (health, SPA index + every
# referenced asset, SPA deep route, CLI API roundtrip). Smoke failure aborts
# with an ALARM block instead of shipping a broken instance.
#
# LOCK (fabro-332e, partial): two overlapping `just up` runs raced the SPA
# dist mirror on 2026-08-25 and shipped an instance whose UI 404'd every
# asset while health stayed green. The lock file (tmp/just-up.lock, held by
# flock for the WHOLE pipeline; logic in scripts/up.nu) makes the second run
# abort immediately with the holder's pid instead of corrupting the mirror.
up:
    direnv exec . nu scripts/up.nu

# Host-side dev-artifact prune (target/ stale GC + tmp/docker-context).
# NEVER touches docker volumes/images/builder cache (30-min toolchain +
# release-build caches live there) — see scripts/dev-artifact-prune.nu.
dev-prune:
    nu scripts/dev-artifact-prune.nu

# Build the release binary and the local docker image (cached; uses cargo dev docker-build)
build-image: web-deps
    cargo --locked dev docker-build --arch {{ arch }} --tag {{ image }}

# Build the release image and push it to the fork's GHCR namespace
# (ghcr.io/denkhaus/fabro): <version>-<shortsha> plus `latest`.
# Needs a ghcr.io docker login with write:packages (see script header).
# The toolchain image NO LONGER rides the release (ADR-0042, retired
# 2026-11-09): the line's toolchain environment is repo-declared and
# built by the engine at run initialization from the checkout itself —
# no registry tag, no pin step, no parity gate.
# (The retired `image-release` recipe — local build + GHCR push —
# was removed 2026-11-10: the line releases host-built per ADR-0041 and
# the GHCR mirror pushes from the host; nothing consumed `latest`.)

# Build the release image ON THE HOST daemon (ADR-0041): scp the
# current scripts/host-release.nu to the host and run it there — the
# anonymous public clone, the builder container, the compile and the
# docker build all happen on the host; the dev machine only triggers.
# Output: local image denkhaus/fabro:<version>-<sha12>, consumed by
# fabro-tofu's local-tag pin; the optional ghcr mirror is tofu's
# post-deploy step (default on). HOST IDENTITY IS CALLER-SUPPLIED AND
# DELIBERATELY HAS NO DEFAULT: addresses, ports and users of the
# deployment are private (fabro-tofu envs/, the parked private-first
# decision in ADR-0041's consequences) and never ride this public
# repo — not even as recipe defaults (2026-11-09 leak, caught in
# review). No credentials needed for the build itself (public repo).
# /opt/fabro-release (the scp target) is provisioned by fabro-tofu's
# docker-host release_install — never created by ad-hoc SSH here. The
# remote command travels as ONE ssh argument: ssh arg-joining drops the
# empty '' of a defaulted --sha, and nu then fails at the flag (live
# 2026-11-09, the window's first rehearsal). Keepalive options make a
# silent network drop a detectable failure instead of a zombie session
# whose remote side (and the compile it drove) died unnoticed (live
# 2026-11-09: a 90-minute pipeline vanished this way, exit 255 only on
# the manual kill).
host-release host port arch='amd64' sha='':
    #!/usr/bin/env bash
    set -euo pipefail
    scp -P {{ port }} scripts/host-release.nu {{ host }}:/opt/fabro-release/host-release.nu
    ssh -p {{ port }} -o ServerAliveInterval=30 -o ServerAliveCountMax=6 {{ host }} "nu /opt/fabro-release/host-release.nu --arch {{ arch }} --sha '{{ sha }}'" | tee /tmp/host-release-last.log
    # The CLI release binary (#1335): pull the packaged artifact back and
    # attach it to the release tag — create-if-absent, clobber on upload.
    # No gh on the host (and no host auth): the upload rides the dev
    # machine's gh, per ADR-0041's credential posture.
    artifact=$(grep -oP 'host-release: binary artifact \K.*' /tmp/host-release-last.log | tail -1 || true)
    if [ -n "$artifact" ]; then
      version=$(grep -oP 'host-release: pipeline start — denkhaus/fabro:\K[0-9a-z.\-]+' /tmp/host-release-last.log | tail -1)
      sha_arg="{{ sha }}"
      tmpdir=$(mktemp -d)
      scp -P {{ port }} "{{ host }}:$artifact" "$tmpdir/" >/dev/null
      # The .sha256 asset (work#1465's release-side arm): the fabro
      # upgrade door downloads `{tarball}.sha256` and verifies the
      # download against it. Computed HERE from the file we actually
      # upload, never from the host log line (verify-never-assume).
      tarball="$tmpdir/$(basename "$artifact")"
      (cd "$tmpdir" && sha256sum "$(basename "$artifact")" > "$(basename "$artifact").sha256")
      gh release view "$version" --repo denkhaus/fabro >/dev/null 2>&1 \
        || gh release create "$version" --repo denkhaus/fabro --target "$(git rev-parse HEAD)" --title "$version" --notes "Release $version. The CLI ships as the static musl binary attached below (work#1335)."
      gh release upload "$version" "$tarball" "$tarball.sha256" --repo denkhaus/fabro --clobber
      echo "release binary attached: $version/$(basename "$artifact") (+ .sha256)"
      rm -rf "$tmpdir"
      ssh -p {{ port }} {{ host }} "rm -f '$artifact'"
    else
      echo "no binary artifact line in the host log — release attach skipped"
    fi

# Deploy window ceremony (ADR-0041 host-built path) — the mechanical
# phases of a release window as repeatable steps, driven by
# scripts/deploy-window.nu. Phases: pause | build | pins | plan | apply
# | arm | commit. The HUMAN moments stay outside by design: the bench
# gate before the window, the plan review between plan and apply, gopass
# warmth, and the live proof after apply. Host identity resolves from
# the tofu prod profile at runtime and never rides this public repo.
deploy phase:
    nu scripts/deploy-window.nu {{ phase }}

# Build only the release binary and stage it (no docker image build)
build-binary: web-deps
    cargo --locked dev docker-build --arch {{ arch }} --compile-only

# Sync the .agents/skills/rust-style-guide mirror from the canonical
# .fabro/skills copy (fabro-6538 pair invariant). Run after ANY edit to the
# canonical side; the parity battery verifies the pair and REDs on divergence.
sync-style-guide:
    rsync -a --delete .fabro/skills/rust-style-guide/ .agents/skills/rust-style-guide/
    nu .fabro/scripts/skill-parity-fixtures.nu

# Install workspace JS dependencies for the SPA build (bun workspace, root lockfile)
web-deps:
    bun install --frozen-lockfile

# Install the staged binary as the user CLI (~/.fabro/bin/fabro)
install-cli:
    nu scripts/install-cli.nu "{{ staged }}" "{{ cli_bin }}"

# Start the compose stack (recreates the container when the image changed).
# Both compose files pin `name: fabro` (fabro-b03f), so the storage volume
# holding /storage/.home/settings.toml is reused across refreshes.
compose-up:
    docker compose up -d
    # Run-channel bind source (work#1073): docker auto-creates the host
    # dir root-owned on first use; the server drops to uid 1000 at the
    # entrypoint and the channel spawn would fail with EACCES (the
    # run then launches WITHOUT a channel — probe-31 reddens). One
    # idempotent chown via the container's root heals any host state.
    docker exec -u 0 fabro-lokal chown 1000:1000 /var/lib/fabro/run-channels

# One-command install-mode recovery: print the install URL + token from
# the running container's logs (the server logs the full URL on boot in
# install mode, before /api/v1/* exists). Open it, finish the wizard; the
# container exits and its restart policy reboots it configured, then
# `just smoke` goes green.
install-url:
    nu scripts/install-url.nu

# Stop the compose stack
compose-down:
    docker compose down

# Show compose container status
ps:
    docker compose ps

# Follow server logs
logs:
    docker compose logs -f --tail 200

# Wait until the server health endpoint answers (max 90s)
wait-healthy:
    nu scripts/wait-healthy.nu "{{ port }}"

# Smoke check: health, SPA index + every referenced asset, SPA deep route,
# CLI API roundtrip against the running server (scripts/smoke.nu)
smoke: wait-healthy
    nu scripts/smoke.nu "{{ port }}" "{{ cli_bin }}"

# Clean stale host build artifacts from target/ without a full cargo clean.
# Logic lives in scripts/clean-target.nu; see its header for the growth
# mechanics (cargo never GCs; the docker release build uses its own volume).
#
# Modes: stale (default: drop incremental/ dirs unused >= 6h) | sweep
# (additionally cargo-sweep --time 24) | all (full cargo clean).
# Script flags: `nu scripts/clean-target.nu <mode> --dry-run` to preview.
clean mode="stale":
    nu scripts/clean-target.nu "{{ mode }}"
    # tmp janitor: fork-clone build caches + stale tmp artifacts (work#168-
    # adjacent disk hygiene; 63 GB of vendor/target + old dumps found and
    # cleared 2026-11-17 — the recipes live in dev-artifact-prune.nu).
    nu scripts/dev-artifact-prune.nu

# Touched-crates quality gate (fabro-5453): derives changed crates from the
# run diff and gates exactly those (fmt full, clippy+nextest per touched
# crate). Runs inside the run sandbox; logic lives in scripts/qualitygate.nu.
# `--condensed` (denkhaus/work#1772) folds compile noise into one summary
# line per tier, keeps the real error, and tees the full transcript — the
# develop tester's stage output must fit the engine's output caps.
qualitygate *args:
    nu scripts/qualitygate.nu {{ args }}

# Vocabulary-flip consumer sweep (work#1997): the mandatory pre-land
# step of the flip checklist (docs/internal/vocabulary-flip-checklist.md).
# Pass the OLD variant strings the flip retires; RED (exit 1) names every
# consumer that must be updated in the same change.
vocab-sweep *terms:
    nu scripts/vocab-sweep.nu {{ terms }}

# Deterministic verification dispatcher (fabro-6e7f): stage-scoped checks
# derived from the diff — `just verify implementer` is the one mechanical
# verification call agent stages make; the tester gate stays authoritative.
verify stage='':
    nu scripts/verify.nu {{ stage }}

# Run a workflow end to end: create+start+attach, wait, integrate the run
# branch (ff-pull when auto-merge landed, else provisional squash-merge).
# No ask-based review — painpoint observations file through the run-end
# hook (ADR-0038 stage 4; the revisor workflow retired with it).
# Thin wrapper — logic lives in scripts/run_workflow.nu.
# Examples:
#   just run develop --goal "Implement product seed fabro-6a5a ..."
# just run develop --adopt 01M0WW
run *args:
    nu scripts/run_workflow.nu {{ args }}

# One ADR-0015 qualification cycle, sequential by design (the
# serialization principle): a develop run (implements the most relevant
# open seed through gate+review). The revisor leg retired with the
# run-end observation filing (ADR-0038 stage 4); the cycle is the
# develop leg alone. Examples:
#   just cycle
#   just cycle --goal "'implement fabro-6a5a'"
#
# INVOCATION MODEL (user directive 2026-09-05): /iterate and
# /merge-upstream are the USER's manual entry points; this target (and
# `just run`) is the AGENT-facing surface — local agent sessions invoke
# it (background + heartbeat) when an iterate cycle delegates to the
# workflow. While a cycle is in flight, no other tracker consumer (agent
# session, /iterate, upstream merge) may claim items — serialization
# principle: one line, one executor.
cycle *args:
    nu scripts/run_workflow.nu develop {{ args }}

# Validate workflow graphs without the ~7 min Rust test-harness cold
# build: builds just the fabro CLI (fabro-cli subset) and runs the full
# create check (petri admission) on every
# .fabro/workflows/*/workflow.fabro graph, plus stage-journal coverage
# and the conductor schema probe (lints live in battery-runner,
# fabro-0d77). @-file refs are resolved by
# the frontend itself. Optional target: workflow name, workflow dir,
# workflow.toml path, or graph path.
#
# Examples:
#   just validate-workflows
# just validate-workflows develop
validate-workflows target="":
    nu scripts/validate-workflows.nu {{ if target == "" { "" } else { target } }}

# Lint every nushell script: parse check (nu --ide-check) + the
# interpolated-regex scan that parse tools cannot see (verify.nu class).
lint-nu:
    nu scripts/lint-nu.nu

# Report bare HTTP-status assertions in tests (the fabro_test helpers
# are the strategy rule); --gate reddens once the migration decision
# item lands.
lint-test-asserts:
    nu scripts/lint-test-asserts.nu

# Engine-coupling lint (ADR-0052, denkhaus/work#1716): engine code must
# not name a fabro project workflow. Names come from .fabro/workflows/*;
# exceptions live in scripts/lint-engine-coupling-exceptions.txt and a
# stale one fails, so the list can only shrink.
lint-engine-coupling:
    nu scripts/lint-engine-coupling.nu

# Workflow-grants lint (ADR-0052, denkhaus/work#1716): the project's
# allow-list of the [run.grants] blocks under .fabro/workflows/, plus
# the one-declaring-workflow rule per verdict field.
lint-workflow-grants:
    nu scripts/lint-workflow-grants.nu

# Log-curation lint (denkhaus/work#2330): the rootprint shipper's
# curated-INFO allow-list names every target whose INFO line is an
# operator-visible milestone (the worklist-empty schedule skip).
lint-log-curation:
    nu scripts/lint-log-curation.nu

# Vendored fork crates (fabro-eeee/work#1253, ADR-0034): vendor/petri,
# vendor/pebble, and vendor/sandbox-driver are SNAPSHOTS of the denkhaus
# fork branches, consumed
# through the path patches in Cargo.toml. `vendor-pins` proves the
# snapshot — content hash, tree sha against the fork commit, and that
# every patched crate resolves from the tree instead of a git source.
vendor-pins:
    nu scripts/vendor-pins-fixtures.nu

# Sync a vendored fork with its branch. `just vendor status` (drift, no
# clone), `just vendor import petri` (fork tip -> tree + PINS),
# `just vendor export petri 'message...'` (tree -> fork commit, pushed;
# the fork stays the history archive and the upstream-PR vehicle).
# The message rides the shell-quoted `{{ quote(message) }}` slot: parens, #, and spaces
# arrive verbatim (work#1522 — a raw {{ args }} paste re-parsed
# through bash and died on them).
#
# Flags reach the script as flags (denkhaus/work#1866: `just vendor
# export petri --dry-run` bound `--dry-run` into the message slot and
# pushed a real fork commit with that message):
#   just vendor export petri --dry-run              preview, never commits or pushes
#   just vendor export petri 'message...' --dry-run the message, then the flags
#   just vendor export petri -m 'message...'        same message, option form (ONE word;
#                                                   a message with spaces, parens or
#                                                   # takes the positional form)
# A `message` that starts with `-` is a flag just bound to the slot, so
# it is forwarded as one; the `case` classifies the shell-quoted word
# (never a raw interpolation). Trailing `flags` ride raw: they are single
# shell words by nature (--dry-run), never a message.
# Pinned by scripts/vendor-recipe-fixtures.nu (argv inspection through a
# recording shim; no fork is touched).
vendor verb name='' message='' *flags='':
    case {{ quote(message) }} in '') if [ -n "{{ name }}" ]; then exec nu scripts/vendor-sync.nu {{ quote(verb) }} {{ quote(name) }} {{ flags }}; else exec nu scripts/vendor-sync.nu {{ quote(verb) }} {{ flags }}; fi;; -*) exec nu scripts/vendor-sync.nu {{ quote(verb) }} {{ quote(name) }} {{ quote(message) }} {{ flags }};; *) exec nu scripts/vendor-sync.nu {{ quote(verb) }} {{ quote(name) }} -m {{ quote(message) }} {{ flags }};; esac

# Session sprint-ledger rotation (iterate-skill bookkeeping, SESSION-OWNED):
# iterate-state.json keeps the newest 10 sprints, older ones move to
# iterate-state-archive.jsonl (one record per line, append-only,
# oldest first). Run after a sprint close when notes > 10 — the state file
# must stay readable whole (the 50 KB read-tool limit). Lanes and
# qualitygate batteries never invoke this.
rotate-notes:
    nu scripts/rotate-sprint-notes.nu

rotate-notes-dry:
    nu scripts/rotate-sprint-notes.nu --dry-run

# Gate arithmetic for a sprint close (sprint-74 retro 2026-11-02: the
# hand-computed "no gates due at 75" was wrong — %3 and %5 both due).
# %2 code review, %3 architecture review, %5 rust-security review; no
# argument = the next sprint (sprints_completed + 1).
gates sprint="":
    nu scripts/gates-due.nu {{ sprint }}

# Sprint close, ONE entry point (append record from stdin, rotate,
# gates for the next sprint, commit skeleton):
#   echo "<the sprint note>" | nu scripts/sprint-close.nu <N> [--ran-code-review ...]
# The --ran-* flags move the ledger's last_*_at_sprint markers for gates
# that ran at this close. Run from the repo root, after the sprint's
# last substantive commit.
# Provider-window gate twin smoke (fabro-2919): the three gate behaviors —
# a scripted 429 holds the tick and refuses manual fires, a reopened window
# fires on the next recheck tick — proven against the real twin-openai
# provider in seconds. Run this BEFORE any deploy that touches the gate
# (fork_line_recovery.rs, automation_scheduler.rs, the llm probe path);
# it also runs in every plain fabro-server test round.
smoke-window-gate:
    cargo nextest run -p fabro-server window_gate

# Delete LOCAL branches whose commits are already on origin/denkhaus
# (the remote side is GitHub's delete_branch_on_merge; local clones
# keep merged branches forever without this). -d refuses unmerged.
branch-sweep:
    @git fetch --prune origin
    # The `$$` is the grep end anchor (single-quoted data, not the PID)
    # — the one documented literal in this justfile, cited for the lint.
    @git branch --merged origin/denkhaus | grep -vE '^\*?\s*denkhaus$$' | xargs -r git branch -d # justfile-lint: allow-$$
