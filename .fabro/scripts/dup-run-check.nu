#!/usr/bin/env nu
# Deterministic duplicate-run preflight (fabro-8c75): does a merged
# IMPLEMENTATION of the given seed id(s) already exist on the merge-target
# branch? Replaces the any-commit grep + LLM-judgment clause in the
# implementer preflight and the revisor duplicate-run check (Step 3.5).
#
# Usage:
#   nu .fabro/scripts/dup-run-check.nu <seed-id> [<seed-id>...] [--base <ref>] [--self <run-id>]
#   (default base: origin/denkhaus — the FACTS merge-target branch)
#
# Mechanical classification, no LLM judgment:
#   - tracker-authoritative: the tracker's state for the id — resolved via
#     the migrated `seeds:<id>` label on denkhaus/work (gh label search) —
#     closed -> duplicate, UNLESS the closing evidence classifies as a
#     self-closure (--self).
#   - history: commits on the base ref referencing the seed id, restricted
#     to LANDED commits — true merge commits (2-parent), squash-merge
#     subjects ending in `(#<n>)`, and (work#191) direct single-parent
#     commits naming the id in their subject or on a non-bullet body
#     line (the mention-only rule below gates the body form).
#   - a landed-PR commit whose subject names a revisor pass only FILED the
#     seed -> filed-only, NOT a duplicate.
#   - fabro-4401 mention-only: a landed commit whose ONLY seed-id
#     references sit on journal-style bullet lines of the commit body
#     (subject clean) MENTIONS the seed — e.g. a cherry-pick whose squash
#     message pastes the run's observations ("* sprint ledger bootstrap
#     (ADR-0024, fabro-cadd skeleton) ...") while the diff is entirely
#     foreign — -> mention-only, counted in `mention_only_matches`,
#     never an implementation match. A real implementation names the seed
#     in its subject or a narrative body line ("Root cause (fabro-x):"),
#     so it still matches.
#   - single-parent commits whose ONLY id reference sits on bullet body
#     lines (mention-only, fabro-4401) stay outside the landed set and
#     are reported as `other` — informational, never a duplicate.
#
# Closure identity (fabro-e6a0): every implementation match carries a
# `closure` field derived from the commit's `Fabro-Run:` trailer —
#   self    the trailer names the invoking run (--self <run-id>)
#   foreign anything else (no trailer, or a different run); the raw
#           trailer run-id ships as `trailer_run` for consumers
# Self matches never drive a `duplicate` verdict: with --self supplied they
# auto-downgrade the verdict to `clean` with a `closure_note`. Status-
# independent: an in_progress item whose own landed PR matches is a
# self-closure, not a duplicate. When the tracker says closed but no
# implementation match exists, the closing commit is resolved by body-grep
# (any base-ref commit whose body names the id — the subject-truncation
# fallback) and reported as `closing_evidence` with the same closure
# classification. (work#1477: the retired file-tracker close arm and its
# adjacent-landed-PR trailer inheritance watched the pre-cutover store;
# both can never fire on a post-cutover base.)
#
# Regression (fabro-395b, 2026-09-19): landed commits that merely REOPEN,
# VERIFY, or do tracker bookkeeping for the named seed (e769f791
# 'fabro-29f7: reopen gate seed, verify upstream offers remain unmerged
# ... (#250)'; f3c12e03 'Verify fabro-6a78 fix in-tree; move seed to
# in_progress ... (#254)') used to count as landed implementations and
# mechanically re-closed deliberately reopened seeds in the pre-planner
# preflight (incident runs 01M2WG2Z42N8P2QKX0K7VXT1MC /
# 01M2WHTHVGK360638W9H9PN2BT). Such subjects now classify filed-only.
#
# Output: one JSON object per seed id (JSONL stream on stdout). Verdicts:
#   duplicate | clean | degraded
# Exit 0 unless the invocation itself is wrong (then 2).

def parse-log [text: string] {
    $text
    | lines
    | compact
    | each {|l|
        let p = ($l | parse --regex '^(?<sha>[0-9a-f]{7,40}) (?<subject>.*)$')
        if ($p | is-empty) { null } else { $p | first }
    }
    | compact
}

def git-log-matching [base, id, extra] {
    let r = (do { ^git log ...$extra --format="%H %s" --grep $id -n 200 $base } | complete)
    if $r.exit_code != 0 {
        return {rows: [], error: $r.stderr}
    }
    {rows: (parse-log $r.stdout), error: null}
}

# fabro-a32f: the filed-only marker covers every revisor-line commit
# convention observed on the merge target, not just `Revisor pass:` —
# `Revise run <id>; file fabro-xxxx (#n)` (e.g. a7ee183 filing
# fabro-ea41/fabro-7aac via PR #206) and `file N ... seeds` subjects
# MERELY FILE the named seeds and must never count as landed
# implementations. Conservative by design: when a revisor commit both
# implements and files, it is classified filed-only (a false negative
# routes the planner normally; a false positive would mechanically
# close live work in the pre-planner preflight).
# fabro-0d48: also cover the comma/and-separated `file seeds fabro-X
# and fabro-Y` shape (e.g. 706d639 'Improve: revise develop run
# 01M2Q7VVH, file seeds fabro-6ae9 and fabro-... (#212)') and the
# `revise develop run` variant of the revise-run phrase — previously
# neither matched, so revisor filing commits landed among
# implementations with closure=foreign and forced verdict=duplicate.
# fabro-395b: also classify tracker-bookkeeping subjects naming the seed
# — reopen/verify/move-seed/close-seed phrasings (incident: e769f791
# 'fabro-29f7: reopen gate seed, verify ... (#250)' and f3c12e03
# 'Verify fabro-6a78 fix in-tree; move seed to in_progress ... (#254)'
# re-closed deliberately reopened seeds on 2026-09-19). Same conservative
# direction: a false negative routes the planner; a false positive would
# auto-close live work.
def classify-filed [rows, id] {
    $rows | each {|r|
        {sha: $r.sha, subject: $r.subject, filed_only: ($r.subject =~ '(?i)(revisor (pass|:))|(\brevise\s+(develop\s+)?run\b)|(\bfile\s+\d+\s+[^;()]*seeds?\b)|(;\s*file\s+fabro-[0-9a-z]+)|(\bfile\s+seeds?\s+fabro-[0-9a-z]+)|(\breopen\b)|(\bverify\b)|(\bmove\s+seed\b)|(\bclose\s+seed\b)'),
         mention_only: (mention-only? $r.sha $id $r.subject)}
    }
}

# fabro-4401: a landed commit whose subject does NOT carry the seed id and
# whose every id-bearing body line is a journal-style bullet (`* ...`,
# `- ...`, `+ ...`) only MENTIONS the seed — the incident shape is
# cherry-pick a7f7b2d4b8 (#356), whose squash body pasted the run's
# observation bullets ("* sprint ledger bootstrap (ADR-0024, fabro-cadd
# skeleton) ...") while its diff implemented entirely foreign work; the
# resulting 'duplicate' verdict was a false positive the planner had to
# re-derive (run 01M3YWBVKHAC8EHPYWM9BQBXZ3). A real implementation
# commits the id in its subject or a narrative body line ("Root cause
# (fabro-x): ..."), which bullets never match, so it stays an
# implementation match. Conservative in the filed-only direction: a false
# negative routes the planner normally; a false positive would force a
# duplicate verdict on a mention.
def mention-only? [sha: string, id: string, subject: string] {
    if ($subject | str contains $id) {
        return false
    }
    let r = (do { ^git log -1 --format=%B $sha } | complete)
    if $r.exit_code != 0 {
        return false
    }
    let hits = ($r.stdout | lines | where {|l| ($l | str contains $id) and (not ($l | str trim | is-empty))})
    if ($hits | is-empty) {
        return false
    }
    # every id-bearing body line is a bullet: journal-observation paste,
    # not an implementation narrative
    $hits | all {|l| $l =~ '^\s*[*+-]\s'}
}

# Fabro-Run trailer of one commit; null when the commit has none.
def trailer-run [sha: string] {
    let r = (do { ^git log -1 --format=%B $sha } | complete)
    if $r.exit_code != 0 {
        return null
    }
    let m = ($r.stdout | parse --regex '(?m)^[ \t]*Fabro-Run:[ \t]*(?<run>\S+)')
    if ($m | is-empty) { null } else { $m | last | get run }
}

# closure identity vs the invoking run: self only when the trailer names it.
def classify-closure [tr, self_id] {
    if ($tr != null and $self_id != null and $tr == $self_id) { "self" } else { "foreign" }
}

# Add trailer identity + closure to each implementation match.
def with-closure [rows, self_id] {
    $rows | each {|r|
        let tr = (trailer-run $r.sha)
        {sha: $r.sha,
         subject: $r.subject,
         filed_only: $r.filed_only,
         trailer_run: $tr,
         closure: (classify-closure $tr $self_id)}
    }
}

# Tracker-closed arm with empty implementation matches: resolve the closing
# commit by body-grep (the id in a commit body beyond the squash subject)
# and classify ITS trailer, so the JSON never lacks closure identity.
# (work#1477: the retired store-log close arm — which grepped the pre-cutover
# file tracker's history for a JSON close line — and the trailer inheritance
# that served only that arm (fabro-cf2a) can never fire again: the store
# left the tree at the tracker cutover, denkhaus/work#988/#990.)
def resolve-closing [base, id, self_id] {
    let pool = (git-log-matching $base $id []).rows
    if ($pool | is-empty) {
        return null
    }
    let c = ($pool | first)
    let tr = (trailer-run $c.sha)
    {source: "body-grep",
     sha: $c.sha,
     subject: $c.subject,
     trailer_run: $tr,
     closure: (classify-closure $tr $self_id)}
}

def main [...ids: string, --base: string = "origin/denkhaus", --self: string] {
    if ($ids | is-empty) {
        print -e "dup-run-check: no seed id given — usage: nu .fabro/scripts/dup-run-check.nu <seed-id>... [--base <ref>] [--self <run-id>]"
        exit 2
    }
    let self_id = ($self | default null)
    let remote = ($base | split row "/" | first)
    let branch = ($base | split row "/" | skip 1 | str join "/")
    let fetch = (do { ^git fetch $remote $branch } | complete)

    for id in $ids {
        mut tracker_status = "unknown"
        mut tracker_note = ""
        # Tracker status through the work tracker (cutover stage 5,
        # denkhaus/work#988): the migrated item's `seeds:fabro-xxxx` label
        # resolves the id, gh reads the issue state — label search works
        # today; the facade's legacy-id seam (fork.26) can replace the gh
        # call later (work#1030 direction, 2026-10-28: the toolchain goes
        # gh-free — the tracker arm moves onto the channel via the shim /
        # agent tools). Unknown stays fail-open (a broken lookup must not
        # fake a verdict). A MISSING external raises nu::shell::
        # external_command, which do|complete does NOT capture — guard
        # with try so a gh-less run sandbox (ADR-0019 toolchain, the
        # work#1030 deadlock) fails open instead of killing the script.
        let gh_state = (try {
            do { gh api --method GET 'search/issues' -f q=('repo:denkhaus/work is:issue label:"seeds:' + $id + '"') -f per_page=1 --jq '.items | if (length) > 0 then .[0].state else "missing" end' } | complete
        } catch {|err|
            {exit_code: 1, stdout: '', stderr: $"tracker lookup unavailable: ($err.msg)"}
        })
        if $gh_state.exit_code == 0 {
            let state = ($gh_state.stdout | str trim)
            if $state in ['open' 'closed'] {
                $tracker_status = $state
            } else {
                $tracker_note = "tracker item not found by legacy label"
            }
        } else {
            $tracker_note = "tracker lookup failed — tracker check skipped"
        }

        if $fetch.exit_code != 0 {
            {seed: $id, verdict: "degraded", reason: "fetch failed", detail: $fetch.stderr} | to json --raw | print
            continue
        }

        let merges = (git-log-matching $base $id [--merges]).rows
        let all_no_merge = (git-log-matching $base $id [--no-merges]).rows
        let squashes = ($all_no_merge | where {|r| ($r.subject =~ '\(#\d+\)$')})
        # work#191 (fabro-679a): a DIRECT single-parent fix commit on the
        # base branch whose subject names the seed id — e.g. real 47eedbe
        # 'Enforce the routing context contract in agent-stage outputs
        # (fabro-c42f)' — is a landed implementation even without a `(#n)`
        # PR suffix: it changed the merge-target branch itself, which is
        # what "landed" means for the duplicate check. Such commits fold
        # into the landed set ROUTED THROUGH classify-filed, so
        # filing-only subjects (reopen/verify/move-seed/file-seeds,
        # fabro-395b/fabro-0d48/fabro-a32f) keep their filed-only class
        # and bullet-only body mentions (fabro-4401) stay in `other`.
        # Conservative direction unchanged: a false negative routes the
        # planner normally; a false positive would mechanically close
        # live work in the pre-planner preflight.
        let directs = ($all_no_merge | where {|r|
            (not ($r.subject =~ '\(#\d+\)$')) and (not (mention-only? $r.sha $id $r.subject))})
        let landed_rows = ($merges | append $squashes | append $directs)
        let landed = (classify-filed $landed_rows $id)
        let implementations = ($landed | where {|r| (not $r.filed_only) and (not $r.mention_only)})
        let filed_only = ($landed | where {|r| $r.filed_only})
        let mention_only = ($landed | where {|r| $r.mention_only})
        let landed_shas = ($landed_rows | each {|r| $r.sha})
        let other = ($all_no_merge | where {|r| $r.sha not-in $landed_shas})

        let impl = (with-closure $implementations $self_id)
        let foreign_impl = ($impl | where {|r| $r.closure == "foreign"})

        let closing_evidence = (if $tracker_status == "closed" and ($impl | length) == 0 {
            (resolve-closing $base $id $self_id)
        } else {
            null
        })

        let tracker_closure = (if $tracker_status != "closed" {
            null
        } else if ($impl | length) > 0 {
            $impl | first | get closure
        } else if $closing_evidence != null {
            $closing_evidence.closure
        } else {
            "unknown"
        })

        let verdict = (if ($foreign_impl | length) > 0 or $tracker_closure == "foreign" or $tracker_closure == "unknown" {
            "duplicate"
        } else {
            "clean"
        })

        let closure_note = (if $verdict == "clean" and $self_id != null and (($impl | length) > 0 or $tracker_status == "closed") {
            $"self-closure: Fabro-Run trailer names ($self_id)"
        } else {
            null
        })

        {seed: $id,
         verdict: $verdict,
         tracker_status: $tracker_status,
         tracker_note: (if ($tracker_note | is-empty) { null } else { $tracker_note }),
         implementation_matches: $impl,
         filed_only_matches: ($filed_only | length),
         mention_only_matches: ($mention_only | length),
         other_refs: ($other | length),
         closing_evidence: $closing_evidence,
         closure_note: $closure_note} | to json --raw | print
    }
}
