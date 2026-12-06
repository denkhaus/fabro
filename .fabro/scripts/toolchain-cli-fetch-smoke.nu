#!/usr/bin/env nu
# The toolchain image's fabro-fetch layer, pinned (work#1978 review
# fold): the claim "four-mode tested against a faithful RUN extraction
# with stubbed curl/jq" must be reproducible FROM THE TREE, not only
# from a session's scratch dir. This battery extracts the fabro-fetch
# RUN block out of .fabro/Dockerfile.toolchain verbatim (the line range
# anchored on `COPY Cargo.toml /tmp/fabro-version-Cargo.toml` through
# the block's last continuation line), materializes it as a bash
# script, and drives the four tag-resolution modes against stubbed
# curl/jq on PATH:
#
#   1. tag pin    — FABRO_VERSION_TAG set, checkout version AHEAD of
#                   the pin: the tag's OWN version asset is fetched, NO
#                   releases/latest call, NO checkout-version case
#                   check (the pin is authoritative).
#   2. unset, checkout ahead — the loud FATAL ("has no release yet"),
#                   a non-zero exit.
#   3. unset, checkout matching — today's latest-release path, the
#                   releases/latest call present.
#   4. bare-version tag (no sha suffix) — version = the tag.
#
# Substitutions, named (everything else runs verbatim):
#   - the install prefix /usr/local/bin becomes the test's temp bin dir
#     (the logic under test is tag/version RESOLUTION, not the install
#     location);
#   - the version fixture rides /tmp/fabro-version-Cargo.toml (the
#     block's hard-coded COPY target) — modes write it sequentially;
#   - curl and jq are PATH stubs: latest-release JSON canned, the
#     download URL serves a fixture tarball (a stub `fabro` that prints
#     its own version — so the tar step REALLY extracts), the .sha256
#     asset answers 22 (the tolerate-absent branch).
#
# Envelope trust-class note (honest, no fixture chase for v1): the
# stubs pin the FETCH mechanics, not GitHub's real response envelope —
# a real releases/latest schema change is invisible here by design;
# the cooked run's own `fabro --version` after the fetch is the
# release-coupling surface, guarded in production by the loud FATAL.
#
# RED-GREEN proven 2026-12-06: against the pre-fix Dockerfile
# (HEAD~1's file — pass it as the argument) mode 1 FATALs (the old
# layer required the checkout-version case check even in tag mode);
# against the current tree all four modes pass:
#   nu .fabro/scripts/toolchain-cli-fetch-smoke.nu
#   nu .fabro/scripts/toolchain-cli-fetch-smoke.nu <other-dockerfile>

# Extract the fabro-fetch RUN block as ONE logical sh line from the
# Dockerfile: anchored on the COPY that feeds the version read,
# continuations joined with spaces (Docker folds `\`-terminated lines
# into ONE line — a newline join would shatter it), the leading `RUN `
# keyword stripped so the script IS the block's shell.
def extract-run-block [dockerfile: string]: nothing -> string {
    let lines = (open --raw $dockerfile | lines)
    let anchor_idx = ($lines | enumerate
        | where {|r| ($r.item | str trim) == 'COPY Cargo.toml /tmp/fabro-version-Cargo.toml' }
        | get 0.index)
    let start_idx = ($lines | enumerate
        | skip ($anchor_idx + 1)
        | where {|r| ($r.item | str trim | str starts-with 'RUN ') }
        | get 0.index)
    let last_idx = (($lines | length) - 1)
    mut out = []
    for i in $start_idx..$last_idx {
        let line = ($lines | get $i)
        if ($line | str ends-with '\') {
            let cut = (($line | str length) - 1)
            $out = ($out | append ($line | str substring 0..<$cut))
        } else {
            $out = ($out | append $line)
            break
        }
    }
    let joined = ($out | str join ' ')
    let kw_end = (($joined | str index-of 'RUN ') + 4)
    $joined | str substring $kw_end..
}

# The stubbed curl: logs every argv (the modes assert WHICH endpoints
# were dialed), answers the canned latest-release JSON, fails the
# .sha256 asset (the tolerate-absent branch), and serves the fixture
# tarball for release-download URLs (honoring curl's -o target).
let CURL_SRC = '#!/bin/sh
echo "curl $*" >> "$FABRO_TC_CURL_LOG"
case "$*" in
    *"/releases/latest"*)
        echo "{\"tag_name\": \"0.362.0-fork.48-6cf347102029\"}"
        exit 0
        ;;
    *".sha256")
        exit 22
        ;;
    *"fabro-0.362.0-fork.48-x86_64-unknown-linux-musl.tar.gz"*)
        out=""
        prev=""
        for a in "$@"; do
            if [ "$prev" = "-o" ]; then out="$a"; fi
            prev="$a"
        done
        cat "$FABRO_TC_TARBALL" > "$out"
        exit 0
        ;;
esac
# The registry 404s any asset that does not exist — the stub is
# version-strict for the same reason: a download URL naming an asset
# that no release carries (the pre-fix tag mode fetched the
# CHECKOUT-named asset under the tag) must fail the fetch.
exit 22
'
let JQ_SRC = '#!/bin/bash
# jq -er .tag_name over the canned latest-release envelope
echo "0.362.0-fork.48-6cf347102029"
'

def fail [what: string]: nothing -> nothing {
    print -e $"toolchain-cli-fetch-smoke: FAIL — ($what)"
    exit 1
}

# Reset the shared fixture surfaces between modes.
def reset-fixture [curl_log: string, bin: string]: nothing -> nothing {
    rm -f $curl_log /tmp/fabro.tgz ($bin | path join 'fabro')
}

# One mode drive: env, the process exit record, nothing piped — the
# exit code is read from the complete record. The interpreter is the
# ABSOLUTE /bin/sh: the Docker RUN runs under /bin/sh (dash), and the
# battery's PATH must never decide the interpreter.
def drive [script: string, env_map: record]: nothing -> any {
    do {
        with-env $env_map {
            /bin/sh $script
        }
    } | complete
}

# The dockerfile under test: the argument, else the tree's own
# (the smoke lives in .fabro/scripts, the Dockerfile one level up)
const DEFAULT_DOCKERFILE = (path self | path dirname | path join '..' 'Dockerfile.toolchain')

def main [dockerfile?: string]: nothing -> nothing {
    let df = ($dockerfile | default $DEFAULT_DOCKERFILE)
    if not ($df | path exists) {
        fail $"dockerfile not found: ($df)"
    }
    let tmp = (mktemp -d -t toolchain-fetch.XXXXXX)
    let bin = ($tmp | path join 'usr-local-bin')
    let stubs = ($tmp | path join 'stubs')
    mkdir $bin
    mkdir $stubs
    let curl_log = ($tmp | path join 'curl.log')
    let curl_stub = ($stubs | path join 'curl')
    let jq_stub = ($stubs | path join 'jq')
    $CURL_SRC | save -f $curl_stub
    $JQ_SRC | save -f $jq_stub
    ^chmod +x $curl_stub $jq_stub
    # The fixture tarball: a stub `fabro` at the archive's top level —
    # the extracted block's tar step must REALLY extract it.
    let tgz_dir = ($tmp | path join 'tgz-src')
    mkdir $tgz_dir
    "#!/bin/sh
echo 'stub-fabro 0.362.0-fork.48 (stub)'
" | save -f ($tgz_dir | path join 'fabro')
    ^chmod +x ($tgz_dir | path join 'fabro')
    let tarball = ($tmp | path join 'fabro-fixture.tgz')
    ^tar -czf $tarball -C $tgz_dir fabro
    let script = ($tmp | path join 'fetch.sh')
    extract-run-block $df | save -f $script
    ^chmod +x $script
    let script_body = (open --raw $script | str replace -a '/usr/local/bin' $bin)
    $script_body | save -f $script
    let version_toml = '/tmp/fabro-version-Cargo.toml'
    # PATH order: the stubs FIRST (curl/jq must resolve to the stubs),
    # then the standard system dirs (sed/printf/head). PATH rides the
    # with-env as a LIST (nu's native form — a string is silently
    # ignored and the block inherits the battery's reduced PATH).
    let stub_path = [$stubs '/usr/bin' '/bin']

    # Mode 1: the tag pin with an AHEAD checkout version — the pin is
    # authoritative: the tag's own asset, no latest call, no case
    # check, the stub really installed.
    'version = "0.999.0-fork.99"
' | save -f $version_toml
    reset-fixture $curl_log $bin
    let m1 = (drive $script {
        PATH: $stub_path
        FABRO_VERSION_TAG: '0.362.0-fork.48-6cf347102029'
        FABRO_TC_CURL_LOG: $curl_log
        FABRO_TC_TARBALL: $tarball
    })
    if $m1.exit_code != 0 {
        fail $"mode 1 tag pin: must succeed, got exit ($m1.exit_code): ($m1.stderr | str substring 0..240)"
    }
    if not ($m1.stdout | str contains 'from tag 0.362.0-fork.48-6cf347102029') {
        fail $"mode 1 must fetch THE TAG: ($m1.stdout | str substring 0..240)"
    }
    if (open --raw $curl_log | str contains 'releases/latest') {
        fail 'mode 1 (tag pin) must not dial releases/latest — the pin is authoritative'
    }
    if (open --raw $curl_log | str contains 'fabro-0.999.0-fork.99') {
        fail 'mode 1 must fetch the TAG-named asset, never the checkout-named one (the pre-fix skew)'
    }
    let installed = ($bin | path join 'fabro')
    if not ($installed | path exists) {
        fail 'mode 1 must install the fetched binary (the tar step runs verbatim)'
    }
    let ver = (do { ^$installed } | complete)
    if not ($ver.stdout | str contains 'stub-fabro') {
        fail $"mode 1's installed stub must run: ($ver.stdout | str substring 0..120)"
    }

    # Mode 2: unset with an AHEAD checkout version — the loud FATAL,
    # a non-zero exit (worded non-zero: the exact code is transport).
    'version = "0.999.0-fork.99"
' | save -f $version_toml
    reset-fixture $curl_log $bin
    let m2 = (drive $script {
        PATH: $stub_path
        FABRO_TC_CURL_LOG: $curl_log
        FABRO_TC_TARBALL: $tarball
    })
    if $m2.exit_code == 0 {
        fail 'mode 2 (unset, checkout ahead) must FATAL with a non-zero exit'
    }
    if not ($m2.stderr | str contains 'has no release yet') {
        fail $"mode 2 must carry the teaching FATAL: ($m2.stderr | str substring 0..240)"
    }

    # Mode 3: unset with the MATCHING checkout version — today's path:
    # the releases/latest call happens, the fetch succeeds.
    'version = "0.362.0-fork.48"
' | save -f $version_toml
    reset-fixture $curl_log $bin
    let m3 = (drive $script {
        PATH: $stub_path
        FABRO_TC_CURL_LOG: $curl_log
        FABRO_TC_TARBALL: $tarball
    })
    if $m3.exit_code != 0 {
        fail $"mode 3 unset matching: must succeed, got exit ($m3.exit_code): ($m3.stderr | str substring 0..240)"
    }
    if not (open --raw $curl_log | str contains 'releases/latest') {
        fail 'mode 3 (unset) must dial releases/latest — the floor check needs it'
    }

    # Mode 4: a bare-version tag (no sha suffix) — version = the tag.
    'version = "0.999.0-fork.99"
' | save -f $version_toml
    reset-fixture $curl_log $bin
    let m4 = (drive $script {
        PATH: $stub_path
        FABRO_VERSION_TAG: '0.362.0-fork.48'
        FABRO_TC_CURL_LOG: $curl_log
        FABRO_TC_TARBALL: $tarball
    })
    if $m4.exit_code != 0 {
        fail $"mode 4 bare tag: must succeed, got exit ($m4.exit_code): ($m4.stderr | str substring 0..240)"
    }
    if not ($m4.stdout | str contains 'from tag 0.362.0-fork.48') {
        fail $"mode 4 must resolve the bare tag verbatim: ($m4.stdout | str substring 0..240)"
    }

    rm -rf $tmp
    rm -f $version_toml /tmp/fabro.tgz
    print 'toolchain-cli-fetch-smoke: ok — four modes (tag pin skips the latest call / ahead-checkout FATALs loud / matching fetches / bare tag) over the extracted RUN block'
}
