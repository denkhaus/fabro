#!/usr/bin/env nu
# lint-log-curation: the curated-INFO allow-list of the rootprint log
# shipper must name every target whose INFO line is an operator-visible
# lifecycle milestone (denkhaus/work#2330).
#
# Born from the 2026-12-16 incident: the scheduler's worklist-empty
# skip ("Scheduled fire skipped: every declared worklist is empty",
# target fabro_server::server::schedule_when_empty) is an INFO line,
# and Vector ships INFO only for allow-listed targets. The target was
# missing, so a gear that idled for an hour left no record in rootprint
# while its sibling fired — the operator read the silence as a broken
# line. The emit site was correct; the ship policy was not.
#
# Three assertions, all HARD:
#   1. every REQUIRED target below appears in the allow-list regex of
#      compose/rootprint-vector.yaml (the curated-INFO gate);
#   2. the keep filter still honors the curated flag;
#   3. every REQUIRED target resolves to a module in this tree — a
#      renamed module silently empties its allow-list entry. A
#      non-required entry without a module prints as an advisory (the
#      allow-list may carry a target for a feature not yet landed).
#
# To admit a new curated target: decide it in docs/internal/logging-
# strategy.md, add it to the Vector regex AND to REQUIRED here with the
# why. The list only grows by decision; a required entry whose module
# is gone is red, never silently dropped.
#
# Shell:   nu scripts/lint-log-curation.nu
# Wired:   scripts/verify.nu (the implementer stage, unconditional) and
#          .fabro/scripts/battery-runner.nu lint.
# Exit:    0 green, 1 any finding, 2 broken scope (file or gate missing).

const VECTOR_CONFIG = 'compose/rootprint-vector.yaml'

# Targets whose every INFO line is a shipped milestone. One row per
# target with the decision that admitted it.
const REQUIRED = [
    {
        target: 'fabro_server::server::schedule_when_empty'
        # work#2330: the only record of an idle gear.
        why: 'worklist-empty schedule skip (work#2330)'
    }
    {
        target: 'fabro_server::server::automation_scheduler'
        why: 'scheduler lifecycle (ADR-0005)'
    }
    {
        target: 'fabro_server::server::handler::workflow_versions'
        why: 'workflow-version store registrations (ADR-0005)'
    }
]

# Expand the allow-list regex into its full target list: every
# `fabro_<crate>::<parent>(<leaf>|<leaf>)` group becomes one
# `fabro_<crate>::<parent><leaf>` per leaf; a bare alternative stays as
# written. The anchors `^...$` are stripped first.
def expand-targets [regex: string]: nothing -> list<string> {
    mut body = ($regex | str replace --regex '^\^' '' | str replace --regex '\$$' '')
    # Unwrap ONE outer group when it wraps the whole body (depth stays
    # above zero until the closing character): `^(A|B)` -> `A|B`.
    if ($body | str starts-with '(') and ($body | str ends-with ')') {
        let chars = ($body | split chars)
        let inner = ($chars | slice ..<-1)
        mut depth = 0
        mut wraps = true
        for char in $inner {
            if $char == '(' { $depth = $depth + 1 }
            if $char == ')' { $depth = $depth - 1 }
            if $depth == 0 { $wraps = false; break }
        }
        if $wraps {
            $body = ($body | str substring 1..<-1)
        }
    }
    # Every `fabro_<crate>::<parent>(<leaf>|<leaf>)` group becomes one
    # `fabro_<crate>::<parent><leaf>` per leaf; a target without a group
    # stays as written.
    let found = ($body | parse --regex 'fabro_(?<crate>[a-z_]+)::(?<rest>[a-z_:]+)(?:[(](?<leaves>[^)]*)[)])?')
    mut targets = []
    for hit in $found {
        if ($hit.leaves | is-empty) {
            $targets = ($targets | append $"fabro_($hit.crate)::($hit.rest)")
        } else {
            for leaf in ($hit.leaves | split row '|') {
                $targets = ($targets | append $"fabro_($hit.crate)::($hit.rest)($leaf)")
            }
        }
    }
    $targets
}

# `crate::a::b` resolves to lib/*/<crate>/src/a/b.rs or .../a/b/mod.rs.
def module-exists [target: string]: nothing -> bool {
    let segments = ($target | split row '::')
    let crate = ($segments | first | str replace --all '_' '-')
    let manifests = (
        glob $"lib/*/($crate)/Cargo.toml"
        | where {|manifest| ($manifest | path dirname | path basename) == $crate }
    )
    if ($manifests | is-empty) { return false }
    let src = ($manifests | first | path dirname | path join 'src')
    let module_path = ($segments | skip 1 | str join '/')
    let module_file = ($src | path join $"($module_path).rs")
    let module_dir = ($src | path join $module_path 'mod.rs')
    ($module_file | path exists) or ($module_dir | path exists)
}

def main []: nothing -> nothing {
    if not ($VECTOR_CONFIG | path exists) {
        print $"lint-log-curation: ($VECTOR_CONFIG) not found — scope broken"
        exit 2
    }
    let doc = (open $VECTOR_CONFIG)
    let enrich = ($doc | get -o transforms.enrich.source)
    let condition = ($doc | get -o transforms.keep_warnings.condition)
    if $enrich == null or $condition == null {
        print $"lint-log-curation: ($VECTOR_CONFIG) lacks transforms.enrich.source or transforms.keep_warnings.condition — scope broken"
        exit 2
    }

    mut findings = []

    # The curated flag must still gate the keep filter, or the whole
    # allow-list ships nothing.
    if not ($condition | str contains 'curated_info') {
        $findings = ($findings | append $"the keep_warnings.condition no longer reads the curated_info flag: ($condition)")
    }

    # The allow-list regex: the one `match(tgt, r'...')` line.
    let gate = ($enrich | lines | where {|line| $line =~ 'match[(]tgt' } | first)
    if $gate == null {
        print $"lint-log-curation: no curated-INFO gate in ($VECTOR_CONFIG) — scope broken"
        exit 2
    }
    let parsed = ($gate | parse --regex "r'(?<regex>[^']+)'")
    if ($parsed | is-empty) {
        let trimmed = ($gate | str trim)
        print $"lint-log-curation: the curated-INFO gate carries no single-quoted regex — scope broken: ($trimmed)"
        exit 2
    }
    let targets = (expand-targets ($parsed | first | get regex))
    if ($targets | is-empty) {
        print $"lint-log-curation: no fabro_* target in the allow-list regex — scope broken: ($parsed | first | get regex)"
        exit 2
    }

    for row in $REQUIRED {
        if $row.target not-in $targets {
            $findings = ($findings | append $"($VECTOR_CONFIG): the curated-INFO allow-list omits target ($row.target) — ($row.why); its INFO lines never reach rootprint")
        }
    }
    for target in $targets {
        if not (module-exists $target) {
            let detail = $"allow-listed target ($target) resolves to no module under lib/ — a renamed or removed module ships nothing"
            if ($REQUIRED | where {|row| $row.target == $target } | is-not-empty) {
                $findings = ($findings | append $detail)
            } else {
                # Not a required target: a dead entry wastes nothing but
                # must not hide either.
                print $"lint-log-curation: advisory — ($detail)"
            }
        }
    }

    let resolved = ($targets | where {|target| module-exists $target })
    if ($findings | is-not-empty) {
        print $"lint-log-curation: HARD findings: ($findings | length)"
        for finding in $findings { print $"  ($finding)" }
        exit 1
    }
    print $"lint-log-curation: clean — ($REQUIRED | length) required targets shipped, ($resolved | length) of ($targets | length) allow-listed targets resolve"
}
