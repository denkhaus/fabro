#!/usr/bin/env nu
# The filing-lane contract pin (denkhaus/work#2154): a follow-on whose
# fix surface is OUTSIDE this repository, or that waits on a deploy or
# a live observation, must be filed with NO lane and the `ops` topic
# label — never into `lane:develop`. The specimen was denkhaus/work#2033
# (fabro-tofu work, deploy-conditioned, filed into develop): every
# develop run that met it claimed and released it, one wasted lap per
# encounter.
#
# The rule is prompt prose plus a door parameter (the lane is named in
# `fabro_work_create`'s `lane`, validated server-side), so the PIN is a
# pure file assertion over every text that states the rule, in the way
# triage-contract-smoke.nu pins the triage prompt. No tracker, no git,
# no live server, no cargo.
#
#   nu .fabro/workflows/triager/scripts/filing-lane-smoke.nu
#
# Contract (each needle is the rule's own wording, drift-checked):
#   1. the triager prompt names the rule and the class (outside this
#      repository / deploy or a live observation), the route (omit
#      `lane`, carry `ops`) and the cost it avoids;
#   2. the develop prompts carry the same route: PROJECT_FACTS (one
#      place per workflow), the deferred record's fix-surface duty in
#      the shared observations include, and the planner's ENVELOPE arm;
#   3. the label standard (docs/agents/triage-labels.md) states it;
#   4. parity with the doors — the create tool's description teaches
#      the omitted `lane` (fabro-tool common.rs) and the create door
#      resolves the parameter (fabro-server items.rs). A prompt that
#      names a parameter the door dropped fails here.
const SCRIPTS_DIR = (path self | path dirname)
const ROOT = ($SCRIPTS_DIR | path join '../../../..')
const TRIAGE = ($SCRIPTS_DIR | path join '../prompts/triage.md')
const DEVELOP_PROMPTS = ($ROOT | path join '.fabro/workflows/develop/prompts')
const LABELS_DOC = ($ROOT | path join 'docs/agents/triage-labels.md')
const TOOL_COMMON = ($ROOT | path join 'lib/components/fabro-tool/src/common.rs')
const SERVER_DOOR = ($ROOT | path join 'lib/apps/fabro-server/src/server/handler/work/items.rs')

# One row per contract arm: {file, needle, why}. Needles are the
# minimal distinctive substrings — a rewrite in other words passes only
# if every load-bearing claim stays present.
def contract-arms []: nothing -> list<any> {
    [
        {file: $TRIAGE, needle: 'FIX SURFACE, never where the finding was recorded', why: 'the rule is named: the surface decides, not the recording run'}
        {file: $TRIAGE, needle: "NO lane — omit `lane` and carry the free-form `ops` topic label", why: 'the route for out-of-repo and deploy-conditioned demand'}
        {file: $TRIAGE, needle: 'outside this repository (another repository, an external tool, infrastructure)', why: 'the out-of-repo class is defined'}
        {file: $TRIAGE, needle: 'waits on a deploy or a live observation', why: 'the deploy-conditioned class is defined'}
        {file: $TRIAGE, needle: 'never default to a lane', why: 'an unclear surface is read, not defaulted'}
        {file: $TRIAGE, needle: "name it in the `lane` parameter, never as a hand-spelled `labels` entry", why: 'the lane rides the validated parameter'}
        {file: ($DEVELOP_PROMPTS | path join 'project-facts.md'), needle: "belongs UNLANED with the `ops` topic label", why: 'develop states the same route in its one facts block'}
        {file: ($DEVELOP_PROMPTS | path join 'observations.md'), needle: 'NAME its fix surface', why: 'a deferred record says where the work lands, so the triager can route it'}
        {file: ($DEVELOP_PROMPTS | path join 'planner.md'), needle: 'another repository, or a deploy or live observation it waits on, release it as a misroute', why: 'the planner treats such an item as a misroute'}
        {file: $LABELS_DOC, needle: "UNLANED with the `ops` topic label", why: 'the label standard carries the route'}
    ]
}

# The prompts are hard-wrapped, so needles may straddle line breaks:
# collapse every whitespace run to one space before matching.
def collapse []: string -> string {
    str replace --all --regex '\s+' ' '
}

def main []: nothing -> nothing {
    mut failed = false
    for arm in (contract-arms) {
        let text = (open --raw $arm.file | collapse)
        if not ($text | str contains $arm.needle) {
            let why = $arm.why
            let needle = $arm.needle
            let name = ($arm.file | path basename)
            print -e $"filing-lane-smoke: ($name) lost its contract arm — ($needle) \($why\)"
            $failed = true
        }
    }
    # Door parity. The Rust sources wrap lines with backslash
    # continuations: unwrap them before collapsing.
    let tool = (open --raw $TOOL_COMMON
        | str replace --all --regex '\\\n\s*' ''
        | collapse)
    if not ($tool | str contains "OMIT `lane` to file into NO lane") {
        print -e "filing-lane-smoke: the create tool description lost its no-lane teaching (fabro-tool common.rs)"
        $failed = true
    }
    let door = (open --raw $SERVER_DOOR | collapse)
    if not ($door | str contains 'request.lane.as_deref()') {
        print -e "filing-lane-smoke: the create door no longer resolves a `lane` parameter (fabro-server items.rs)"
        $failed = true
    }
    # The prompt must not teach the retired form: a lane hand-spelled in
    # the labels array was the only route before the parameter existed.
    # (Backtick-free needle: nushell reads a backtick inside a
    # single-quoted string as a delimiter.)
    let triage = (open --raw $TRIAGE | collapse)
    if ($triage | str contains 'lane:develop"') {
        print -e 'filing-lane-smoke: the triage prompt hand-spells a lane label again — the lane rides the `lane` parameter'
        $failed = true
    }
    if $failed {
        error make {msg: 'filing-lane-smoke: the out-of-repo filing route drifted between the prompts and the create door (denkhaus/work#2154)'}
    }
    print "filing-lane-smoke: ok — out-of-repo and deploy-conditioned follow-ons file UNLANED with the `ops` label: named in the triage prompt, PROJECT_FACTS, the shared observations include and the label standard; the create tool and door carry the lane parameter (work#2154)"
}
