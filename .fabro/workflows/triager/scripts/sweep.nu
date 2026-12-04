#!/usr/bin/env nu
# The triager sweep (ADR-0044, denkhaus/work#1365): the LLM-free batch
# read over the global observation feed. One command stage walks the
# untriaged records — the painpoints AND the deferred (work#1775:
# postponed follow-on work is triaged beside the friction, ADR-0044's
# one-record-triage-owner stays intact) — oldest first (the backlog
# ages out ahead of the fresh), deduped on the fact head (engine
# retries re-record the first fact; the consumer collapses), capped at
# the batch size — and emits them as packets for the judgment pass
# (the evidence pipe: scripts fetch, the agent judges). Each packet
# carries its record's category; the judgment pass reads it to file
# deferred-born items under the free-form `deferred` topic label.
#
# The feed is the WORKLIST (the ADR-0044 separation): workflow-agnostic
# and state-driven, never a verdict queue — a settled run's records
# stay reachable, and a future record-producing workflow needs no
# verdict semantics to be seen. The feed's untriaged filter never
# matches an ARCHIVED run's records (work#1372: the archive derives a
# terminal triage state at read time), so this sweep skips dead runs
# with no sweep-side rule of its own.
#
# FACT FAILURE DISCIPLINE (the standing rule): a door call that fails
# FAILS THE STAGE — exit non-zero, the engine retries; never absorb a
# failed read.

use ../../../scripts/lib/fact_head.nu [parse-head, head-of]
use ../../../scripts/lib/work_channel.nu [
    server, cli, observation-feed-argv, emit-envelope, title-own-run
]

const CALLER = 'triager-sweep'
# The categories the sweep walks, one feed read each (the feed's
# category param is single-valued — per-category reads keep the door
# shaped, no API change).
const CATEGORIES = ['painpoint' 'deferred']
# One pass works at most this many records PER CATEGORY: the agent pass
# judges serially, and a backlog bigger than this is a drain the next
# ticks continue (the feed is the worklist; nothing is lost).
const BATCH = 20

# Pure: the DISTINCT observations of a feed page — dedupe on the
# machine head (line one): an engine retry of a recording stage
# re-records the first fact, and the consumer collapses (the grilled
# keyed form, the adjudicator fast path's rule verbatim).
def distinct-observations [observations: list<any>]: nothing -> list<any> {
    mut seen = []
    mut kept = []
    for observation in $observations {
        let head = (parse-head $observation.text)
        let key = (if $head != null { head-of $head } else { $observation.text })
        if not ($key in $seen) {
            $seen = ($seen | append $key)
            $kept = ($kept | append $observation)
        }
    }
    $kept
}

# Pure: one category's feed page → the GROUPED packets (work#1912):
# same-shape records share ONE packet, every packet lists its members
# as (run_id, seq) pairs — the judgment pass dispositions per member —
# and each packet carries its category (work#1775: the judgment pass
# files deferred-born items under the `deferred` topic label).
def category-packets [category: string, observations: list<any>]: nothing -> list<any> {
    group-packets $category $observations
}

# The line-one class token a record groups on (work#1912): a machine
# head's fact value (`fact=lane-drained lane=develop` groups as
# lane-drained), a prose first token carrying the `<token>:` convention
# (`parked-conflict: ...` groups as parked-conflict), or null — plain
# prose without a class token never groups (each record its own
# packet). The RECORDING RUN ID is deliberately NOT the key: the flood
# this collapses came from a DIFFERENT recording run per pass; the
# finding's identity is the shape, not the reporter.
def class-token [text: string]: nothing -> any {
    let head = (parse-head $text)
    if $head != null {
        return ($head | get -o fact)
    }
    let first = ($text | lines | get -o 0 | default '')
    let token = ($first | split row ' ' | get -o 0 | default '')
    if ($token =~ '^[a-z][a-z0-9_-]*:$') {
        return ($token | str replace ':' '')
    }
    null
}

# Pure: one category's deduped observations → the grouped packets, in
# first-seen order. Records sharing a class token join the group's
# packet (its summary fields stay the FIRST member's — the oldest, the
# feed's order); unclassed prose passes through as a singleton. Every
# packet carries `members`, so the judgment pass reads one uniform
# shape.
def group-packets [category: string, observations: list<any>]: nothing -> list<any> {
    mut groups = []
    for observation in (distinct-observations $observations) {
        let class = (class-token $observation.text)
        let member = {run_id: $observation.run_id, seq: $observation.seq}
        let packet = {
            run_id: $observation.run_id,
            seq: $observation.seq,
            recorded_at: $observation.recorded_at,
            text: $observation.text,
            category: $category,
            members: [$member],
        }
        if $class == null {
            $groups = ($groups | append {class: null, packet: $packet})
            continue
        }
        let hits = ($groups | enumerate | where {|g| $g.item.class == $class})
        if ($hits | is-empty) {
            $groups = ($groups | append {class: $class, packet: $packet})
        } else {
            let hit = ($hits.0.index)
            $groups = ($groups | enumerate | each {|g|
                if $g.index == $hit {
                    # No update-closure here: nu's update hands the closure
                    # the whole row, not the field's value — the joined
                    # members are computed BEFORE the record rebuild.
                    let joined = ($g.item.packet.members | append $member)
                    let rebuilt = ($g.item.packet | reject members | insert members $joined)
                    {class: $g.item.class, packet: $rebuilt}
                } else {
                    $g.item
                }
            })
        }
    }
    $groups | get packet
}

def main [--smoke]: nothing -> nothing {
    let srv = (server $CALLER)
    # One feed read per category; a failed read FAILS the stage (the
    # fact failure discipline, verbatim).
    let packets = ($CATEGORIES | each {|category|
        let res = (cli $CALLER (observation-feed-argv $srv --category $category --triage 'untriaged' --sort-by 'recorded' --limit $BATCH --page 1))
        if $res.exit_code != 0 {
            print -e $"($CALLER): observation feed read failed: ($res.stderr | str trim | str substring 0..240)"
            exit 1
        }
        let parsed = (try { $res.stdout | from json } catch { null })
        if not ($parsed | describe | str starts-with "record") {
            print -e $"($CALLER): observation feed stdout is not the GlobalObservationList record"
            exit 1
        }
        category-packets $category ($parsed | get -o observations | default [])
    } | flatten)

    # The pass title (#1159 follow-through): the sweep shape lands on
    # the board tile — the operator reads what THIS pass works without
    # opening the run. The breakdown names both categories' shares.
    let breakdown = ($CATEGORIES | each {|category|
        let n = ($packets | where {|packet| $packet.category == $category} | length)
        $"($n) ($category)\(s\)"
    } | str join ', ')
    title-own-run $CALLER $"Triager: ($breakdown) this pass"
    print $"($CALLER): ($breakdown) this pass"
    # Both labels are GRAPH CONTRACT (the workflow.fabro edges match the
    # preferred label byte-for-byte) — never reword them here.
    let label = (if ($packets | is-empty) { "Feed empty" } else { "Painpoints pending triage" })
    emit-envelope $label 'triage' {packets: $packets} $smoke
}
