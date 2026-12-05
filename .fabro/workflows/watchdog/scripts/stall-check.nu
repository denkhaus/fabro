#!/usr/bin/env nu
# The dead-man stall check (ADR-0039 stage F, denkhaus/work#1107; grilled
# 2026-11-05): every ENABLED scheduler gear must have a healthy
# quiet-cause verdict — a completed pass or a fresh skip inside the
# tick window — or, failing that, a KNOWN cause for its quiet (the
# provider-window hold, a tripped breaker, a recorded error). The
# verdict is the server-side quiet-cause door's (denkhaus/work#1459):
# this script reads it from the automations list door instead of
# re-deriving its own stall windows from the cron shapes — the
# tick-window (3x the tick interval) is the door's parameter, not a
# table here. A gear whose automation is disabled (or absent) stays
# SILENT — the user's pause is authoritative and never overridden. An
# enabled gear whose verdict is `drift_lag` (the silent stall: no
# success, no attempt, no fresh skip within the window) is a STALL:
# this script exits non-zero, the watchdog run fails, and the Slack
# lifecycle notification carries the alarm to the operator.
#
# FACT FAILURE DISCIPLINE: a door read that fails FAILS THE STAGE — for
# the watchdog a failed read IS alarm-worthy (the server unreachable
# from the run sandbox is itself a stall signal).
#
# META-STALL (grilled: list visibility): nothing here watches the
# watchdog itself. Its automation row (last fire, last error) and
# `fabro ps -a --workflow watchdog` make a dead watchdog visible on the
# operator's manual glance.

use ../../../scripts/lib/work_channel.nu [
    server, cli, title-own-run, automations-list-argv
]

const CALLER = 'watchdog-stall-check'

# Title THIS run with the sweep outcome through the shared advisory
# wrapper (work_channel::title-own-run — the #1159 follow-through for
# pass workflows): healthy, stall, or door failure all land on the
# board tile; a broken door titles the run instead of dying nameless
# (#1165 — twenty green runs carried the auth failure only in their
# failure string).
def set-title [title: string]: nothing -> nothing {
    title-own-run $CALLER $title
}

# The gears this project watches (the WATCH LIST only — the stall
# windows live in the quiet-cause door's parameter, never here).
const GEARS = [
    [workflow];
    [adjudicator]
    [triager]
    [merger]
    [develop]
]

# The automation rows of the project (the gear automations live on the
# same server; name shape `<workflow>@fabro`). HARD on transport
# failure.
def automation-rows []: nothing -> list<any> {
    let srv = (server $CALLER)
    # The automations door through the registry builder (work#1150) —
    # the retired inline literal is pinned in lane-commons-fixtures.nu.
    let res = (cli $CALLER (automations-list-argv $srv))
    if $res.exit_code != 0 {
        set-title $"Watchdog: door failure — automations list: ($res.stderr | str trim | str substring 0..48)"
        print -e $"($CALLER): automations list failed: ($res.stderr | str trim | str substring 0..240)"
        exit 1
    }
    try { $res.stdout | from json } catch {
        set-title "Watchdog: door failure — automations list printed no JSON"
        print -e $"($CALLER): automations list printed no JSON: ($res.stdout | str trim | str substring 0..240)"
        exit 1
    }
}

# The workflow's schedule trigger row, or null when the automation is
# absent or carries no schedule trigger.
def schedule-trigger [rows: list<any>, workflow: string]: nothing -> any {
    ($rows
        | where {|r| ($r | get -o workflow | default '') == $workflow}
        | get -o 0 | default null
        | get -o triggers | default []
        | where {|t| ($t | get -o type | default '') == 'schedule'}
        | get -o 0 | default null)
}

# The gear's quiet-cause verdict as the door stamped it on the schedule
# trigger (`quiet_cause`): null when the line is not quiet, the cause
# name otherwise.
def quiet-cause [schedule: any]: nothing -> any {
    if $schedule == null { return null }
    ($schedule | get -o quiet_cause | default null)
}

def main []: nothing -> nothing {
    let rows = (automation-rows)
    mut stalls = []
    mut healthy = []
    for gear in $GEARS {
        let schedule = (schedule-trigger $rows $gear.workflow)
        if $schedule == null or (not ($schedule | get -o enabled | default false)) {
            # The pause is authoritative: a disabled gear never alarms,
            # even with work waiting (grilled stall semantics).
            print $"($CALLER): ($gear.workflow): automation disabled — silent, the pause is authoritative"
            continue
        }
        let cause = (quiet-cause $schedule)
        if $cause == 'drift_lag' {
            # THE SILENT STALL: no success, no attempt and no fresh skip
            # within the tick window, and no known cause for the quiet —
            # the verdict the watchdog alarms on.
            $stalls = ($stalls | append {
                gear: $gear.workflow,
                detail: $"quiet-cause verdict drift_lag — no completed pass, no fresh skip, no known cause within the tick window"
            })
            continue
        }
        # Healthy, or quiet with a known cause (a completed pass, an
        # idle skip, a provider-window hold, a breaker pause, a recorded
        # error) — never a stall.
        $healthy = ($healthy | append $"($gear.workflow)\(($cause | default 'ok'))")
    }
    if ($stalls | is-empty) {
        if ($healthy | is-empty) {
            set-title "Watchdog: no enabled gears — the pause is authoritative, silence is health"
        } else {
            set-title $"Watchdog: all enabled gears healthy — ($healthy | str join ', ')"
        }
        print $"($CALLER): all enabled gears healthy: ($healthy | str join ', ')"
        print 'preferred_label: "All gears healthy"'
        return
    }
    # THE ALARM: exit non-zero, name every stalled gear. The run fails;
    # the Slack lifecycle notification pings the operator.
    set-title $"Watchdog STALL: ($stalls | each {|s| $"($s.gear): ($s.detail)"} | str join '; ')"
    print -e $"($CALLER): GEAR STALL — the dead-man watch alarms:"
    for stall in $stalls {
        print -e $"($CALLER):   ($stall.gear): ($stall.detail)"
    }
    exit 1
}
