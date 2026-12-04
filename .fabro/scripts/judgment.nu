#!/usr/bin/env nu
# judgment.nu — shared Jev (TypeSafe System One) judgment caller (ADR-0022).
#
# Vehicle for session-side judgments in the LOCAL session skills
# (iterate / integrate; skill boundary 2026-09-16: never wired into
# fabro workflow prompts).
#
# A THIN WRAPPER (denkhaus/work#1858): since the CLI owns the judgment
# client (`fabro judgment`, over fabro_llm::judgment) and the log schema
# (fabro_llm::judgment::log_line), this script forwards every call to
# the verb with today's argument shape and prints the verb's record
# verbatim. It carries no endpoint, no model and no HTTP of its own: the
# engine's constants decide (base URL and default model), `--model` and
# `--endpoint` are the escape hatch. The hand-rolled HTTP, parse and log
# code is gone; its golden lines live on as fixtures under
# lib/apps/fabro-cli/tests/it/cmd/fixtures/judgment and pin the verb.
#
# ONE outbound call per invocation. FAIL-OPEN BY CONTRACT (ADR-0022: a
# judgment is advisory): every error path (missing key, timeout, 429/5xx,
# bad JSON, no input) still prints exactly one JSON record with
# degraded=true and exits 0 — a caller can never break because of this
# script.
#
# Usage:
#   nu .fabro/scripts/judgment.nu --request req.json
#   cat req.json | nu .fabro/scripts/judgment.nu --log-file ~/jd.jsonl \
#       --skill integrate --phase commit-triage --subject 'abc1234'
#
# Request shape ({state, questions}; the model is added by the verb —
# callers never hardcode vendor versions):
#   {"state": ..., "questions": {"<id>": {"type":"noul|choice|score", ...}}}
# criteria is an option-id -> description RECORD (never a bare array;
# the endpoint rejects arrays, and the model answers the option ids).
# EVERY question needs a "type" (choice|noul|score|box — the endpoint
# discriminates on it), and a noul question needs criteria OR
# instructions (the endpoint 400s otherwise). Minimal complete example:
#   {"state": "<full wait-what context>",
#    "questions": {
#      "the_fork": {"type": "choice", "question": "...",
#        "criteria": {"opt_a": "<what choosing a means>",
#                     "opt_b": "<...>"}},
#      "appetite": {"type": "noul", "question": "...",
#        "instructions": "<what the risk dimension means>"}}}
#
# Output (stdout, one JSON record): answers + meta
#   {answers, model, latency_ms, cost_usd, status, degraded, error?}
#
# Log: one fabro-judgment-v1 line per call, same fields as the engine
# stream plus session provenance (skill, phase, subject). DEFAULT log
# path (used when --log-file is omitted) is the canonical session log:
#   ~/.local/state/fabro-judgments/<YYYY-MM-DD>.jsonl  (one FILE per day)
# — every caller (iterate/integrate, ad-hoc) lands in the SAME place;
# --log-file exists for overrides only (the engine hook passes
# .fabro/judgments/<run_id>.jsonl).
#
# Credentials: OPENROUTER_API_KEY from the environment ONLY, read by the
# verb the way every engine caller hands it to the client. Never logged,
# never echoed, no fallback file location.
#
# WHICH BINARY: `fabro` on PATH, or the path FABRO_BIN names (the repo's
# lane-script convention) when the installed CLI is older than the tree.
# A CLI without the verb degrades loudly — the record says so, exit 0 —
# instead of silently judging with a second client.

def main (
    --request: path                                  # JSON file with {state, questions}; omit to read stdin
    --model: string = ''                             # escape hatch: a wire model id; default: the engine's judgment model
    --endpoint: string = ''                          # escape hatch (ops seam: proxies, scripted twins); default: the engine's endpoint
    --log-file: string = ''                          # override; default: ~/.local/state/fabro-judgments/<date>.jsonl
    --skill: string = ''                             # provenance: calling skill (integrate, iterate, ...)
    --phase: string = ''                             # provenance: phase inside the skill
    --subject: string = ''                           # provenance: judged object (commit sha, file, seed id)
    --max-time: duration = 30sec                     # outbound call budget
) {
    let bin = ($env.FABRO_BIN? | default 'fabro')
    if not (verb_available $bin) {
        # Fail-open: the judgment is skipped, never the caller.
        let reason = (
            "fabro judgment verb unavailable at '" + $bin
            + "' (fail-open: no judgment; use a CLI that carries the verb, or point FABRO_BIN at one)"
        )
        let record = {
            answers: null
            model: $model
            latency_ms: 0.0
            cost_usd: null
            status: null
            degraded: true
            error: $reason
        }
        $record | to json --raw | print
        return
    }

    mut args = ['judgment']
    if not ($request | is-empty) { $args = ($args | append [--request $request]) }
    if not ($model | is-empty) { $args = ($args | append [--model $model]) }
    if not ($endpoint | is-empty) { $args = ($args | append [--endpoint $endpoint]) }
    if not ($log_file | is-empty) { $args = ($args | append [--log-file $log_file]) }
    if not ($skill | is-empty) { $args = ($args | append [--skill $skill]) }
    if not ($phase | is-empty) { $args = ($args | append [--phase $phase]) }
    if not ($subject | is-empty) { $args = ($args | append [--subject $subject]) }
    if $max_time != 30sec {
        $args = ($args | append [--max-time ($max_time / 1sec | into int)])
    }

    # Forward stdin (the request, when --request is omitted) and the
    # verb's streams; the verb prints one record and exits 0 on every
    # judgment path.
    let res = ($in | run-external $bin ...$args | complete)
    if not ($res.stdout | is-empty) { print -n $res.stdout }
    if not ($res.stderr | is-empty) { print -e -n $res.stderr }
}

def verb_available [bin: string]: nothing -> bool {
    # A binary that does not exist is a CLI without the verb, not an error.
    let probe = (try { run-external $bin 'judgment' '--help' | complete } catch { {exit_code: 1} })
    $probe.exit_code == 0
}
