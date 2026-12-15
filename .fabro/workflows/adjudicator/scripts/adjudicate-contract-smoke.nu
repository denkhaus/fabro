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
# work#2176 (ADR-0061 decision 5) reshapes the contract to RECOMMENDATION
# MODE, and the arms follow it: the role statement (the agent judges
# content; it never writes the verdict), the structured proposal surface
# (output.recommendation) and its required evidence fields, the route to
# the dispose stage, the blocked review's per-criterion verify duty with
# its verified proposal grammar, the already-landed settle rule
# (merge=verified, NEVER a repeated parked — work#2165), the content-only
# refusal rule (work#2171), and the pinned-facet re-contract rule
# (work#2022). The verdict-write disciplines (the mark grant, the close
# arm) left the prompt WITH the authorship — their absence is pinned by
# the fork test (fork_adjudicator_blocked_review.rs), the behavioral rule
# arms by dispose-smoke.nu.
#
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
            needle: 'You judge content; you do not write the verdict.'
            why: 'the recommendation role, stated honestly (work#2176)'
        }
        {
            needle: 'output.recommendation'
            why: 'the structured proposal travels in the key the dispose stage reads (work#2176)'
        }
        {
            needle: 'Recommendation ready'
            why: 'every response routes the proposal to the dispose stage (work#2176)'
        }
        {
            needle: 'criteria'
            why: 'the proposal cites the criteria it checked — the dispose rule reads them (work#2176)'
        }
        {
            needle: 'tree_checks'
            why: 'a verified proposal carries the per-criterion tree evidence (work#2176)'
        }
        {
            needle: 'source: "packet"'
            why: 'the packet summary alone never carries a refusal (work#2176)'
        }
        {
            needle: 'The pinned-facet re-contract rule'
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
            needle: 'settle verdict you propose is `merge=verified`, NEVER a repeated `parked`',
            why: 'the already-landed settle rule: the re-entry settles, it never re-parks (work#2165)'
        }
        {
            needle: 're-parking an already-landed packet re-serves it every lap forever',
            why: 'the loop consequence that names the settle as the only agent-side exit (work#2165)'
        }
        {
            needle: 'a refusal NEVER reasons from',
            why: 'the content-only refusal rule: the mechanical no-PR shape belongs to the plane, never the agent (work#2171)'
        }
        {
            needle: 'Verify per criterion, against the tree',
            why: 'the blocked review verifies the already-landed evidence itself (work#1968)'
        }
        {
            needle: 'parked-fork:'
            why: 'the park proposal must carry the operator question on the lap (work#1906, work#2176)'
        }
        {
            needle: 'recommend: <run> <field>=<value> because',
            why: 'the recommendation note grammar — the evidence record the lap reads (work#2176)'
        }
        {
            needle: 'starts with `landed-evidence:` followed by THE ITEM KEY',
            why: 'the in-lap landed-evidence note grammar — the second verified evidence source the dispose stage accepts beside the planner note (work#2213)'
        }
        {
            needle: 'starts with `fact=blob-review-evidence` followed by THE ITEM KEY',
            why: 'the blob-diff review evidence note grammar — the landed-evidence spelling for a patch that exists only as checkpoint blobs (the PR-less verified class)'
        }
        {
            needle: "pull the FULL patch through the run's blob pages — `fabro_run_diffs`",
            why: 'the blob-pages instruction names its discovery door — the executable path the grant admits (denkhaus/work#2326); without the tool the instruction was unexecutable (run 01M9XQW5M2JP)'
        }
        {
            needle: "`fabro_blob` pages a reference's content by `offset` and `limit`",
            why: 'the blob-pages instruction names the paging door — the patch content arrives as blob references and fabro_blob reads them (denkhaus/work#2326)'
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
    # The authorship is GONE: the prompt must not command the write
    # tools the toolbox no longer grants (the fork test pins the
    # toolbox side; this pin holds the prompt side).
    for gone in ['fabro_run_mark' 'fabro_work_close'] {
        if ($text | str contains $gone) {
            print -e $"adjudicate-contract-smoke: prompt still names \($gone\) — the verdict write and the close left the agent with the authorship (work#2176)"
            $failed = true
        }
    }
    if $failed {
        error make {msg: 'adjudicate-contract-smoke: the adjudicate prompt no longer carries the recommendation contract (denkhaus/work#2176) or the pinned-facet re-contract rule (denkhaus/work#2022)'}
    }
    print 'adjudicate-contract-smoke: ok — the recommendation contract stays in the adjudicate prompt: the role statement, the output.recommendation proposal, the Recommendation-ready route, the cited criteria and tree checks, the blocked review per criterion, the already-landed settle rule (merge=verified, never a repeated parked), the content-only refusal rule, the pinned-facet re-contract rule; and the verdict write plus the close stay out of the prompt (work#2176)'
}
