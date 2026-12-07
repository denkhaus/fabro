#!/usr/bin/env nu
# Salvage sweep (fabro-f312, user directive 2026-09-30): never let the work
# of a failed run vanish silently. For every TERMINAL run in the window the
# sweep detects stranded noteworthy work - a failed or green-lie run (any
# stage failed while the run read succeeded) whose stage diffs carry real
# changes - and files ONE salvage-pointer seed citing the run, the dump
# export command and the affected seed. Deterministic script first: the
# consumer prompt keeps only the call + verdict routing.
#
# Verdicts (one line per run): salvage:none | salvage:filed <seed-id> |
# salvage:pointer-exists | sweep:skip:<reason>. Exit 0 always - the verdict
# routing is the caller's business.

const ANALYSIS = 'salvage-analysis.nu'
source $ANALYSIS
use lib/terminal_status.nu [is-terminal-kind]

def main [
  --server: string = 'https://mirtuell.net'  # the production line
  --since: duration = 24hr                    # the sweep window
  --max-runs: int = 25                        # cap dumps per sweep
  --dry-run                                   # report verdicts, file nothing
] {
  let cutoff = ((date now) - $since | format date '%Y-%m-%dT%H:%M:%S')
  let runs = (do { ^fabro ps -a --json --server $server } | complete)
  if $runs.exit_code != 0 {
    print -e $"salvage-sweep: fabro ps failed — ($runs.stderr | str substring 0..160)"
    exit 1
  }
  let terminal = ($runs.stdout | from json | where {|r|
    # The one terminal vocabulary (work#1446): the shared predicate —
    # a parked human_needed run is terminal, its stranded work is as
    # salvageable as a failed run's.
    is-terminal-kind ($r.status?.kind? | default 'unknown')
  } | where {|r| ($r.start_time? | default '') >= $cutoff } | first $max_runs)
  for run in $terminal {
    let dump_dir = (mktemp -d)
    let export = (do { ^fabro dump --output $dump_dir --server $server $run.run_id } | complete)
    if $export.exit_code != 0 {
      print $"sweep:skip:dump-failed ($run.run_id)"
      continue
    }
    let analysis = (analyze-dump $dump_dir)
    if not $analysis.candidate {
      print $"salvage:none ($run.run_id)"
      continue
    }
    if not $analysis.noteworthy {
      print $"salvage:none ($run.run_id) — no noteworthy work"
      continue
    }
    # Known-pointer check through the tracker: the facade's text search
    # reaches closed items too, so an already-filed pointer (open OR
    # closed) suppresses a re-file (cutover stage 5, denkhaus/work#988).
    let known = (do { ^fabro work --server $server list --project fabro --query $run.run_id --json --limit 5 } | complete)
    if ($known.exit_code == 0 and ($known.stdout | str contains $run.run_id)) {
      print $"salvage:pointer-exists ($run.run_id)"
      continue
    }
    if $dry_run {
      print $"salvage:would-file ($run.run_id) — affected ($analysis.affected_item), ($analysis.changed) changed lines, ($analysis.new_files) new files, ($analysis.work_filings) work-item tool filings"
      continue
    }
    let goal_short = ($run.goal? | default '' | str substring 0..90)
    let today = (date now | format date '%Y-%m-%d')
    let body = ('SALVAGE POINTER (fabro-f312 sweep, ' + $today + '): terminal run ' + $run.run_id + ' — ' + $goal_short + ' — carries noteworthy stranded work (' + ($analysis.changed | into string) + ' changed lines, ' + ($analysis.new_files | into string) + ' new files, ' + ($analysis.work_filings | into string) + ' work-item tool filings); affected item: ' + $analysis.affected_item + '. Export: FABRO_SERVER=' + $server + ' fabro dump --output <dir> ' + $run.run_id + '. Review the stage diffs, land the work via PR citing the run, then close this pointer.')
    let title = ('salvage: run ' + $run.run_id + ' carries noteworthy stranded work')
    # The mandatory filing flags (work#2026): the CLI refuses a create
    # without --priority and --type — a salvage pointer is a task.
    let filed = (do { $body | ^fabro work --server $server create --project fabro --title $title --body-file - --label salvage --label revision --priority 2 --type task --json } | complete)
    if ($filed.exit_code != 0) {
      print -e $"salvage-sweep: work create failed for ($run.run_id) — ($filed.stderr | str substring 0..120)"
      print $"sweep:skip:file-failed ($run.run_id)"
      continue
    }
    print $"salvage:filed ($run.run_id)"
  }
  print 'salvage-sweep: done'
}
