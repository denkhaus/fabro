#!/usr/bin/env nu
# Graph-contract smoke (fabro-83df / fabro-92e2, 2026-09-19; rewritten for
# the ADR-0032 phase-3 topology): pins the develop graph's deterministic
# contracts. Pure file assertions, no tracker, no git — the same
# reporter-smoke pattern (checked into the repo, wired into
# scripts/qualitygate.nu's loop-asset tier via .fabro/scripts/battery-runner.nu).
#
#   nu .fabro/workflows/develop/scripts/graph-contract-smoke.nu
#
# Contract:
#   1. planner node carries NO goal_gate — deterministic guard bypasses
#      made gated runs die; routing owns the flow.
#   2. NO preflight -> exit edge — the preflight is report-only
#      (fabro-83df); a landed-but-open item is adjudicated by roles,
#      never a script exit.
#   3. NO retired nodes: tracker_guard, claim_check, gatebounce must not
#      reappear (ADR-0032 phase 3 — host scripts cannot read the server-
#      side tracker; their arms folded into the planner tools and the
#      post-claim preflight). The channel-capable lane_check is the
#      sanctioned resurrection (work#1144): a command stage reading the
#      lane through the run channel — the capability the host script
#      lacked.
#   4. start -> env_guard -> planner wiring: the placement guard is
#      first and start has NO second outgoing edge (fabro-2357). The
#      lane_check node is TEMPORARILY REVERTED (work#1156); the graph
#      pins the reverted shape and the node returns with the fix.
#      The guard node carries on_failure="exit" (work#1277): the
#      default `route` policy let a red guard take its unconditional
#      edge into the planner (sprint-85 misfire, run killed manually);
#      `exit` ends the run failed AT the guard instead.
#   5. The claim-contract chain: planner -> preflight ("Seed claimed"),
#      preflight reading the granted-item packet on stdin
#      (stdin_source="current_item_json", script line carries
#      --work-item), preflight -> implementer ("Preflight done"), and the
#      outcome=failed bounce back to the planner (fabro-c42f class).
#   6. planner -> exit ("Tracker empty") EXISTS — the drained-queue
#      exit is the planner's own since the tracker guard retired and the
#      one legitimately successful PR-less finish. The already-landed
#      verdict PARKS (work#1419): planner -> already_landed_park
#      ("Already landed"), and the park node's sole unconditional
#      x.kind="deadlock" exit — see 6b. The failed-planner route ends
#      RED through its own hop (work#1865): planner ->
#      planner_failed_exit (outcome=failed) with the sole unconditional
#      x.kind="soft" exit — see 6c. The two no-code-change laps PARK
#      (work#1994) — see 6d: "Verification-only" through the
#      already-landed park (never evidence: an empty diff there was the
#      no-op soft exit), and "Stale basis" through its own
#      stale_basis_park hop (the old plain exit finished green PR-less
#      and the claim released every lap).
#   7. The work-item tool grants: the planner's x.fabro_tools names
#      fabro_work_next (the atomic claim), the reporter node names
#      fabro_work_close, and the evidence node runs --work-item with the
#      packet on stdin (fork 7 context flow).
#   9. The failed-exit claim hygiene (work#1545, promoted to the
#      platform by work#1620): the reconciler's terminal-run arm
#      releases the failed family's claims pre-verdict (the Rust hold
#      seam and its tests own the invariant), so the planner prompt
#      carries NO prose release rule — the paragraph must stay deleted —
#      and keeps only the title-retry discipline.
#   10. The pull reviewer (work#1624, ADR-0051): the reviewer's
#      x.fabro_tools names fabro_run_diffs (the discovery door the pull
#      protocol drives) and keeps fabro_blob (patch paging); the
#      reviewer node carries NO x.fs_hide (reads are free — the review-
#      time readability class closes) while the reviewer's write side
#      stays the empty fs_write capability denial; the reviewer prompt
#      names the pull doors and no longer re-teaches the read-only
#      recital (ADR-0051 deletion contract — the graph attributes are
#      the mechanical owner). work#1648: the DELIVERY exclusion is
#      GRAPH-LEVEL — one x.delivery_exclude=".agents/**" on the graph
#      block that every stage checkpoint honors by default, overridable
#      per node; the per-node x.fs_hide enumeration retired (it drifted
#      by construction). The checkpoint quarantines those paths from the
#      commit and names them as deferrals — the loop's bookkeeping is
#      never the line's delivery.
#   11. The condensed tester gate (denkhaus/work#1772): the tester node
#      runs the gate with --condensed — the engine caps stage output
#      (petri OUTPUT_CAP front-drop, the line caps,
#      x.preamble_output_max_lines), so the visible tail must carry the
#      gate's real error, not cargo's compile chatter. The gate tees
#      the FULL transcript to a temp file it names in the stage output.
#   12. The post-review TS-client regen stage (denkhaus/work#1758,
#      demand 2): the reviewer's Approved verdict hops through
#      ts_client_regen before the reporter — NO direct reviewer ->
#      reporter edge (the regen net must sit on every approved API run;
#      a restored direct edge silently bypasses it), the node runs
#      ts-client-regen.nu, and its reporter edge stays UNCONDITIONAL
#      (the stage never reds — its failure arm records the
#      deferred-action painpoint and exits green). The script's
#      diff-scoped arms are pinned by ts-client-regen-smoke.nu.

const GRAPH = ('.fabro/workflows/develop/workflow.fabro' | path expand)

def fail [what: string]: nothing -> nothing {
    print -e $"graph-contract-smoke: FAIL — ($what)"
    exit 1
}

def main [] {
    if not ($GRAPH | path exists) { fail $"graph not found: ($GRAPH)" }
    let text = (open --raw $GRAPH)
    let lines = ($text | lines)

    # planner node block: from 'planner [' to the next lone ']'
    let start = ($lines | enumerate | where {|e| ($e.item | str trim) == 'planner ['} | get -o index | first | default null)
    if $start == null { fail 'planner node not found' }
    let end = ($lines | enumerate | where {|e| $e.index > $start and ($e.item | str trim) == ']'} | get -o index | first | default null)
    if $end == null { fail 'planner node block not terminated' }
    let block = ($lines | skip ($start + 1) | take ($end - $start - 1))
    # strip inline comments before matching — the rationale comment
    # legitimately names goal_gate, only the attribute is a regression
    if ($block | any {|l| ($l | split row '//' | first | str contains 'goal_gate')}) {
        fail 'planner node carries goal_gate (fabro-92e2 regression): deterministic guard exits would die at the terminal gate check'
    }
    # 7. the atomic claim grant is pinned on the planner node itself
    if not ($block | any {|l| ($l | str contains 'fabro_work_next')}) {
        fail 'planner x.fabro_tools missing fabro_work_next — the atomic claim grant (ADR-0032) must live on the planner node'
    }

    # 8. #1303: the reviewer's patch-paging door — patch content arrives
    # as blob refs and fabro_blob pages it back; without the grant the
    # reviewer dies at the all-error-round limit
    # (run 01M7BAS8MN0FWAWCHXE73K1Z5R).
    # 8b. work#1624 / ADR-0051: the pull-model discovery door — the
    # evidence stage emits metadata only, so the reviewer ENUMERATES the
    # run's checkpoint diffs itself through fabro_run_diffs. The engine
    # tool lands on the parallel branch; fabro-43cf logs a
    # catalog-missing name as a warning until then, never a refusal —
    # the assets lead, the binary follows in the same deploy window.
    let r_start = ($lines | enumerate | where {|e| ($e.item | str trim) == 'reviewer ['} | get -o index | first | default null)
    if $r_start == null { fail 'reviewer node not found' }
    let r_end = ($lines | enumerate | where {|e| $e.index > $r_start and ($e.item | str trim) == ']'} | get -o index | first | default null)
    if $r_end == null { fail 'reviewer node block not terminated' }
    let r_block = ($lines | skip ($r_start + 1) | take ($r_end - $r_start - 1))
    if not ($r_block | any {|l| ($l | str contains 'fabro_blob')}) {
        fail 'reviewer x.fabro_tools missing fabro_blob (#1303) — patch content arrives as blob refs and fabro_blob pages it; without the grant every large review dies'
    }
    if not ($r_block | any {|l| ($l | str contains 'fabro_run_diffs')}) {
        fail 'reviewer x.fabro_tools missing fabro_run_diffs (work#1624, ADR-0051) — the pull model enumerates checkpoint diffs through it; without the grant the reviewer cannot pull'
    }
    # 10b. the reviewer's write side stays a capability denial
    # (fabro-1dae): an empty fs_write denies every file-tool write.
    # Reads free, writes none (ADR-0051).
    if not ($r_block | any {|l| ($l | str trim | str trim -r -c ',') == 'x.fs_write=""'}) {
        fail 'reviewer x.fs_write="" lost — the empty write envelope is the mechanical owner of the write denial (fabro-1dae; ADR-0051 keeps it)'
    }
    # 10c. the reviewer prompt carries the pull protocol and has dropped
    # the read-only recital (ADR-0051 deletion contract: a prompt rule
    # that re-teaches a mechanical enforcement is deleted with the
    # mechanism — the graph attributes above are the owner).
    let REVIEWER_PROMPT = ('.fabro/workflows/develop/prompts/reviewer.md' | path expand)
    if not ($REVIEWER_PROMPT | path exists) { fail 'reviewer prompt not found' }
    let rev_text = (open --raw $REVIEWER_PROMPT)
    if not ($rev_text | str contains 'fabro_run_diffs') {
        fail 'reviewer prompt lost the pull door — the protocol must name fabro_run_diffs (work#1624, ADR-0051)'
    }
    if not ($rev_text | str contains 'fabro_blob') {
        fail 'reviewer prompt lost the patch-paging door — the protocol must name fabro_blob (work#1624, ADR-0051)'
    }
    if ($rev_text | str contains 'BY ENGINE ENFORCEMENT') {
        fail 'reviewer prompt re-teaches the read-only recital (ADR-0051 deletion contract) — the x.tools/x.fs_write graph attributes are the mechanical owner'
    }

    # 2. report-only preflight never exits the run
    if ($lines | any {|l| ($l | str contains 'preflight -> exit')}) {
        fail 'preflight -> exit edge exists (fabro-83df regression): report-only preflight must never exit the run'
    }

    # 3. retired nodes stay retired (comment-STRIPPED lines only — the
    # rationale comments name them by design)
    let code = ($lines | each {|l| ($l | split row '//' | first)})
    # 10a. work#1648: the delivery exclusion is GRAPH-LEVEL — exactly
    # ONE x.delivery_exclude=".agents/**" on the graph block, honored by
    # every stage checkpoint by default (envelope-declaring or not), so
    # a new committing stage cannot re-open the hole work#1624's
    # probe-09 drive proved live (the unrestricted exit stage
    # re-committed a quarantined file). The per-node x.fs_hide
    # enumeration is GONE: it drifted by construction. The REVIEWER
    # stays exclusion-clean on the write side through its empty
    # fs_write.
    let delivery_attr = ($code | where {|l| ($l | str trim | str trim -r -c ',') == 'x.delivery_exclude=".agents/**"'})
    if ($delivery_attr | length) != 1 {
        fail $"the develop graph must carry exactly ONE graph-level delivery exclusion — x.delivery_exclude on the graph block set to .agents/** (work#1648): ($delivery_attr | to json -r)"
    }
    let node_hides = ($code | where {|l| ($l | str contains 'x.fs_hide')})
    if ($node_hides | length) != 0 {
        fail $"per-node x.fs_hide carries the retired delivery-exclusion enumeration (work#1648) — the graph-level x.delivery_exclude is the one owner: ($node_hides | to json -r)"
    }
    for node in ["tracker_guard" "claim_check" "gatebounce"] {
        if ($code | any {|l| ($l | str contains $node)}) {
            fail $"retired node ($node) reappeared in code — ADR-0032 phase 3 regression: its arms belong to the planner tools / post-claim preflight"
        }
    }

    # 4. toolchain-placement guard (fabro-2357): start -> env_guard ->
    # planner, POSIX sh guard script, single start edge.
    if not ($code | any {|l| ($l | str contains 'start -> env_guard')}) {
        fail 'start -> env_guard edge missing — a misplaced manual fire would die cryptically at the first nu stage'
    }
    if not ($code | any {|l| ($l | str contains 'env_guard -> planner')}) {
        fail 'env_guard -> planner edge missing — the placement guard must precede every LLM/nu stage'
    }
    if not ($code | any {|l| ($l | str contains 'toolchain-guard.sh develop') and ($l | str starts-with '        script="sh ')}) {
        fail 'env_guard script line must run the shared guard via POSIX sh with the develop lane flag — nu cannot guard a sandbox without nu'
    }
    let start_edges = ($code | where {|l| ($l | str trim | str starts-with 'start ->')})
    if ($start_edges | length) != 1 {
        fail $'start must have exactly ONE outgoing edge, the placement guard; found ($start_edges | length) — a second edge would bypass it'
    }
    # work#1277: the guard's red must STOP the run, never route on. The
    # env_guard node block must carry on_failure="exit" (petri Policy::Exit
    # skips the unconditional edge); the default `route` policy routed a
    # red guard straight into the planner in sprint 85.
    # One binding, one truth: the literal serves the predicate and the
    # fail message (the work#1057 rule — a hand-copied pair drifts).
    let guard_policy = 'on_failure="exit"'
    let guard_start = ($lines | enumerate | where {|e| ($e.item | str trim) == 'env_guard ['} | get -o index | first | default null)
    if $guard_start == null { fail 'env_guard node not found' }
    let guard_end = ($lines | enumerate | where {|e| $e.index > $guard_start and ($e.item | str trim) == ']'} | get -o index | first | default null)
    if $guard_end == null { fail 'env_guard node block not terminated' }
    let guard_block = ($lines | skip ($guard_start + 1) | take ($guard_end - $guard_start - 1))
    if not ($guard_block | any {|l| ($l | str trim | str trim -r -c ',') == $guard_policy}) {
        fail $"env_guard missing ($guard_policy) (work#1277): the default route policy lets a red guard take its unconditional edge into the planner — the guard red must end the run"
    }

    # 5. claim-contract chain (fabro-c42f, ADR-0032 form)
    if not ($code | any {|l| ($l | str contains 'planner -> preflight') and ($l | str contains 'Seed claimed')}) {
        fail 'planner -> preflight ("Seed claimed") edge missing — the claimed route must pass the deterministic preflight'
    }
    if not ($code | any {|l| ($l | str contains 'preflight -> implementer') and ($l | str contains 'Preflight done')}) {
        fail 'preflight -> implementer ("Preflight done") edge missing — the unconditional fail-open route lost'
    }
    if not ($code | any {|l| ($l | str contains 'preflight -> planner') and ($l | str contains 'outcome=failed')}) {
        fail 'preflight -> planner bounce edge missing — a dropped granted-item packet must re-enter the planner, not park the run'
    }
    if not ($code | any {|l| ($l | str contains 'planner-preflight.nu --work-item')}) {
        fail 'preflight script line missing --work-item — the develop lane must run the granted-item mode, never the seeds candidate mode'
    }
    if not ($code | any {|l| ($l | str contains 'stdin_source="current_item_json"')}) {
        fail 'stdin_source="current_item_json" missing — the deterministic preflight/evidence nodes read the granted-item packet, not a tracker id'
    }

    # 6. planner decision exits
    if not ($lines | any {|l| ($l | str contains 'planner -> exit') and ($l | str contains 'Tracker empty')}) {
        fail 'planner -> exit ("Tracker empty") edge missing: the drained-queue exit belongs to the planner since the tracker guard retired'
    }
    if ($lines | any {|l| ($l | str contains 'planner -> exit') and ($l | str contains 'Stale basis')}) {
        fail 'planner -> exit ("Stale basis") is a PLAIN exit again: the lap finished green PR-less and the claim released every lap (work#1994) — the route belongs through stale_basis_park'
    }
    # 6b. the already-landed park (work#1419, operator decision
    # 2026-11-17): the verdict parks the run needs-human with the claim
    # pinned. The planner routes "Already landed" to the park node — NOT
    # to exit: a x.kind on a planner edge can never fire, because the
    # classifier (fabro-843d sole_exit_route) skips a kind edge beside
    # the planner's plain exit siblings ("Tracker empty", "Stale basis",
    # "Planner failed"), and the old plain edge concluded green PR-less,
    # the adjudicator refused it, and the claim released every lap (a p1
    # item re-claimed each lap at the queue head). The park node's exit
    # contracts mirror the tester fallback's (work#1057): EXACTLY one
    # exit edge (a second plain route breaks the sole-exit-route
    # classification), it carries x.kind="deadlock", and it stays
    # UNCONDITIONAL (the park stage always succeeds).
    if not ($lines | any {|l| ($l | str contains 'planner -> already_landed_park') and ($l | str contains 'Already landed') and ($l | str contains 'preferred_label=\"Already landed\"')}) {
        fail 'planner -> already_landed_park ("Already landed") edge missing: the already-landed verdict must reach the park node (work#1419)'
    }
    let park_exits = ($lines | where {|l| ($l | str contains 'already_landed_park -> exit')})
    if (($park_exits | length) != 1) {
        fail $"the park node must have exactly ONE edge to exit, found ($park_exits | length) — a second plain route breaks the sole-exit-route classification \(fabro-843d\) and the already-landed park would not fire \(work#1419\)"
    }
    let park_exit_line = ($park_exits | first)
    if not ($park_exit_line | str contains 'x.kind="deadlock"') {
        fail 'the park -> exit edge must carry x.kind="deadlock" — without it the already-landed finish exits unclassified, the claim releases, and the item re-enters the queue every lap (work#1419)'
    }
    if ($park_exit_line | str contains 'condition=') {
        fail 'the park -> exit edge must stay UNCONDITIONAL — the park stage always succeeds, and a plain fallback beside the kind edge would break the sole-exit-route classification (fabro-843d)'
    }

    # 6c. the failed-planner exit (denkhaus/work#1865): the planner's
    # `outcome=failed` route must leave the run RED. The old plain
    # `planner -> exit` edge let the exit stage's success fold the run
    # SUCCEEDED — red gate plus failed planner read green, and a pull
    # request was requested from that verdict (PR #769). The route hops
    # through the planner_failed_exit node (the blocked_park contract,
    # work#1586): EXACTLY one exit edge, it carries x.kind="soft" (a
    # planner failure is the soft-exit class — work preserved, the next
    # run re-enters, run_publish refuses any non-Succeeded run), and it
    # stays UNCONDITIONAL.
    if not ($lines | any {|l| ($l | str contains 'planner -> planner_failed_exit') and ($l | str contains 'outcome=failed')}) {
        fail 'planner -> planner_failed_exit (outcome=failed) edge missing: the failed-planner route must reach the hop node (work#1865)'
    }
    let failed_exits = ($lines | where {|l| ($l | str contains 'planner_failed_exit -> exit')})
    if (($failed_exits | length) != 1) {
        fail $"the planner_failed_exit node must have exactly ONE edge to exit, found ($failed_exits | length) — a second plain route breaks the sole-exit-route classification \(fabro-843d\) and the failed-planner exit would not fire \(work#1865\)"
    }
    let failed_exit_line = ($failed_exits | first)
    if not ($failed_exit_line | str contains 'x.kind="soft"') {
        fail 'the planner_failed_exit -> exit edge must carry x.kind="soft" — without it the planner-failed finish exits unclassified and folds plain-succeeded over a red gate (work#1865)'
    }
    if ($failed_exit_line | str contains 'condition=') {
        fail 'the planner_failed_exit -> exit edge must stay UNCONDITIONAL — the hop stage always succeeds, and a plain fallback beside the kind edge would break the sole-exit-route classification (fabro-843d)'
    }

    # 6d. the no-code-change laps PARK (denkhaus/work#1994). A claim
    # whose work needs no code change ended in two wrong shapes: the
    # verification-only lap reached evidence with an empty diff, the
    # no-op guard fired no_op_empty_diff twice and the lap took the
    # soft exit (failed(soft_stop), item open, a lap burned per slot,
    # the gear breaker marched); the stale-basis lap took a PLAIN exit
    # and concluded SUCCEEDED PR-less, the adjudicator released the
    # claim, and the next lap re-claimed it (silent, green). Both now
    # hop through a pass-through park node whose sole exit edge carries
    # the deadlock kind — the already_landed_park / blocked_park
    # contract — so the run parks needs-human with the claim pinned.
    # "Verification-only" reuses already_landed_park (the criteria are
    # met; only the referencing commit is absent) and must NO LONGER
    # reach evidence.
    if not ($lines | any {|l| ($l | str contains 'planner -> already_landed_park') and ($l | str contains 'Verification-only') and ($l | str contains 'preferred_label=\"Verification-only\"')}) {
        fail 'planner -> already_landed_park ("Verification-only") edge missing: a verification-only claim must park, never run the lap (work#1994)'
    }
    if ($lines | any {|l| ($l | str contains 'planner -> evidence') and ($l | str contains 'Verification-only')}) {
        fail 'planner -> evidence ("Verification-only") is back: an empty diff on that route is the no-op guard soft exit that burned a lap per slot (work#1994)'
    }
    if not ($lines | any {|l| ($l | str contains 'planner -> stale_basis_park') and ($l | str contains 'Stale basis') and ($l | str contains 'preferred_label=\"Stale basis\"')}) {
        fail 'planner -> stale_basis_park ("Stale basis") edge missing: the stale-basis route must park, never exit plain (work#1994)'
    }
    let stale_exits = ($lines | where {|l| ($l | str contains 'stale_basis_park -> exit')})
    if (($stale_exits | length) != 1) {
        fail $"the stale_basis_park node must have exactly ONE edge to exit, found ($stale_exits | length) — a second plain route breaks the sole-exit-route classification \(fabro-843d\) and the stale-basis park would not fire \(work#1994\)"
    }
    let stale_exit_line = ($stale_exits | first)
    if not ($stale_exit_line | str contains 'x.kind="deadlock"') {
        fail 'the stale_basis_park -> exit edge must carry x.kind="deadlock" — without it the stale-basis finish exits unclassified and folds plain-succeeded (work#1994)'
    }
    if ($stale_exit_line | str contains 'condition=') {
        fail 'the stale_basis_park -> exit edge must stay UNCONDITIONAL — the park stage always succeeds, and a plain fallback beside the kind edge would break the sole-exit-route classification (fabro-843d)'
    }

    # 7. the reporter records facts through the capability channel; the
    # evidence node runs --work-item with the packet on stdin
    if not ($code | any {|l| ($l | str contains 'evidence.nu --work-item')}) {
        fail 'evidence script line missing --work-item — the capture must read the granted-item packet mode'
    }
    let rep_start = ($lines | enumerate | where {|e| ($e.item | str trim) == 'reporter ['} | get -o index | first | default null)
    if $rep_start == null { fail 'reporter node not found' }
    let rep_end = ($lines | enumerate | where {|e| $e.index > $rep_start and ($e.item | str trim) == ']'} | get -o index | first | default null)
    if $rep_end == null { fail 'reporter node block not terminated' }
    let rep_block = ($lines | skip ($rep_start + 1) | take ($rep_end - $rep_start - 1))
    if not ($rep_block | any {|l| ($l | str contains 'reporter.nu --work-item')}) {
        fail 'reporter node must run reporter.nu --work-item — the deterministic channel form (denkhaus/work#990)'
    }
    if not ($rep_block | any {|l| ($l | str trim | str trim -r -c ',') == 'stdin_source="current_item_json"'}) {
        fail 'reporter stdin_source lost current_item_json — the packet must reach the facts stage too'
    }
    if ($rep_block | any {|l| ($l | str contains 'prompt=')}) {
        fail 'reporter must NOT be an agent node — the channel carries the observation calls (denkhaus/work#990)'
    }
    # The stage-G strip (ADR-0039, #1115): the planner holds NO close
    # grant and no closeout node exists — the adjudicator is the only
    # closer. (Pinned over $code — comment lines name the history.)
    if ($code | any {|l| ($l | str contains 'fabro_work_close')}) {
        fail 'fabro_work_close grant in the develop graph — a run never closes items (ADR-0039 stage G, #1115)'
    }
    if ($code | any {|l| ($l | str contains 'closeout')}) {
        fail 'a closeout reference survived the stage-G rename — the node is the reporter now'
    }

    # 7. gate-red bounce edge is EXPLICIT conditional (work#1029): an
    # unconditional bounce makes the b00c fake-green fold downgrade a
    # completed run to failed/workflow_error while the engine said
    # success (run 01M5ZEWKAMMZ: status split, publish path skipped,
    # work salvaged by hand). The generation cap (work#1057) keeps the
    # 3-reds deadlock guard reachable: without it the bounce conditional
    # outranks the unconditional fallback and swallows the third red too
    # (the fabro-6baf regression).
    # One binding, one truth: the condition literal serves the predicate
    # and the fail message (a copy drifted once already — the review
    # caught >= 3 prose beside a < 2 condition, work#1057).
    let gate_red_cond = 'condition="outcome=failed && nodes.tester.generation < 2"'
    if not ($lines | any {|l| ($l | str contains 'tester -> implementer') and ($l | str contains 'Gate red') and ($l | str contains $gate_red_cond)}) {
        fail $"tester -> implementer Gate red must carry ($gate_red_cond) — an unconditional bounce re-splits engine success from the platform record (work#1029), and a bounce without the generation cap retires the 3-reds human guard (work#1057)"
    }
    # The fallback's own contracts (work#1057): EXACTLY one tester -> exit
    # edge (a second plain route breaks fabro-843d sole_exit_route and
    # leaves the deadlock finish unclassified — probe-30 drive 2), it
    # carries x.kind="deadlock", and it stays UNCONDITIONAL (the third
    # red and unroutable outcomes fall through to it).
    let tester_exits = ($lines | where {|l| ($l | str contains 'tester -> exit')})
    if (($tester_exits | length) != 1) {
        fail $"tester must have exactly ONE edge to exit, found ($tester_exits | length) — a second plain exit route breaks the sole-exit-route classification; probe-30 drive 2 landed succeeded, work#1057"
    }
    let exit_line = ($tester_exits | first)
    if not ($exit_line | str contains 'x.kind="deadlock"') {
        fail 'the tester -> exit fallback must carry x.kind="deadlock" — without it the third red exits unclassified (work#1057)'
    }
    if ($exit_line | str contains 'condition=') {
        fail 'the tester deadlock fallback must stay UNCONDITIONAL — a condition on it would leave the third red and unroutable outcomes with no edge (work#1057)'
    }

    # 8b. work#1735: the reviewer's cycle guard must EXCLUDE the terminal
    # Approved verdict. Every reviewer edge carries a condition, so they
    # all sit in the engine's FIRST routing tier, where equal weights
    # resolve by lexical target order and "exit" beats "reporter" — a
    # guard without the exclusion ate an APPROVED verdict at generation 3
    # (run 01M8J7ARNM933J51MMYP6962JG: no reporter, no PR, the run read
    # soft_stop with an unfired edge's label). The behavioral pin lives in
    # fabro-petri's fork_review_guard_tiering twin; this arm holds the
    # graph's own declaration in place.
    let guard_exclusion = 'preferred_label != \"Approved\"'
    let reviewer_guard = ($lines | where {|l| ($l | str contains 'reviewer -> exit') and ($l | str contains 'x.kind="deadlock"')})
    if (($reviewer_guard | length) != 1) {
        fail $"reviewer must have exactly ONE deadlock-kind edge to exit, found ($reviewer_guard | length)"
    }
    if not (($reviewer_guard | first) | str contains $guard_exclusion) {
        fail $"the reviewer deadlock guard must exclude the terminal Approved verdict \($guard_exclusion\) — without it the guard outranks an Approved verdict at generation 3 and the reporter never runs (work#1735)"
    }

    # 11. the condensed tester gate (denkhaus/work#1772): the tester
    # script carries --condensed — the engine caps stage output (petri
    # OUTPUT_CAP front-drop, the line caps, x.preamble_output_max_lines),
    # so on a big compile the visible tail must carry the gate's real
    # error, not cargo's progress chatter. The gate tees the FULL
    # transcript to a temp file it names in the stage output.
    let t_start = ($lines | enumerate | where {|e| ($e.item | str trim) == 'tester ['} | get -o index | first | default null)
    if $t_start == null { fail 'tester node not found' }
    let t_end = ($lines | enumerate | where {|e| $e.index > $t_start and ($e.item | str trim) == ']'} | get -o index | first | default null)
    if $t_end == null { fail 'tester node block not terminated' }
    let t_block = ($lines | skip ($t_start + 1) | take ($t_end - $t_start - 1))
    if not ($t_block | any {|l| ($l | str trim | str trim -r -c ',') == 'script="just qualitygate --condensed"'}) {
        fail 'tester script lost --condensed (denkhaus/work#1772): the engine caps stage output — the condensed gate keeps the real error in the visible tail and tees the full transcript'
    }

    # 12. The post-review TS-client regen stage (denkhaus/work#1758,
    # demand 2): the Approved verdict hops through ts_client_regen
    # before the reporter, and NO direct reviewer -> reporter edge may
    # return — a restored direct edge silently bypasses the regen net
    # on every approved API run. The node runs the diff-scoped script;
    # its reporter edge stays UNCONDITIONAL (the stage never reds — the
    # failure arm records the deferred-action painpoint and exits
    # green, so facts report on every approved run).
    if not ($lines | any {|l| ($l | str contains 'reviewer -> ts_client_regen') and ($l | str contains 'preferred_label=\"Approved\"')}) {
        fail 'reviewer -> ts_client_regen (Approved) edge missing — the approved verdict must pass the diff-scoped TS-client regen before the reporter (work#1758)'
    }
    if ($code | any {|l| ($l | str contains 'reviewer -> reporter')}) {
        fail 'a direct reviewer -> reporter edge exists — the regen net is bypassed: the Approved verdict must hop through ts_client_regen (work#1758)'
    }
    let regen_start = ($lines | enumerate | where {|e| ($e.item | str trim) == 'ts_client_regen ['} | get -o index | first | default null)
    if $regen_start == null { fail 'ts_client_regen node not found' }
    let regen_end = ($lines | enumerate | where {|e| $e.index > $regen_start and ($e.item | str trim) == ']'} | get -o index | first | default null)
    if $regen_end == null { fail 'ts_client_regen node block not terminated' }
    let regen_block = ($lines | skip ($regen_start + 1) | take ($regen_end - $regen_start - 1))
    if not ($regen_block | any {|l| ($l | str trim | str trim -r -c ',') == 'script="nu .fabro/workflows/develop/scripts/ts-client-regen.nu"'}) {
        fail 'ts_client_regen must run ts-client-regen.nu — the diff-scoped regen script (work#1758)'
    }
    # work#1648: the regen node's delivery exclusion rides the
    # graph-level x.delivery_exclude (pinned above) — no per-node
    # attribute to check here anymore.
    let regen_exits = ($lines | where {|l| ($l | str contains 'ts_client_regen -> reporter')})
    if (($regen_exits | length) != 1) {
        fail $"ts_client_regen must have exactly ONE edge to reporter, found ($regen_exits | length) — the regen stage never reds, the reporter follows unconditionally (work#1758)"
    }
    if ($regen_exits | first | str contains 'condition=') {
        fail 'the ts_client_regen -> reporter edge must stay UNCONDITIONAL — the failure arm records and exits green, so facts report on every approved run (work#1758)'
    }

    # 9. the failed-exit claim hygiene (work#1545, promoted to the
    # platform by work#1620): the reconciler's terminal-run arm
    # releases the failed family's claims pre-verdict (the Rust hold
    # seam and its tests own the invariant), so the prompt must carry NO
    # prose release rule — a reintroduced paragraph is prose-over-
    # platform, the exact class the promotion deleted. The prompt keeps
    # the title-retry discipline (a transient fabro_run_set_title
    # failure is re-issued, never counted fatal on its own) and still
    # names the release tool for candidate iteration.
    let PLANNER_PROMPT = ('.fabro/workflows/develop/prompts/planner.md' | path expand)
    if not ($PLANNER_PROMPT | path exists) { fail 'planner prompt not found' }
    let prompt_text = (open --raw $PLANNER_PROMPT)
    if not ($prompt_text | str contains 'TITLE-RETRY DISCIPLINE') {
        fail 'planner prompt lost the title-retry discipline (denkhaus/work#1545): a transient set-title failure must be retried, never counted fatal alone — the incident sank a stage whose fourth attempt succeeded'
    }
    if ($prompt_text | str contains 'RELEASE-BEFORE-FAILED-EXIT') {
        fail 'planner prompt re-added the release-before-failed-exit rule (work#1620 promoted it to the platform): the reconciler releases the failed family pre-verdict — a prose rule over the platform invariant is the class the promotion deleted'
    }
    if not ($prompt_text | str contains 'fabro_work_release') {
        fail 'planner prompt names no release tool — the candidate-iteration release-and-ask-again loop is unexecutable without fabro_work_release'
    }

    print 'graph-contract-smoke: OK — planner ungated+tool-claiming, preflight report-only on the granted item, retired nodes absent, placement guard wired, the reporter records facts through the channel, no close authority, failed exits release their claim through the platform (work#1620, the prose rule stays deleted), the failed-planner route ends red through its hop (work#1865), the no-code-change laps park through their hops (work#1994), the pull reviewer grants fabro_run_diffs+fabro_blob with no reviewer hide and the write denial intact, the graph-level x.delivery_exclude owns the .agents delivery exclusion for every stage checkpoint (work#1648, work#1624, ADR-0051; the per-node enumeration retired), the tester runs the condensed gate (work#1772), the Approved verdict hops through the diff-scoped TS-client regen before the reporter (work#1758)'
}
