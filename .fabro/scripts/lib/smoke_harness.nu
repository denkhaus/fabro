#!/usr/bin/env nu
# The smoke harness (denkhaus/work#1109): the per-facade shim state
# fixtures, the run-shaped temp git repo builder, the fail-log marker
# gate, and the real-parser argv pin driver existed as ~200 embedded
# lines in closeout-smoke.nu; every stage-D/G smoke (the adjudicator
# fast path first) needs the same machinery. This module owns it; no
# smoke re-implements the shapes.
#
# The fail gate: nu 0.115 catches `exit` inside `try` (e2e arms live in
# one), so a bare exit-1 fail would print FAIL and still end green —
# the battery reads exit codes. Every fail lands in a marker file whose
# path rides the environment (a def cannot close over a runtime `let`);
# the closing gate turns any recorded fail into a real non-zero exit.

# The fail-log path for THIS smoke, from the environment marker.
# `start-fail-log` returns the path; the CALLER binds it into the
# environment at its own top level (nu scopes env changes inside defs —
# a def's load-env never reaches the caller).
export def fail-log-path []: nothing -> string {
    $env.SMOKE_FAIL_LOG? | default ''
}

# Create the fail-log marker file and return its path. Call ONCE, at
# the script's top level, and bind the result into the environment:
#   load-env {SMOKE_FAIL_LOG: (start-fail-log 'my-smoke')}
# (nu scopes env changes inside defs; the top-level load-env persists.)
export def start-fail-log [prefix: string]: nothing -> string {
    mktemp -t $"($prefix)-fails.XXXXXX"
}

# Record one failure: print it and append it to the marker file, then
# exit 1 (the battery's read is the marker, not the exit — see above).
export def fail [what: string]: nothing -> nothing {
    print -e $"smoke: FAIL — ($what)"
    $"($what)\n" | save --append (fail-log-path)
    exit 1
}

# End the fail gate: any recorded fail turns into a real non-zero exit;
# a clean (or absent) marker file is removed. Call ONCE, after every
# arm.
export def end-fail-gate []: nothing -> nothing {
    let log = (fail-log-path)
    if ($log | is-empty) { return }
    if ((try { open --raw $log } catch { '' }) | str trim | is-not-empty) {
        exit 1
    }
    rm -f $log
}

# The env record pointing a lane script at the shim: FABRO_BIN fakes the
# binary, FABRO_SERVER names a dead transport (the shim never dials it),
# FABRO_WORK_SHIM_STATE names the state file.
export def shim-env [shim: string, state: string]: nothing -> record {
    {FABRO_BIN: $shim, FABRO_SERVER: "http://127.0.0.1:1", FABRO_WORK_SHIM_STATE: $state}
}

# --- The residual boilerplate extraction (#1131, the sprint-78
# architecture gate): four blocks the smokes re-grew 4-6 copies each
# after the #1109 state/git/fail-gate extraction. This module resolves
# them relative to ITSELF — a smoke names its script and state, never
# counts `../` levels or re-resolves the real binary.

# The work-channel shim next to this module (.fabro/scripts/). Kills
# the up-level counting every smoke re-derived. A const (path self only
# exists at parse time).
export const SHIM = (path self | path dirname | path join '..' 'fabro-work-shim.nu')

# Drive one shim-backed script end to end and return the
# complete-wrapped record: shim env, optional FABRO_RUN_ID (the
# observation-record smoke arms), optional stdin (the closeout/evidence
# packet arms), optional extra args. The caller asserts the record.
export def drive [script: string, state: string, args: list<string> = [], run_id: string = '', stdin_text: string = '']: nothing -> any {
    # Run identity is HERMETIC: an ambient FABRO_RUN_ID (the engine binds
    # the identity quartet into every command-stage shell, so smokes run
    # inside a run always carry one) is hidden first; the explicit
    # run_id argument is the only source. A drive with no run_id tests
    # the script's missing-identity refusal, not the caller's env.
    let extra = (if ($run_id | is-empty) { {} } else { {FABRO_RUN_ID: $run_id} })
    do {
        with-env (shim-env $SHIM $state) {
            hide-env FABRO_RUN_ID --ignore-errors
            with-env $extra {
                $stdin_text | ^nu $script ...$args
            }
        }
    } | complete
}

# The routing-envelope extraction a command-stage smoke needs after a
# drive: the last stdout line that parses as JSON. The 4th re-grown
# copy (work#1906's settle smoke, after fast-path/reconcile/closing-pass)
# triggered the extraction — a new smoke uses this instead of restating
# the try/lines/compact/where/last/from json chain; the older smokes
# migrate opportunistically when they next change.
export def drive-envelope [script: string, state: string, args: list<string> = [], run_id: string = '', stdin_text: string = '']: nothing -> any {
    let res = (drive $script $state $args $run_id $stdin_text)
    let envelope = (if $res.exit_code == 0 {
        try { $res.stdout | lines | compact | where {|l| $l | str starts-with '{'} | last | from json } catch { null }
    } else {
        null
    })
    {exit_code: $res.exit_code, stderr: $res.stderr, envelope: $envelope}
}

# The negative arm five smokes re-state verbatim: with FABRO_SERVER
# hidden (the ambient shell may carry it — the arm must test the
# ABSENCE), the script must refuse at the channel guard, exit 1.
export def refuses-missing-server [script: string, state: string, args: list<string> = [], stdin_text: string = '']: nothing -> nothing {
    let run = (do {
        with-env {FABRO_BIN: $SHIM, FABRO_WORK_SHIM_STATE: $state} {
            # --ignore-errors: the ABSENCE is the tested shape (nu 0.117's
            # hide-env errors on a missing variable, and a clean shell
            # carries no FABRO_SERVER — the drive's FABRO_RUN_ID hide
            # below uses the same flag for the same reason).
            hide-env FABRO_SERVER --ignore-errors
            $stdin_text | ^nu $script ...$args
        }
    } | complete)
    if $run.exit_code != 1 {
        fail $"a missing FABRO_SERVER must be refused loudly (exit 1) for ($script): exit ($run.exit_code)"
    }
}

# The tree CLI every argv pin drives (the closeout-smoke resolution):
# target/debug/fabro beside this repo, else the PATH fabro. (path self
# is parse-time — the path rides a const.)
const TREE_BIN = (path self | path dirname | path join '..' '..' '..' 'target' 'debug' 'fabro')
export def tree-bin []: nothing -> string {
    if ($TREE_BIN | path exists) { $TREE_BIN } else { which fabro | get 0.path }
}

# Pin a list of argv shapes against the REAL clap parser on a dead
# server (the shim is position-blind — only the real parser catches a
# grammar drift). Resolves the binary once for the whole list; the
# dead-server string is the caller's (its shapes embed it). Prints the
# shared ok line.
export def pin-argvs [dead: string, shapes: list<list<string>>]: nothing -> nothing {
    let bin = (tree-bin)
    for shape in $shapes {
        pin-argv $bin $dead $shape
    }
    print 'ok: every outbound argv parses against the real CLI grammar'
}

# Write one full shim state (the caller owns the shape; fresh-work-state
# is the common one-item starting point).
export def write-shim-state [path: string, state: record]: nothing -> nothing {
    $state | to json --raw | save -f $path
}

# The one-open-item shim state the closeout-class smokes start from.
export def fresh-work-state [path: string, title: string]: nothing -> nothing {
    write-shim-state $path {items: [
        {itemKey: "denkhaus/work#1", title: $title, body: "the item body", state: "open", labels: []}
    ], claims: [], nextKey: 8001, log: []}
}

# A temp git repo shaped like a RUN checkout: branch fabro/run/<run_id>,
# an initial commit, then a checkpoint commit whose subject carries the
# run-id marker (run-base anchors on it) and whose diff carries
# `impl_text`. Returns the repo path; every git call is explicit about
# its directory (no cd side effect) and the caller owns cd/cleanup (the
# `finally` idiom).
export def run-shaped-repo [run_id: string, impl_text: string]: nothing -> string {
    let repo = (mktemp -d -t smoke-run-repo.XXXXXX)
    git -C $repo init -q -b $"fabro/run/($run_id)" .
    git -C $repo config user.email smoke@localhost
    git -C $repo config user.name smoke-harness
    echo initial | save -f ($repo | path join base.txt)
    git -C $repo add base.txt
    git -C $repo commit -qm "initial"
    $impl_text | save -f ($repo | path join impl.txt)
    git -C $repo add impl.txt
    git -C $repo commit -qm $"fabro\(($run_id)\): the fixture implementing checkpoint"
    $repo
}

# Drive one CLI argv against a dead server and fail when the output
# names a clap parse error: the shim is position-blind (nu binds
# declared flags wherever they appear), so only the REAL parser can pin
# an argv grammar ('unexpected argument' is a parse error, everything
# else is the expected transport failure).
export def pin-argv [bin: string, dead_server: string, shape: list<string>]: nothing -> nothing {
    let run = (do { ^$bin ...$shape } | complete)
    let combined = ($run.stdout + $run.stderr)
    if ($combined | str contains 'unexpected argument') {
        fail $"an argv drifted out of the real parser's grammar: ($shape | str join ' ') — ($combined | str substring 0..240)"
    }
    if ($combined | str contains 'unrecognized subcommand') {
        fail $"the binary predates a verb — build the tree CLI \(cargo build -p fabro-cli\) or fix PATH: ($combined | str substring 0..240)"
    }
}
