#!/usr/bin/env nu
# Verification commons (denkhaus/work#1445, architecture candidate C1):
# the diff-scope and nextest-classification shapes that verify.nu,
# qualitygate.nu and run_anchor.nu each carried as mirrored copies — ONE
# diff-scope seam. Every consumer sources (`use`/`source`) THIS module;
# no consumer re-implements the shapes (the regrowth pin in
# scripts/verification-commons-fixtures.nu holds that).
#
# Owned shapes, exactly once:
#   - the run-id parse (`fabro/run/<id>` branch pattern) and the
#     fixed-string checkpoint subject mark (the work#1108 anchor triple;
#     .fabro/scripts/lib/run_anchor.nu stays the develop-graph adapter
#     and delegates here);
#   - run-base: checkpoint hit + the checkpoint-miss JOURNAL fallback
#     (work#1427) + the HEAD^ last resort;
#   - the crate-extraction regex (four former sites: verify.nu x3,
#     qualitygate.nu x1);
#   - the vendor whitespace-churn partition (work#1610): snapshot files
#     vs PINS.toml, whitespace-only diff vs content change;
#   - test-file / inline-cfg(test) classification (fabro-2f70);
#   - the web-surface predicate (work#1304);
#   - the vendor-surface predicate (denkhaus/work#1444);
#   - the clap-surface predicate and the help-snapshot scope rule
#     (denkhaus/work#1429): args.rs/main.rs in a crate's diff put that
#     crate's cmd::*::help family in its nextest scope;
#   - the nextest Summary parser with the work#1424/#1432 verdict
#     distinction: "0 tests matched the filter" is a legit gate FAIL,
#     "output unparseable" is a tooling error — never a gate verdict.
#   - the inherited-red classifier (denkhaus/work#1771): whether a
#     just-failed verify tier also fails on the untouched base (git
#     stash push/pop around ONE bounded re-run of the same argv), plus
#     the failure-location extraction the verdict names.
#
# Regex hygiene (run 01M2GVW7GGGB, lint-nu's interpolated-regex scan):
# every regex here is a PLAIN string; regex groups never travel inside
# $'...' / $"..." interpolation.

# Pure: the run id from a run branch (`fabro/run/<id>`), `off_run` when
# the branch is not a run branch. The regex anchors the END of the
# branch (`[^/]+$`): `fabro/run/a/b` is not a run branch.
export def id-from-branch [branch: string, off_run: string = '']: nothing -> string {
    let id = ($branch | parse --regex 'fabro/run/(?P<id>[^/]+)$' | get -o id.0 | default '')
    if ($id | is-empty) { $off_run } else { $id }
}

# The current git branch, trimmed ('' on a detached HEAD).
export def current-branch []: nothing -> string {
    git branch --show-current | str trim
}

# The run id of THIS checkout (`fabro/run/<id>` branch), `off_run` off a
# run branch.
export def run-id [off_run: string = '']: nothing -> string {
    id-from-branch (current-branch) $off_run
}

# Pure: the FIXED-STRING git grep mark for a run's checkpoint commits
# (`fabro(<id>):`). The value carries LITERAL parentheses (the source's
# `\(` is string-escaping against interpolation, not part of the value):
# with --fixed-strings the parens match literally, while a regex-shaped
# mark like `fabro.<id>:` silently matches nothing (it lacks the `)`
# before `:`), which once produced empty diff sections and misleading
# evidence.
export def subject-mark [run_id: string]: nothing -> string {
    $"fabro\(($run_id)\):"
}

def short-of [rev: string]: nothing -> string {
    do { git rev-parse --short $rev } | complete | get stdout | str trim
}

# The ONE short-sha derivation, public for consumers outside run-base
# (verify.nu's inherited-red verdict, work#1771): a run-local diff base
# (origin tip, checkpoint parent), never a release tag. The file stays
# allow-listed for the pattern by the release-sha battery (fabro-06da) —
# consumers call this instead of regrowing `git rev-parse --short`
# beside the module.
export def rev-short [rev: string]: nothing -> string {
    short-of $rev
}

# The newest commit identifiable as THIS run's engine-written journal
# commit, '' when none. Detection (work#1427): engine-written commits —
# journal, auto-commit, checkpoint — carry the `Fabro-Run: <id>` trailer
# (see any merge commit by fabro-the-factory in the log); checkpoint
# commits additionally carry the `fabro(<id>):` subject. ONE git log,
# both marks OR'd (git's default for multiple --grep), --fixed-strings
# so the parentheses stay literal. Bounded to the recent window like the
# checkpoint scan: recovery work sits at the branch tip.
def newest-journal-sha [run_id: string]: nothing -> string {
    let trailer = ('Fabro-Run: ' + $run_id)
    let res = (do { git log --format=%H -n 40 --fixed-strings --grep (subject-mark $run_id) --grep $trailer } | complete)
    if $res.exit_code != 0 { return '' }
    $res.stdout | lines | compact | get -o 0 | default ''
}

# The run base: WHAT the diff scopes against, and HOW it was anchored.
# Arms, in decision order:
#   off-run (not a run branch)           -> the consumer's draft scope:
#       default: HEAD (uncommitted changes), how 'off-run', grounded
#       false; --origin-branch: origin/<branch> tip when it exists
#       (verify.nu's arm), else HEAD, how 'origin'.
#   checkpoint hit                       -> parent of the picked
#       checkpoint commit (subject `fabro(<id>):`), how 'checkpoint'.
#       --checkpoint-pick: 'earliest' = the run's FIRST checkpoint
#       (whole-run scope — the qualitygate/run_anchor contract),
#       'latest' = the newest (stage scope — verify.nu's contract).
#       Both consumers keep their historical pick.
#   checkpoint MISS (work#1427 fallback) -> parent of the NEWEST
#       engine-written journal commit for this run (trailer OR subject —
#       see newest-journal-sha), how 'journal', grounded true.
#   journal miss, parent exists          -> HEAD^, how 'head-parent'
#       (LAST resort), grounded true.
#   root edge (no parent at all)         -> HEAD, how 'head', grounded
#       false.
#
# WHY the fallback grounds on the newest journal commit and NOT on an
# unconditional HEAD^ (the ac624e096a interim): the demand (work#1427)
# is "the last journal commit's diff" as the scope source. base =
# journal^ yields exactly that diff on a clean tree (HEAD == the journal
# commit) and only ever WIDENS when later commits exist — verify more,
# never less. Unconditional HEAD^ under-scopes: when the newest commit
# is not itself the journal commit (a shell fixup commit, a merge), it
# scopes to that one commit and silently skips the committed-but-
# unverified work the fallback exists to catch — the empty-or-thin-scope
# class that burns a gate cycle on "nothing to verify". HEAD^ therefore
# remains ONLY as the last resort when no commit identifies the run at
# all, and HEAD only for the root-commit edge. Merge-commit edge: the
# trailer grep can hit a merge; rev-parse takes its FIRST parent —
# over-inclusive (covers the whole merged branch), still never under.
export def run-base [
    off_run: string = ''
    --origin-branch
    --checkpoint-pick: string = 'earliest'
]: nothing -> record<base: string, short: string, grounded: bool, how: string> {
    let branch = (current-branch)
    let run_id = (id-from-branch $branch $off_run)
    if $run_id == $off_run {
        if $origin_branch {
            let origin = $"origin/($branch)"
            let has_origin = ((do { git rev-parse --verify --quiet $origin } | complete | get exit_code) == 0)
            if $has_origin {
                let base = (do { git rev-parse $origin } | complete | get stdout | str trim)
                {base: $base, short: (short-of $base), grounded: true, how: 'origin'}
            } else {
                {base: 'HEAD', short: (short-of 'HEAD'), grounded: false, how: 'origin-missing'}
            }
        } else {
            {base: 'HEAD', short: (short-of 'HEAD'), grounded: false, how: 'off-run'}
        }
    } else {
        let checkpoints = (do { git log --format=%H --fixed-strings --grep (subject-mark $run_id) } | complete | get stdout | lines | compact)
        if ($checkpoints | is-not-empty) {
            let sha = (if $checkpoint_pick == 'latest' { $checkpoints | first } else { $checkpoints | last })
            let base = (do { git rev-parse $"($sha)^" } | complete | get stdout | str trim)
            {base: $base, short: (short-of $base), grounded: true, how: 'checkpoint'}
        } else {
            let journal = (newest-journal-sha $run_id)
            if ($journal | is-not-empty) {
                let base = (do { git rev-parse $"($journal)^" } | complete | get stdout | str trim)
                {base: $base, short: (short-of $base), grounded: true, how: 'journal'}
            } else {
                let has_parent = ((do { git rev-parse --verify --quiet 'HEAD^' } | complete | get exit_code) == 0)
                if $has_parent {
                    let base = (do { git rev-parse 'HEAD^' } | complete | get stdout | str trim)
                    {base: $base, short: (short-of $base), grounded: true, how: 'head-parent'}
                } else {
                    {base: 'HEAD', short: (short-of 'HEAD'), grounded: false, how: 'head'}
                }
            }
        }
    }
}

# The ONE crate-extraction regex: a workspace crate path under
# lib/{apps,components,foundation}/. Null off the workspace layout (a
# bare directory prefix without a crate segment still attributes — the
# original sites' shape, kept).
export def crate-of-path [p: string]: nothing -> any {
    $p | parse --regex '^lib/(?:apps|components|foundation)/(?P<crate>[^/]+)/' | get -o crate.0
}

# Unique crates touched by a path list, in first-appearance order.
# `parse` yields a table PER input string, so `each` would nest the
# result (list<list<record>> — the run-1 gate crash); the per-path
# helper flattens that away.
export def crates-from-paths [paths: list<string>]: nothing -> list<string> {
    $paths | each {|p| crate-of-path $p} | where {|c| $c != null} | uniq
}

# A test file by the repo's layout: tests/ dirs, *_tests.rs companions,
# or a tests.rs module file inside src/.
export def is-test-file [p: string]: nothing -> bool {
    ($p | str contains '/tests/') or ($p | str ends-with '_tests.rs') or ($p | str ends-with '/tests.rs')
}

# The touched-surface enumeration (work#1482): git diff covers tracked
# files only, so a brand-new file was invisible until staged — its crate
# dropped out of the derived verification lane and the new tests never
# ran. The untracked set (gitignore-respecting) joins the diff; the
# union is the touched surface. Over-detection is fail-safe: it widens
# verification, never narrows it.
export def diff-paths [base: string]: nothing -> list<string> {
    let tracked = (git diff --name-only $base | lines | compact)
    let untracked = (git ls-files --others --exclude-standard | lines | compact)
    $tracked | append $untracked | uniq
}

# fabro-2f70: a diff touching an inline `#[cfg(test)]` module (the repo's
# dominant test convention) also marks the file test-touched — previously
# only test-path filenames counted, so inline-module edits silently
# degraded verify to a compile check. Two signals from the per-file diff,
# both fail-safe (over-detection only widens to the full crate suite):
#   1. a CHANGED line (+/-, not context) contains `cfg(test)` — the
#      attribute itself was added/removed (whole-file deletions land here
#      too, since removing the file removes the attribute line);
#   2. a changed line falls inside the file's cfg(test) region: at/after
#      the first `#[cfg(test)]` attribute line. The region extends toward
#      EOF (approximation: content after a closed mid-file module counts
#      too), which only widens verification, never narrows it. Added
#      lines are judged in new-file numbering against the current file;
#      removed lines in old-file numbering against the base blob.
export def first-cfg-line [content: list<string>]: nothing -> any {
    let idx = ($content
        | enumerate
        | where {|r| $r.item | str contains '#[cfg(test)]'}
        | get -o index)
    if ($idx | is-empty) { null } else { ($idx | first) + 1 } # 1-based
}

export def is-inline-test-diff [base: string, p: string]: nothing -> bool {
    let old_blob = (do { git show $"($base):($p)" } | complete)
    # NEW-FILE widening (work#1482): git diff is empty for untracked
    # paths, so a brand-new source file cannot prove its inline-test
    # content through the diff. A path that exists now but has no base
    # blob is new; its own cfg(test) content decides (fail-safe:
    # over-detection widens to the full crate suite, never narrows).
    if ($old_blob.exit_code != 0) and ($p | path exists) {
        return ((open --raw $p | lines) | any {|l| $l | str contains '#[cfg(test)]'})
    }
    let diff = (git diff $base -- $p)
    if ($diff | is-empty) { return false }
    let lines = ($diff | lines)
    let changed = ($lines | where {|l|
        ((($l | str starts-with '+') and (not ($l | str starts-with '+++'))) or
            (($l | str starts-with '-') and (not ($l | str starts-with '---'))))})
    if ($changed | any {|l| $l | str contains 'cfg(test)'}) { return true }
    if (not ($p | path exists)) { return false }
    let new_cfg = (first-cfg-line (open --raw $p | lines))
    let old_cfg = (if $old_blob.exit_code == 0 {
        first-cfg-line ($old_blob.stdout | lines)
    } else { null })
    mut old_ln = 0
    mut new_ln = 0
    for l in $lines {
        if ($l | str starts-with '@@') {
            let h = ($l | parse --regex '^@@ -(?P<o>\d+)(?:,\d+)? \+(?P<n>\d+)(?:,\d+)? @@')
            if ($h | is-not-empty) {
                $old_ln = ($h.o | first | into int)
                $new_ln = ($h.n | first | into int)
            }
        } else if ($l | str starts-with '+') and (not ($l | str starts-with '+++')) {
            if ($new_cfg != null) and ($new_ln >= $new_cfg) { return true }
            $new_ln = $new_ln + 1
        } else if ($l | str starts-with '-') and (not ($l | str starts-with '---')) {
            if ($old_cfg != null) and ($old_ln >= $old_cfg) { return true }
            $old_ln = $old_ln + 1
        } else if ($l | str starts-with ' ') {
            $old_ln = $old_ln + 1
            $new_ln = $new_ln + 1
        }
        # headers, \-no-newline markers, and everything else: no advance
    }
    false
}

# The web surface (work#1304): the bun workspace members —
# apps/fabro-web/** and lib/packages/** (the API client is
# workspace:*-consumed by the web app, so its diffs verify through the
# web suite too).
export def web-surface-path? [p: string]: nothing -> bool {
    ($p | str starts-with 'apps/fabro-web/') or ($p | str starts-with 'lib/packages/')
}

# The vendor surface (denkhaus/work#1444): everything under vendor/ — the
# vendored fork snapshots (vendor/{petri,pebble,sandbox-driver}) AND the
# provenance record vendor/PINS.toml. A diff here must run the ADR-0034
# provenance verification — qualitygate.nu's vendor tier keys on this
# predicate and gates `just vendor-pins`.
export def vendor-surface-path? [p: string]: nothing -> bool {
    $p | str starts-with 'vendor/'
}

# The loop-asset surface (work#1701): checked-in workflow assets —
# graphs, prompts, templates (.fabro/workflows/**) — plus the run skills
# (.fabro/skills/**). A diff here touches no crate, which is how a red
# fabro-dot shape pin sat unseen for four days (PR #674's reconcile
# stage, 2026-11-22..26): verify.nu's implementer stage selects the
# fabro-dot suite and the loop-asset battery tier on this predicate.
# `.fabro/scripts/**` keeps its own battery discipline and is
# deliberately NOT part of this predicate.
export def loop-asset-path? [p: string]: nothing -> bool {
    ($p | str starts-with '.fabro/workflows/') or ($p | str starts-with '.fabro/skills/')
}

# The vendored snapshot files (work#1610): vendor/ paths MINUS the PINS
# provenance record itself — exactly the files whose blob hashes feed
# content_sha256. Formatting churn here is BY DESIGN never an editable
# surface: the snapshots sit outside the repo's fmt/clippy scope, and a
# real change must ride `just vendor export`.
export def vendor-snapshot-path? [p: string]: nothing -> bool {
    ($p | str starts-with 'vendor/') and ($p != 'vendor/PINS.toml')
}

# Pure per-path verdict (work#1610): the diff against `base` is
# WHITESPACE-ONLY when both blob contents are equal after stripping ALL
# whitespace — the rustfmt churn class (re-indent, rewrap, blank lines,
# trailing space). Anything else is a content event:
#   added file    (no base blob)     -> false
#   deleted file   (no worktree file)-> false
# Non-vendor paths (PINS.toml included) are never whitespace events.
export def vendor-whitespace-only? [base: string, p: string]: nothing -> bool {
    if not (vendor-snapshot-path? $p) { return false }
    let old_blob = (do { git show $"($base):($p)" } | complete)
    if $old_blob.exit_code != 0 { return false }
    if not ($p | path exists) { return false }
    let old_stripped = ($old_blob.stdout | str replace --all --regex '\s' '')
    let new_stripped = ((open --raw $p) | str replace --all --regex '\s' '')
    $old_stripped == $new_stripped
}

# The vendor diff partition (work#1610): among the touched paths, the
# vendored snapshot files split into whitespace-only churn (formatting,
# the fail-fast class) and content changes (the `just vendor export`
# class the vendor-pins tier judges). PINS.toml and non-vendor paths
# never enter either side. Duplicate calls per path are deliberate — the
# lists stay independent and the shape stays battery-testable.
export def vendor-churn-split [base: string, paths: list<string>]: nothing -> record<churn: list<string>, content: list<string>> {
    let snapshots = ($paths | where {|p| vendor-snapshot-path? $p})
    {
        churn: ($snapshots | where {|p| vendor-whitespace-only? $base $p}),
        content: ($snapshots | where {|p| not (vendor-whitespace-only? $base $p)}),
    }
}

# The clap surface (denkhaus/work#1429): a crate's arg-surface source
# files — args.rs (the clap Parser/Subcommand definitions) and main.rs
# (the binary entry whose --help output the help snapshots pin). A diff
# touching either can change ANY command's help output, so the owning
# crate's help-snapshot-bearing tests must join its nextest scope: an
# args.rs-only diff used to verify as a bare compile check, and a stale
# help snapshot landed silently (the work#1361 finding).
export def clap-surface-path? [p: string]: nothing -> bool {
    ($p | str ends-with '/args.rs') or ($p | str ends-with '/main.rs')
}

# Pure: whether THIS crate's touched paths include a clap-surface file
# (per-crate attribution through the shared crate extraction; paths
# outside the workspace segments never attribute).
export def clap-surface-touched? [paths: list<string>, crate: string]: nothing -> bool {
    $paths | any {|p| ((crate-of-path $p) == $crate) and (clap-surface-path? $p)}
}

# Pure: the help-snapshot-bearing test names for a crate's
# `tests/it/cmd/` files. The path shape (binary `it`, module `cmd`) names
# the nextest test `cmd::<stem>::help`; a file whose source declares no
# `fn help()` test carries no help snapshot and yields no name (the
# `()` suffix keeps a `fn helper…` declaration from matching). Inputs are
# paths plus their sources, so the mapping stays battery-testable
# without a checkout. Exact full names, in input order.
export def help-snapshot-names [cmd_files: table]: nothing -> list<string> {
    $cmd_files
    | where {|r| $r.src | str contains 'fn help()'}
    | each {|r|
        let stem = ($r.file | parse --regex 'cmd/(?P<stem>[^/]+)\.rs$' | get -o stem.0)
        if $stem == null { '' } else { ('cmd::' + $stem + '::help') }
    }
    | where {|n| $n != ''}
}

# The repo root through the module's own location (scripts/lib/ is two
# levels down): makes the scope walk CWD-independent for every consumer.
const REPO_ROOT = (path self | path dirname | path dirname | path dirname)

# The ONE rule site (denkhaus/work#1429): a crate's help-snapshot scope
# from its touched paths. [] when the diff does not touch the crate's
# clap surface OR the crate carries no help-snapshot-bearing tests —
# crates without a tests/it/cmd/ family map to [] (a no-op, never a
# zero-match filter; the zero-selection guard keeps its meaning).
export def crate-help-snapshot-scope [touched: list<string>, crate: string]: nothing -> list<string> {
    if (not (clap-surface-touched? $touched $crate)) { return [] }
    let files = (glob ($REPO_ROOT | path join 'lib' '*' $crate 'tests' 'it' 'cmd' '*.rs'))
    if ($files | is-empty) { return [] }
    help-snapshot-names ($files | each {|f| ({file: $f, src: (open --raw $f)}) })
}

# Classification of a nextest display (work#1424 / work#1432). Parse the
# COMBINED stdout+stderr text — nextest prints its ENTIRE display,
# including the Summary line, to STDERR, and a stdout-only parse
# false-FAILs green name-filter runs (0 bytes on stdout). Kinds:
#   'ran'          — a Summary line with a positive tests-run count;
#   'zero-matched' — a Summary line reporting 0 tests run: the filter
#                    matched nothing, a LEGIT gate FAIL (the zero-
#                    selection guard's meaning, fabro-bdff);
#   'unparseable'  — no Summary line at all: a tooling error, NOT a gate
#                    verdict (the distinction work#1424/#1432 demand).
export def nextest-summary [output: string]: nothing -> record<kind: string, ran: any> {
    let m = ($output | lines | parse --regex 'Summary\s+\[[^\]]*\]\s+(?P<ran>\d+)\s+tests?\s+run' | last)
    if ($m | is-empty) {
        {kind: 'unparseable', ran: null}
    } else {
        let ran = ($m | get ran | into int)
        if $ran == 0 { {kind: 'zero-matched', ran: 0} } else { {kind: 'ran', ran: $ran} }
    }
}

# The name-filter gate verdict (fabro-bdff's zero-selection guard with
# the work#1424/#1432 distinction folded in): exit code + the COMBINED
# output + the extracted-name count -> {verdict, ran, reason}.
#   pass       — exited 0 and ran at least the expected count;
#   fail       — a REAL test verdict: non-zero exit, or the filter
#                matched fewer tests than extracted (zero-matched
#                included — "0 tests matched the filter" is a legit
#                FAIL, never green);
#   tool-error — the output has no Summary line at all: the tool broke
#                (crash, format drift); NOT a gate verdict — the caller
#                must report it with a distinct exit/detail marker,
#                never as a red test run (and never as green).
export def nextest-filter-verdict [exit_code: int, output: string, expected: int]: nothing -> record<verdict: string, ran: any, reason: string> {
    let s = (nextest-summary $output)
    if $s.kind == 'unparseable' {
        {verdict: 'tool-error', ran: null, reason: 'no Summary line in the nextest output'}
    } else if $exit_code != 0 {
        {verdict: 'fail', ran: $s.ran, reason: 'nextest exited non-zero'}
    } else if $s.ran < $expected {
        if $s.kind == 'zero-matched' {
            {verdict: 'fail', ran: $s.ran, reason: '0 tests matched the filter'}
        } else {
            let ran_s = ($s.ran | into string)
            let exp_s = ($expected | into string)
            {verdict: 'fail', ran: $s.ran, reason: ('ran ' + $ran_s + ' tests, extracted ' + $exp_s)}
        }
    } else {
        {verdict: 'pass', ran: $s.ran, reason: ''}
    }
}

# --- Inherited-red classification (denkhaus/work#1771) ---------------------

# Pure: the first diagnostic location from a tier's failure output —
# the `--> path:line[:col]` rustc/clippy marker, the rustfmt
# `Diff in <path> at line N:` marker, a nextest FAIL test name, or a
# battery-runner FAILED path — else '' (no location pinned). Lines first,
# then parse: nu's `^` anchor holds per line only after `lines`. The path
# arm excludes colons (`[^\s:]`) so `path:line:col` keeps the line in the
# line column instead of trailing it into the path (the greedy-`\S+`
# mis-extraction the first draft paid).
export def red-location [output: string]: nothing -> string {
    let rows = ($output | lines)
    let diag = ($rows | parse --regex '^\s*-->\s+(?P<path>[^\s:]+):(?P<line>\d+)')
    if ($diag | is-not-empty) {
        return $"($diag.path.0):($diag.line.0)"
    }
    let fmt = ($rows | parse --regex '^Diff in (?P<path>[^\s:]+) at line (?P<line>\d+):')
    if ($fmt | is-not-empty) {
        return $"($fmt.path.0):($fmt.line.0)"
    }
    let test = ($rows | parse --regex 'FAIL\s+\[[^\]]*\]\s+(?P<name>\S+)')
    if ($test | is-not-empty) {
        return $test.name.0
    }
    let battery = ($rows | parse --regex '^battery-runner: \S+ FAILED: (?P<path>\S+)')
    if ($battery | is-not-empty) {
        return $battery.path.0
    }
    ''
}

# The base probe (denkhaus/work#1771): whether a JUST-FAILED tier also
# fails on the UNTOUCHED base, via git stash push/pop around ONE bounded
# re-run of the same argv. Verdicts:
#   inherited   — the tier fails with the worktree at the base content
#                 (stash applied, diff-vs-base empty): a PRE-EXISTING
#                 break the diff merely inherits.
#   diff-caused — the tier passes there: the red needs this diff.
#   committed   — the tier fails on the stashed tree, but committed work
#                 sits between base and HEAD, so the failing tree is NOT
#                 the base: the break lives in committed content (the
#                 base or earlier commits) — real signal, blame unproven.
#   fail-open   — the probe could not run or decide (nothing uncommitted
#                 to stash, stash mechanics failed, the probe hit its
#                 timeout cap): the caller keeps the normal red verdict.
# Cost contract: zero added cost on a green lane; on red, ONE extra tier
# run bounded at --timeout-secs (600, the house tool ceiling). Exit 124
# is the cap's kill signal — inconclusive, never evidence of inheritance.
# Safety: the stash pop runs on every path past a successful push; a pop
# that collides with probe-regenerated untracked files (the Cargo.lock
# class) cleans the worktree's untracked residue — everything legitimate
# rides the stash, ignored paths (target/, node_modules/) survive `clean`
# without -x — and retries once, loudly.
export def inherited-red-probe [
    base: string
    cmd_argv: list<string>
    --timeout-secs: int = 600
]: nothing -> record<verdict: string, note: string, output: string> {
    # Identity for the temporary stash commits: run sandboxes may carry
    # no git identity; constant values keep the mechanics deterministic.
    let ident = ['-c', 'user.name=verify-lane', '-c', 'user.email=verify@fabro.sh']
    let dirty = (do { git ...$ident status --porcelain } | complete)
    if $dirty.exit_code != 0 {
        return {verdict: 'fail-open', note: 'git status failed before the stash', output: ''}
    }
    if ($dirty.stdout | str trim | is-empty) {
        return {verdict: 'fail-open', note: 'nothing uncommitted to stash — a committed diff cannot be stashed away', output: ''}
    }
    let push = (do { git ...$ident stash push --include-untracked -m 'verify-lane inherited-red probe (work#1771)' } | complete)
    if $push.exit_code != 0 {
        return {verdict: 'fail-open', note: 'git stash push failed', output: ''}
    }
    # The stashed tree is HEAD; it is the BASE only when no committed
    # work sits between base and HEAD.
    let remaining = (do { git diff --name-only $base } | complete)
    let base_clean = ($remaining.exit_code == 0) and (($remaining.stdout | str trim) == '')
    if not $base_clean {
        let pop = (do { git ...$ident stash pop } | complete)
        let n = ($remaining.stdout | lines | compact | length)
        let pop_note = (if $pop.exit_code != 0 {
            ' STASH POP FAILED — recover the diff with `git stash list` / `git stash pop`'
        } else {
            ''
        })
        return {verdict: 'committed', note: $"committed work sits between base and HEAD \(($n) files\) — the stash exposes HEAD, not the base.($pop_note)", output: ''}
    }
    # The bounded re-run of the SAME argv. `timeout` when present (a hung
    # probe must not stall the lane); absent binary -> unbounded (the
    # work#1336 shape: a missing guard beats a broken lane).
    let bounded = (not (which timeout | is-empty))
    let res = (if $bounded {
        do { ^timeout $timeout_secs ...$cmd_argv } | complete
    } else {
        do { run-external ...$cmd_argv } | complete
    })
    let verdict = (
        if $res.exit_code == 0 { 'diff-caused' }
        else if $res.exit_code == 124 { 'fail-open' }
        else { 'inherited' }
    )
    # Restore FIRST — the verdict must never leave the diff stashed.
    let pop = (do { git ...$ident stash pop } | complete)
    let note = (if $pop.exit_code != 0 {
        # The collision case (the Cargo.lock class): git applied the
        # tracked part, then tripped on probe-regenerated untracked
        # files. Clean the residue, reset the tracked tree — it holds
        # exactly the content the stash re-applies — and pop again. The
        # stash entry survives every failed pop, so the diff is never
        # lost even if this recovery itself breaks.
        let cleaned = (do { git clean -fd } | complete)
        let reset = (do { git checkout -- . } | complete)
        let retry = (do { git ...$ident stash pop } | complete)
        if $retry.exit_code != 0 {
            'STASH POP FAILED after the probe — recover the diff with `git stash list` / `git stash apply`'
        } else {
            'probe-regenerated untracked files collided with the stash pop — cleaned and retried OK'
        }
    } else {
        ''
    })
    {verdict: $verdict, note: $note, output: ($res.stdout + $res.stderr)}
}
