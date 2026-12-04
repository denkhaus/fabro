#!/usr/bin/env nu
# Judgment-shadow hook (fabro-8e13, ADR-0022 wave 1; fabro-d367 transport
# fix). SHARED by the loop workflows: each workflow.toml carries THIS ONE
# copy — byte-identical — inside its [[run.hooks]] script string (a quoted
# heredoc piped through `nu -c`), never duplicated by hand; the
# judgment-shadow sync battery (battery-runner registry) REDs on drift.
#
# WHY THE HEREDOC TRANSPORT (fabro-d367): the hook is host-side
# (sandbox=false) so OPENROUTER_API_KEY stays in the server env and never
# enters a run sandbox — but a host-side hook runs with `sh -c` and NO
# workspace cwd whenever the run's sandbox does not share the host
# filesystem (the Docker provider, i.e. the packaged server container,
# where the repo's files do not exist at all). A repo-relative
# `nu .fabro/scripts/judgment-shadow.nu` there exits 1 on EVERY stage —
# file not found, before any node filtering — silently, because the hook
# is non-blocking. Carrying the script inside the command is the only
# transport that reaches the server container; the file stays the source
# of truth for it.
#
# Fires on stage_complete. On evidence/reviewer/analyze completion it
# asks ONE judgment over the stage's context_updates (ADR-0022) and
# appends ONE fabro-judgment-v1 line to the run stream. Since
# denkhaus/work#1858 the call and the log line are the CLI verb's
# (`fabro judgment`, over fabro_llm::judgment): this script builds the
# questions and the provenance, hands them to the verb, and carries no
# endpoint or model of its own — the engine's constants decide.
#
# STREAM ANCHOR (fabro-d367): `.fabro/judgments/<run_id>.jsonl` when the
# cwd is a workspace (the file rides the run branch — host-provider and
# dev runs), else `$FABRO_STORAGE_DIR/judgments/<run_id>.jsonl` (the
# packaged server container's persistent volume), else stdout only. With
# no anchor reachable the line still prints, so the attempt is visible.
#
# SHADOW ONLY: no engine decision consumes the stream. Thresholds and
# consumers wait for the evaluation report (ADR-0022 sequencing).
#
# Fail-open on EVERY path (fabro-d367: LOUD fail-open): missing
# key/context, timeout, 4xx/5xx, invalid response, script-internal errors
# — a degraded line records the attempt wherever an anchor exists, a
# one-line status always prints to stdout, and the exit code is ALWAYS 0
# so a non-blocking hook never reports a silent code-1 'executed' again.
# The engine hook timeout remains the outer bound (a kill = skip, no
# line).
#
# Secrets: OPENROUTER_API_KEY comes from the server process env only
# (server-secrets-strategy); it never enters a run sandbox or a prompt.
#
# TRANSPORT CONTRACT (fabro-091b): the four workflow.toml hook entries
# declare this file in `files` and run it by path
# (`nu "$FABRO_HOOK_ASSETS/.fabro/scripts/judgment-shadow.nu"`); the
# bundler carries it in the closure and the server stages it host-side.
# No embedding constraints remain. The explicit call at the bottom (not
# `def main`) is kept so the same bytes run identically as a script file
# (nu auto-calls only `main`) and through `nu -c` (which auto-calls
# nothing).
#
# THE FALLBACK (denkhaus/work#1858): the verb reaches a deployment only
# with the release that carries it, while this script rides the workflow
# closure of whatever checkout starts the run. Until the denkhaus line
# has such a release, a CLI that answers `fabro judgment --help` with a
# failure sends the hook down its own HTTP path (`legacy_call`), which
# writes the same line. The sync battery pins both roads; delete the
# fallback, and this paragraph, once the pinned CLI knows the verb.

const JUDGED_NODES = [evidence reviewer analyze]
const ENDPOINT_DEFAULT = "https://openrouter.ai/api/v1/systemone"
# The call budget handed to the verb: under the hook's 15s engine timeout.
const CALL_BUDGET_SECS = "12"

# Where this call's line lands: the workspace stream when the cwd is a
# checkout, the server storage volume otherwise. null = stdout only.
def stream_path [run_id: string] {
    if ($run_id | is-empty) { return null }
    if ('.fabro' | path type) == 'dir' {
        return $".fabro/judgments/($run_id).jsonl"
    }
    let storage = ($env.FABRO_STORAGE_DIR? | default '')
    if ($storage | is-empty) { return null }
    $"($storage | str trim -r -c '/')/judgments/($run_id).jsonl"
}

def append_line [path: string, entry: record]: nothing -> nothing {
    let dir = ($path | path dirname)
    if ($dir != '.') { mkdir $dir }
    $"($entry | to json -r)\n" | save --append $path
}

# The 1-based visit number of this node in the run: the lines already in
# the stream, plus one.
def next_visit [file: any, run_id: string] {
    if ($run_id | is-empty) { return 0 }
    if $file == null { return 1 }
    if not ($file | path exists) { return 1 }
    ((open --raw $file | lines | compact | length) + 1)
}

# Whether the CLI the hook resolves knows the judgment verb.
def verb_available [bin: string]: nothing -> bool {
    # A binary that does not exist is a CLI without the verb, not an error.
    let probe = (try { run-external $bin 'judgment' '--help' | complete } catch { {exit_code: 1} })
    $probe.exit_code == 0
}

# The hand the verb takes: the request on stdin, provenance and the
# stream anchor as flags, the endpoint override as a flag. Prints the
# status line from the verb's record. Fail-open.
def judge_with_verb [bin: string, endpoint: string, file: any, run_id: string, node: string, visit: int, request: string] {
    let args = (
        ['judgment' '--run-id' $run_id '--node' $node '--visit' ($visit | into string)
         '--endpoint' $endpoint '--max-time' $CALL_BUDGET_SECS]
        | append (if $file == null { ['--log-file' '-'] } else { ['--log-file' $file] })
    )
    let res = ($request | run-external $bin ...$args | complete)
    let record = ($res.stdout | str trim | from json)
    if $record.degraded {
        print $"judgment-shadow: degraded \(call: ($record.error | default '' | str substring 0..120))"
    } else if $file == null {
        # No anchor reachable: keep the attempt visible on stdout —
        # never a silent exit, never an unanchored write.
        print $"judgment-shadow: no stream anchor — ($record | to json -r)"
    } else {
        print $"judgment-shadow: ($node) recorded \(degraded: null)"
    }
}

# The fallback road for a CLI without the verb (see THE FALLBACK above):
# today's HTTP call and log line, unchanged in behaviour.
def legacy_call [endpoint: string, key: string, run_id: string, node: string, updates: any, questions: any] {
    let started = (date now)
    if ($key | is-empty) {
        return {degraded: 'no_key'}
    }
    try {
        let response = (
            http post
                --headers {Authorization: $"Bearer ($key)"}
                --content-type application/json
                $endpoint
                {
                    model: 'jev-latest'
                    state: {run_id: $run_id, node: $node, context_updates: $updates}
                    questions: $questions
                }
        )
        # nu hands back a parsed record for JSON responses and a
        # plain string otherwise; normalize before cell-path access.
        let response = (
            if ($response | describe | str starts-with 'string') {
                $response | from json
            } else {
                $response
            }
        )
        let latency = ((date now) - $started)
        {
            answers: ($response.answers? | default null)
            latency_ms: ($latency / 1ms | into int)
            # OpenRouter's System One response reports usage.cost
            # (the typesafe.ai surface called it cost_usd).
            cost_usd: ($response.usage?.cost? | default null)
        }
    } catch {|err| {degraded: ($err.msg | str substring 0..120)}}
}

def judgment_shadow_hook []: nothing -> nothing {
    let ctx_path = ($env.FABRO_HOOK_CONTEXT? | default '')
    if ($ctx_path | is-empty) {
        print 'judgment-shadow: no FABRO_HOOK_CONTEXT — skipped'
        return
    }
    # fabro-d367: an unreadable/invalid context file must degrade, not
    # exit 1 (the original silent every-stage failure class).
    let ctx = (
        try { open $ctx_path } catch {|err|
            print $"judgment-shadow: degraded (context_open: ($err.msg | str substring 0..120))"
            return
        }
    )
    # A non-JSON context file opens as a plain string; only a record can
    # carry the fields this hook filters on.
    if not (($ctx | describe) | str starts-with 'record') {
        print 'judgment-shadow: degraded (context_open: context is not a record)'
        return
    }
    if (($ctx.event? | default '') != 'stage_complete') { return }
    let node = ($ctx.node_id? | default '')
    if not ($node in $JUDGED_NODES) { return }
    let run_id = ($ctx.run_id? | default '')
    let key = ($env.OPENROUTER_API_KEY? | default '')
    let updates = ($ctx.context_updates? | default {})

    # Question shapes follow the System One API (same schema on both
    # surfaces; OpenRouter reference: Submit a System One request):
    # a map of typed questions; choice questions carry the options as a
    # criteria map (option id -> meaning).
    let verdict = {
        type: 'choice'
        instructions: 'Adjudicate the reviewed change as a whole: does the evidence support the verdict the reviewer reached?'
        criteria: {
            approved: 'The change satisfies its spec; approve.'
            changes_requested: 'The change has gaps; changes are requested.'
            verification_blocked: 'The evidence is insufficient to judge.'
        }
    }
    let residue = (
        $updates.anomaly_files?
        | default []
        | each {|f| {
            $"residue:($f)": {
                type: 'choice'
                instructions: $"A file changed by the diff is not named by the seed spec. Why is `($f)` in the diff?"
                criteria: {
                    residue: 'Direct leftover of the implementation approach.'
                    adjacent_repair: 'Necessary repair adjacent to the spec.'
                    scope_creep: 'Beyond the spec; should be its own seed.'
                    harmless_churn: 'Cosmetic or mechanical churn.'
                }
            }
        } }
        | reduce -f {} {|it, acc| $acc | merge $it }
    )
    let questions = ($residue | merge {verdict_pre_screen: $verdict})

    # Ops seam: an explicit endpoint override (self-hosted proxies,
    # scripted twin tests); the production default stays the engine's.
    let endpoint = ($env.JUDGMENT_SHADOW_ENDPOINT? | default $ENDPOINT_DEFAULT)
    let file = (stream_path $run_id)
    let visit = (next_visit $file $run_id)

    # The verb road: the CLI the hook resolves (FABRO_BIN when a lane
    # script points at a shim, else `fabro` on PATH) knows the verb.
    let bin = ($env.FABRO_BIN? | default 'fabro')
    if (verb_available $bin) {
        let request = (
            {state: {run_id: $run_id, node: $node, context_updates: $updates}, questions: $questions}
            | to json -r
        )
        try {
            judge_with_verb $bin $endpoint $file $run_id $node $visit $request
        } catch {|err|
            print $"judgment-shadow: degraded \(verb: ($err.msg | str substring 0..120))"
        }
        return
    }

    # The fallback road: the line is assembled here, as before.
    let line = (legacy_call $endpoint $key $run_id $node $updates $questions)
    let entry = {
        schema: 'fabro-judgment-v1'
        run_id: $run_id
        node: $node
        visit: $visit
        ts: (date now | format date '%+')
        model: 'jev-latest'
        questions_hash: ($questions | to json -r | hash sha256)
        answers: ($line.answers? | default null)
        latency_ms: ($line.latency_ms? | default null)
        cost_usd: ($line.cost_usd? | default null)
        degraded: ($line.degraded? | default null)
    }
    if $file == null {
        # No anchor reachable: keep the attempt visible on stdout —
        # never a silent exit, never an unanchored write.
        print $"judgment-shadow: no stream anchor — ($entry | to json -r)"
        return
    }
    # fabro-d367: the append itself is guarded too — a read-only anchor
    # degrades loudly instead of exiting 1.
    try {
        append_line $file $entry
        print $"judgment-shadow: ($node) recorded \(degraded: ($entry.degraded? | default 'null'))"
    } catch {|err|
        print $"judgment-shadow: degraded (append: ($err.msg | str substring 0..120))"
    }
}

judgment_shadow_hook
