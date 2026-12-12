#!/usr/bin/env nu
# The adjudicate prompt's contract pin (denkhaus/work#2022, the work#1538
# incident): the pinned-facet re-contract rule is the adjudicator's merge
# verdict contract — a product change that reds a contract a FACETS row
# pins is refused without the facet's re-contract in the same merge. The
# rule itself is prompt prose (an LLM stage judgment, ADR-0052: the
# engine never knows it), so the PIN is a pure file assertion over the
# prompt text: deleting or drifting the rule's load-bearing sentences
# fails this battery, exactly the way graph-contract-smoke pins the
# develop graph's literals. No tracker, no git, no live server.
#
#   nu .fabro/workflows/adjudicator/scripts/adjudicate-contract-smoke.nu
#
# Contract (each needle is the rule's own wording, drift-checked):
#   1. the rule is NAMED — 'The pinned-facet re-contract rule' heading;
#   2. the extension arm — the workflow-asset bench-surface rule
#      extends to engine changes that move a pinned facet;
#   3. the refusal arm — the verdict is merge=refused naming the
#      missing re-contract;
#   4. the verified arm — an already-landed change that reds a pinned
#      facet without its re-contract is NOT confirmed.
# work#2165 adds the settle rule's arms: an already-landed packet
# settles merge=verified, NEVER a repeated parked (the loop the agent's
# re-park produced), and the blocked review states the rule over its
# packets.
# The closing-when proof guard's own pin (the RED-first bench waiter)
# lives in closing-pass-smoke.nu — this battery owns the merge-verdict
# half of the item only.

const SCRIPTS_DIR = (path self | path dirname)
const PROMPT = ($SCRIPTS_DIR | path join '../prompts/adjudicate.md')

# One needle per contract arm: {needle: the prompt's own wording, why:
# the sentence that must not drift}. Kept as the minimal distinctive
# substrings — a rewrite that keeps the rule in other words still
# passes only if every load-bearing claim stays present.
def contract-arms []: nothing -> list<any> {
    [
        {
            needle: 'The pinned-facet re-contract rule',
            why: 'the rule is named and findable in the prompt'
        }
        {
            needle: 'extends to engine changes that move a pinned facet',
            why: 'the workflow-asset bench-surface rule covers engine changes'
        }
        {
            needle: 'the verdict is `merge=refused` naming the missing re-contract',
            why: 'the refusal arm: no re-contract in the same merge, no enable'
        }
        {
            needle: 'without its re-contract is NOT confirmed',
            why: 'the verified arm: an already-landed red facet is not confirmed'
        }
        {
            needle: 'settle verdict is `merge=verified`, NEVER a repeated `parked`',
            why: 'the already-landed settle rule: the re-entry settles, it never re-parks (work#2165)'
        }
        {
            needle: 're-parking an already-landed packet re-serves it every lap forever',
            why: 'the loop consequence that names the settle as the only agent-side exit (work#2165)'
        }
        {
            needle: 'settles `merge=verified`, NOT `parked`',
            why: 'the blocked review states the settle rule over its packets (work#2165)'
        }
        {
            needle: 'a refusal NEVER reasons from',
            why: 'the content-only refusal rule: the mechanical no-PR shape belongs to the plane, never the agent (work#2171)'
        }
        {
            needle: 'refused with `verdict_settled`',
            why: 'the verdict door settled answer is named in the prompt (work#2171)'
        }
        {
            needle: 'never retry the mark, never re-mark with a different verdict',
            why: 'the settled answer ends the mark - the retry-loop is forbidden (work#2171)'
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
            print -e $"adjudicate-contract-smoke: prompt lost its contract arm — ($arm.needle) \($arm.why\)"
            $failed = true
        }
    }
    if $failed {
        error make {msg: 'adjudicate-contract-smoke: the adjudicate prompt no longer carries the pinned-facet re-contract rule (denkhaus/work#2022)'}
    }
    print 'adjudicate-contract-smoke: ok — the pinned-facet re-contract rule stays in the adjudicate prompt: named, engine-extended, refused without the same-merge re-contract, verified arm unconfirmed without it (work#2022); the already-landed settle rule stays: merge=verified, never a repeated parked (work#2165); the content-only refusal rule and the verdict-door settled answer stay (work#2171)'
}
