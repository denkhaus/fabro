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
    print 'adjudicate-contract-smoke: ok — the pinned-facet re-contract rule stays in the adjudicate prompt: named, engine-extended, refused without the same-merge re-contract, verified arm unconfirmed without it (work#2022)'
}
