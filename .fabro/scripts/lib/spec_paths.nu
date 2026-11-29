#!/usr/bin/env nu
# Shared loop-asset spec-path seam: `loop-asset?` (the loop lane's
# fs allow-list predicate) and `spec-named-loop-paths` (the spec-named
# loop-asset paths a seed body mandates in the run diff) lived as
# private defs of scripts/qualitygate.nu; the claim gate needs the
# SAME extraction to emit the list into stage output (the implementer's
# pre-tester spec-paths self-check), and sourcing qualitygate whole
# collides on its `def main`. One file, both callers, no drift — the
# anchor_check.nu idiom (shared scripts over copies).
#
# `source` resolves against THIS file's directory.
source ../../workflows/develop/scripts/anchor_check.nu

# Pure: one path against the loop-lane allow-list (mirrors the loop
# implementer's x.fs_write — keep the pair in sync; the loop
# graph-contract smoke pins the graph side).
export def loop-asset? [p: string]: nothing -> bool {
    # the ONE lib/ exception: the fabro-dot checked-in-workflows
    # snapshot under this directory is mechanically derived from
    # .fabro/workflows graphs — accepting it (`cargo insta accept`)
    # is part of the loop lane's one-unit graph edit, not a
    # product-code edit. Every other lib/ path stays out of lane.
    if ($p | str starts-with "lib/components/fabro-dot/src/snapshots/") { return true }
    let prefix_hit = ([".fabro/" "scripts/"] | any {|q| $p | str starts-with $q})
    ($prefix_hit) or ($p == "justfile")
}

# Pure: expand every `{a,b,...}` comma group of a brace-form citation
# into its alternatives (cartesian across groups, recursive on the
# remainder). A token without a comma group returns itself untouched —
# only an enumeration is an expansion; `{record}` stays literal and is
# dropped by the brace filter downstream. Exported for the fixture
# battery (the pure-function pin).
export def expand-brace-groups [p: string]: nothing -> list<string> {
    let m = ($p | parse --regex '^(?<pre>[^{}]*)\{(?<alts>[^{}]*,[^{}]*)\}(?<post>.*)$')
    if ($m | is-empty) { return [$p] }
    let row = ($m | first)
    ($row.alts | split row ',' | where {|a| ($a | str trim) != ''})
    | each {|a| expand-brace-groups ($row.pre + $a + $row.post)}
    | flatten
}

# Pure: the spec/brief path-token rows of a body — the SHARED extraction
# every lane consumes (one token home, no local regex copy). Extraction
# is deliberately conservative so a named path is always diffable:
#   - URLs strip before tokenizing (a host/path never parses as a repo
#     path);
#   - literal citations: the path-character class (no braces — a comma
#     group cannot tokenize under it), each candidate carrying its
#     literal token as `lit`;
#   - brace-form citations: the SAME boundary, one wider character class
#     that admits braces and commas; only tokens carrying a `{a,b}`
#     comma group survive, expanded BEFORE the filters run (work#6: a
#     `{a,b,c}` group cannot tokenize under the literal class — the
#     claim gate once emitted ONE path for a three-file citation and
#     under-constrained the whole run). Trailing sentence punctuation
#     (`,` `.`) trims off the expanded paths exactly like the literal
#     trailing dot;
#   - the hygiene filter: `.fabro/journal/` and `.fabro/revisions/`
#     paths drop (journal and revision citations are PROVENANCE — the
#     Origin/Basis lines point at the reviewer run that filed the
#     residual or the revision record it authored, never an edit
#     mandate; both are append-only records no pass edits, so keeping
#     the citation was a permanent false RED on every residual seed);
#     globs/wildcards drop (`*` `?` — keeping them would false-hit every
#     root sweep); brace literals that did not expand drop; a trailing
#     slash drops.
# Lane predicates stay with their consumers (below): the rows are
# lane-neutral. Returns {clean, rows}: `clean` is the URL-stripped body,
# carried so a consumer can run the creation-intent window (the needle
# against the LITERAL token) without re-deriving it.
def spec-path-rows [desc: string]: nothing -> record<clean: string, rows: list<record<path: string, lit: string>>> {
    if ($desc | is-empty) { return {clean: "", rows: []} }
    let clean = ($desc | str replace --all --regex '\S+://\S+' ' ')
    let plain = ($clean
        | parse --regex '(?<![A-Za-z0-9._/-])(?<p>[A-Za-z0-9._/-]+/[A-Za-z0-9._/-]+)'
        | get -o p
        | default []
        | each {|p| {path: ($p | str trim -r -c '.'), lit: $p}})
    let braced = ($clean
        | parse --regex '(?<![A-Za-z0-9._/-])(?<p>[A-Za-z0-9._{},/-]+/[A-Za-z0-9._{},/-]+)'
        | get -o p
        | default []
        | where {|t| ($t | parse --regex '\{[^{}]*,[^{}]*\}' | is-not-empty)}
        | each {|t|
            expand-brace-groups $t | each {|e|
                {path: ($e | str trim -r -c ',' | str trim -r -c '.'), lit: $t}
            }
        }
        | flatten)
    let rows = (($plain | append $braced)
        | uniq
        | where {|r|
            ((not ($r.path | str starts-with '.fabro/journal/')) and (not ($r.path | str starts-with '.fabro/revisions/')) and (not ($r.path | str contains '*')) and (not ($r.path | str contains '?')) and (not ($r.path | str contains '{')) and (not ($r.path | str ends-with '/')))
        })
    {clean: $clean, rows: $rows}
}

# Pure: the spec-named loop-asset paths of a seed body — the LOOP lane's
# consumer of spec-path-rows. The loop-asset predicate (the loop
# implementer's envelope) stays the lane boundary here, on top of the
# shared filters:
#   - only loop-asset paths;
#   - paths that resolve as directories in THIS worktree drop (the
#     battery runs from the checkout root; a directory can never appear
#     in a file-only diff);
#   - creation-named paths drop (the claim gate's shared
#     creation-intent window, anchor_check.nu): `Add scripts/new.nu`
#     is a proposed target, not an edit mandate, while `extend
#     scripts/old.nu` stays enforced.
export def spec-named-loop-paths [desc: string]: nothing -> list<string> {
    let extracted = (spec-path-rows $desc)
    $extracted.rows
    | where {|r| loop-asset? $r.path}
    | where {|r| ($r.path | path type) != 'dir'}
    | where {|r| (not (creation-named? $extracted.clean $r.path)) and (not (creation-named? $extracted.clean $r.lit))}
    | get path
    | uniq
}

# Pure: the paths a planner brief names (denkhaus/work#1759) — the
# PRODUCT lane's consumer of spec-path-rows (one extraction home with
# the loop lane; no local regex copy). The lane predicates differ on
# purpose, and the differences ARE the item:
#   - NO loop-asset filter: the brief is the product lane's change
#     mandate and names loop-prefixed paths (the spec yaml under docs/)
#     exactly like loop ones — promoting them from churn is the point
#     of work#1759;
#   - NO creation-window drop: the classification asks in-scope vs
#     anomaly about a diff that ALREADY happened — a path the brief
#     proposed creating and the run then created is seed-scoped, not an
#     edit-mandate question;
#   - NO directory-resolve drop: harmless here (a non-glob directory
#     token never matches a file path in the classifier), and the worktree
#     dependency would only surprise;
#   - globs stay dropped (fail-safe): a glob-naming brief degrades to the
#     tracker body's path set, it never promotes a subtree it did not
#     name file-by-file.
export def brief-named-paths [desc: string]: nothing -> list<string> {
    let extracted = (spec-path-rows $desc)
    $extracted.rows | get path | uniq
}
