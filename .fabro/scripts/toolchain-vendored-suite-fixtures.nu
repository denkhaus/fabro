#!/usr/bin/env nu
# Fixture battery for the vendored petri suite's run-sandbox
# runnability (denkhaus/work#2098): the vendored petri-attractor-steps
# suite was 108/232 red in EVERY run sandbox while green on the host.
# Root cause, measured in run 01M9RZ9T3J75KPK8QD2SZC577J: the run
# toolchain image lacked two things the suite needs.
#
#   (a) sandbox-driver-host ON PATH — Petri reaches every sandbox
#       provider through sandbox-driver's JSON-RPC plugin protocol,
#       HOST scopes included; without the binary, 108/239 tests fail
#       wholesale with routable step failures. With the binary on PATH
#       the suite runs 238/239.
#   (b) a REAL ripgrep binary — the remaining failure,
#       environment_meets_the_pebble_contract, greps through the host
#       plugin, which launches scope commands from an EMPTY environment
#       (PATH/HOME and a few friends only). The image's rg resolved to
#       a mise shim, and a shim needs MISE_DATA_DIR /
#       MISE_TRUSTED_CONFIG_PATHS to resolve its tool — inside
#       plugin-scrubbed commands every shim call exits 1. With a real
#       rg ahead of the shims the suite runs 239/239.
#
# Both fixes land in .fabro/Dockerfile.toolchain (the repo-declared
# toolchain image, ADR-0042): the plugin is built from the checkout's
# vendored sandbox-driver snapshot and installed to /usr/local/bin;
# ripgrep moves off the mise toolset to a pinned musl-static release
# binary, the same class as seeds/mulch. This battery pins the wiring
# from the tree so a future edit cannot silently retire either arm.
#
# Usage: nu .fabro/scripts/toolchain-vendored-suite-fixtures.nu
#   (exit 0 = all pass)

const SCRIPTS_DIR = (path self | path dirname)
const DOCKERFILE = ($SCRIPTS_DIR | path join '..' 'Dockerfile.toolchain')

# Assert helper: record one case result, abort the battery on mismatch.
def expect [case: string, got, want] {
    if $got != $want {
        print $"toolchain-vendored-suite-fixtures: FAIL ($case)"
        print $"  got:  ($got | to json --raw)"
        print $"  want: ($want | to json --raw)"
        exit 1
    }
    print $"toolchain-vendored-suite-fixtures: ok ($case)"
}

def main []: nothing -> nothing {
    let text = (open --raw $DOCKERFILE)
    let lines = ($text | lines)

    # (a) the plugin build stage: built FROM the cook stage (warm
    # target), inside the vendored snapshot, locked, and the host
    # plugin package by name.
    expect 'a: plugin-build stage rides on chef-cook' (
        $lines | any {|l| ($l | str trim) == 'FROM chef-cook AS plugin-build'}
    ) true
    expect 'a: plugin-build builds inside the vendored snapshot' (
        $lines | any {|l| ($l | str trim) == 'WORKDIR /src/vendor/sandbox-driver'}
    ) true
    expect 'a: plugin-build builds the host plugin locked' (
        $lines | any {|l| ($l | str trim) == 'RUN cargo build --locked -p sandbox-driver-host'}
    ) true
    # (a) the final stage installs the binary to /usr/local/bin —
    # installed, not symlinked, so the terminal cleanup that deletes
    # /opt/target per run cannot take it.
    let copy_line = ($lines | where {|l| ($l | str contains '/usr/local/bin/sandbox-driver-host')} | first)
    expect 'a: final installs the plugin binary from plugin-build' (
        $copy_line | str contains 'COPY --from=plugin-build /opt/target/debug/sandbox-driver-host'
    ) true
    expect 'a: final asserts the binary is executable' (
        $lines | any {|l| ($l | str contains 'test -x /usr/local/bin/sandbox-driver-host')}
    ) true

    # (b) ripgrep as a direct pinned binary, both arches checksummed,
    # installed to /usr/local/bin — and OFF the mise toolset, because a
    # mise shim cannot resolve inside plugin-scrubbed commands.
    expect 'b: rg version arg pinned' (
        $lines | any {|l| ($l | str trim) == 'ARG RG_VERSION=15.2.0'}
    ) true
    expect 'b: rg x86_64 checksum pinned' (
        $lines | any {|l| ($l | str trim) == 'ARG RG_SHA256_X86_64=33e15bcf1624b25cdd2a55813a47a2f95dbe126268203e76aa6a585d1e7b149c'}
    ) true
    expect 'b: rg aarch64 checksum pinned' (
        $lines | any {|l| ($l | str trim) == 'ARG RG_SHA256_AARCH64=800b1e7206afe799dfb5a6901f23147cfaabe0e52210538100f61e86e1740915'}
    ) true
    expect 'b: rg tarball comes from the pinned release' (
        $text | str contains 'BurntSushi/ripgrep/releases/download/${RG_VERSION}'
    ) true
    expect 'b: rg installed to /usr/local/bin' (
        $text | str contains 'install -m 0755 "/tmp/ripgrep-${RG_VERSION}-${triple}/rg" /usr/local/bin/rg'
    ) true
    expect 'b: rg version check runs in the layer' (
        $text | str contains 'rg --version'
    ) true
    expect 'b: mise toolset carries no ripgrep shim' (
        $lines | any {|l| ($l | str contains 'aqua:BurntSushi/ripgrep')}
    ) false
    # The remaining mise pins stay: the shim problem is ripgrep-only,
    # and bun/just/nushell keep the lab-image parity. The mise `use -g`
    # block spans continuation lines, so the pins are checked at text
    # level.
    expect 'b: bun pin stays on the mise toolset' ($text | str contains 'bun@1.4.0') true
    expect 'b: just pin stays on the mise toolset' ($text | str contains 'just@1.58.0') true
    expect 'b: nushell pin stays on the mise toolset' ($text | str contains 'aqua:nushell/nushell@0.117.0') true

    # (c) docs agreement: AGENTS.md names the vendored-suite invocation
    # this wiring makes green — image and documentation name the same
    # suite, so a retired invocation cannot outlive the fix.
    let agents = (open --raw ($SCRIPTS_DIR | path join '..' '..' 'AGENTS.md'))
    expect 'c: AGENTS.md documents the vendored suite invocation' (
        $agents | str contains 'cargo nextest run --locked -p petri-attractor-steps'
    ) true
}

main
