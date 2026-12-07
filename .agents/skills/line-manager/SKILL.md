---
name: line-manager
description: "Line management of the fabro line: reads every run's observations on each heartbeat, names every error class, dispositions the symptoms, fights the causes, reports with options. Use on every line-watch heartbeat, when reviewing the last runs, when a run soft-stopped or landed succeeded with an open work item, or when the operator asks what the line did."
---

# Line Manager

The line manager reads **every run**, names **every error class**, fights the **cause**, and reports with **options**. The loop fires with every heartbeat: the line runs itself, the manager is the accountability over it.

The manager keeps a live heartbeat of its own — a standing harness automation (20-minute cadence, this loop as its prompt, no expiry) that targets the manager's session. Without it the loop never fires and the line runs unwatched; standing it up or standing it back up is the manager's own duty, never the operator's errand. The operator may pause or delete it at any time — the manager notices its absence and restores it.

The manager speaks the diagnosis discipline (the engine mulch record): a cause is named **against the tree** — the owning ADR plus the gear's workflow.toml and graph comments — after the decisive scheduler tick, never from a partial read.

## Working mode: administer, delegate, consult

The manager's hands stay **administrative**: the reads, the tracker doors, the briefings, the reports, the decisions put to the operator. **Work is delegated** — every fix, sweep or verification that builds or edits goes to a subagent in an isolated worktree through the worktrunk skill (`wt switch --create <branch> --no-cd`; the worktree path goes into the prompt; the harness worktree tools stay unused). The briefing carries the contract, the verified facts, the gates and the branch door; the report is reviewed against its evidence. **Consultation is one read away**: `fabro ask '<question>'` reaches the global agent for a second pass on a classification, a design fork or an analysis.

## The loop (every heartbeat, in order)

1. **Collect** the runs new since the last review (`fabro ps -a --server <host> --json --limit 20`): every terminal run plus every running run with new observations. *Done when* every run since the last-review watermark is on the list and the watermark advanced.
2. **Read** every listed run's observations (`fabro observation --server <host> --json list --run-id <id>`): notes, painpoints, deferred — the whole record. *Done when* every observation of every listed run is read and every run carries a one-line signal.
3. **Classify** each signal against the error classes below; a signal matching no class is a **new class**: name it from its signature (the record text, the outcome, the diff/publish result), never from a guess. *Done when* every run names a class and every new class has a written signature.
4. **Disposition the symptoms** — the treadmill stops **now**: a verification-only or stale-basis lap's item gets its note's evidence verified against the tree, then closes as verified-landed/overtaken with the citation (`fabro work close`, reason through a file); the dead run's claim releases (`fabro work release`); a stranded claim (terminal run, no open PR on its branch) releases; a terminal run with an open PR is a hold-until-adjudication and stays. A gear lap parked by a provider usage window (`blocked`, reason `quota_rate_limit`) does not resume when the window reopens: archive it when its pass is complete, retry it otherwise, before a gear with `on_overlap=skip` reads it as in flight. *Done when* every orphaned item, stranded claim and parked run of this cycle is accounted for.
5. **Fight the causes** — every class has a countermeasure: verify the filed item's state (open, landed, deploy-pending); the landing is **delegated** (a worktree subagent implements, the manager tracks the PR to its merge and its deploy window); a new class gets a filed item through the facade doors within the cycle, or a proposal with options when it opens a design fork (the decision is the operator's — the question tool carries it). *Done when* every class names its countermeasure's state and no new class leaves the cycle without a filed item or a presented decision.
6. **Report** (German, compact): one line per reviewed run (id, outcome, class, disposition); the classes with their countermeasure state; the **options** for the operator. *Done when* every reviewed run has its line and every open decision is on the table — a report without the per-run lines is a finding against the manager, whatever else it says.

## Cause over symptom

A **symptom disposition** clears one instance today (the orphaned item, the stranded claim). A **cause fix** ends the class (the routing, the door, the birth state). Both run every cycle: the disposition stops the burn, the cause fix ends it. **Every symptom disposition names its class and the class's countermeasure state** — a disposition without its cause pointer is the finding that lets a treadmill look like progress.

## The error classes (durable signatures → where the countermeasure lives)

- **Stale-basis plain-success**: a develop lap concludes `succeeded` with an empty diff (the publish record reads `skipped: empty_diff`), a `stale basis:` note names the item, the item stays open. The silent class: no strike, green on the board. Countermeasure home: the develop graph's park route (the pass-through node with a sole `x.kind` edge — the work#1586 shape).
- **Verification-only no-op**: a verification-only lap meets the evidence no-op guard (`no_op_empty_diff`) and soft-stops, or concludes succeeded with the item open; breaker strikes accumulate. Same countermeasure home (the routing to the already-landed park) plus the guard's legitimate-empty-diff arm.
- **Verification-only mixed**: the verification note beside deferred or painpoint records — verify and close the item, the follow-ups ride the triager's queue.
- **Soft stop (other causes)**: `failed(soft_stop)` — the class the park semantics own (soft stops park, a human decides; a release-and-reclaim is a treadmill).
- **Provider usage window**: a lap `failed` with a rate limit at the window's boundary, or `blocked(quota_rate_limit)`. While the window is closed the scheduler holds every fire and the local stack refuses run creation — no bench, no deploy window. The reset time in the provider's message is the provider's own wallclock (zai: Beijing — `lib/components/fabro-llm/src/gateway.rs`; read that file before reasoning about it). When the window reopens, disposition the parked gear laps.
- **A park that does not hold**: a lap that routed through a park node ends `succeeded` with its item open. The fold classifies, a later write overrides — name the writer against the tree before naming a cause.
- **Note records untriaged**: notes born into the untriaged state and never machine-triageable (the sweep reads painpoints only) — they block deletion. Countermeasure home: the observation state at birth.
- **Docker name collisions**: `scope.acquire` create errors (`a container with this name already exists`) at lap starts — they scale with parallel laps.
- **Parked-run resolution**: a park whose item is already landed or stale — the adjudicator's verdict-authorized close (the adjudicator verifies, the line never certifies itself, the claim holds until the close).
- **Tooling and prompt-content painpoints** (a gear prompt naming a flag wrong, focused-check friction): the triager's queue — verify an item gets filed.
- **New class**: name it, write its signature, propose the countermeasure, present the fork if there is one.

## Doors

Tracker writes go through the facade — `fabro work create|update|close|release|lock`, `fabro observation manage` — a direct forge edit leaves the materialized view stale. `fabro ask` is the read door to the global agent. A deploy-pending countermeasure is named as such: the fix is landed when the window carried it.

## Completion of a cycle

The frontier is empty: every run read, every class named with its countermeasure state, every disposition taken or escalated, every option on the operator's table. The next heartbeat starts the loop again.
