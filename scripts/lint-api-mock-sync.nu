#!/usr/bin/env nu
# lint-api-mock-sync (denkhaus/work#1773): the sibling-field grep gate
# for OpenAPI required-field changes.
#
# Born from run 01M8KS3S6FZHBY8E49ME7AXED0 (work#1552 pass): adding the
# required `uncheckedParts` field to `WorkItemCloseResponse` updated the
# server tests but missed the fabro-cli mock helper `close_response_json`
# in `lib/apps/fabro-cli/tests/it/cmd/work.rs` — the CLI deserialization
# failed the whole crate suite at the gate. The TS-client gap is a
# generator gap (denkhaus/work#1770); THIS lint covers the other blind
# spot: hand-written mock JSON builders in sibling crates that no
# generator ever touches.
#
# Method — the item's proven search, made deterministic:
#   1. diff the `required` arrays of `components.schemas` between a base
#      spec and the head spec (parsed YAML, not text anchors);
#   2. for every added/removed required field, pick the schema's most
#      DISTINCTIVE sibling property — the one whose name occurs least in
#      the searched files (a common `id` matches everything; the rare
#      property names the schema's own fixtures);
#   3. grep every file for that sibling: each hit is a mock JSON builder
#      for the schema. An ADDED required field must appear in every hit
#      (missing -> RED); a REMOVED field must appear in none (stale ->
#      RED). RED names the files to update.
#
# The sibling and the field are grepped as QUOTED WIRE KEYS (`"name":`),
# not bare identifiers: a mock builder writes the schema's wire keys,
# while a bare snake_case key collides with everyday code symbols (the
# ServerNamespace `run_channel` collision, denkhaus/work#2170: 26
# production files mentioning the run-channel module were named as
# "mock builders"). CamelCase keys keep working — their wire form is
# the same quoted string the work#1552 incident grepped. `vendor/` is
# excluded from the default scan: the vendored forks carry their own
# wire protocols (the sandbox-driver compat suite's own `"auth"`
# detail), and a fabro schema's mock builders never live in a fork
# snapshot.
#
# Red findings exit 1. Skips (no delta, new spec file, schema without an
# identifier-safe sibling, no mock mentioning any sibling) print as
# advisories and stay green — the lint never invents work.
#
# Shell:   nu scripts/lint-api-mock-sync.nu [--base <git-ref>]
#          --base    git ref holding the base spec (default: run-base
#                    from the verification commons, origin-branch arm)
#          --spec    head spec path (default: the repo's OpenAPI spec)
#          --base-spec  explicit base spec FILE — the fixture seam; with
#                    it set, git is never consulted
#          --search-root  root for the sibling grep (default: repo root)
#          --glob    rg file glob (default: '*.rs' — every Rust mock
#                    builder; the generated TS client is a generator
#                    concern, not this lint's)
# Wired:   scripts/verify.nu (the api-spec lane) + AGENTS.md 'API
#          workflow'. Battery: scripts/api-mock-sync-fixtures.nu
#          (registered in .fabro/scripts/battery-runner.nu).

source lib/verification_commons.nu

# One row per schema: its required list and its property names.
def spec-schemas [doc: record]: nothing -> list<any> {
    let schemas = ($doc | get -o components.schemas | default {})
    if (($schemas | columns | is-empty)) { return [] }
    $schemas | columns | each {|name|
        let s = ($schemas | get $name)
        {
            schema: $name
            required: ($s | get -o required | default [])
            props: ($s | get -o properties | default {} | columns)
        }
    }
}

# Required-field deltas between base and head schema tables: added
# fields (head required minus base), removed fields (base minus head —
# including every field of a schema that vanished from head entirely).
# A schema that exists ONLY in head is NEW (work#2081's false-positive
# class: RunResolveResponse's `terminal_status` collided with the
# codebase's own status vocabulary and flagged six bystander files) —
# a new schema has no PRIOR mock builders to fall out of sync, so its
# rows carry new: true and the caller prints an advisory, never a RED.
def required-deltas [base: list<any>, head: list<any>]: nothing -> list<any> {
    mut rows = []
    for h in $head {
        let b = ($base | where schema == $h.schema)
        let old = ($b | get -o required.0 | default [])
        let is_new = (($b | is-empty))
        for f in ($h.required | where {|f| $f not-in $old }) {
            $rows = ($rows | append {schema: $h.schema, field: $f, direction: 'added', new: $is_new, props: $h.props})
        }
        if (($b | is-not-empty)) {
            for f in ($old | where {|f| $f not-in $h.required }) {
                $rows = ($rows | append {schema: $h.schema, field: $f, direction: 'removed', new: false, props: $h.props})
            }
        }
    }
    for b in $base {
        if (($head | where schema == $b.schema | is-empty)) {
            for f in $b.required {
                $rows = ($rows | append {schema: $b.schema, field: $f, direction: 'removed', new: false, props: $b.props})
            }
        }
    }
    $rows
}

# The most distinctive identifier-safe sibling property of the changed
# schema and the files mentioning it (the mock JSON builders). A
# sibling that names a property of ANY OTHER schema in the same spec is
# no candidate: a shared key cannot identify which schema a hand-written
# mock was written for (the ServerNamespace class, denkhaus/work#2170 —
# every sibling of the settings namespace collides with another
# schema's or another protocol's JSON).
def pick-sibling [
    f: record,
    shared: list<string>,
    search_root: string,
    glob: string,
]: nothing -> record<ok: bool, sibling: string, files: list<string>, reason: string> {
    let cands = ($f.props | where {|p|
        ($p != $f.field) and ($p =~ '^[A-Za-z0-9_-]+$') and ($p not-in $shared)
    })
    if ($cands | is-empty) {
        return {ok: false, sibling: '', files: [], reason: 'no identifier-safe sibling property — grep mock builders by hand'}
    }
    let pattern = ('"' + '(' + ($cands | str join '|') + ')' + '"[[:space:]]*:')
    let res = (do { ^rg -o --no-filename --glob $glob --glob '!vendor/**' -e $pattern $search_root } | complete)
    if ($res.exit_code >= 2) {
        return {ok: false, sibling: '', files: [], reason: 'rg sibling scan failed'}
    }
    let counts = ($res.stdout | lines | compact | uniq -c | sort-by count value)
    if (($counts | is-empty)) {
        return {ok: true, sibling: ($cands | sort | first), files: [], reason: 'no file mentions any sibling property'}
    }
    let sib = ($counts | first).value
    let fres = (do { ^rg -l --glob $glob --glob '!vendor/**' -e $sib $search_root } | complete)
    if ($fres.exit_code >= 2) {
        return {ok: false, sibling: $sib, files: [], reason: 'rg sibling file list failed'}
    }
    {ok: true, sibling: $sib, files: ($fres.stdout | lines | compact), reason: ''}
}

# One delta -> one verdict record. Offenders are files mentioning the
# sibling but missing an ADDED field (or still carrying a REMOVED one).
def check-delta [
    f: record,
    shared: list<string>,
    search_root: string,
    glob: string,
]: nothing -> record<status: string, sibling: string, files: list<string>, offenders: list<string>, detail: string> {
    let pick = (pick-sibling $f $shared $search_root $glob)
    if (not $pick.ok) {
        return {status: 'skip', sibling: '', files: [], offenders: [], detail: $pick.reason}
    }
    if (($pick.files | is-empty)) {
        return {status: 'skip', sibling: $pick.sibling, files: [], offenders: [], detail: $pick.reason}
    }
    mut offenders = []
    # The wire key's shape — `"field":` — never a bare string that
    # merely shares the name (the `RunGraph::new("retention")`
    # workflow-title shape, denkhaus/work#2170).
    let field_key = ('"' + $f.field + '":')
    for file in $pick.files {
        let has_field = ((open --raw $file) | str contains $field_key)
        let guilty = (if $f.direction == 'added' { (not $has_field) } else { $has_field })
        if $guilty {
            $offenders = ($offenders | append $file)
        }
    }
    {status: 'checked', sibling: $pick.sibling, files: $pick.files, offenders: $offenders, detail: ''}
}

def main [
    --base: string = ''
    --spec: string = 'docs/public/api-reference/fabro-api.yaml'
    --base-spec: string = ''
    --search-root: string = '.'
    --glob: string = '*.rs'
] {
    # Base spec: explicit file (fixture seam), else git show from the
    # base ref (default: the commons run-base, origin-branch arm).
    let base_tbl = (if $base_spec != '' {
        spec-schemas (open $base_spec)
    } else {
        let b = (if $base != '' { $base } else { (run-base '' --origin-branch --checkpoint-pick 'latest').base })
        let res = (do { ^git show $"($b):($spec)" } | complete)
        if ($res.exit_code != 0) {
            print "api-mock-sync: spec absent from the base — new file, no prior mock builders to sync"
            return
        }
        let tmp = (mktemp)
        $res.stdout | save --force $tmp
        let tbl = (spec-schemas (open --raw $tmp | from yaml))
        rm $tmp
        $tbl
    })
    let head_tbl = (spec-schemas (open $spec))
    let deltas = (required-deltas $base_tbl $head_tbl)
    if (($deltas | is-empty)) {
        print "api-mock-sync: no required-field changes in the spec — nothing to check"
        return
    }
    mut red = false
    # Property keys two or more head schemas share: they cannot
    # fingerprint a mock's schema (the pick-sibling rule).
    let all_props = ($head_tbl | get props | flatten)
    let shared = ($all_props | group-by | items {|key, group|
        if (($group | length) > 1) { $key } else { null }
    } | compact)
    for f in $deltas {
        let head = $"api-mock-sync: [($f.direction)] required field '($f.field)' \(schema ($f.schema)\)"
        if ($f.direction == 'added' and $f.new) {
            print $"($head) — SKIPPED: schema is new in the head spec — no prior mock builders to sync"
            continue
        }
        let r = (check-delta $f $shared $search_root $glob)
        if $r.status == 'skip' {
            print $"($head) — SKIPPED: ($r.detail)"
        } else if (($r.offenders | is-not-empty)) {
            $red = true
            let what = (if $f.direction == 'added' {
                $"mentions sibling '($r.sibling)' but is missing the added field"
            } else {
                "still mentions the removed field — update the mock JSON builder"
            })
            print $"($head) — RED: ($f.direction) required field, mock builders out of sync:"
            for file in $r.offenders {
                print $"  - ($file)"
            }
            print $"every file listing sibling '($r.sibling)' is a mock JSON builder for the schema: ($what)"
        } else {
            print $"($head) — OK: ($f.direction) field, sibling '($r.sibling)' — \(($r.files | length)\) sibling file\(s\) in sync"
        }
    }
    if $red {
        print "api-mock-sync: RED — sync every listed mock JSON builder \(AGENTS.md 'API workflow'\)"
        exit 1
    }
    print $"api-mock-sync: green — \(($deltas | length)\) required-field change\(s\) checked"
}
