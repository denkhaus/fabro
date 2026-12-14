#!/usr/bin/env nu
# The triage prompt's already_linked contract pin (denkhaus/work#2121,
# the loop-load family — work#1912's sibling): the manage door's
# idempotent `already_linked` echo must be taught as TERMINAL — a live
# triager pass re-issued the same link_existing decision six times on
# one already-disposed record because the echo read as inconclusive
# (pure burn, no data damage). The rule itself is prompt prose (an LLM
# stage judgment, ADR-0052: the engine never knows it), so the PIN is a
# pure file assertion over the prompt text, exactly the way
# adjudicate-contract-smoke.nu pins the adjudicate prompt, plus a
# parity arm against the door's marker source. No tracker, no git, no
# live server, no cargo.
#
#   nu .fabro/workflows/triager/scripts/triage-contract-smoke.nu
#
# Contract (each needle is the rule's own wording, drift-checked):
#   1. the rule is NAMED — 'The already_linked echo is terminal';
#   2. the door's decisive marker is quoted VERBATIM — 'idempotent
#      success: the record is already disposed' (the parity arm holds
#      the prompt and the door to the same marker string);
#   3. the one-generation pin — 'Spend ONE generation' (pinned: not N);
#   4. the advance arm — never re-verify the record, never re-issue.
const SCRIPTS_DIR = (path self | path dirname)
const PROMPT = ($SCRIPTS_DIR | path join '../prompts/triage.md')
# The door's marker source: the response the server actually returns
# for an already-linked pair (work#2121's fix direction b — the marker
# the prompt quotes verbatim).
const DOOR = ($SCRIPTS_DIR | path join '../../../../lib/apps/fabro-server/src/server/handler/orchestration.rs')
# The manage tool's own description (the triage agent reads the
# teaching at call time, not only in the prompt — the belt-and-
# suspenders arm the run 01M9GSSWGBMGCZ0QPNJEKN3Z09 added).
const TOOL_COMMON = ($SCRIPTS_DIR | path join '../../../../lib/components/fabro-tool/src/common.rs')
# The create door (denkhaus/work#2204): the prompt's claim that
# fabro_work_create files its decisions AND links must hold against the
# door's own source — the decision write rides the create beside the
# link rows (FILED_DECISION, the one wire-name owner).
const CREATE_DOOR = ($SCRIPTS_DIR | path join '../../../../lib/apps/fabro-server/src/server/handler/work/items.rs')
const MARKER = 'already_linked — idempotent success: the record is already disposed, never re-issue this link'

# One needle per contract arm: {needle: the prompt's own wording, why:
# the sentence that must not drift}. Kept as the minimal distinctive
# substrings — a rewrite that keeps the rule in other words still
# passes only if every load-bearing claim stays present.
def contract-arms []: nothing -> list<any> {
    [
        {
            needle: 'The already_linked echo is terminal',
            why: 'the rule is named and findable in the prompt'
        }
        {
            needle: 'idempotent success: the record is already disposed',
            why: 'the door marker is quoted verbatim'
        }
        {
            needle: 'Spend ONE generation',
            why: 'the one-generation pin: the echo costs one generation, not N'
        }
        {
            needle: 'never re-verify the record',
            why: 'the advance arm: no re-decide, no re-issue'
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

# The prompt is hard-wrapped, so needles may straddle line breaks:
# collapse every whitespace run to one space before matching.
def collapse []: string -> string {
    str replace --all --regex '\s+' ' '
}

def main []: nothing -> nothing {
    let text = (open --raw $PROMPT | collapse)
    mut failed = false
    for arm in (contract-arms) {
        if not ($text | str contains $arm.needle) {
            print -e $"triage-contract-smoke: prompt lost its contract arm — ($arm.needle) \($arm.why\)"
            $failed = true
        }
    }
    # Parity arm: the prompt's verbatim marker must stay the marker the
    # DOOR actually returns — a drift between the two re-opens the
    # re-deciding loop the rule closes. The Rust source wraps lines with
    # backslash continuations: unwrap them before collapsing.
    let door = (open --raw $DOOR
        | str replace --all --regex '\\\n\s*' ''
        | collapse)
    if not ($door | str contains $MARKER) {
        print -e 'triage-contract-smoke: the manage door no longer returns the decisive marker the prompt quotes'
        $failed = true
    }
    # Tool-description arm: the manage tool's description carries the
    # same teaching at call time — the marker echo is a SUCCESS, the
    # record disposed, never a re-verify cue. Same backslash-continuation
    # unwrap as the door's Rust source.
    let tool = (open --raw $TOOL_COMMON
        | str replace --all --regex '\\\n\s*' ''
        | collapse)
    if not ($tool | str contains 'answers the marker `already_linked` in the reason') {
        print -e 'triage-contract-smoke: the manage tool description lost its marker teaching (fabro-tool common.rs)'
        $failed = true
    }
    # Create-door arm (denkhaus/work#2204): the prompt claims
    # `fabro_work_create file their decisions and links` — the parity
    # pin holds the door to that sentence. The create door's source must
    # carry the decision write beside its link write (the FILED_DECISION
    # const is the one owner of the `filed` wire name); a create that
    # links without deciding re-opens the provenance gap the item
    # closed. Same backslash-continuation unwrap as the door arms above.
    let create_door = (open --raw $CREATE_DOOR
        | str replace --all --regex '\\\n\s*' ''
        | collapse)
    if not ($create_door | str contains 'observation_triage::FILED_DECISION') {
        print -e 'triage-contract-smoke: the create door lost its filed-decision write — the prompt claims fabro_work_create files decisions AND links (denkhaus/work#2204)'
        $failed = true
    }
    if not ($text | str contains 'fabro_work_create file') {
        print -e 'triage-contract-smoke: the prompt lost its create-door filing claim (the decisions-and-links sentence)'
        $failed = true
    }
    if $failed {
        error make {msg: 'triage-contract-smoke: the triager prompt no longer teaches the already_linked echo as terminal (denkhaus/work#2121)'}
    }
    print 'triage-contract-smoke: ok — the already_linked echo stays terminal in the triage prompt: named, marker quoted verbatim against the door, one generation, advance without re-verify (work#2121); the create door files its decision beside its link (work#2204)'
}
