#!/usr/bin/env nu
# The triage prompt's contract pin (denkhaus/work#2121, the loop-load
# family — work#1912's sibling): the manage door's idempotent
# `already_linked` echo is TERMINAL. The live treadmill: a triager pass
# re-issued the same link_existing decision six more times on one
# already-disposed record, each write returning the echo — pure burn,
# no data damage. The rule itself is prompt prose (an LLM stage
# judgment, ADR-0052: the engine never knows it), so the PIN is a pure
# file assertion over the prompt text, the adjudicate-contract-smoke
# pattern (work#2022): deleting or drifting the rule's load-bearing
# sentences fails this battery. No tracker, no git, no live server.
#
#   nu .fabro/workflows/triager/scripts/triage-contract-smoke.nu
#
# Contract (each needle is the rule's own wording, drift-checked):
#   1. the rule is NAMED — 'The `already_linked` echo is terminal'
#      heading, citing the door's response marker verbatim;
#   2. the SUCCESS arm — the echo means the record is disposed; advance
#      to the next packet;
#   3. the ONE-generation arm — spend ONE generation, never re-verify,
#      never re-issue the decision;
#   4. the journal arm — one triage note per disposed record;
#   5. the discipline echo — an already_linked answer is neither
#      friction nor a re-queue: the next packet is the only move.

const SCRIPTS_DIR = (path self | path dirname)
const PROMPT = ($SCRIPTS_DIR | path join '../prompts/triage.md')

# One needle per contract arm: {needle: the prompt's own wording, why:
# the sentence that must not drift}. Kept as the minimal distinctive
# substrings — a rewrite that keeps the rule in other words still
# passes only if every load-bearing claim stays present.
def contract-arms []: nothing -> list<any> {
    [
        {
            needle: 'The `already_linked` echo is terminal',
            why: 'the rule is named and findable in the prompt'
        }
        {
            needle: 'a SUCCESS — the record is disposed; advance to the next packet',
            why: 'the success arm: the echo means disposed, not failed'
        }
        {
            needle: 'spend ONE generation on an already-linked record',
            why: 'the one-generation arm: never re-verify, never re-issue'
        }
        {
            needle: 'one triage note per disposed record',
            why: 'the journal arm: one note, one journal line'
        }
        {
            needle: 'the next packet is the only move',
            why: 'the discipline arm: an already_linked answer is not a re-queue'
        }
    ]
}

def main []: nothing -> nothing {
    # The prompt is hard-wrapped, so needles may straddle line breaks:
    # collapse every whitespace run to one space before matching.
    let text = (open --raw $PROMPT | str replace --all --regex '\s+' ' ')
    mut failed = false
    for arm in (contract-arms) {
        if not ($text | str contains $arm.needle) {
            print -e $"triage-contract-smoke: prompt lost its contract arm — ($arm.needle) ($arm.why)"
            $failed = true
        }
    }
    if $failed {
        error make {msg: 'triage-contract-smoke: the triage prompt no longer carries the already_linked-is-terminal rule (denkhaus/work#2121)'}
    }
    print 'triage-contract-smoke: ok — the already_linked echo stays terminal in the triage prompt: named, success-not-failure, one generation, one note per disposed record, next packet the only move (work#2121)'
}
