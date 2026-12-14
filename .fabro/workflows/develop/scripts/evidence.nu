#!/usr/bin/env nu
# Evidence METADATA for the pull reviewer (work#1624, ADR-0051).
#
# The capture era is over: the reviewer pulls the run's actual diffs
# itself — `fabro_run_diffs` enumerates the run's checkpoint diffs and
# `fabro_blob` pages patch content — so this stage emits structured
# metadata only. Five records, no diff text:
#
#   1. the integrity header — run base, claimed item, diff base,
#      seed-work/loop-churn totals, worktree state;
#   2. the stat map — one +adds/-dels line per changed file since the
#      run base, tagged seed/churn: the completeness checklist the
#      reviewer pulls against (the fabro-b798 contract, pull-shaped);
#   2b. the mode-change list — `git diff --summary` mode-change lines
#      for tracked files whose executable bit flipped since the run
#      base (work#2128: the harness edit tool resets 100755 -> 100644
#      on executable loop-asset scripts and the blob patch carries NO
#      mode line, so this record is the only mechanical surface the
#      regression can surface on);
#   3. the classification — the seed-work file list (review scope,
#      source before docs) and the loop-churn counts;
#   4. the anomaly list — loop paths changed alongside seed work that
#      the seed spec does not name (fabro-c0e5/fabro-d76c), numstat
#      only — the reviewer adjudicates each by pulling its patch;
#   5. the worktree state — untracked files, which no checkpoint diff
#      carries.
#
# DELETED with the capture (ADR-0051 deletion contract — the rules that
# compensated for it die with it): the git-diff text walks
# (diff-walk/capped-diff-walk), the inline budgets (HARD_CAP,
# EMIT_BUDGET, CHURN_DIFF_LINE_CAP), the blob-ref inlining
# (resolve-blobrefs), the spec/checks inline sections, and every
# truncation disclosure. Size handling has no in-stage machinery left
# to compensate for.
#
# The claimed item still comes from CONTEXT via the engine
# (stdin_source="current_item_json") and the claim-integrity check
# stays (denkhaus/work#990): the stage names the item it classified
# for, hard-failing on any mismatch.
#
# Output text is contract: the reviewer prompt names these records —
# change wording there too.

# Shared lane-script modules (denkhaus/work#1108): the run-anchor triple
# (branch/run-id/run-base) and the work channel (server/bin resolution,
# the facade call) live in .fabro/scripts/lib/ — one implementation,
# every lane script a consumer.
use ../../../scripts/lib/run_anchor.nu
use ../../../scripts/lib/work_channel.nu
# The loop-lane classifier (fabro-70b5): in the LOOP lane the loop assets
# ARE the seed work (the review scope), everything else is out-of-lane
# churn. The classifier is the shared lib's loop-asset? (work#264: the
# loop-work-path mirror retired - one implementation in lib/spec_paths.nu;
# the run-scope fixtures pin the sourcing).
source ../../../scripts/lib/spec_paths.nu

# Dev-loop machinery this repo owns; never part of a seed's review scope.
const LOOP_PREFIXES = [".fabro/" ".mulch/" ".seeds/" ".prime/" ".agents/" "docs/" "scripts/"]
const LOOP_ROOTS = ["justfile" "AGENTS.md" "CLAUDE.md" ".gitignore"]

# Doc-ish extensions sort LAST in the classification lists: review
# hinges on source, so the reviewer pulls source files first
# (reviewer@3 painpoint, run 01M0T2GW). Stable within each group by path.
const DOC_EXTENSIONS = ["md" "markdown" "txt" "rst" "adoc" "ad"]

# The no-code-change planner labels (denkhaus/work#1994): a claim whose
# work needs no code change ends with an EMPTY diff by nature. Beside
# one of these labels the evidence no-op guard treats the empty diff as
# legitimate and passes it; every other label keeps the genuine no-op
# contract (red without a deferral). Exact matches only — the planner's
# routing directive carries the label verbatim.
const NO_CODE_CHANGE_LABELS = ["Verification-only" "Stale basis"]

# ---------------------------------------------------------------------------
# helpers — resolve facts
# ---------------------------------------------------------------------------

# Wrap bare " /word " tokens in backticks: agent nodes treat them as skill
# references ("Unknown skill" crash). Two passes catch consecutive tokens
# (a /b /c d) — the trailing space of match one is the leading of match two.
def sanitize [text: string]: nothing -> string {
    let one = ($text | str replace --all --regex '(?m)(^|\s)/([a-z][a-z0-9_.-]*)(\s|$)' '$1`/$2`$3')
    $one | str replace --all --regex '(?m)(^|\s)/([a-z][a-z0-9_.-]*)(\s|$)' '$1`/$2`$3'
}

# Source files sort before docs in the classification lists: the
# reviewer pulls the source patches first.
def diff-sort-key [path: string]: nothing -> string {
    let ext = ($path | path parse | get extension? | default "" | str lowercase)
    if $ext in $DOC_EXTENSIONS { $"z:($path)" } else { $"a:($path)" }
}

def is-loop-path [path: string]: nothing -> bool {
    ($LOOP_PREFIXES | any {|p| $path | str starts-with $p}) or ($path in $LOOP_ROOTS)
}

# Paths literally named by the seed spec (fabro-d76c): a seed body that
# names a loop-path file (e.g. a develop-workflow prompt) as part of its
# change used to see that file flagged in the anomaly list anyway —
# the split was pure path-prefix classification, blind to the spec.
# Extraction is MECHANICAL: path-shaped tokens (contain "/", no spaces)
# pulled from the claimed seed's description; a token ending in "**" or
# "*" names every path under its prefix; the four bare root files match
# as whole words. Fail-open by design: null seed / empty description /
# no tokens -> [] and the lane split degrades to the pre-fabro-d76c
# behavior exactly (never a wrong promotion).
def spec-named-paths [wip: any]: nothing -> list<string> {
    if $wip == null { return [] }
    let desc = ($wip | get -o description | default "")
    if ($desc | is-empty) { return [] }
    let toks = ($desc | parse --regex '(?P<tok>[A-Za-z0-9_.@*-]+(?:/[A-Za-z0-9_.@*-]+)+)' | get -o tok | default [])
    let pathed = ($toks
        | each {|t| $t | str replace -r '^[(`(]+' '' | str replace -r "[).,;:'`]+$" '' }
        | where {|t| ($t | str length) > 1 }
        | uniq)
    let bare_roots = ["justfile" "AGENTS.md" "CLAUDE.md" ".gitignore"]
    let bare = ($bare_roots | where {|b|
        let rx = ('\b(?P<x>' + $b + ')\b')
        ($desc | parse --regex $rx | get -o x | default [] | is-not-empty)
    })
    $pathed | append $bare
}

# Does one spec token name this changed path? Exact match, or — only for
# an explicitly globbed token ("dir/**", "dir/*") — prefix match under
# the glob's directory. A bare directory token ("docs/") never promotes
# its children: only an explicit glob does.
def spec-token-names [tok: string, path: string]: nothing -> bool {
    if $tok == $path { return true }
    if ($tok | str ends-with "*") {
        let pre = ($tok | str replace -r '\*+$' '')
        if ($pre | str ends-with "/") and ($path | str starts-with $pre) { return true }
    }
    false
}

def spec-names-path [spec_paths: list<string>, path: string]: nothing -> bool {
    $spec_paths | any {|tok| spec-token-names $tok $path }
}

# The planner brief's named paths (denkhaus/work#1759): the stat-map
# classification keyed only on the tracker body's literal file names, so
# a seed-scoped change whose path the BODY does not name surfaced as
# anomaly churn — run 01M8J7ARNM's fabro-api.yaml hunk was the
# spec-first half of the item's own feature (the planner brief named the
# spec path as the OpenAPI-first demand) and still burned adjudication
# attention on a false positive. The brief rides the run context
# (context_updates.current_seed_brief, the planner's output); the run
# stream records every stage completion's context updates as
# visit.completed derived records, so the channel's events door resolves
# the LATEST planner write. The extraction is the shared lib's
# brief-named-paths — one extraction home with the loop lane's
# spec-named-loop-paths, minus the loop-asset predicate (the brief is
# the product lane's mandate; promoting its loop-prefixed paths IS the
# item).
#
# ADVISORY by design (the fail-open contract, like spec-named-paths' null
# arm): any read or parse failure prints a notice and degrades the
# classification to the tracker body alone — the pre-work#1759 behavior,
# never a stage failure, never a wrong promotion.
# The run stream's `fabro events --json` stdout, "" when the read
# fails (advisory, the fail-open contract): ONE read serves both
# stream consumers — the planner brief (work#1759) and the planner
# label (work#1994).
def planner-stream [run_id: string]: nothing -> string {
    let srv = (work_channel server 'evidence')
    let res = (work_channel cli 'evidence' (work_channel events-argv $srv $run_id))
    if $res.exit_code != 0 {
        print -e $"evidence: run stream brief read failed \(advisory — the classification degrades to the tracker body, the no-op guard stays fully armed\): ($res.stderr | str trim | str substring 0..160)"
        return ""
    }
    $res.stdout
}

def planner-brief [stream: string]: nothing -> string {
    brief-from-stream $stream
}

# Pure: the routing label of one stream record's visit, "" when the
# record carries none. The planner's routing directive rides the
# visit.completed projection as item.derived.outcome.output.preferred_label
# over the planner's own subject node; every level guards — a record
# kind drift reads as no label (fail-closed: the no-op guard stays
# armed).
def label-of-record [rec: any]: nothing -> string {
    if not ($rec | describe | str starts-with "record") { return "" }
    let item = ($rec | get -o item | default {})
    if not ($item | describe | str starts-with "record") { return "" }
    let subject = ($item | get -o subject | default {})
    if not ($subject | describe | str starts-with "record") { return "" }
    let node = ($subject | get -o node | default {})
    if not ($node | describe | str starts-with "record") { return "" }
    if ($node | get -o name | default "") != "planner" { return "" }
    let derived = ($item | get -o derived | default {})
    if not ($derived | describe | str starts-with "record") { return "" }
    if ($derived | get -o event | default "") != "visit.completed" { return "" }
    let outcome = ($derived | get -o outcome | default {})
    if not ($outcome | describe | str starts-with "record") { return "" }
    if ($outcome | get -o status | default "") != "success" { return "" }
    let output = ($outcome | get -o output | default {})
    if not ($output | describe | str starts-with "record") { return "" }
    let label = ($output | get -o preferred_label | default "")
    if ($label | describe) == "string" and ($label | str trim | is-not-empty) { $label | str trim } else { "" }
}

# Pure: the LATEST successful planner visit's routing label across the
# stream (JSON Lines, chronological). A re-plan's label supersedes the
# earlier one — the active label is the one that routed the lap into
# this stage. Every line parses defensively: a malformed line yields no
# label, never an error.
def planner-label-from-stream [stdout: string]: nothing -> string {
    let labels = ($stdout | lines | each {|l|
        label-of-record (try { $l | from json } catch { null })
    } | where {|b| $b != "" })
    if ($labels | is-empty) { "" } else { $labels | last }
}

# Pure: one stream record's brief, "" when the record carries none. The
# shape is the petri visit.completed projection — item.derived.event
# names it, item.derived.outcome.context_updates is the merged context
# map the engine applied for the stage — and every level guards: a
# record kind drift (or a prose line that only LOOKS relevant) reads as
# no brief.
def brief-of-record [rec: any]: nothing -> string {
    if not ($rec | describe | str starts-with "record") { return "" }
    let item = ($rec | get -o item | default {})
    if not ($item | describe | str starts-with "record") { return "" }
    let derived = ($item | get -o derived | default {})
    if not ($derived | describe | str starts-with "record") { return "" }
    if ($derived | get -o event | default "") != "visit.completed" { return "" }
    let updates = ($derived | get -o outcome | default {} | get -o context_updates | default {})
    if not ($updates | describe | str starts-with "record") { return "" }
    let brief = ($updates | get -o current_seed_brief | default "")
    if ($brief | describe) == "string" and ($brief | str trim | is-not-empty) { $brief } else { "" }
}

# Pure: the latest current_seed_brief across `fabro events --json`
# stdout (JSON Lines, one record per line). Only visit.completed derived
# records carry a stage's context updates; the stream is chronological,
# so the LAST non-empty brief wins — a re-plan's brief supersedes the
# earlier one, which is exactly the active-brief semantics the
# classification wants. Every line parses defensively: a malformed line
# yields no brief, never an error.
def brief-from-stream [stdout: string]: nothing -> string {
    let briefs = ($stdout | lines | each {|l|
        brief-of-record (try { $l | from json } catch { null })
    } | where {|b| $b != "" })
    if ($briefs | is-empty) { "" } else { $briefs | last }
}

# numstat rows {add del path} for base -> working tree (staged + unstaged).
# numstat emits "-" for binary files; `total` counts those as 0.
def numstat-rows [base: string]: nothing -> list<record<add: string, del: string, path: string>> {
    git diff --numstat $base
    | lines
    | compact
    | each {|l| $l | parse --regex '(?P<add>\d+|-)\s+(?P<del>\d+|-)\s+(?P<path>.+)$' | get 0 }
}

# Paths whose worktree content differs from HEAD (staged or unstaged) —
# the tracked-file half of git status: exactly the paths the stat map can
# list while NO checkpoint blob carries them (work#2004: run
# 01M95TF4H6's .mulch/mulch.config.yaml +1/-0, blobless — the reviewer
# had to reconcile it from raw git status). Untracked files never reach
# the numstat and stay the worktree section's business. Fail-open: a
# failed read classifies nothing dirty (every tag degrades to covered,
# never a stage failure).
def dirty-paths []: nothing -> list<string> {
    let out = (do { git diff --numstat HEAD } | complete)
    if $out.exit_code != 0 { return [] }
    ($out.stdout | parse --regex '(?m)^(?P<add>\d+|-)\s+(?P<del>\d+|-)\s+(?P<path>.+)$' | get -o path | default [])
}

def total [rows: list, col: string]: nothing -> int {
    # Guard the empty case: `math sum` errors on an empty stream (seen with
    # a clean worktree and no run base), and numstat "-" counts as 0.
    let vals = ($rows | get -o $col | default [] | each {|x| if $x == '-' { 0 } else { $x | into int } })
    if ($vals | is-empty) { 0 } else { $vals | math sum }
}

def worktree-state []: nothing -> record<lines: list<string>, label: string> {
    let lines = (git status --porcelain | lines | compact)
    let label = (if ($lines | is-empty) { "clean" } else { $"dirty: ($lines | length) entries" })
    {lines: $lines, label: $label}
}

# The claimed item comes from CONTEXT via the engine (stdin_source=
# "current_item_json" on the evidence node) — never from scanning the
# tracker for claims: run 01M294HH captured a DIFFERENT concurrent
# item's spec and diff base that way. The channel resolve and the
# claims check below hard-fail on any mismatch (denkhaus/work#990).

# Resolve the claimed item (denkhaus/work#990): stdin is the
# granted-item packet {itemKey,title,body} the planner forwarded from
# its tool result — the packet NAMES the item, the CHANNEL resolves it
# authoritatively (`fabro work show`) and the run's claim is verified
# against the live claims ledger (`fabro work claims` must show THIS
# run's claim on THAT item — the integrity check packets could never
# do; run 01M294HH's wrong-item capture class dies at the source).
# A malformed packet, an unresolvable item, or a missing claim each
# hard-fail: a silent fallback would reintroduce the wrong-item capture.
# The live claim states that hold an item (the push gate's live set).
def live-claim-states []: nothing -> list<string> {
    ["granted" "active" "awaiting_merge"]
}

# The metadata-time integrity check (denkhaus/work#990): THIS run must
# hold a live claim on EXACTLY this item. Hard-fail otherwise — the
# metadata speaks for a claim, not for a key that happens to parse.
def verify-run-claim [item_key: string]: nothing -> nothing {
    let rid = (run_anchor run-id 'local')
    let res = (work_channel call 'evidence' [claims --project fabro --json])
    if $res.exit_code != 0 {
        print -e $"evidence: work claims failed — cannot verify this run's claim: ($res.stderr | str trim)"
        exit 1
    }
    let claims = (try { $res.stdout | from json } catch { null })
    let claims_kind = ($claims | describe)
    if not (($claims_kind | str starts-with "list") or ($claims_kind | str starts-with "table")) {
        print -e $"evidence: work claims returned unparsable output \(not a claim list\) — cannot verify this run's claim on \($item_key\)"
        exit 1
    }
    let held = ($claims | where {|c|
        (($c | get -o itemKey | default '') == $item_key) and (
            ($c | get -o runId | default '') == $rid
        ) and (
            ($c | get -o state | default '') in (live-claim-states)
        )
    })
    if ($held | is-empty) {
        print -e $"evidence: run \($rid\) holds no live claim on \($item_key\) — the metadata would speak for an item this run is not working"
        exit 1
    }
}

# The pure decision under the no-op guard: 'pass' keeps the stage green,
# 'red' stops it before review. Pulled out of the IO wrapper so the smoke
# can table it without git or the work channel. The fourth row is the
# legitimate-empty-diff arm (work#1994): beside a no-code-change planner
# label an empty diff is the lap's nature, not a lost-work signal.
def no-op-verdict [seed_rows: list, churn_rows: list, deferred: list, planner_label: string = ""]: nothing -> string {
    if (($seed_rows | is-not-empty) or ($churn_rows | is-not-empty)) { 'pass' } else if ($planner_label in $NO_CODE_CHANGE_LABELS) { 'pass' } else if ($deferred | is-not-empty) { 'pass' } else { 'red' }
}

# The no-op guard (retro sprint 108 K2; the run's own painpoint, SEQ 25
# of 01M930MCX1S87AJS0JPV4XD3ZV): a green implementer outcome with an
# EMPTY diff is indistinguishable from a silently-skipped stage until the
# reviewer pulls the diffs — that run's lap 1 cost $12.82 and two hours
# before "Changes requested" surfaced it, and the re-entry lap re-paid
# the whole item. If nothing changed since the run base, a `deferred`
# observation must exist naming the scope move; without one this stage
# reds here, BEFORE review, instead of paying the reviewer loop. The
# observation read failing is NOT the guard's red: the reviewer loop
# stays the net when the evidence read itself is broken (fail-open, the
# script's own convention for broken reads).
#
# work#1978 (run 01M946Z8D2DER35QWWBSNKQS9Q seq 19): the guard was
# SKIPPED in production — but not by CLI staleness. The read went
# through the work-wrapped `call` shape (`fabro work --server X
# observation ...`), clap-rejected as "unrecognized subcommand
# 'observation'" on EVERY CLI version; the release-coupled sandbox CLI
# actually carries the verb (the verb landed 2026-11-01, every release
# since fork.45 ships it). The read now rides the observation facade
# (the registry's observation-list-argv), feature-detects the verb
# FIRST (the release-coupled CLI may genuinely lack a trunk-newer
# facade), and parses the CLI's {observations: [...]} envelope.
# The loud-skip painpoint (work#1978 review fold): a skipped guard was
# invisible until archaeology — run 01M946Z8D2's skip surfaced only in
# the reviewer's painpoint, one layer removed. Every loud-skip branch
# records its reason as a `painpoint` observation on the run's channel
# (the stderr print stays beside it). The record is ADVISORY: it rides
# the same channel that just failed, so its own failure never fails the
# already-skipping stage.
#
# work#1994 (the verification-only/stale-basis arm): the planner label
# rides --planner-label. A lap the planner routed as "Verification-only"
# or "Stale basis" needs no code change, so its empty diff is
# LEGITIMATE: the guard passes it through before any observation read
# and the routing proceeds to the park. The no-op guard's contract for
# the GENUINE no-op — an empty diff with NO such planner label — is
# unchanged: red without a deferral, the recovery recipe, the soft
# exit. An unreadable label reads as "" and arms the genuine contract.
def skip-painpoint [reason: string]: nothing -> nothing {
    print -e $reason
    let rec = (try {
        work_channel observation-record 'evidence' 'painpoint' $reason
    } catch { null })
    if ($rec == null) or ($rec.exit_code != 0) {
        print -e 'evidence: the skip painpoint record failed (advisory) — the stderr line above stays the record of note'
    }
}

def no-op-guard [seed_rows: list, churn_rows: list, --planner-label: string = ""]: nothing -> nothing {
    if (($seed_rows | is-not-empty) or ($churn_rows | is-not-empty)) { return }
    if ($planner_label in $NO_CODE_CHANGE_LABELS) {
        print -e $"evidence: no-op guard passed — the planner routed this lap \"($planner_label)\" \(no code change\); the empty diff is legitimate \(work#1994\)"
        return
    }
    # The loop-asset feature-detect FIRST (work#1978): the sandbox CLI
    # is the release-coupled pinned binary, so a trunk-newer facade can
    # be absent here. Detect up front and take the loud skip — never
    # fail the read mid-guard.
    if not (work_channel verb-supported 'observation') {
        skip-painpoint 'evidence: no-op guard skipped — the sandbox CLI has no observation facade (release-coupled binary predates the verb); the reviewer loop stays the net for this pass'
        return
    }
    let rid = (run_anchor run-id 'local')
    let srv = (work_channel server 'evidence')
    # The observation facade seats --server at the FACADE level — the
    # registry's observation-list-argv, never the work-wrapped `call`
    # shape (that shape is clap-rejected on every CLI version).
    let res = (work_channel cli 'evidence' (work_channel observation-list-argv $srv $rid))
    if $res.exit_code != 0 {
        skip-painpoint $"evidence: no-op guard skipped — the observation read failed \(($res.stderr | str trim)\): the reviewer loop stays the net for this pass"
        return
    }
    let deferred = (try {
        $res.stdout | from json | get -o observations | default [] | where {|o| ($o | get -o category | default '') == 'deferred' }
    } catch {
        skip-painpoint 'evidence: no-op guard skipped — the observation list was unparsable: the reviewer loop stays the net'
        null
    })
    if $deferred == null { return }
    if (no-op-verdict $seed_rows $churn_rows $deferred $planner_label) == 'pass' { return }
    # The recovery half of the guard (the operator's challenge: detection
    # alone lets the run die - route it back instead). The routing
    # directive (the engine's last-routing-object-wins contract) marks the
    # stage failed with the No-op label - the graph's evidence ->
    # implementer edge reads it (generation-capped) - and carries the
    # recovery recipe as a context key the implementer prompt consumes.
    # The teaching line rides stderr for the journal.
    let recovery = "NO-OP RECOVERY: the previous pass's edits did not reach the worktree (the changed-file set is empty). (1) Check for the lost work FIRST: git stash list - a verify base-probe stash may hold it; inspect git stash show -p and pop the stash that carries the item's work. (2) Re-apply git-tracked file modes the harness tools may have reset (ls -l on tracked executable scripts; chmod +x to match git). (3) Re-implement whatever remains missing per the brief. (4) If the scope legitimately moved, file it instead: fabro_observation_record with category deferred naming the move - this stage passes an empty diff only beside a deferred observation."
    print -e 'evidence: NO-OP GUARD - the changed-file set since the run base is EMPTY and no deferred observation names a scope move. Routing back to the implementer with the recovery recipe (generation-capped; the second no-op takes the soft exit).'
    print '{"outcome": "failed", "failure_reason": "no_op_empty_diff", "preferred_next_label": "No-op", "context_updates": {"output.no_op_recovery": $recovery}}'
    exit 1
}

# Resolve the claimed item: packet for the key, channel for the truth.
def claimed-item [work_item: bool]: nothing -> any {
    if not $work_item {
        print -e "evidence: --work-item is the only mode (the seeds stdin leg died with the tracker)"
        exit 2
    }
    let raw = (cat | str join | str trim)
    if ($raw | is-empty) {
        print -e "evidence: stdin carried no granted-item packet (current_item_json missing — planner context_updates drop)"
        exit 1
    }
    let pkt = (try { $raw | from json } catch { null })
    if not ($pkt | describe | str starts-with "record") {
        print -e $"evidence: granted-item packet is not a JSON object: ($raw | str substring 0..120)"
        exit 1
    }
    let key = ($pkt | get -o itemKey | default "" | str trim)
    if ($key | is-empty) {
        print -e "evidence: granted-item packet carries no itemKey"
        exit 1
    }
    verify-run-claim $key
    let res = (work_channel call 'evidence' [show --project fabro $key --json])
    if $res.exit_code != 0 {
        print -e $"evidence: work show \($key\) failed — item not resolvable through the channel: ($res.stderr | str trim)"
        exit 1
    }
    let item = (try { $res.stdout | from json } catch { null })
    if not ($item | describe | str starts-with "record") or (($item | get -o itemKey | default '') != $key) {
        print -e $"evidence: work show \($key\) returned no matching item record"
        exit 1
    }
    {id: $key, title: ($item | get -o title | default ""), description: ($item | get -o body | default "")}
}

# ---------------------------------------------------------------------------
# section printers — one metadata record each (output text is contract)
# ---------------------------------------------------------------------------

# Chunked stdout write (work#1669): the stat map is printed ONE LINE PER
# write, never one big string. A single write sized by the whole map
# hits the EAGAIN class at large changed-file counts (~800+, the ad23
# incident's emit-chunk guard family); per-line writes keep every flush
# small. BYTE-IDENTICAL to `print $text` (the section strings are
# newline-terminated): `split row "\n"` keeps the trailing empty
# segment, so each line's own "\n" rebuilds the text and the trailing
# empty segment's write is exactly the newline `print` appends — the
# output contract (evidence-smoke) never changes. NOT a resurrected
# emit-chunk GUARD: no truncation, no cap, no drop — every line lands.
def print-chunked [text: string]: nothing -> nothing {
    for line in ($text | split row "\n") {
        print -n $"($line)\n"
    }
}

def integrity-section [
    base_short: string
    seed_desc: string
    diff_desc: string
    seed_rows: list
    churn_rows: list
    wt_label: string
]: nothing -> string {
    $"(integrity-line $base_short $seed_desc $diff_desc)\n(integrity-line-counts $seed_rows $churn_rows $wt_label)\n"
}

# The header line naming both bases mechanically: the run base (numstat
# and integrity counts stay run-scoped) and the diff base the stat map
# is anchored at (the run base — claims are server-side,
# denkhaus/work#1056).
def integrity-line [
    base_short: string
    seed_desc: string
    diff_desc: string
]: nothing -> string {
    $"evidence: base=($base_short) seed=($seed_desc) diff-base=($diff_desc)"
}

def integrity-line-counts [
    seed_rows: list
    churn_rows: list
    wt_label: string
]: nothing -> string {
    let seed_files = ($seed_rows | get -o path | default [])
    let churn_files = ($churn_rows | get -o path | default [])
    let dirty_n = (($seed_rows | append $churn_rows) | where {|r| row-dirty $r} | length)
    let head = $"integrity: seed-work=($seed_files | length) files +(total $seed_rows add)/-(total $seed_rows del) | loop-churn=($churn_files | length) files +(total $churn_rows add)/-(total $churn_rows del)"
    # The dirty clause is concatenated, not interpolated: a literal "("
    # inside a $"..." string opens a subexpression (the nu paren trap).
    ($head + " | dirty-files=" + ($dirty_n | into string) + " (no checkpoint blob, work#2004) | worktree=" + $wt_label)
}

# Per-file pull-door classification (work#2004): [diff-covered] — the
# worktree matches HEAD for the path, so the whole listed delta is
# committed and the checkpoint/run pull doors produce it; [dirty ...] —
# the path differs from HEAD, so part or all of the listed delta is
# UNCOMMITTED worktree churn no checkpoint blob carries. The reviewer
# reconciles a listed-but-blobless path from THIS tag (dirty
# loop-asset churn on churn rows, uncommitted work it names as a finding
# on seed rows), never from raw git status. Rows without a "dirty"
# field classify as covered (pure-fixture compatibility).
def row-dirty [r: any]: nothing -> bool {
    ($r | get -o dirty | default false)
}

def pull-tag [r: any, is_churn: bool]: nothing -> string {
    if not (row-dirty $r) {
        "[diff-covered]"
    } else if $is_churn {
        "[dirty loop-asset churn — no checkpoint blob]"
    } else {
        "[dirty — no checkpoint blob]"
    }
}

# Per-file plus/minus stat map right under the integrity header
# (fabro-b798): the reviewer's completeness checklist and PULL LIST —
# one line per changed file since the run base, run-scoped like the
# integrity counts, seed work first and loop churn second, each tagged.
# Every file on the map must be pulled (fabro_run_diffs, paged via
# fabro_blob) and adjudicated; a file the pull doors cannot produce is
# a finding the reviewer names, never a silent skip — and a
# [dirty ...] tag is the EXPLICIT classification that settles the
# listed-but-blobless class without raw git status (work#2004). Pure:
# rows in, text out.
def stat-map-section [seed_rows: list, churn_rows: list]: nothing -> string {
    let head = "\n== stat map: every changed file since run base, +adds/-dels (completeness checklist — every file listed here must be pulled and adjudicated; seed = seed work, churn = loop churn; tag [diff-covered] = committed, pull its patch; tag [dirty ...] = uncommitted worktree churn, NO checkpoint blob — adjudicate from the tag, not raw git status, work#2004) ==\n"
    if ($seed_rows | is-empty) and ($churn_rows | is-empty) {
        return ($head + "(no changed files since run base)\n")
    }
    let seed_lines = ($seed_rows | each {|r| $"seed  +($r.add)/-($r.del) ($r.path) (pull-tag $r false)" })
    let churn_lines = ($churn_rows | each {|r| $"churn +($r.add)/-($r.del) ($r.path) (pull-tag $r true)" })
    $head + ($seed_lines | append $churn_lines | str join "\n") + "\n"
}

# work#2128: mode-change rows since the run base — `git diff --summary`
# emits one " mode change <old> => <new> <path>" line per tracked file
# whose mode flipped. This is the ONLY surface that names a 100755 ->
# 100644 reset of an executable loop-asset script (the harness edit
# tool's known mode reset, work#1932's review-side effect): numstat
# shows no delta and no blob patch carries a mode line. Fail-open like
# every read here: a failed summary read classifies no mode changes
# (never a stage failure).
def mode-change-rows [base: string]: nothing -> list<record<old: string, new: string, path: string>> {
    let out = (do { git diff --summary $base } | complete)
    if $out.exit_code != 0 { return [] }
    ($out.stdout | parse --regex '(?m)^ mode change (?P<old>\d+) => (?P<new>\d+) (?P<path>.+)$')
}

# work#2128: the mode-change record — one line per mode flip, the
# `git diff --summary` form, right under the stat map. Pure: rows in,
# text out. No diff text rides here (ADR-0051): a summary mode line is
# metadata, not patch content.
def mode-change-section [rows: list]: nothing -> string {
    let head = "\n== mode changes: git diff --summary mode-change lines since run base \(a tracked executable script whose mode flipped shows HERE — the blob patch carries NO mode line, work#2128; re-apply the exec bit before merging\) ==\n"
    if ($rows | is-empty) {
        return ($head + "(no mode changes since run base)\n")
    }
    let lines = ($rows | each {|r| $"($r.path) mode ($r.old) => ($r.new)" } | str join "\n")
    $head + $lines + "\n"
}

def seed-work-files-section [seed_rows: list]: nothing -> string {
    let head = "\n== seed work: changed files (review scope — pull each file's patch) ==\n"
    if ($seed_rows | is-empty) {
        $head + "(none — no project source changed since run base)\n"
    } else {
        let lines = ($seed_rows
            | sort-by {|r| diff-sort-key $r.path }
            | each {|r| $"($r.path) +($r.add)/-($r.del) (pull-tag $r false)" } | str join "\n")
        $"($head)($lines)\n"
    }
}

def loop-churn-section [churn_rows: list]: nothing -> string {
    let head = "\n== loop churn (dev-loop machinery: workflow/scripts/tracker/expertise/config; counts only, not seed work) ==\n"
    if ($churn_rows | is-empty) {
        $head + "(none)\n"
    } else {
        let lines = ($churn_rows | each {|r| $"($r.path) +($r.add)/-($r.del) (pull-tag $r true)" } | str join "\n")
        $"($head)($lines)\n"
    }
}

# Mixed records (seed work AND loop churn, fabro-c0e5) get an anomaly
# LIST: loop paths changed alongside seed work, minus the files the
# seed spec names (fabro-d76c — spec-named loop paths are seed work,
# listed above), so the header's claim is literally true. The list is
# NUMSTAT ONLY (work#1624, ADR-0051): no diff text rides here — the
# reviewer adjudicates EVERY listed file (residue vs adjacent repair vs
# scope creep) by pulling its patch, never from capped capture text.
def anomaly-section [churn_rows: list]: nothing -> string {
    let head = "\n== anomaly: changed files NOT named by the seed spec (loop paths changed alongside seed work, excluding spec-named files — adjudicate EVERY listed file: residue vs adjacent repair vs scope creep; pull each file's patch) ==\n"
    if ($churn_rows | is-empty) {
        return ($head + "(no anomaly files against the run base — loop files changed before the base only)\n")
    }
    let lines = ($churn_rows | each {|r| $"($r.path) +($r.add)/-($r.del) (pull-tag $r true)" } | str join "\n")
    $"($head)($lines)\n"
}

def worktree-section [wt_lines: list<string>]: nothing -> string {
    let head = "\n== working tree == git status --porcelain (untracked files show here; they are in NO checkpoint diff — flag any that look like seed work or artifacts; a stat-map line tagged [dirty ...] names a tracked path whose uncommitted delta also appears here, work#2004) ==\n"
    if ($wt_lines | is-empty) {
        $head + "(clean)\n"
    } else {
        let lines = ($wt_lines | each {|l| sanitize $l } | str join "\n")
        $"($head)($lines)\n"
    }
}

# ---------------------------------------------------------------------------
# main
# ---------------------------------------------------------------------------

# Pure classification (fabro-70b5 lane split + fabro-d76c spec-awareness):
# product lane inverts loop-ness, loop lane inverts it again (loop assets
# = seed work); the tracker file flips sides with the lane (product churn
# vs loop seed work — reviewed files). A spec-named path flips to seed
# work regardless of lane, so the anomaly list carries only files the
# seed spec does NOT name. Pure on purpose: the smoke proves the split
# without git.
def classify-rows [rows: list, lane: string, spec_paths: list<string>]: nothing -> record<seed: list, churn: list> {
    let spec_named = {|r| spec-names-path $spec_paths $r.path }
    let seed = (if $lane == "loop" {
        $rows | where {|r| (loop-asset? $r.path) or (do $spec_named $r)} | sort-by path
    } else {
        $rows | where {|r| (not (is-loop-path $r.path)) or (do $spec_named $r)} | sort-by path
    })
    let churn = (if $lane == "loop" {
        $rows | where {|r| (not (loop-asset? $r.path)) and (not (do $spec_named $r))} | sort-by path
    } else {
        $rows | where {|r| (is-loop-path $r.path) and (not (do $spec_named $r))} | sort-by path
    })
    {seed: $seed, churn: $churn}
}

# Lane parameter (fabro-70b5): product (default — develop's reviewer
# scope is repo code, loop paths are churn) or loop (the meta lane's
# reviewer scope IS the loop assets; everything else is out-of-lane and
# surfaces in the anomaly list for adjudication). Passed by the
# calling graph's script line; deterministic via the run's workflow spec.
def main [--lane: string = "product", --work-item]: nothing -> nothing {
    let base = (run_anchor run-base)
    let no_base_note = (if not $base.grounded {
        "NO RUN BASE — no checkpoint commits found for this run.\nThe stat map below is empty or misleading; treat this metadata as unreliable.\n\n"
    } else { "" })

    # Journal files (.fabro/journal/<run-id>.jsonl, one line per stage
    # completion, plus legacy <node>@<visit>.json) are meta context:
    # run-machinery stage records about the workflow itself, consumed later
    # by the improve workflow. They are NO review input —
    # dropped here, so they appear in NO record and NO count.
    let rows = (numstat-rows $base.base | where {|r| not ($r.path | str starts-with ".fabro/journal/")}
        | each {|r| $r | insert dirty ($r.path in (dirty-paths)) })
    # The claimed seed FIRST: its description names the files the spec
    # mandates, and spec-named files are seed work in EVERY lane
    # (fabro-d76c) — a spec that names a loop-path file (a develop
    # workflow prompt, say) must not see it flagged as anomaly churn.
    let wip = (claimed-item $work_item)
    # The planner brief SECOND (work#1759): the brief names the paths the
    # item's demands mandate that the tracker body does not (the
    # OpenAPI-first spec path of run 01M8J7ARNM). Brief-named paths join
    # the spec-named set BEFORE the churn tagging, so the stat map's
    # split reads BOTH sources; the read is advisory (planner-brief's
    # fail-open contract).
    let wip_paths = (spec-named-paths $wip)
    let stream = (planner-stream (run_anchor run-id 'local'))
    let brief_paths = (brief-named-paths (planner-brief $stream))
    let split = (classify-rows $rows $lane ($wip_paths | append $brief_paths))
    let seed_rows = $split.seed
    let churn_rows = $split.churn
    no-op-guard $seed_rows $churn_rows --planner-label (planner-label-from-stream $stream)

    let wt = (worktree-state)
    let seed_desc = (if $wip == null { "none-in-progress" } else { $"($wip.id): ($wip.title)" })

    # Stat-map anchor: the run base. ADR-0032: work-item claims are
    # server-side — no tracker-file claim transition exists to anchor
    # on, so the numstat anchors at the run base directly (named in the
    # header, never silent).
    let diff_desc = ($base.short + " (run base — claims are server-side, no tracker-file claim anchor)")

    # Critical-first emission — the records a tail-truncated render hits
    # last are the least load-bearing (the worktree state).
    let integrity = (integrity-section $base.short $seed_desc $diff_desc $seed_rows $churn_rows $wt.label)
    let stat_map = (stat-map-section $seed_rows $churn_rows)
    let mode_sec = (mode-change-section (mode-change-rows $base.base))
    let files = (seed-work-files-section $seed_rows)
    let churn = (loop-churn-section $churn_rows)
    # Mixed records (seed work AND loop churn) get an anomaly list
    # (fabro-c0e5); clean or churn-only records skip it.
    let anomaly = (if (not ($seed_rows | is-empty)) and (not ($churn_rows | is-empty)) {
        anomaly-section $churn_rows
    } else { "" })
    let worktree = (worktree-section $wt.lines)

    print ($no_base_note | str trim -r -c "\n")
    print $integrity
    print-chunked $stat_map
    print $mode_sec
    print $files
    print $churn
    if ($anomaly | is-not-empty) { print $anomaly }
    print $worktree
}
