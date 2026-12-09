#!/bin/sh
# Build-headroom guard (denkhaus/work#2045): run sandboxes build Rust
# into /opt/target on the container's root overlay, and the overlay can
# saturate mid-build (incident run 01M98J0R6RAAFKSHAGZ2GN9V1M: 503G/503G,
# rustc "No space left on device", SQLite disk-full test failures).
# When the filesystem holding the build target dir is below a headroom
# threshold, prune the re-creatable bulk the incident's recovery deleted:
#
#   1. <target>/debug/incremental        — cargo recreates it anyway
#      (and the toolchain image bakes CARGO_INCREMENTAL=0 since this
#      item, so fresh sandboxes never grow it in the first place);
#   2. extensionless large test binaries in <target>/debug/deps
#      (> 10 MiB, no dot in the name) — re-linked from the kept
#      .rlib/.rmeta dependency artifacts;
#   3. $CARGO_HOME/registry/src          — re-extractable from the
#      .crate cache in registry/cache, which is NEVER touched.
#
# POSIX sh BY NECESSITY (the toolchain-guard pattern): the guard runs in
# a sandbox before anything is assumed about nu. Advisory by design:
# the prune NEVER reds the run (exit 0 even when df fails or a removal
# is refused — failures print `build-headroom:` warnings on stderr); a
# red guard would end the run at env_guard (on_failure="exit") over a
# disk condition the run cannot fix by dying.
#
# Usage: sh .fabro/scripts/build-headroom-guard.sh
# Test seams (fixture battery only — production passes no flags/env):
#   FABRO_HEADROOM_TARGET_DIR  build target dir to guard (default: $CARGO_TARGET_DIR or /opt/target)
#   FABRO_HEADROOM_CARGO_HOME  cargo home whose registry/src may be pruned (default: $CARGO_HOME or /root/.cargo)
#   FABRO_HEADROOM_MIN_KB      threshold in KiB below which the prune fires (default: 8 GiB)
#   FABRO_HEADROOM_FORCE_LOW   1 = treat free space as below threshold (battery arm)
#   FABRO_HEADROOM_DRY_RUN     1 = report what would be pruned, delete nothing

set -u

min_kb="${FABRO_HEADROOM_MIN_KB:-8388608}"
target_dir="${FABRO_HEADROOM_TARGET_DIR:-${CARGO_TARGET_DIR:-/opt/target}}"
cargo_home="${FABRO_HEADROOM_CARGO_HOME:-${CARGO_HOME:-/root/.cargo}}"
dry_run="${FABRO_HEADROOM_DRY_RUN:-0}"
force_low="${FABRO_HEADROOM_FORCE_LOW:-0}"

# Free KiB of the filesystem holding path; empty when df cannot answer
# (fail-open: no prune decision, the run proceeds as before).
free_kb_of() {
    _path="$1"
    if [ ! -e "$_path" ]; then
        _path="$(dirname "$_path")"
    fi
    df -Pk "$_path" 2>/dev/null | tail -n 1 | awk '{print $4}'
}

# One candidate's KiB (du, metadata-only); 0 when du cannot answer.
size_kb_of() {
    du -sk "$1" 2>/dev/null | awk '{print $1}'
}

report() {
    echo "build-headroom: $*"
}
warn() {
    echo "build-headroom: $*" >&2
}

probe="$target_dir"
free_kb="$(free_kb_of "$probe")"

if [ "$force_low" = "1" ]; then
    report "forced low-space arm (battery); threshold ${min_kb} KiB"
    free_kb="0"
elif [ -z "$free_kb" ]; then
    report "df could not measure ($probe) — no prune decision, run proceeds"
    exit 0
fi

if [ "$free_kb" -ge "$min_kb" ]; then
    report "free ${free_kb} KiB >= ${min_kb} KiB — no prune needed"
    exit 0
fi

report "free ${free_kb} KiB below ${min_kb} KiB — pruning re-creatable build caches"

freed_kb=0
pruned=0

# Prune one path (dir or file) when present, honoring dry-run.
prune_path() {
    _p="$1"
    if [ ! -e "$_p" ]; then
        return 0
    fi
    _kb="$(size_kb_of "$_p")"
    case "${_kb:-}" in
        ''|*[!0-9]*) _kb=0 ;;
    esac
    if [ "$dry_run" = "1" ]; then
        report "dry-run: would prune $_p (~${_kb} KiB)"
        return 0
    fi
    if rm -rf -- "$_p" 2>/dev/null; then
        freed_kb=$((freed_kb + _kb))
        pruned=$((pruned + 1))
    else
        warn "failed to remove $_p — continuing (advisory guard)"
    fi
}

prune_path "$target_dir/debug/incremental"
prune_path "$cargo_home/registry/src"

# Extensionless large executables in deps: test binaries and bin
# artifacts re-linked from kept artifacts. 512-byte-block units keep
# the predicate portable across GNU and BSD find; +20480 blocks =
# strictly more than 10 MiB.
deps_dir="$target_dir/debug/deps"
if [ -d "$deps_dir" ]; then
    if [ "$dry_run" = "1" ]; then
        find "$deps_dir" -maxdepth 1 -type f ! -name '*.*' -size +20480 -print \
            | while IFS= read -r _f; do
                _kb="$(size_kb_of "$_f")"
                report "dry-run: would prune $_f (~${_kb:-0} KiB)"
            done
    else
        find "$deps_dir" -maxdepth 1 -type f ! -name '*.*' -size +20480 -print0 2>/dev/null \
            | xargs -0 -r rm -rf -- 2>/dev/null \
            || warn "failed to prune large extensionless binaries in $deps_dir — continuing"
    fi
fi

if [ "$dry_run" = "1" ]; then
    report "dry-run: no bytes freed by design"
else
    report "pruned ${pruned} named paths (~${freed_kb} KiB); deps sweep silent"
fi
exit 0
