#!/usr/bin/env nu
# The status-split check (denkhaus/work#1752, the family-level detector
# — ADR-0039 stage F's second rule): a STATUS SPLIT is a terminal run
# whose engine conclusion (`conclusion.status`, what the engine's
# executor concluded) and fold verdict (the projection fold's run
# status kind) DISAGREE. The naming incident (run
# 01M8J7ARNM933J51MMYP6962JG, 2026-11-29) sat unnoticed for hours: the
# engine finished green, the fold classified red (`soft_stop`), nothing
# mechanical watched the divergence. The family runs both directions —
# engine green / fold red (#822, #845) and engine red / fold green
# (#1586, plain-succeeded over a deadlock route) — so BOTH alarm here.
#
# The rule: every run whose conclusion timestamp falls inside the scan
# window THIS workflow declares in its workflow.toml
# (`[watchdog.split_scan] window_minutes` — runs terminal since the
# last pass, two hourly ticks wide so one skipped pass never loses a
# split) is inspected through the run channel and compared. The
# candidate bound comes from the ps door: a terminal run's end is
# start_time + wall_time_ms, so only runs ending inside the window are
# inspected — the door set stays bounded (tens per pass, not the whole
# store). The conclusion timestamp from the inspect record is the
# authoritative window test.
#
# COMPARABILITY (the declared family): the fold side carries polarity
# for `succeeded` (green) and `failed` (red); the conclusion side for
# `succeeded` and `partially_succeeded` (green — StageOutcome's own
# is_successful) and `failed` (red). A fold of `human_needed` or `dead`
# is a routing/infrastructure outcome with no engine counterpart
# polarity, and a conclusion of `skipped` or absent likewise — a run
# missing one half is never a split (nothing to disagree). Only
# comparable pairs with OPPOSED polarity alarm.
#
# The alarm is the run's OWN failure: this script exits non-zero, the
# watchdog run fails AT the split_check stage (on_failure="exit"), and
# the Slack lifecycle notification carries it to the operator.
#
# FACT FAILURE DISCIPLINE: a door read that fails FAILS THE STAGE — for
# the watchdog a failed read IS alarm-worthy (the server unreachable
# from the run sandbox is itself a signal). A missing scan-window
# declaration fails closed the same way: a windowless scan must not
# silently shrink to nothing.

use ../../../scripts/lib/work_channel.nu [
    server, cli, title-own-run, ps-argv, inspect-argv
]

const CALLER = 'watchdog-status-split-check'

# THIS workflow's own definition declares the scan window (no
# engine-side table, no workflow-name keying — ADR-0052); the script
# reads it from the workflow.toml beside this file.
const SCRIPTS_DIR = (path self | path dirname)

# Title THIS run with the sweep outcome through the shared advisory
# wrapper (the #1159 follow-through for pass workflows): healthy,
# split, or door failure all land on the board tile; a broken door
# titles the run instead of dying nameless (#1165).
def set-title [title: string]: nothing -> nothing {
    title-own-run $CALLER $title
}

# The scan window in minutes, from the workflow declaration. Fail
# closed when the declaration is missing: silence here would mean an
# unbounded or empty scan, and neither is the declared rule.
def scan-window []: nothing -> int {
    let manifest = ($SCRIPTS_DIR | path join '..' 'workflow.toml')
    let minutes = (
        open $manifest
        | get -o watchdog | default {}
        | get -o split_scan | default {}
        | get -o window_minutes | default null
    )
    if $minutes == null or ($minutes <= 0) {
        set-title "Watchdog: no split-scan window declared — [watchdog.split_scan] window_minutes is missing in workflow.toml"
        print -e $"($CALLER): no scan window: [watchdog.split_scan] window_minutes is not declared \(or not positive\) in ($manifest) — fail closed, never scan silently"
        exit 1
    }
    $minutes
}

# The ps door's terminal rows (every run, all workflows, JSON). HARD on
# transport failure and on non-JSON output — a broken ps door is
# itself alarm-worthy (stall-check's discipline).
def ps-rows []: nothing -> list<any> {
    let res = (cli $CALLER (ps-argv (server $CALLER) --all))
    if $res.exit_code != 0 {
        set-title $"Watchdog: door failure — ps: ($res.stderr | str trim | str substring 0..48)"
        print -e $"($CALLER): ps failed: ($res.stderr | str trim | str substring 0..240)"
        exit 1
    }
    try { $res.stdout | from json } catch {
        set-title "Watchdog: door failure — ps printed no JSON"
        print -e $"($CALLER): ps printed no JSON: ($res.stdout | str trim | str substring 0..240)"
        exit 1
    }
}

# The inspect door's record for one run: a one-element array whose
# record carries the fold status (`status.kind`) beside the engine
# conclusion (`conclusion` — null when the run never concluded). HARD
# on failure: a run the ps door named but inspect cannot read is a
# broken door, not a silent skip.
def inspect-record [run_id: string]: nothing -> any {
    let res = (cli $CALLER (inspect-argv (server $CALLER) $run_id))
    if $res.exit_code != 0 {
        set-title $"Watchdog: door failure — inspect: ($res.stderr | str trim | str substring 0..48)"
        print -e $"($CALLER): inspect ($run_id) failed: ($res.stderr | str trim | str substring 0..240)"
        exit 1
    }
    let parsed = (try { $res.stdout | from json } catch { null })
    # The door prints a one-element array; a parsed list renders as
    # `list<...>` OR `table<...>` depending on the payload's shape —
    # both spellings are the array answer, everything else is not.
    let parsed_kind = (if $parsed == null { '' } else { $parsed | describe })
    let parsed_is_array = ((($parsed_kind | str starts-with 'list') or ($parsed_kind | str starts-with 'table')))
    if ($parsed == null) or (not $parsed_is_array) or ($parsed | is-empty) {
        set-title "Watchdog: door failure — inspect printed no record"
        print -e $"($CALLER): inspect ($run_id) printed no one-element array: ($res.stdout | str trim | str substring 0..240)"
        exit 1
    }
    ($parsed | get 0)
}

# A run's effective terminal time off the ps row: start_time plus
# wall_time_ms (the conclusion's total once the run ended — the end
# time the ps door does not carry as a field). Unknown or unparsable
# shapes answer null: such a row never enters the candidate set
# (conservative, the terminal-vocabulary posture).
def terminal-at [row: record]: nothing -> any {
    let start = ($row | get -o start_time | default '')
    let wall = ($row | get -o wall_time_ms | default 0)
    if ($start | is-empty) { return null }
    let start_at = (try { $start | into datetime } catch { null })
    if $start_at == null { return null }
    ($start_at + (($wall | default 0) * 1ms))
}

# The fold side's polarity: green for `succeeded`, red for `failed`,
# none for every other kind (human_needed and dead are routing
# outcomes without an engine counterpart polarity — see the header).
def fold-polarity [kind: string]: nothing -> string {
    if $kind == 'succeeded' { 'green' } else if $kind == 'failed' { 'red' } else { '' }
}

# The conclusion side's polarity: green for the two successful
# StageOutcome spellings, red for `failed`, none for `skipped` or an
# absent conclusion.
def conclusion-polarity [status: string]: nothing -> string {
    if $status == 'succeeded' or $status == 'partially_succeeded' { 'green' } else if $status == 'failed' { 'red' } else { '' }
}

def main []: nothing -> nothing {
    let window_minutes = (scan-window)
    let cutoff = ((date now) - ($window_minutes * 1min))
    let rows = (ps-rows)
    # Candidates: terminal rows whose fold kind carries polarity and
    # whose effective end (start + wall) falls inside the window — the
    # bounded inspect set. The conclusion timestamp is re-checked per
    # record below (authoritative).
    let candidates = ($rows | where {|r|
        let kind = ($r | get -o status | default {} | get -o kind | default '')
        let ended = (terminal-at $r)
        ((fold-polarity $kind) != '') and ($ended != null) and ($ended >= $cutoff)
    })
    mut splits = []
    mut checked = 0
    for r in $candidates {
        let record = (inspect-record $r.run_id)
        let fold_kind = ($record | get -o status | default {} | get -o kind | default '')
        let conclusion = ($record | get -o conclusion | default null)
        let conclusion_status = (if $conclusion == null { '' } else { $conclusion | get -o status | default '' })
        let fold = (fold-polarity $fold_kind)
        let engine = (conclusion-polarity $conclusion_status)
        if $fold == '' or $engine == '' { continue }
        # The authoritative window test: the conclusion's own
        # timestamp, not the ps row's derived end.
        let at = ($conclusion | get -o timestamp | default '')
        if ($at | is-empty) { continue }
        let concluded_at = (try { $at | into datetime } catch { null })
        if $concluded_at == null or ($concluded_at < $cutoff) { continue }
        $checked = ($checked + 1)
        if $fold != $engine {
            $splits = ($splits | append {
                run: $r.run_id,
                fold: $fold_kind,
                conclusion: $conclusion_status,
            })
        }
    }
    if ($splits | is-empty) {
        set-title $"Watchdog: no status splits — ($checked) comparable terminal run\(s\) in the last ($window_minutes) minutes agree"
        print $"($CALLER): no status splits: ($checked) comparable terminal run\(s\) inside the ($window_minutes)-minute window agree \(conclusion vs fold\)"
        print 'preferred_label: "No status splits"'
        return
    }
    # THE ALARM: exit non-zero, name every split with both halves. The
    # run fails; the Slack lifecycle notification pings the operator.
    set-title $"Watchdog STATUS SPLIT: ($splits | each {|s| $"($s.run): conclusion ($s.conclusion) vs fold ($s.fold)"} | str join '; ')"
    print -e $"($CALLER): STATUS SPLIT — the engine conclusion and the fold verdict disagree:"
    for split in $splits {
        print -e $"($CALLER):   ($split.run): conclusion \(($split.conclusion)\) vs fold \(($split.fold)\) — the naming incident's class, work#1752"
    }
    exit 1
}
