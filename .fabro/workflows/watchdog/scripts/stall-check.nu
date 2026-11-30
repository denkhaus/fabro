#!/usr/bin/env nu
# The dead-man stall check (ADR-0039 stage F, denkhaus/work#1107; grilled
# 2026-11-05): every ENABLED scheduler gear must have COMPLETED a pass
# within 3x its tick interval — or, failing that, the scheduler must have
# SERVED its newest slot and skipped it on the gear's own declared fire
# condition (the automation row's skip record): an honestly idle gear is
# healthy, a gear that went silent is not. A gear whose automation is
# disabled (or absent) stays SILENT — the user's pause is authoritative
# and never overridden. An enabled gear with neither a completed pass
# nor a fresh skip in its window is a STALL: this script exits non-zero,
# the watchdog run fails, and the Slack lifecycle notification carries
# the alarm to the operator.
#
# The stall windows derive from the grilled cron shapes (epic #1107
# stage-F design): adjudicator */15 -> 45m, merger 10,40 -> 90m,
# develop 20,50 -> 90m. K=3 consecutive ticks without a completed pass.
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
    server, cli, title-own-run, automations-list-argv, ps-argv
]
use ../../../scripts/lib/terminal_status.nu [is-terminal-kind]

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

# The gears and their stall windows (3x the tick interval, K=3).
const GEARS = [
    [workflow interval_minutes window_minutes];
    [adjudicator 15 45]
    [triager 15 45]
    [merger 30 90]
    [develop 30 90]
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

# Whether the workflow's gear automation has its SCHEDULE trigger
# enabled. Absent automation = not enabled (the pre-window posture: the
# gears go live at the fork.30 cutover, stage G).
def schedule-enabled [rows: list<any>, workflow: string]: nothing -> bool {
    let row = ($rows | where {|r| ($r | get -o workflow | default '') == $workflow} | get -o 0 | default null)
    if $row == null { return false }
    let schedule = ($row | get -o triggers | default [] | where {|t| ($t | get -o type | default '') == 'schedule'} | get -o 0 | default null)
    if $schedule == null { return false }
    ($schedule | get -o enabled | default false)
}

# The age (minutes) of the workflow's newest TERMINAL run — its last
# completed pass. null when the workflow has none. HARD on transport
# failure. A pass that started within the window but still runs does
# not count: only a COMPLETED pass proves the gear works.
def last-pass-age-minutes [workflow: string]: nothing -> any {
    let srv = (server $CALLER)
    # The ps door through the registry builder (work#1150): --all widens
    # past this watchdog's own runs, the workflow filter is server-side.
    let res = (cli $CALLER (ps-argv $srv --all --workflow $workflow))
    if $res.exit_code != 0 {
        set-title $"Watchdog: door failure — ps for ($workflow): ($res.stderr | str trim | str substring 0..48)"
        print -e $"($CALLER): ps failed for ($workflow): ($res.stderr | str trim | str substring 0..240)"
        exit 1
    }
    let runs = (try { $res.stdout | from json } catch {
        set-title $"Watchdog: door failure — ps for ($workflow) printed no JSON"
        print -e $"($CALLER): ps printed no JSON for ($workflow): ($res.stdout | str trim | str substring 0..240)"
        exit 1
    })
    let terminal = ($runs | where {|r|
        # The one terminal vocabulary (work#1446): the shared predicate —
        # succeeded/failed/human_needed/dead, both canceled spellings
        # accepted (the engine emits none of the canceled kinds).
        is-terminal-kind ($r | get -o status | get -o kind | default '')
    })
    let newest = ($terminal | sort-by start_time --reverse | get -o 0 | default null)
    if $newest == null { return null }
    let started = ($newest | get -o start_time | default '' | into datetime)
    (((date now) - $started) / 1min | into int)
}

# The workflow's newest recorded slot skip and its age (minutes), or null
# when its schedule trigger carries no readable skip record. The scheduler
# writes the record when a slot is skipped by the workflow's OWN declared
# fire condition (the engine names no workflow; the reason is the
# engine's, not this script's) and refreshes or clears it at every slot.
# A record the script cannot read counts as no record — the doubt falls
# to the alarm, never to silence.
def skip-age-minutes [rows: list<any>, workflow: string]: nothing -> any {
    let schedule = ($rows
        | where {|r| ($r | get -o workflow | default '') == $workflow}
        | get -o 0 | default null
        | get -o triggers | default []
        | where {|t| ($t | get -o type | default '') == 'schedule'}
        | get -o 0 | default null)
    let skip = ($schedule | get -o skip | default null)
    if $skip == null { return null }
    let at = ($skip | get -o at | default null)
    if $at == null { return null }
    let skipped = (try { $at | into datetime } catch { return null })
    {reason: ($skip | get -o reason | default 'unknown'), age: (((date now) - $skipped) / 1min | into int)}
}

def main []: nothing -> nothing {
    let rows = (automation-rows)
    mut stalls = []
    mut healthy = []
    for gear in $GEARS {
        let enabled = (schedule-enabled $rows $gear.workflow)
        if not $enabled {
            # The pause is authoritative: a disabled gear never alarms,
            # even with work waiting (grilled stall semantics).
            print $"($CALLER): ($gear.workflow): automation disabled — silent, the pause is authoritative"
            continue
        }
        let age = (last-pass-age-minutes $gear.workflow)
        if $age != null and $age <= $gear.window_minutes {
            $healthy = ($healthy | append $"($gear.workflow)\(($age)min\)")
            continue
        }
        # No completed pass in the window: a pass is only one proof of
        # life. A slot the scheduler SERVED and skipped on the workflow's
        # declared fire condition is the other — the gear is idle, not
        # stalled. The record must be fresh (inside the same window):
        # the scheduler refreshes or clears it at every slot, so a stale
        # record means the scheduler went quiet after one skip.
        let skip = (skip-age-minutes $rows $gear.workflow)
        if $skip != null and $skip.age <= $gear.window_minutes {
            $healthy = ($healthy | append $"($gear.workflow)\(idle: slot skipped ($skip.age)min ago, ($skip.reason)\)")
            continue
        }
        if $age == null {
            $stalls = ($stalls | append {gear: $gear.workflow, detail: 'enabled but NEVER completed a pass, and no slot skip on record'})
        } else {
            $stalls = ($stalls | append {gear: $gear.workflow, detail: $"last completed pass ($age)min ago, window ($gear.window_minutes)min, no fresh slot skip"})
        }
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
