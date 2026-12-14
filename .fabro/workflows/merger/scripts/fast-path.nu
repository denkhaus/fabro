#!/usr/bin/env nu
# The merger fast path (ADR-0039 stage E, denkhaus/work#1107): the
# LLM-free batch sweep over the closable queue. One command stage walks
# the WHOLE worklist — every terminal develop run the adjudicator
# marked merge:enabled without a settled closable verdict — merges the
# clean mass through the door, smokes every integrated tree (the
# grilled cheap verification: cargo check on the merged line), and
# marks the verdict; conflicts and parks route to the agent pass as
# packets (the evidence-to-reviewer pipe: scripts merge, the agent
# resolves).
#
# THE SMOKE (grilled 2026-11-02, cheap_smoke): after each merge the
# sandbox fetches the line branch and checks out the merged tip
# in-place (the shared target/ keeps the cache warm — a fresh worktree
# would pay a cold build per run), cargo check --workspace runs, and
# the original checkout is restored. A green smoke marks
# closable:enabled; a red smoke parks (the integration broke the line —
# the operator sees the parked run, the next pass re-smokes after a
# fix or revert). Since denkhaus/work#1944 (the #804 window) the smoke
# is path-adaptive: a merged range touching a loop-asset path also
# runs the fabro-dot shape suite, so a merged shape change without its
# snap update parks the run naming the shape pin.
#
# PARKED runs re-enter every pass (only enabled and refused free a
# run): they route to the agent pass — an open escalation is a judgment
# the fast path cannot resolve.
#
# FACT FAILURE DISCIPLINE (the standing rule): a door call that fails
# FAILS THE STAGE — exit non-zero, the engine retries; never absorb a
# failed read or write. The ONE exception is the door's own conflict
# signal (the merge_conflict refusal): that is a packet, not a failure.
# The label arm applies the same rule to session pull requests
# (denkhaus/work#1869): its conflict packet carries no run — the pull
# request is the identity, the head branch the work surface — and
# re-enters every pass until the resolve pass lands a resolution (the
# PR list is the anti-join: a merged pull request no longer lists).
#
# THE SESSION CLOSE CHAIN (denkhaus/work#1957, the stale-open item
# class): a session pull request that merges green closes the work
# items its goal/PR-body name through the `Work <owner/repo#n>:` goal
# convention — the same mark+close treatment the run arm's landings
# get (the claim run is marked closable=enabled, the close door lands
# the claim merge-complete). Convention-scoped: never guessed links;
# a merged pull request naming no convention item skips LOUDLY.

use ../../../scripts/lib/work_channel.nu [
    server, run-merge-argv, cli, read-queue-hard, mark-run-hard, work-close-argv, work-claims-argv, emit-envelope, title-own-run
]
use ../../../../scripts/lib/verification_commons.nu [loop-asset-path?]

const CALLER = 'merger-fast-path'
const FIELD = 'closable'
const WORKFLOW = 'develop'

# One verdict write through the door (HARD: a failed mark fails the
# stage — the engine retries the whole sweep; marks are idempotent at
# the fold, a re-sweep is gap-safe).
# The verdict write (HARD: the wrapper is the shared policy, #1132);
# this alias carries the script's FIELD. mark-run-hard answers whether
# the verdict wrote (false on the verdict door's settled answer,
# work#2171); this sweep ignores the answer — a settled skip needs no
# caller-side handling beyond the skip mark-run-hard already did.
def mark-run [run_id: string, verdict: string]: nothing -> bool {
    mark-run-hard $CALLER $FIELD $run_id $verdict
}

# The cheap integration smoke (grilled): fetch the line, check out the
# merged tip in-place, cargo check the workspace, restore the original
# checkout. The restore keys on the HEAD SHA (a branch NAME round-trips
# dirty through nu strings and once detached the session's HEAD — the
# 2026-11-03 incident this comment memorializes). Returns 'green' or
# 'red' — transport failures are RED too (fail-closed: an
# unverifiable tree never enables a close).
#
# The path-adaptive shape arm (denkhaus/work#1944, the #804 window):
# when the merged range (pre-fetch line tip -> merged tip) touches a
# loop-asset path, the smoke ALSO runs the fabro-dot shape suite on
# the merged tree — a stale shape snap is a TEST failure, invisible to
# cargo check, which is how a red pin sat unseen on the merged trunk
# for a day (#804). A red shape suite is a red smoke (the run parks)
# and the red output names the shape pin. The session-side net stays
# where it is (verify.nu's loop-asset arm); this closes the
# merge-without-snap window.
def smoke-merged-tree []: nothing -> string {
    let original = (do { git rev-parse HEAD } | complete)
    if $original.exit_code != 0 {
        print -e $"($CALLER): smoke cannot resolve the checkout: ($original.stderr | str trim | str substring 0..200)"
        return 'red'
    }
    let original_sha = ($original.stdout | str trim)
    # The pre-merge line tip, captured BEFORE the fetch ages the
    # remote-tracking ref — the diff base of the shape arm. Null when
    # the ref does not resolve (fail-closed selection below).
    let base = (do { git rev-parse origin/denkhaus } | complete)
    let base_sha = (if $base.exit_code == 0 { $base.stdout | str trim } else { null })
    let fetch = (do { git fetch origin denkhaus } | complete)
    if $fetch.exit_code != 0 {
        print -e $"($CALLER): smoke fetch failed: ($fetch.stderr | str trim | str substring 0..200)"
        return 'red'
    }
    let checkout = (do { git checkout -q FETCH_HEAD } | complete)
    if $checkout.exit_code != 0 {
        print -e $"($CALLER): smoke checkout failed: ($checkout.stderr | str trim | str substring 0..200)"
        return 'red'
    }
    let check = (do { cargo check --workspace --quiet } | complete)
    # The shape arm: run the fabro-dot suite when the merged range IS
    # (or may be — fail-closed on an unreadable base or diff) a
    # loop-asset diff. Null means the suite was not selected.
    let shape = (if $base_sha == null {
        smoke-shape-suite
    } else {
        let paths = (do { git diff --name-only $base_sha FETCH_HEAD } | complete)
        let names = (if $paths.exit_code == 0 { $paths.stdout | lines | compact } else { null })
        if $names == null or (loop-asset-diff? $names) { smoke-shape-suite } else { null }
    })
    # Restore the engine's checkout WHATEVER the checks said — the SHA is
    # the unambiguous target (a branch name would detach a session that
    # started on one).
    let restore = (do { git checkout -q $original_sha } | complete)
    if $restore.exit_code != 0 {
        print -e $"($CALLER): smoke restore failed: ($restore.stderr | str trim | str substring 0..200)"
    }
    if $check.exit_code != 0 {
        print -e $"($CALLER): smoke RED — the integrated tree does not check: ($check.stderr | str trim | str substring 0..300)"
        return 'red'
    }
    if $shape != null and $shape.exit_code != 0 {
        print -e $"($CALLER): smoke RED — the fabro-dot shape pin failed on the integrated tree \(work#1944, the #804 window\): ($shape.stderr | str trim | str substring 0..300)"
        return 'red'
    }
    'green'
}

# The fabro-dot shape suite run on the merged tip — the suite whose
# insta pin covers every checked-in workflow bundle's shape.
def smoke-shape-suite []: nothing -> any {
    do { cargo nextest run -p fabro-dot } | complete
}

# Pure: does a merged diff select the shape arm? TRUE when any path in
# the merged range is a loop asset — verification_commons.nu's
# loop-asset-path?, the SAME predicate verify.nu's loop-asset arm
# uses. Exported so the unit smoke pins the selection arms with no git
# plumbing.
export def loop-asset-diff? [paths: list<string>]: nothing -> bool {
    $paths | any {|p| loop-asset-path? $p }
}

# Pure: the provider-agnostic repository spelling of a forge origin URL
# (`https://github.com/owner/name.git` and `git@host:owner/name.git` both
# give `owner/name`; the label door takes exactly that spelling).
export def origin-repo [url: string]: nothing -> any {
    let url = ($url | str trim | str replace -r '\.git$' '')
    if ($url | parse -r '^[a-z]+://[^/]+/(?<repo>[^/]+/[^/]+)$' | get -o repo.0) != null {
        $url | parse -r '^[a-z]+://[^/]+/(?<repo>[^/]+/[^/]+)$' | get repo.0
    } else if ($url | parse -r '^[^:/@]+@[^:]+:(?<repo>[^/]+/[^/]+)$' | get -o repo.0) != null {
        $url | parse -r '^[^:/@]+@[^:]+:(?<repo>[^/]+/[^/]+)$' | get repo.0
    } else {
        null
    }
}

# Pure (denkhaus/work#1957): the work-item keys a session pull
# request's title and body name through the goal convention
# `Work <owner/repo#n>:` — the same parse the targeted-build goal
# uses. Convention-scoped by design: a bare `#n`, a `work#n` without
# the `Work ` head, or a link in any other shape NEVER closes (never
# guessed links). A bare `work#n` gains the tracker's owner.
export def goal-named-items [title: string, body: string]: nothing -> list<string> {
    let text = ($title + "\n" + $body)
    $text
    | parse -r '\bWork\s+(?P<key>(?:[A-Za-z0-9_.\-]+/)?work#\d+)\s*:'
    | get -o key
    | default []
    | uniq
    | each {|key| if ($key | str contains '/') { $key } else { $"denkhaus/($key)" } }
}

# The project's live claims through the ledger door (work#1957): the
# item->claim-run join the session close chain walks. HARD on transport
# AND parse failure — the join feeds the mark half, and a silent empty
# would strand every goal-named close.
def read-claims-hard [srv: string]: nothing -> list<any> {
    let res = (cli $CALLER (work-claims-argv $srv))
    if $res.exit_code != 0 {
        print -e $"($CALLER): work claims read failed: ($res.stderr | str trim | str substring 0..240)"
        exit 1
    }
    let parsed = (try { $res.stdout | from json } catch { null })
    let shape = ($parsed | describe)
    # A JSON array of claim records parses as a list (or a table, nu's
    # name for a list of records) — never a scalar or a record.
    if not (($shape | str starts-with "list") or ($shape | str starts-with "table")) {
        print -e $"($CALLER): work claims stdout is not the claim list"
        exit 1
    }
    $parsed
}

# The session arm's close chain (denkhaus/work#1957, the stale-open
# item class): a merged session pull request's goal-named items get the
# mark+close treatment — the item's live claim run is marked
# closable=enabled (the mark half, the run arm's precedent), then the
# close door lands the claim merge-complete (the close half). The
# parse is convention-scoped; a merged pull request naming no
# convention item skips LOUDLY, an item with no live claim skips
# loudly (the door lands nothing without one), and the door's typed
# refusals defer like the closing pass's — only an unknown refusal is
# a HARD failure (the standing fact-failure discipline). Returns the
# day's buckets for the lap summary.
def session-close [srv: string, pr: record, claims: list<any>]: nothing -> record {
    mut closed = []
    mut deferred = []
    mut skipped = []
    let items = (goal-named-items ($pr | get -o title | default '') ($pr | get -o body | default ''))
    if ($items | is-empty) {
        print $"($CALLER): session pull request #($pr.id) names no goal-convention item — the close chain leaves it \(work#1957\)"
        return {closed: $closed, deferred: $deferred, skipped: $skipped}
    }
    for item in $items {
        let matches = ($claims | where {|c| ($c | get -o itemKey | default '') == $item})
        let claim = (if ($matches | is-empty) { null } else { $matches | last })
        if $claim == null {
            print $"($CALLER): session close skips ($item) — no live claim, the door lands nothing without one \(work#1957\)"
            $skipped = ($skipped | append {pr: $pr.id, item: $item})
            continue
        }
        let run_id = ($claim | get -o runId)
        # The claim record carries its project (the real door always
        # does); the fallback covers a fixture claim without one.
        let project = ($claim | get -o projectId | default 'fabro')
        # The mark half: the claim run's closable verdict flips enabled —
        # the door's own authorization, and the closing pass's idempotent
        # retry surface (a later re-read answers already-closed).
        mark-run-hard $CALLER $FIELD $run_id 'enabled' ('session landing #' + $pr.id + ' — the goal-named item earned merge-complete (work#1957)')
        # The close half: the door lands the claim merge-complete.
        let reason = ('landed via session merge #' + $pr.id + ' (work#1957)')
        let res = (cli $CALLER (work-close-argv $srv $project $item $reason))
        let stderr = ($res.stderr | str trim)
        if $res.exit_code == 0 {
            print $"($CALLER): session close landed ($item) \(merge #($pr.id)\)"
            $closed = ($closed | append {pr: $pr.id, item: $item})
        } else if ($stderr | str contains '[close_no_live_claim]') {
            print $"($CALLER): session close: ($item) already closed — done"
            $closed = ($closed | append {pr: $pr.id, item: $item})
        } else if ($stderr | str contains '[close_radius_open]') {
            print $"($CALLER): session close defers ($item) — the closure radius is open, the next pass retries"
            $deferred = ($deferred | append {pr: $pr.id, item: $item})
        } else if ($stderr | str contains '[close_not_closable]') {
            print $"($CALLER): session close defers ($item) — the door refuses the close, the entry defers \(work#2122 shape\)"
            $deferred = ($deferred | append {pr: $pr.id, item: $item})
        } else {
            print -e $"($CALLER): session close failed for ($item): ($stderr | str substring 0..300)"
            exit 1
        }
    }
    {closed: $closed, deferred: $deferred, skipped: $skipped}
}

# The label arm (ADR-0040's session half, work#1205): open pull requests
# of the checkout's repository carrying the merge:enabled label — session
# work integrating through the same door the run sweep uses. Run pull
# requests carry no label, so the worklists cannot overlap. Version
# skew: until the server ships the label door, the list call fails and
# the arm SKIPS with a warning (never a stage failure — the run sweep
# above already did its job).
#
# A merge refusal splits in two (denkhaus/work#1869): the door's typed
# conflict signal (`[merge_conflict]`, the same code the run merge door
# carries) is a PACKET for the agent pass — the resolve pass resolves
# on the pull request's head branch through the session resolve door;
# every other refusal is a reported failure the lap summary counts by
# name. Nothing folds into a silent log line.
def label-arm [srv: string, smoke: bool]: nothing -> record {
    let origin = (do { git remote get-url origin } | complete)
    if $origin.exit_code != 0 {
        print -e $"($CALLER): label arm cannot resolve the checkout origin — skipping"
        return {listed: 0, merged: [], red_smoke: [], conflicts: [], failed: [], closed: [], close_deferred: [], close_skipped: []}
    }
    let repo = (origin-repo $origin.stdout)
    if $repo == null {
        print -e $"($CALLER): label arm cannot parse the origin '($origin.stdout | str trim)' — skipping"
        return {listed: 0, merged: [], red_smoke: [], conflicts: [], failed: [], closed: [], close_deferred: [], close_skipped: []}
    }

    let list_res = (cli $CALLER ['pr' 'list' '--server' $srv '--repo' $repo '--label' 'merge:enabled' '--json'])
    if $list_res.exit_code != 0 {
        print -e $"($CALLER): label door unavailable on this server — skipping the session arm: ($list_res.stderr | str trim | str substring 0..160)"
        return {listed: 0, merged: [], red_smoke: [], conflicts: [], failed: [], closed: [], close_deferred: [], close_skipped: []}
    }
    let prs = ($list_res.stdout | from json | get -o data | default [])
    if ($prs | is-empty) {
        return {listed: 0, merged: [], red_smoke: [], conflicts: [], failed: [], closed: [], close_deferred: [], close_skipped: []}
    }
    print $"($CALLER): label arm: ($prs | length) session pull request\(s\) admitted"

    # work#1957: the claims read feeds the session close chain — ONE
    # read, only when a listed pull request names a goal-convention
    # item (a listing without the convention never pays it).
    let claims = (if ($prs | any {|pr| (goal-named-items ($pr | get -o title | default '') ($pr | get -o body | default '')) | is-not-empty}) {
        read-claims-hard $srv
    } else { [] })

    mut merged = []
    mut red = []
    mut conflicts = []
    mut failed = []
    mut closed = []
    mut close_deferred = []
    mut close_skipped = []
    for pr in $prs {
        let merge_res = (cli $CALLER ['pr' 'merge-by-id' $pr.id '--server' $srv '--repo' $repo '--method' 'merge' '--json'])
        if $merge_res.exit_code != 0 {
            if ($merge_res.stderr | str contains '[merge_conflict]') {
                # The typed conflict signal: a packet for the resolve
                # pass, keyed on the pull request (no run behind it).
                print -e $"($CALLER): session pull request #($pr.id) conflicts with the line — packet for the resolve pass"
                $conflicts = ($conflicts | append {run_id: null, verdict: "pending", kind: "conflict", pull_request: $pr.id, branch: ($pr | get -o head_branch | default null)})
                continue
            }
            print -e $"($CALLER): label merge failed for #($pr.id): ($merge_res.stderr | str trim | str substring 0..200)"
            $failed = ($failed | append $pr.id)
            continue
        }
        print $"($CALLER): merged session pull request #($pr.id) \(($pr.title | str substring 0..80)\)"
        # The same grilled cheap smoke as the run sweep: the integrated
        # tree must check. A red smoke cannot park (no run) — it reports
        # loudly here and in the title; the operator reverts.
        let smoke_verdict = (if $smoke { 'green' } else { smoke-merged-tree })
        if $smoke_verdict == 'green' {
            $merged = ($merged | append $pr.id)
            # work#1957: a green session landing closes the goal-named
            # items AT the merge (mark + close); a red smoke never
            # closes — the operator reverts, the item stays open.
            let outcome = (session-close $srv $pr $claims)
            $closed = ($closed | append $outcome.closed)
            $close_deferred = ($close_deferred | append $outcome.deferred)
            $close_skipped = ($close_skipped | append $outcome.skipped)
        } else {
            $red = ($red | append $pr.id)
        }
    }
    {listed: ($prs | length), merged: $merged, red_smoke: $red, conflicts: $conflicts, failed: $failed, closed: ($closed | flatten), close_deferred: ($close_deferred | flatten), close_skipped: ($close_skipped | flatten)}
}

def main [--smoke]: nothing -> nothing {
    let srv = (server $CALLER)
    # The merger's worklist (work#1126): the closable anti-join
    # RESTRICTED to merge:enabled runs — a merge:pending run cannot kill
    # the sweep at the door and a merge:refused run cannot become an
    # immortal parked packet.
    let entries = (read-queue-hard $CALLER $FIELD $WORKFLOW '' 'merge=enabled')

    mut packets = []
    mut merged_enabled = []
    mut smoke_parked = []
    mut malformed_parked = []
    for entry in $entries {
        let run_id = $entry.run.id
        let has_pr = ($entry.run | get -o pull_request | default null) != null

        if $entry.verdict == "parked" {
            # An open escalation re-enters: the agent pass re-engages
            # with the conflict's context. The packet carries the
            # claimed item inline (work#1910): its full provider-stable
            # key (work_item/project) and the acceptance fold — so the
            # resolve pass reads the item's done-state WITHOUT any door
            # (the archived-superseded settlement keys on it) and can
            # verify through fabro_work_show with the full key, never a
            # bare number it would have to compose first.
            $packets = ($packets | append {run_id: $run_id, verdict: "parked", kind: "parked", pull_request: ($entry.run | get -o pull_request | default null), work_item: ($entry | get -o work_item | default null), project: ($entry | get -o project | default null), acceptance: ($entry | get -o acceptance | default null)})
            continue
        }

        if not $has_pr {
            # Malformed: the adjudicator enabled a PR-less run (the
            # pass-one fast path refuses those). Park for the operator.
            mark-run $run_id "parked"
            $malformed_parked = ($malformed_parked | append $run_id)
            continue
        }

        # The merge door. A conflict refusal is a packet; anything else
        # non-zero is a HARD failure.
        let merge_res = (cli $CALLER (run-merge-argv $srv $run_id))
        if $merge_res.exit_code != 0 {
            if ($merge_res.stderr | str contains '[merge_conflict]') {
                $packets = ($packets | append {run_id: $run_id, verdict: "pending", kind: "conflict", pull_request: ($entry.run | get -o pull_request | default null), work_item: ($entry | get -o work_item | default null), project: ($entry | get -o project | default null), acceptance: ($entry | get -o acceptance | default null)})
                continue
            }
            print -e $"($CALLER): run merge failed for ($run_id): ($merge_res.stderr | str trim | str substring 0..300)"
            exit 1
        }
        print $"($CALLER): merged ($run_id) \(($merge_res.stdout | str trim)\)"

        # The grilled cheap smoke on the integrated tree. The --smoke
        # fixture drive skips the tree work (no checkout exists in a
        # unit smoke; the transport arms are pinned by the conflicted
        # fixture instead) and treats the integration as green.
        let smoke_verdict = (if $smoke { 'green' } else { smoke-merged-tree })
        if $smoke_verdict == 'green' {
            mark-run $run_id "enabled"
            $merged_enabled = ($merged_enabled | append $run_id)
        } else {
            mark-run $run_id "parked"
            $smoke_parked = ($smoke_parked | append $run_id)
        }
    }

    # The label arm (work#1205): session pull requests admitted by the
    # merge:enabled label integrate through the same door. Its conflict
    # packets join the run packets — one worklist for the resolve pass
    # (denkhaus/work#1869).
    let label = (label-arm $srv $smoke)
    let session_conflicts = ($label | get -o conflicts | default [])
    let session_failed = ($label | get -o failed | default [])
    $packets = ($packets ++ $session_conflicts)

    # The session conflict ids name themselves in the summary (never
    # folded into the red count): the operator sees WHICH pull requests
    # the resolve pass took, and which failed the door outright.
    let conflict_ids = ($session_conflicts | get -o pull_request | default [] | each {|id| $"#($id)" } | str join ", ")
    let conflict_summary = (if ($session_conflicts | is-empty) { "" } else { $"; conflicting session PRs packeted for the resolve pass: ($conflict_ids)" })
    let failed_summary = (if ($session_failed | is-empty) { "" } else { $"; \(($session_failed | length)\) session PR merge\(s\) FAILED the door: ($session_failed | each {|id| $"#($id)" } | str join ", ")" })
    # work#1957: the session close chain's own numbers — the goal-named
    # items closed at the merges, the deferred and skipped ones named
    # by count (the per-item lines above carry the detail). Optional
    # access throughout (work#2142): an early-skipped label arm's
    # record predates the close chain — a missing close column counts
    # as zero, it never crashes the sweep's summary.
    let close_summary = $"; closed \(($label | get -o closed | default [] | length)\) goal-named item\(s\) at the merges \(($label | get -o close_deferred | default [] | length)\) deferred, \(($label | get -o close_skipped | default [] | length)\) skipped\) \(work#1957\)"

    # The pass title (#1159 follow-through): the sweep shape lands on
    # the board tile. Advisory (work_channel::title-own-run).
    title-own-run $CALLER $"Merger: merged \(($merged_enabled | length)\) runs + \(($label.merged | length)\) session PRs with green smoke + closed \(($label | get -o closed | default [] | length)\) goal-named items; parked \(($smoke_parked | length)\) red-smoke + \(($malformed_parked | length)\) malformed + \(($label.red_smoke | length)\) red session smokes; \(($session_conflicts | length)\) conflicting session PRs; \(($packets | length)\) packet\(s\) for the agent pass"
    print $"($CALLER): merged \(($merged_enabled | length)\) runs with green smoke; session arm merged \(($label.merged | length)\) of \(($label.listed)\) \(($label.red_smoke | length)\) red\)($conflict_summary)($failed_summary)($close_summary); parked \(($smoke_parked | length)\) on red smoke and \(($malformed_parked | length)\) malformed; \(($packets | length)\) packet\(s\) for the agent pass"
    let integration = {
        packets: $packets,
        merged_enabled: $merged_enabled,
        smoke_parked: $smoke_parked,
        malformed_parked: $malformed_parked,
        label_arm: $label,
    }
    let label = (if ($packets | is-empty) { "Queue empty" } else { "Runs pending integration" })
    emit-envelope $label 'integration' $integration $smoke
}
