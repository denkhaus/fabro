#!/usr/bin/env nu
# fabro-work-shim (denkhaus/work#990, reworked per-facade in #1109): the
# host-side channel shim for batteries — a state-file fake for the CLI
# facades so the lane scripts' channel contracts are pinnable without a
# server. The real channel exists only inside run sandboxes
# (FABRO_RUN_CHANNEL_SOCK is the run's mount); batteries point FABRO_BIN
# at THIS script and FABRO_WORK_SHIM_STATE at a JSON state file. Every
# invocation is appended to state.log (argv + the subcommand's OWN
# flags + stdin) so a smoke can assert the exact call sequence, and
# every mutation lands in the state file so a smoke can assert the
# durable outcome.
#
# PER-FACADE FLAG SCOPING (#1109): nu's script parser forces every
# accept-able flag into main's signature (a rest-only main rejects
# `--server` outright), so the union DECLARATION below is the
# interpreter's tax. The SEMANTICS stay per-facade: each subcommand
# owns exactly its own flag set, a flag from another facade's domain is
# refused loudly (`flag --x does not belong to <facade> <sub>`), and the
# log entry carries only that subcommand's flags — a new facade can no
# longer silently eat another facade's values.
#
# State shape (camelCase, mirroring the CLI's OpenAPI wire form):
#   {items: [{itemKey,title,body,state,labels}],
#    claims: [{claimId,itemKey,runId,lane,state,projectId?}],
#    nextKey: <int>,
#    log: [{argv,flags,stdin}],
#    runs?: [{runId,workflowSlug,status,title?,pullRequest?,claimedItem?,
#             startedMinutesAgo?,wallMs?,statusReason?,conclusionStatus?,
#             concludedMinutesAgo?}],
#    marks?: [{runId,field,verdict,byRun}],
#    markFail?: {"<runId>": "<code>"} (the mark door fails with the typed
#               code for these runs — the verdict door's settled refusal,
#               work#2172's harness),
#    observations?: [{runId,seq,category,text,triage?,recorded_at?}],
#    comments?: {"<itemKey>": [{author,body,createdAt?,url?}...]},
#    commentsFail?: ["<itemKey>"...] (the comments door fails for these keys — work#1854),
#    radius?: {"<itemKey>": [{itemKey,title,state}...]}}
#    pullRequests?: [{id,title,state,url,labels,headBranch?,body?,
#                     conflicted?,failed?}],
#    sessionMerges?: [{id,at}]}
#
# The label door (ADR-0040's session half, work#1205; the conflict
# route is denkhaus/work#1869): `pr list` serves state.pullRequests by
# state and label (open ones only once merged), `pr merge-by-id` either
# lands the pull request in state.sessionMerges and closes it, answers
# the typed conflict signal, or fails on `failed`.
#
# The adjudicator columns (#1107 stage D part 2): `run queue` renders
# RunQueueList over state.runs minus the runs state.marks settled
# (enabled/refused/verified free a run; parked stays queued — the store's own
# semantics), `run mark` appends a verdict record, `observation list`
# (denkhaus/work#2155: a fixture run with status "blocked" and a
# finished-park `blockedReason` lists on the merge field's plain and
# verdict-filtered reads, like the server's queue; a `blockedReason`
# outside the finished parks — an active block, a quota park — never
# lists),
# serves a run's records, and `work radius` serves the fixture radius.
#
# It is a TEST ASSET: nothing in production may resolve the fabro binary
# here.

# The one terminal vocabulary (work#1446): the shim's run-queue door
# classifies through the shared predicate, same four emitted kinds.
use lib/terminal_status.nu [is-terminal-kind, is-finished-park]

def state-path []: nothing -> string {
    let p = ($env.FABRO_WORK_SHIM_STATE? | default '')
    if ($p | is-empty) {
        print -e "fabro-work-shim: FABRO_WORK_SHIM_STATE is not set — batteries must provide the state file"
        exit 2
    }
    $p
}

def load-state [p: string]: nothing -> any {
    try { open --raw $p | from json } catch {
        print -e $"fabro-work-shim: state file unreadable: ($p)"
        exit 2
    }
}

def save-state [p: string, s: any]: nothing -> nothing {
    $s | to json --raw | save -f $p
}

# The LAST element of a list, null when empty (negative-index-free).
def last-or-null [list: list]: nothing -> any {
    let n = ($list | length)
    if $n == 0 { null } else { $list | get ($n - 1) }
}

# Refuse when any flag outside `owned` was provided: the per-facade
# scope guard (#1109). `provided` maps flag name to its bound value —
# an absent value-flag binds null, an absent switch binds false (nu's
# mechanics, verified): both count as absent here.
def refuse-foreign-flags [facade: string, sub: string, provided: record, owned: list<string>]: nothing -> nothing {
    for flag in ($provided | columns) {
        if ($flag in $owned) { continue }
        let value = ($provided | get $flag)
        if ($value != null and $value != false) {
            print -e $"fabro-work-shim: flag --($flag | str replace _ -) does not belong to ($facade) ($sub) — per-facade flag scoping"
            exit 2
        }
    }
}

# THE ARM SPECS (#1130, the sprint-78 architecture gate): one row per
# facade/subcommand pair, OWNED (the per-facade guard's list) and LOGGED
# (the log entry's flags) declared ADJACENTLY — the two per-arm sync
# points that lived pages apart (the signature, the provided record,
# the refuse list, the flags record) collapse to this row beside the
# arm body. The --all drift class (sprint-78's review fold: a flag that
# reached the signature and the arm but not the provided record) is
# structurally harder: a new flag touches the signature, the provided
# record, and THIS row — all three named in the enter path.
const ARMS = [
    [facade sub owned logged];
    ["work" "show" [server project json] [server project json]]
    ["work" "claims" [server project json] [server project json]]
    ["work" "list" [server project query limit lane state cursor json] [server project query json]]
    ["work" "create" [server project title type label priority body_file json] [server project title type label]]
    ["work" "close" [server project reason json] [server project reason]]
    ["work" "radius" [server project json] [server project json]]
    ["work" "comments" [server project json] [server project json]]
    ["run" "queue" [server field workflow verdict requires json] [server field workflow verdict requires json]]
    ["run" "merge" [server json] [server json]]
    ["run" "mark" [server json] [server json]]
    ["run" "resolve" [server json] [server json]]
    ["run" "set-title" [server run json] [server run json]]
    ["pr" "list" [server repo state label json] [server repo state label json]]
    ["pr" "merge-by-id" [server repo method json] [server repo method json]]
    ["observation" "record" [server run_id category text execution firing json] [server run_id category text]]
    ["observation" "list" [server run_id json] [server run_id json]]
    ["observation" "manage" [server run_id seq action reason json] [server run_id seq action reason]]
    ["observation" "feed" [server category triage run_id sort limit page json] [server category triage run_id sort limit page]]
    ["automations" "list" [server json] [server json]]
    ["ps" "" [server workflow json all] [server workflow json all]]
    ["inspect" "" [server json] [server json]]
]

# The spec row for one facade/subcommand pair; refuses loudly on an
# unknown pair (the match's fallback owns that path, this never misses).
def arm-spec [facade: string, sub: string]: nothing -> record {
    let row = ($ARMS | where {|a| $a.facade == $facade and $a.sub == $sub} | get -o 0 | default null)
    if $row == null {
        print -e $"fabro-work-shim: no arm spec for '($facade) ($sub)' — the ARMS table and the match must stay in lockstep"
        exit 2
    }
    $row
}

# The arm prologue (#1130): refuse foreign flags per the spec's OWNED
# list, build the log's flags record from the spec's LOGGED list, append
# the log entry, save, and return the logged state. Every arm body
# starts with `let logged = (enter ...)` and keeps only its semantics.
def enter [spec: record, p: string, s: any, argv: list<string>, stdin_text: string, provided: record]: nothing -> any {
    refuse-foreign-flags $spec.facade $spec.sub $provided $spec.owned
    let flags = ($provided | select ...$spec.logged)
    let logged = ($s | update log ($s.log | append {argv: $argv, flags: $flags, stdin: $stdin_text}))
    save-state $p $logged
    $logged
}

# main's signature is the interpreter-forced UNION of every facade's
# flags (see the header); dispatch scopes them per subcommand.
def main [
    --server: string,             # the facade-level transport flag
    # work
    --project: string,
    --query: string,
    --label: string,
    --limit: string,
    --reason: string,
    --title: string,
    --type: string,               # kebab-safe: binds $type (work create)
    --body-file: string,          # binds $body_file (work create)
    --priority: string,
    --lane: string,
    --state: string,              # work list (work#1476: open | closed | all)
    --cursor: string,             # work list (work#1476: the next-page token)
    # run
    --field: string,              # run queue
    --workflow: string,           # run queue
    --verdict: string,            # run queue (the settled filter, stage E)
    --requires: string,           # run queue (the other-field requirement, work#1126)
    --run: string,                # run set-title (the target run; own run by default)
    --repo: string,               # pr list / pr merge-by-id (the owner/name repository)
    --method: string,             # pr merge-by-id (how the merge lands)
    --all,                        # ps (the dead-man watch's pass read, stage F)
    # observation
    --run-id: string,             # binds $run_id (observation list/record/feed/manage)
    --category: string,           # observation record/feed
    --text: string,               # observation record
    --execution: string,          # observation record
    --firing: string,             # observation record
    --triage: string,             # observation feed (the triage-state filter)
    --sort: string,               # observation feed (recorded = oldest first)
    --page: string,               # observation feed (1-based page)
    --seq: string,                # binds $seq (observation manage — the record's identity)
    --action: string,             # observation manage (no-filing | link-existing | filing-blocked)
    --json,
    ...argv: string               # the subcommand chain and positionals
]: nothing -> nothing {
    let p = (state-path)
    let stdin_text = (cat | str join)
    let s = (load-state $p)

    if ($argv | is-empty) {
        print -e $"fabro-work-shim: expected '<facade> [subcommand] [--server <srv>] ...', got nothing"
        exit 2
    }
    # The facade-presence probe (work#1978's loop-asset feature-detect):
    # `--help` is client-side — the fake answers exit 0 for any verb
    # chain carrying it, exactly the real CLI's help contract, so
    # shim-backed stages' feature-detects reach their reads.
    if ('--help' in $argv) {
        exit 0
    }
    let facade = ($argv | get 0)
    # Single-facade verbs (ps, stage F) carry no subcommand: their flags
    # parse at the top level, so the second slot is ''. inspect
    # (work#1752) is single-facade WITH a positional — the run id rides
    # the second slot, so its subcommand stays '' and the positional
    # chain starts one slot earlier than the two-slot verbs.
    let single_positional = ($facade == 'inspect')
    let sub = (if $single_positional { '' } else { $argv | get -o 1 | default '' })
    let positional = (if $single_positional { $argv | skip 1 } else { $argv | skip 2 })
    let provided = {server: $server, project: $project, query: $query, label: $label, limit: $limit, reason: $reason, title: $title, type: $type, body_file: $body_file, priority: $priority, lane: $lane, state: $state, cursor: $cursor, field: $field, workflow: $workflow, verdict: $verdict, requires: $requires, run: $run, run_id: $run_id, repo: $repo, method: $method, category: $category, text: $text, execution: $execution, firing: $firing, triage: $triage, sort: $sort, page: $page, seq: $seq, action: $action, json: $json, all: $all}

    match [$facade $sub] {
        ["work" "show"] => {
            let logged = (enter (arm-spec "work" "show") $p $s $argv $stdin_text $provided)
            let key = ($positional | get -o 0 | default '')
            let work_item = ($logged.items | where {|it| $it.itemKey == $key} | get -o 0 | default null)
            if $work_item == null {
                print -e $"no work item '($key)' in the shim state"
                exit 1
            }
            if $json { $work_item | to json --raw | print } else { print $"($work_item.itemKey): ($work_item.title)" }
        }
        ["work" "claims"] => {
            let logged = (enter (arm-spec "work" "claims") $p $s $argv $stdin_text $provided)
            $logged.claims | to json --raw | print
        }
        ["work" "list"] => {
            let logged = (enter (arm-spec "work" "list") $p $s $argv $stdin_text $provided)
            # The state filter (work#1476): the shim's items are all
            # open, so `closed` answers empty; `all`/`open` filter the
            # same. The walk serves everything in one envelope — the
            # shim's state is small, `nextCursor` is always null.
            let hits = ($logged.items | where {|it|
                (
                    ($state | is-empty) or ($state == "open" or $state == "all") and ($it.state == "open")
                ) and (
                    ($query | is-empty) or ($it.title | str contains $query) or ($it.body | str contains $query)
                ) and (
                    # The lane filter (work#1144's lane check): the server
                    # translates --lane through the project's lane labels;
                    # the shim filters the same label.
                    ($lane | is-empty) or ($it.labels | any {|l| $l == $"lane:($lane)"})
                )
            })
            # The envelope (work#1476): `--json` prints the
            # WorkItemListResponse record (`.data` + `.total` +
            # `.nextCursor`), never a bare array — the real CLI's shape.
            {data: $hits, total: ($hits | length), nextCursor: null} | to json --raw | print
        }
        ["work" "create"] => {
            let logged = (enter (arm-spec "work" "create") $p $s $argv $stdin_text $provided)
            let n = ($logged | get -o nextKey | default 9000)
            let key = $"denkhaus/work#($n)"
            let labels = (if ($label | is-empty) { [] } else { $label | split row "," })
            let item_type = ($type | default 'task')
            let work_item = {itemKey: $key, title: ($title | default ''), body: $stdin_text, state: "open", labels: ($labels | append $"type:($item_type)")}
            save-state $p ($logged | update items ($logged.items | append $work_item) | update nextKey ($n + 1))
            print $key
        }
        ["work" "close"] => {
            let logged = (enter (arm-spec "work" "close") $p $s $argv $stdin_text $provided)
            let key = ($positional | get -o 0 | default '')
            let work_item = ($logged.items | where {|it| $it.itemKey == $key} | get -o 0 | default null)
            if $work_item == null {
                print -e $"no work item '($key)' in the shim state"
                exit 2
            }
            if $work_item.state == "closed" {
                # The door's idempotence refusal (a previous pass landed
                # it; the claim is gone) — the stable code rides the
                # rendered detail (fabro #1118).
                print -e $"item ($key) has no live claim — there is nothing to land [close_no_live_claim]"
                exit 1
            }
            # The verdict door (work#2122): the real door authorizes off
            # the item's ACTIVE claim run — the LAST run claiming the
            # item models it (the runs array is recency order) — while
            # the queue decorates an entry off the run's LATEST claim.
            # A re-claimed item (an earlier lap's run carries
            # closable=enabled, the newer lap's run — verdict-none —
            # holds the live claim) refuses with the door's own code:
            # neither closable:enabled on the claim run, nor a merge
            # verdict a close-authorized writer vouched (the shim's
            # provenance: the mark's writer run must be named).
            let claiming = ($logged | get -o runs | default [] | where {|r| ($r | get -o claimedItem | default '') == $key})
            let active = ($claiming | last)
            if ($claiming | length) > 0 {
                let marks = ($logged | get -o marks | default [])
                let closable = (last-or-null ($marks | where {|m| $m.runId == $active.runId and $m.field == "closable"}))
                let merge = (last-or-null ($marks | where {|m| $m.runId == $active.runId and $m.field == "merge"}))
                let vouched = ($merge != null) and ($merge.verdict == "verified") and (($merge | get -o byRun | default '') != '')
                let authorized = (($closable != null) and ($closable.verdict == "enabled")) or $vouched
                if not $authorized {
                    print -e $"item ($key) waits for closable: enabled on its run, or for a merge: verified verdict a work_item_close workflow wrote [close_not_closable]"
                    exit 1
                }
            }
            let radius = ($logged | get -o radius | default {} | get -o $key | default [])
            if not ($radius | is-empty) {
                print -e $"item ($key) has an open closure radius [close_radius_open]"
                exit 1
            }
            let closed = ($logged.items | each {|it| if $it.itemKey == $key { $it | update state "closed" } else { $it } })
            save-state $p ($logged | update items $closed)
            print $"Closed ($key)."
        }
        ["work" "radius"] => {
            let logged = (enter (arm-spec "work" "radius") $p $s $argv $stdin_text $provided)
            let key = ($positional | get -o 0 | default '')
            let radius = ($logged | get -o radius | default {} | get -o $key | default [])
            let work_item = ($logged.items | where {|it| $it.itemKey == $key} | get -o 0 | default {itemKey: $key, title: "the fixture work item", body: "", state: "open", labels: []})
            {item: $work_item, radius: $radius} | to json --raw | print
        }
        ["work" "comments"] => {
            # The comment READ verb's fake (ADR-0039 stage D part 2): the
            # item must exist (the endpoint's 404 gate), then its
            # fixture comments come back oldest first, untouched. A key
            # in state.commentsFail fails the call (work#1854's soft
            # pre-fetch pin: the door can be slow and its caller must
            # degrade, not die).
            let logged = (enter (arm-spec "work" "comments") $p $s $argv $stdin_text $provided)
            let key = ($positional | get -o 0 | default '')
            let work_item = ($logged.items | where {|it| $it.itemKey == $key} | get -o 0 | default null)
            if $work_item == null {
                print -e $"no work item '($key)' in the shim state"
                exit 1
            }
            if ($key in ($logged | get -o commentsFail | default [])) {
                print -e $"the comments door failed for '($key)' [comments_door_failed]"
                exit 1
            }
            let comments = ($logged | get -o comments | default {} | get -o $key | default [])
            {comments: $comments} | to json --raw | print
        }
        ["run" "queue"] => {
            let logged = (enter (arm-spec "run" "queue") $p $s $argv $stdin_text $provided)
            let wanted_field = ($field | default "merge")
            let marks = ($logged | get -o marks | default [])
            let runs = ($logged | get -o runs | default [])
            let verdict_filter = ($verdict | default '')
            # The other-field requirement (work#1126): `<field>=<verdict>`
            # — only runs whose LATEST verdict on the OTHER field IS this
            # verdict list (the server-side worklist semantics).
            let requirement = ($requires | default '')
            let require_parts = (if ($requirement | is-empty) { null } else { $requirement | split row '=' })
            if ($require_parts != null) and (($require_parts | length) != 2) {
                print -e $"fabro-work-shim: run queue requires '<field>=<verdict>', got: ($requirement)"
                exit 2
            }
            let require_field = (if $require_parts == null { '' } else { $require_parts | get 0 })
            let require_verdict = (if $require_parts == null { '' } else { $require_parts | get 1 })
            let data = ($runs | where {|r|
                let latest = (last-or-null ($marks | where {|m| $m.runId == $r.runId and $m.field == $wanted_field}))
                let terminal = (is-terminal-kind $r.status)
                # work#2155: the finished parks reach the MERGE queue —
                # the server's plain-sweep arm (blocked runs on a
                # finished park list, every other field and every
                # requirement-bearing read keeps the terminal set).
                let park = (is-finished-park $r.status ($r | get -o blockedReason | default null))
                let admitted = ($terminal or (($wanted_field == "merge") and ($require_parts == null) and $park))
                # Without a filter: the anti-join (pending or parked —
                # the settled runs left). With a filter (stage E):
                # exactly the runs settled on that verdict.
                let verdict_ok = if ($verdict_filter | is-empty) {
                    ($latest == null) or ($latest.verdict == "parked")
                } else {
                    ($latest != null) and ($latest.verdict == $verdict_filter)
                }
                # The requirement half: the OTHER field's latest verdict
                # must BE the required one (absent marks read pending).
                let require_ok = if $require_parts == null {
                    true
                } else {
                    let other = (last-or-null ($marks | where {|m| $m.runId == $r.runId and $m.field == $require_field}))
                    ($other != null) and ($other.verdict == $require_verdict)
                }
                $admitted and $verdict_ok and $require_ok and (($workflow | is-empty) or ($r.workflowSlug == $workflow))
            } | each {|r|
                let latest = (last-or-null ($marks | where {|m| $m.runId == $r.runId and $m.field == $wanted_field}))
                # The acceptance fold (work#1910's inline arm): the real
                # queue decorates each claimed entry with the item's
                # derived done-state. The shim models the states the
                # smokes exercise — closed-while-claiming
                # (closed_unlanded), closed-after-landing
                # (landed_closed), landed-open (closable_landed), and
                # the waiting default — from the item row, the merges
                # log, and the claim; null when the run claimed nothing.
                let acceptance = (if ($r | get -o claimedItem | default null) == null {
                    null
                } else {
                    let key = ($r.claimedItem)
                    let item = ($logged.items | where {|it| $it.itemKey == $key} | get -o 0 | default null)
                    let landed = ($r.runId in ($logged | get -o merges | default [] | get -o runId | default []))
                    if $item == null {
                        null
                    } else if $item.state == "closed" {
                        if $landed { "landed_closed" } else { "closed_unlanded" }
                    } else if $landed {
                        "closable_landed"
                    } else {
                        "waiting_for_merge_verdict"
                    }
                })
                {run: {id: $r.runId, title: ($r | get -o title | default "the fixture run"), timestamps: {completed_at: ($r | get -o completedAt | default null)}, lifecycle: {status: (if ($r | get -o blockedReason | default null) == null { {kind: $r.status} } else { {kind: $r.status, blocked_reason: ($r | get -o blockedReason)} })}, workflow: {slug: $r.workflowSlug}, pull_request: ($r | get -o pullRequest | default null)}, verdict: (if $latest == null { "pending" } else { $latest.verdict }), work_item: ($r | get -o claimedItem | default null), project: ($r | get -o project | default null), acceptance: $acceptance}
            })
            {data: $data, meta: {has_more: false, total: ($data | length)}} | to json --raw | print
        }
        ["run" "merge"] => {
            let logged = (enter (arm-spec "run" "merge") $p $s $argv $stdin_text $provided)
            let run_id = ($positional | get -o 0 | default '')
            let run = ($logged | get -o runs | default [] | where {|r| $r.runId == $run_id} | get -o 0 | default null)
            if $run == null {
                print -e $"fabro-work-shim: no fixture run '($run_id)'"
                exit 2
            }
            if ($run | get -o conflicted | default false) {
                # The door's conflict signal (the fast path's park
                # trigger): the stable code rides the rendered detail's
                # end, bracketed — the same format the real CLI prints
                # (fabro #1118).
                print -e $"the pull request cannot merge: conflict [merge_conflict]"
                exit 1
            }
            let merged = ($logged | update merges (($logged | get -o merges | default []) | append {runId: $run_id, at: (date now)}))
            save-state $p $merged
            let pr = ($run | get -o pullRequest | default null)
            let url = (if $pr == null { '' } else { $"https://github.com/($pr.owner)/($pr.repo)/pull/($pr.number)" })
            print $"run ($run_id) merged — ($url)"
        }
        ["pr" "list"] => {
            let logged = (enter (arm-spec "pr" "list") $p $s $argv $stdin_text $provided)
            let hits = ($logged | get -o pullRequests | default [] | where {|pr|
                ((($state | is-empty) or $state == "all" or $pr.state == $state)
                    and (($label | is-empty) or ($pr.labels | any {|l| $l == $label})))
            })
            let data = ($hits | each {|pr|
                {id: $pr.id, title: $pr.title, state: $pr.state, url: $pr.url, labels: $pr.labels, head_branch: ($pr | get -o headBranch | default null), body: ($pr | get -o body | default null)}
            })
            {data: $data} | to json --raw | print
        }
        ["pr" "merge-by-id"] => {
            let logged = (enter (arm-spec "pr" "merge-by-id") $p $s $argv $stdin_text $provided)
            let id = ($positional | get -o 0 | default '')
            let pr = ($logged | get -o pullRequests | default [] | where {|x| $x.id == $id} | get -o 0 | default null)
            if $pr == null {
                print -e $"fabro-work-shim: no fixture pull request '($id)'"
                exit 2
            }
            if ($pr | get -o conflicted | default false) {
                # The door's typed conflict signal: the stable code rides
                # the rendered detail's end, bracketed — the same format
                # the real CLI prints (fabro #1118).
                print -e $"the pull request cannot merge: conflict [merge_conflict]"
                exit 1
            }
            if ($pr | get -o failed | default false) {
                print -e $"the GitHub merge call failed: [merge_failed]"
                exit 1
            }
            # Landed: the pull request leaves the open worklist (the
            # anti-join) and the merge lands in the audit list.
            let landed = ($logged
                | update sessionMerges (($logged | get -o sessionMerges | default []) | append {id: $id, at: (date now)})
                | update pullRequests ($logged.pullRequests | each {|x| if $x.id == $id { $x | update state "closed" } else { $x }}))
            save-state $p $landed
            print ({id: $id, url: $pr.url, method: $method} | to json --raw)
        }
        ["run" "mark"] => {
            let logged = (enter (arm-spec "run" "mark") $p $s $argv $stdin_text $provided)
            let run_id = ($positional | get -o 0 | default '')
            let pair = ($positional | get -o 1 | default '')
            let parts = ($pair | split row '=')
            if ($run_id | is-empty) or ($parts | length) != 2 {
                print -e $"fabro-work-shim: run mark needs '<run-id> <field>=<verdict>', got: ($argv | str join ' ')"
                exit 2
            }
            let wanted_field = ($parts | get 0)
            let verdict = ($parts | get 1)
            if not ($wanted_field in ["merge" "closable"]) or not ($verdict in ["enabled" "refused" "parked" "verified"]) {
                print -e $"fabro-work-shim: unknown field/verdict in '($pair)' — fields merge|closable, verdicts enabled|refused|parked|verified"
                exit 2
            }
            # The verdict door's settled refusal (denkhaus/work#2172, the
            # workflow-side contract pin, work#2171): the fixture's
            # markFail key makes the mark fail with the door's typed code,
            # bracketed like the real CLI renders it — the harness for the
            # smokes' settled-drop arms.
            let fail_code = ($logged | get -o markFail | default {} | get -o $run_id | default '')
            if ($fail_code | is-not-empty) {
                print -e $"run mark refused: the run was already settled on this field [($fail_code)]"
                exit 1
            }
            let writer = ($env.FABRO_RUN_ID? | default "01SHIM0000000000000000000")
            let marks = ($logged | get -o marks | default [])
            save-state $p ($logged | upsert marks ($marks | append {runId: $run_id, field: $wanted_field, verdict: $verdict, byRun: $writer}))
            print $"run ($run_id) marked ($wanted_field): ($verdict) \(by run ($writer)\)"
        }
        ["run" "resolve"] => {
            # The run-resolve door's fake (denkhaus/work#2081): a
            # resumable-park fixture run settles to its recorded terminal
            # verdict — the fixture's `conclusion` when it carries one
            # (green → succeeded(completed), failed → the recorded
            # reason), else the green default the observed live resume
            # produced. A terminal target answers idempotently; every
            # other shape refuses with the door's typed codes, bracketed
            # like the real CLI renders them.
            let logged = (enter (arm-spec "run" "resolve") $p $s $argv $stdin_text $provided)
            let run_id = ($positional | get -o 0 | default '')
            if ($run_id | is-empty) {
                print -e $"fabro-work-shim: run resolve needs '<run-id>', got: ($argv | str join ' ')"
                exit 2
            }
            let runs = ($logged | get -o runs | default [])
            let target = ($runs | where {|r| $r.runId == $run_id} | get -o 0 | default null)
            if $target == null {
                print -e $"fabro-work-shim: no fixture run '($run_id)' — not found"
                exit 1
            }
            let writer = ($env.FABRO_RUN_ID? | default "01SHIM0000000000000000000")
            let status = ($target | get -o status | default 'running')
            # The kind is the status before the reason parenthesis (the
            # shim's fixture statuses carry "succeeded(completed)"-shaped
            # spellings); the terminal verdict itself rides the ONE
            # vocabulary home, never a regrown quoted list (work#1446).
            let status_kind = ($status | str replace -r '\(.*$' '')
            let terminal = (is-terminal-kind $status_kind)
            if $terminal {
                print ({run_id: $run_id, park_settled: false, terminal_status: $status, by_run: $writer} | to json --raw)
            } else if ($status | str starts-with "blocked") {
                # A fixture run carrying an explicit null conclusion is
                # the conclusion-less park (work#2329): the real door
                # refuses it typed and writes nothing.
                if (($target | columns | where {|c| $c == 'conclusion'} | is-not-empty) and ($target.conclusion == null)) {
                    print -e $"run ($run_id) carries no recorded conclusion — the resolve door settles the verdict the run recorded, never invents one [resolve_no_recorded_verdict]"
                    exit 1
                }
                let recorded = ($target | get -o conclusion | default 'succeeded(completed)')
                let updated = ($runs | each {|r| if $r.runId == $run_id { $r | upsert status $recorded } else { $r } })
                save-state $p ($logged | upsert runs $updated)
                print ({run_id: $run_id, park_settled: true, terminal_status: $recorded, by_run: $writer} | to json --raw)
            } else {
                print -e $"run ($run_id) is ($status) — the resolve door settles only resumable parks [resolve_not_a_park]"
                exit 1
            }
        }
        ["run" "set-title"] => {
            # The title door's fake (fabro-9711/ADR-0030, work#1159): the
            # CLI twin of fabro_run_set_title. The target resolves like
            # the tool's: an explicit --run, else the engine-bound own
            # run; the server trims and caps, so the fake pins both.
            let logged = (enter (arm-spec "run" "set-title") $p $s $argv $stdin_text $provided)
            let selector = (if ($run | is-empty) { ($env.FABRO_RUN_ID? | default '') } else { $run })
            if ($selector | is-empty) {
                print -e "fabro-work-shim: run set-title needs --run <run-id|workflow> or FABRO_RUN_ID — the engine binds it for every command script"
                exit 2
            }
            let runs = ($logged | get -o runs | default [])
            let target = ($runs | where {|r| ($r.runId == $selector) or ($r.runId | str starts-with $selector) or ($r.workflowSlug == $selector)} | get -o 0 | default null)
            if $target == null {
                print -e $"fabro-work-shim: no fixture run '($selector)'"
                exit 1
            }
            let wanted_title = ($positional | get -o 0 | default '')
            if ($wanted_title | str trim | is-empty) {
                print -e "fabro-work-shim: the title must not be blank"
                exit 2
            }
            if (($wanted_title | str trim | str length) > 100) {
                print -e $"fabro-work-shim: the title exceeds the 100-character limit \(($wanted_title | str trim | str length) characters\)"
                exit 2
            }
            let titled = ($wanted_title | str trim)
            let updated = ($runs | each {|r| if $r.runId == $target.runId { $r | upsert title $titled } else { $r } })
            save-state $p ($logged | upsert runs $updated)
            print $"run ($target.runId) titled: ($titled)"
        }
        ["observation" "record"] => {
            let logged = (enter (arm-spec "observation" "record") $p $s $argv $stdin_text $provided)
            let claimed_run = ($run_id | default ($env.FABRO_RUN_ID? | default "shim"))
            let seen = ($logged | get -o observations | default [] | where {|o| $o.runId == $claimed_run})
            let next = (($seen | length) + 1)
            let all = ($logged | get -o observations | default [])
            save-state $p ($logged | upsert observations ($all | append {runId: $claimed_run, seq: $next, category: $category, text: $text}))
            print $"($category) recorded at seq ($next)"
        }
        ["observation" "list"] => {
            let logged = (enter (arm-spec "observation" "list") $p $s $argv $stdin_text $provided)
            let wanted_run = ($run_id | default '')
            let hits = ($logged | get -o observations | default [] | where {|o| $o.runId == $wanted_run} | each {|o| {seq: $o.seq, category: $o.category, text: $o.text}})
            {observations: $hits} | to json --raw | print
        }
        ["observation" "manage"] => {
            # The triage decision door's fake (ADR-0044): the settle
            # stage's stale-park sweep (work#1953) and the triager drive
            # it through the CLI twin. Only `no-filing` is faked — the
            # decision row flips the record's derived state to
            # `reviewed` at the state (the write door's
            # materialization, collapsed).
            let logged = (enter (arm-spec "observation" "manage") $p $s $argv $stdin_text $provided)
            let wanted_run = ($run_id | default '')
            let wanted_seq = (if ($seq | is-empty) { -1 } else { $seq | into int })
            let record = ($logged | get -o observations | default [] | where {|o| $o.runId == $wanted_run and $o.seq == $wanted_seq} | get -o 0 | default null)
            if $record == null {
                print -e $"fabro-work-shim: no observation record seq ($wanted_seq) on run '($wanted_run)'"
                exit 1
            }
            if ($action | default '') != 'no-filing' {
                print -e $"fabro-work-shim: only the no-filing decision is faked, got '($action)'"
                exit 2
            }
            if (($reason | default '' | str trim) | is-empty) {
                print -e "fabro-work-shim: the decision reason must not be blank"
                exit 1
            }
            let decided = ($logged | update observations ($logged | get -o observations | default [] | each {|o|
                if $o.runId == $wanted_run and $o.seq == $wanted_seq { $o | upsert triage 'reviewed' } else { $o }
            }))
            save-state $p $decided
            {run_id: $wanted_run, seq: $wanted_seq, action: "no_filing", reason: ($reason | str trim), decided_at: (date now | format date "%+"), by_run: ($env.FABRO_RUN_ID? | default null)} | to json --raw | print
        }
        ["observation" "feed"] => {
            # The GlobalObservationList fake (ADR-0044): the state's
            # records in the CLI's --json wire form, filtered by
            # category/triage/run, sorted by seq (recorded = oldest
            # first, the sweep's worklist order), paged. A record without
            # a triage field reads untriaged (the derived state's floor).
            let logged = (enter (arm-spec "observation" "feed") $p $s $argv $stdin_text $provided)
            let filtered = ($logged | get -o observations | default []
                | where {|o| ($category | is-empty) or ($o.category == $category)}
                | where {|o| ($run_id | is-empty) or ($o.runId == $run_id)}
                | where {|o| ($triage | is-empty) or (($o | get -o triage | default 'untriaged') == $triage)}
                | each {|o|
                    {
                        run_id: $o.runId,
                        seq: $o.seq,
                        category: $o.category,
                        text: $o.text,
                        recorded_at: ($o | get -o recorded_at | default null),
                        triage: ($o | get -o triage | default 'untriaged'),
                    }
                })
            let sorted = (if $sort == 'recorded' { $filtered | sort-by seq } else { $filtered | sort-by seq --reverse })
            let page_n = (if ($page | is-empty) { 1 } else { $page | into int })
            let limit_n = (if ($limit | is-empty) { 25 } else { $limit | into int })
            let start = (($page_n - 1) * $limit_n)
            let page_rows = ($sorted | skip $start | take $limit_n)
            {observations: $page_rows, total: ($sorted | length)} | to json --raw | print
        }
        ["automations" "list"] => {
            # The dead-man watch's gear read (ADR-0039 stage F): the
            # fixture's automation rows render verbatim; the schedule
            # trigger's enabled flag is the stall semantics' input (a
            # disabled gear stays silent — the pause is authoritative). The
            # optional skipSkippedMinutesAgo renders the real door's
            # schedule-trigger `skip` record (the newest slot skipped by a
            # declared fire condition) so a smoke can pin an idle gear,
            # and the optional quietCause renders the door's
            # schedule-trigger `quiet_cause` verdict (denkhaus/work#1459)
            # so a smoke can pin the stall-check's verdict-driven arms.
            let logged = (enter (arm-spec "automations" "list") $p $s $argv $stdin_text $provided)
            let rows = ($logged | get -o automations | default [] | each {|a|
                let skip = (if ($a | get -o skipSkippedMinutesAgo | default null) == null {
                    null
                } else {
                    let at = ((date now) - (($a.skipSkippedMinutesAgo) * 1min))
                    {at: ($at | format date "%+"), reason: 'worklist_empty'}
                })
                let trigger = {type: "schedule", id: "schedule", enabled: $a.scheduleEnabled, skip: $skip, quiet_cause: ($a | get -o quietCause | default null)}
                let trigger = (if $skip == null { $trigger | reject skip } else { $trigger })
                {workflow: $a.workflow, triggers: [$trigger]}
            })
            $rows | to json --raw | print
        }
        ["ps" ""] => {
            # The dead-man watch's pass read (stage F): the fixture's runs
            # render in the real `ps -a --json` row shape; start_time
            # derives from startedMinutesAgo so the smoke can pin fresh
            # and stale passes without wall-clock gymnastics. wallMs
            # (work#1752) renders the run's wall time so the split
            # check's candidate bound — terminal at start+wall — is
            # pinnable the same way.
            let logged = (enter (arm-spec "ps" "") $p $s $argv $stdin_text $provided)
            let rows = ($logged | get -o runs | default []
                | where {|r| ($workflow | is-empty) or ($r.workflowSlug == $workflow)}
                | each {|r|
                    let started = ((date now) - (($r | get -o startedMinutesAgo | default 60) * 1min))
                    # The status is the real CLI's wire shape (the RunStatus
                    # object): a `blocked(<reason>)` fixture spelling
                    # renders kind plus blocked_reason, like `ps --json`.
                    let status = (if ($r.status | str starts-with "blocked\(") {
                        {kind: "blocked", blocked_reason: ($r.status | str replace -r '^blocked\(' '' | str replace -r '\)$' '')}
                    } else {
                        {kind: $r.status}
                    })
                    {run_id: $r.runId, workflow_name: $r.workflowSlug, workflow_slug: $r.workflowSlug, status: $status, start_time: ($started | format date "%+"), wall_time_ms: ($r | get -o wallMs | default 0), labels: []}
                })
            $rows | to json --raw | print
        }
        ["inspect" ""] => {
            # The status-split door (work#1752): one run's inspect record.
            # The real CLI prints a ONE-ELEMENT ARRAY; the record here is
            # the split check's projection of the door — the fold status
            # (kind, plus reason when the fixture spells one) beside the
            # engine conclusion (status + timestamp, derived from
            # concludedMinutesAgo). A run without conclusionStatus
            # answers conclusion: null, exactly the real Option's wire
            # shape. Timing/stages/diff stay out: no split-check consumer
            # reads them, and the smokes pin only what consumers read.
            let logged = (enter (arm-spec "inspect" "") $p $s $argv $stdin_text $provided)
            let run_id = ($positional | get -o 0 | default '')
            let r = ($logged | get -o runs | default [] | where {|x| $x.runId == $run_id} | get -o 0 | default null)
            if $r == null {
                print -e $"no run '($run_id)' in the shim state"
                exit 1
            }
            let kind = ($r | get -o status | default 'succeeded')
            let status = (if (($r | get -o statusReason | default '') | is-empty) {
                {kind: $kind}
            } else {
                {kind: $kind, reason: $r.statusReason}
            })
            let conclusion = (if (($r | get -o conclusionStatus | default '') | is-empty) {
                null
            } else {
                let at = ((date now) - (($r | get -o concludedMinutesAgo | default 0) * 1min))
                {status: ($r | get -o conclusionStatus), timestamp: ($at | format date "%+")}
            })
            [{run_id: $r.runId, status: $status, archived: false, conclusion: $conclusion}] | to json --raw | print
        }
        _ => {
            print -e $"fabro-work-shim: unsupported facade/subcommand '($facade) ($sub)'"
            exit 2
        }
    }
}
