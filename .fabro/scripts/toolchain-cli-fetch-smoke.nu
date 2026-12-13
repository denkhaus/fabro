#!/usr/bin/env nu
# The toolchain image's fabro-fetch layer, pinned (work#1978 review
# fold): the claim "four-mode tested against a faithful RUN extraction
# with stubbed curl" must be reproducible FROM THE TREE, not only
# from a session's scratch dir. This battery extracts the fabro-fetch
# RUN block out of .fabro/Dockerfile.toolchain verbatim (the line range
# anchored on `COPY Cargo.toml /tmp/fabro-version-Cargo.toml` through
# the block's last continuation line), materializes it as a bash
# script, and drives the four tag-resolution modes against a stubbed
# curl on PATH:
#
#   1. tag pin    — FABRO_VERSION_TAG set, checkout version AHEAD of
#                   the pin: the tag's OWN version asset is fetched, NO
#                   releases/latest call, NO checkout-version case
#                   check (the pin is authoritative).
#   2. unset, checkout ahead — the loud FATAL ("has no release yet"),
#                   a non-zero exit.
#   3. unset, checkout matching — the pinned-tag path (work#2092): the
#                   tag arrives from the release-pin probe's
#                   /tmp/fabro-release-tag file, the fetch succeeds,
#                   and the fetch block dials NO API endpoint (the
#                   probe owns the releases/latest call).
#   4. bare-version tag (no sha suffix) — version = the tag.
#
# work#2092 (the deploy-lockstep pin) adds the PROBE arms: the
# release-pin stage's trim RUN (anchored on the ADD of the
# releases/latest document) is extracted verbatim too and driven
# against canned API documents —
#
#   A. tag_name amid response noise (asset download counts,
#      timestamps, a releases/<id> URL) trims to exactly the tag;
#   B. a DIFFERENT tag trims to a different file — the trimmed
#      /release-tag file IS the cache-key digest, so a new release
#      moves it (the "no cache accident" proof of the mechanism);
#   C. a document with no tag_name FATALs loud (test -n) — the probe
#      never silently pins an empty tag.
#
#   plus the wiring pin: the Dockerfile's cache-key coupling is
#   intact and ORDERED — ADD the document, trim it, COPY --from the
#   trimmed file into the final stage, then the fetch RUN reads it —
#   and the operator escape hatch (ARG FABRO_VERSION_TAG, still
#   referenced in the fetch RUN) survived the rework.
#
# Substitutions, named (everything else runs verbatim):
#   - the install prefix /usr/local/bin becomes the test's temp bin dir
#     (the logic under test is tag/version RESOLUTION, not the install
#     location);
#   - the version fixture rides /tmp/fabro-version-Cargo.toml and the
#     pinned tag rides /tmp/fabro-release-tag (the block's hard-coded
#     COPY targets) — modes write them sequentially;
#   - the probe's /release-tag output becomes the test's temp file;
#   - curl is a PATH stub: it LOGS every argv (the modes assert WHICH
#     endpoints were dialed — no mode may dial releases/latest, the
#     probe owns that call now), fails the .sha256 asset (the
#     tolerate-absent branch), and serves the fixture tarball for
#     release-download URLs (honoring curl's -o target). The stub still
#     ANSWERS a releases/latest call — a tripwire, not a feature: if a
#     future edit reintroduces an API call into the fetch block, the
#     curl-log assertions below catch it.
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

# Extract a RUN block as ONE logical sh line from the Dockerfile:
# anchored on the given line (matched trimmed, verbatim), the next
# RUN after it is taken with continuations joined by spaces (Docker
# folds backslash-terminated lines into ONE line — a newline join
# would shatter it), the leading RUN keyword stripped so the script
# IS the block's shell.
def extract-run-block [dockerfile: string, anchor: string]: nothing -> string {
    let lines = (open --raw $dockerfile | lines)
    let anchor_idx = ($lines | enumerate
        | where {|r| ($r.item | str trim) == $anchor }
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
# were dialed), answers a canned latest-release JSON (the tripwire —
# no mode may dial it), fails the .sha256 asset (the tolerate-absent
# branch), and serves the fixture tarball for release-download URLs
# (honoring curl's -o target).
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

# The fetch block's anchors (work#2092): the version read and the
# pinned-tag read both feed the same RUN; the probe's trim block
# anchors on the ADD of the releases/latest document.
const FETCH_ANCHOR = 'COPY Cargo.toml /tmp/fabro-version-Cargo.toml'
const PROBE_ANCHOR = 'ADD https://api.github.com/repos/denkhaus/fabro/releases/latest /tmp/fabro-latest.json'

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
    $CURL_SRC | save -f $curl_stub
    ^chmod +x $curl_stub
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
    let fetch_body = (extract-run-block $df $FETCH_ANCHOR)
    ($fetch_body | str replace -a '/usr/local/bin' $bin) | save -f $script
    ^chmod +x $script
    let version_toml = '/tmp/fabro-version-Cargo.toml'
    let release_tag = '/tmp/fabro-release-tag'
    # PATH order: the stubs FIRST (curl must resolve to the stub), then
    # the standard system dirs (sed/printf/head/cat/test). PATH rides
    # the with-env as a LIST (nu's native form — a string is silently
    # ignored and the block inherits the battery's reduced PATH).
    let stub_path = [$stubs '/usr/bin' '/bin']

    # Mode 1: the tag pin with an AHEAD checkout version — the pin is
    # authoritative: the tag's own asset, no latest call, no case
    # check, the stub really installed.
    'version = "0.999.0-fork.99"
' | save -f $version_toml
    '0.362.0-fork.48-6cf347102029
' | save -f $release_tag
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

    # Mode 2: unset with an AHEAD checkout version (the probe's pinned
    # tag lags the checkout) — the loud FATAL, a non-zero exit (worded
    # non-zero: the exact code is transport). The pinned-tag fixture is
    # re-written here: mode 1's verbatim fetch block DELETED it (the
    # Dockerfile's own rm cleanup).
    'version = "0.999.0-fork.99"
' | save -f $version_toml
    '0.362.0-fork.48-6cf347102029
' | save -f $release_tag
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

    # Mode 3: unset with the MATCHING checkout version — the
    # work#2092 path: the pinned tag rides /tmp/fabro-release-tag
    # (the probe's output), the fetch succeeds, and NO API endpoint is
    # dialed from the fetch block (the release-pin probe owns the
    # releases/latest call).
    'version = "0.362.0-fork.48"
' | save -f $version_toml
    '0.362.0-fork.48-6cf347102029
' | save -f $release_tag
    reset-fixture $curl_log $bin
    let m3 = (drive $script {
        PATH: $stub_path
        FABRO_TC_CURL_LOG: $curl_log
        FABRO_TC_TARBALL: $tarball
    })
    if $m3.exit_code != 0 {
        fail $"mode 3 unset matching: must succeed, got exit ($m3.exit_code): ($m3.stderr | str substring 0..240)"
    }
    if not ($m3.stdout | str contains 'from tag 0.362.0-fork.48-6cf347102029') {
        fail $"mode 3 must fetch the PINNED tag: ($m3.stdout | str substring 0..240)"
    }
    if (open --raw $curl_log | str contains 'releases/latest') {
        fail 'mode 3 (unset) must not dial releases/latest — the release-pin probe owns the API call'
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

    # ─── The work#2092 probe arms: the release-pin trim block ──────
    # The trim runs verbatim against canned releases/latest documents;
    # only its /release-tag output path is substituted into the temp
    # dir. The document fixture rides /tmp/fabro-latest.json (the
    # block's hard-coded ADD target).
    let probe_tag_out = ($tmp | path join 'release-tag')
    let probe_sh = ($tmp | path join 'probe.sh')
    let probe_body = (extract-run-block $df $PROBE_ANCHOR)
    ($probe_body | str replace -a '/release-tag' $probe_tag_out) | save -f $probe_sh
    ^chmod +x $probe_sh
    let latest_json = '/tmp/fabro-latest.json'
    let doc_noise = '{
  "url": "https://api.github.com/repos/denkhaus/fabro/releases/151",
  "assets_url": "https://api.github.com/repos/denkhaus/fabro/releases/151/assets",
  "tag_name": "0.362.0-fork.48-6cf347102029",
  "name": "fabro 0.362.0-fork.48",
  "published_at": "2026-12-12T18:04:00Z",
  "assets": [
    {
      "name": "fabro-0.362.0-fork.48-x86_64-unknown-linux-musl.tar.gz",
      "download_count": 41
    },
    {
      "name": "fabro-0.362.0-fork.48-x86_64-unknown-linux-musl.tar.gz.sha256",
      "download_count": 3
    }
  ]
}
'

    # Probe arm A: the trim cuts through the response noise to exactly
    # the tag (the API's mutable fields never reach the digest).
    $doc_noise | save -f $latest_json
    let pa = (drive $probe_sh { PATH: $stub_path })
    if $pa.exit_code != 0 {
        fail $"probe A (trim): must succeed, got exit ($pa.exit_code): ($pa.stderr | str substring 0..240)"
    }
    let trimmed = (open --raw $probe_tag_out | str trim)
    if $trimmed != '0.362.0-fork.48-6cf347102029' {
        fail $"probe A must trim to the tag_name, got: ($trimmed)"
    }

    # Probe arm B: a DIFFERENT tag trims to a different file — the
    # trimmed file is the cache-key digest, so a new release moves it
    # (the no-cache-accident proof: same noise shape, new tag).
    ($doc_noise | str replace -a '0.362.0-fork.48-6cf347102029' '0.363.0-fork.49-0123456789ab' | str replace -a '0.362.0-fork.48' '0.363.0-fork.49' | str replace -a '151' '152') | save -f $latest_json
    let pb = (drive $probe_sh { PATH: $stub_path })
    if $pb.exit_code != 0 {
        fail $"probe B (new tag): must succeed, got exit ($pb.exit_code)"
    }
    let trimmed_b = (open --raw $probe_tag_out | str trim)
    if $trimmed_b != '0.363.0-fork.49-0123456789ab' {
        fail $"probe B must trim to the NEW tag, got: ($trimmed_b)"
    }

    # Probe arm C: a document with no tag_name FATALs loud — the probe
    # never silently pins an empty tag (the empty check lives in the
    # extracted block itself).
    '{
  "url": "https://api.github.com/repos/denkhaus/fabro/releases/999",
  "message": "Not Found"
}
' | save -f $latest_json
    let pc = (drive $probe_sh { PATH: $stub_path })
    if $pc.exit_code == 0 {
        fail 'probe C (no tag_name) must FATAL with a non-zero exit'
    }

    # ─── The work#2092 wiring pin: the cache-key coupling, ORDERED ─
    # ADD the document, trim it, COPY --from the trimmed file into the
    # final stage, the fetch RUN reads it, and the operator escape
    # hatch (ARG FABRO_VERSION_TAG, referenced in the fetch RUN)
    # survived the rework.
    let df_lines = (open --raw $df | lines | str trim)
    let idx_of = {|needle: string|
        let hits = ($df_lines | enumerate | where {|r| ($r.item | str contains $needle) })
        if ($hits | is-empty) { -1 } else { $hits | get 0.index }
    }
    let add_idx = (do $idx_of 'ADD https://api.github.com/repos/denkhaus/fabro/releases/latest')
    let trim_idx = (do $idx_of 'sed -n')
    let copy_idx = (do $idx_of 'COPY --from=release-pin /release-tag')
    let cat_idx = (do $idx_of 'cat /tmp/fabro-release-tag')
    let arg_idx = (do $idx_of 'ARG FABRO_VERSION_TAG=')
    let arg_ref_idx = (do $idx_of '${FABRO_VERSION_TAG:-}')
    let wiring = {
        ADD: $add_idx
        trim: $trim_idx
        copy_from: $copy_idx
        fetch_read: $cat_idx
        arg: $arg_idx
        arg_ref: $arg_ref_idx
    }
    $wiring | items {|name, idx|
        if $idx == -1 {
            fail $"wiring: the ($name) line is MISSING from the Dockerfile — the work#2092 cache-key chain is broken"
        }
    }
    if not ($add_idx < $trim_idx and $trim_idx < $copy_idx and $copy_idx < $cat_idx) {
        fail $"wiring: the cache-key chain must be ordered ADD < trim < COPY --from < fetch-read, got ($add_idx) ($trim_idx) ($copy_idx) ($cat_idx)"
    }
    if not ($arg_idx < $cat_idx and $arg_ref_idx > $arg_idx) {
        fail 'wiring: the ARG FABRO_VERSION_TAG escape hatch must precede the fetch RUN and stay referenced in it'
    }
    if not ($fetch_body | str contains '/tmp/fabro-release-tag') {
        fail 'wiring: the extracted fetch block must read the probe output /tmp/fabro-release-tag'
    }

    rm -rf $tmp
    rm -f $version_toml $release_tag $latest_json /tmp/fabro.tgz
    print 'toolchain-cli-fetch-smoke: ok — four modes (tag pin skips the latest call / ahead-checkout FATALs loud / matching fetches from the pinned tag / bare tag) plus the release-pin probe arms (trim, new-tag digest, loud empty) and the ordered cache-key wiring pin'
}
