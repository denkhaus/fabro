#!/usr/bin/env nu
# vocab-sweep (denkhaus/work#1997): the vocabulary-flip consumer sweep.
#
# Born from the work#1908 bounce: a run-status vocabulary flip landed
# with only partial test re-contracts, and the gate caught the rest
# three stages later as 8 deterministic FAILs in consumers the flip
# never touched (cmd::attach, scenario::petri_controls, the
# cmd::work::list_json snapshot). The flip's own diff was green; the
# line paid a full tester stage plus a revert+rerun diagnosis for the
# stragglers.
#
# Method — the checklist's sweep step, made deterministic: given the
# OLD variant strings a flip retires, sweep every consumer surface of
# the flipped vocabulary (lib/, apps/, test/, docs/ including the
# OpenAPI spec, scripts/, and the .fabro workflow/script/skill assets
# — the .nu fixtures and prompts). Every remaining hit is a consumer
# the flip must update in the SAME change. Any hit -> exit 1 listing
# them; a clean sweep -> exit 0. Run history (journal, reports,
# reviews, revisions) is excluded: a past mention is an archive, not a
# consumer.
#
# Shell:   nu scripts/vocab-sweep.nu <old-string> [more-old-strings...]
# Wired:   `just vocab-sweep <old-string>…` (justfile) — the
#          vocabulary-flip checklist in docs/internal calls this
#          recipe as its mandatory pre-land step.
#
# Examples:
#   nu scripts/vocab-sweep.nu <old-variant-string>
#   just vocab-sweep <old-variant-string> [more-old-strings...]

def main [ ...terms: string ] {
    if ($terms | is-empty) {
        print "vocab-sweep: pass at least one old variant string to sweep for"
        exit 2
    }

    # The consumer surfaces of the run vocabulary. Run-history dirs are
    # filtered by glob: a journal record quoting an old string is an
    # archive, not a consumer that must be updated.
    let roots = [
        lib apps test docs scripts justfile AGENTS.md
        .fabro/workflows .fabro/scripts .fabro/skills
    ]
    let exclude_globs = [
        -g '!**/target/**'
        -g '!**/node_modules/**'
        -g '!**/dist/**'
    ]

    let existing_roots = ($roots | where {|root| ($root | path exists) or ($root | path type) == 'file' })

    mut total_hits = 0
    for term in $terms {
        # rg -F: fixed-string match, the term is a literal wire token.
        # rg exit 0 = matches found (consumers still carry the old
        # string); 1 = clean; 2 = error (surfaced as a failed sweep).
        let result = (do { rg -F -n --no-heading ...$exclude_globs -- $term ...$existing_roots } | complete)
        if ($result.exit_code == 2) {
            print $"vocab-sweep: rg failed while sweeping for '($term)':"
            print $result.stderr
            exit 2
        }
        let lines = ($result.stdout | lines | where {|line| ($line | is-not-empty) })
        if ($lines | is-empty) {
            print $"vocab-sweep: clean — no consumer carries '($term)'"
        } else {
            print $"vocab-sweep: '($term)' still lives in ($lines | length) consumer lines:"
            for line in $lines { print $"  ($line)" }
            $total_hits = $total_hits + ($lines | length)
        }
    }

    if ($total_hits > 0) {
        print $"vocab-sweep: RED — ($total_hits) consumer hits remain; update every consumer in the same change, work#1997"
        exit 1
    }
    print "vocab-sweep: green — the old vocabulary is gone from every consumer surface"
}
