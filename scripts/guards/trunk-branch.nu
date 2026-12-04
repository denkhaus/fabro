#!/usr/bin/env nu
# Trunk-branch commit guard (retro sprint 106, K2 — the twice-repeated
# direct trunk commit): the session lands its work through the branch
# door (fix/… / feat/… / docs/… branches, PR, merge:enabled); a commit
# straight onto the trunk branch (`denkhaus` here, `main` in the bench
# repos) is the recorded failure class (mulch failure record,
# sprint-105; re-committed twice on fabro-test main, 2026-12-03). This
# guard refuses the commit on a trunk branch unless the session says so
# explicitly — the trunk-gated artifacts (the sprint ledger, release
# commits, tofu pins) set the override:
#
#   FABRO_ALLOW_TRUNK_COMMIT=1 git commit …
#
# The override rides the ENVIRONMENT, never a forgotten flag: a
# deliberate trunk commit states itself in the command that makes it.

# The trunk branches this repo's commits must never land on directly.
const TRUNK_BRANCHES = ['denkhaus' 'main' 'master']

def main []: nothing -> nothing {
    if ($env | get -o FABRO_ALLOW_TRUNK_COMMIT | default '') == '1' {
        print 'trunk-branch: override set — the trunk commit rides'
        return
    }
    let branch = (do { git branch --show-current } | complete | get stdout | str trim)
    if ($branch | is-empty) {
        # Detached HEAD (a run checkout, a rebase): nothing to guard.
        print 'trunk-branch: detached HEAD — unguarded'
        return
    }
    if $branch in $TRUNK_BRANCHES {
        print $"trunk-branch: REFUSED — committing straight to ($branch). Land through a branch door \(fix/… → PR → merge:enabled\); the trunk-gated artifacts set FABRO_ALLOW_TRUNK_COMMIT=1 explicitly."
        exit 1
    }
    print $"trunk-branch: ok \(($branch)\)"
}
