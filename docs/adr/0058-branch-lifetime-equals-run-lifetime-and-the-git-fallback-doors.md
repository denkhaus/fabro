# ADR-0058: Branch lifetime = run lifetime, and the git-fallback doors

- Status: Accepted
- Date: 2026-12-05
- Deciders: user + agent (grill session)
- Related: ADR-0057 (run deletion is an operator action), ADR-0039
  (observation records, door symmetry), ADR-0042 (the engine cooks the
  toolchain image), ADR-0027's one-change posture, denkhaus/work#1933,
  denkhaus/work#1664 (the runs board bulk delete)

## Context

A run's files view — the diff view, the sandbox browser, the
sandbox-files collection — reads the LIVE sandbox only. Once the sandbox
is pruned (every terminal run's is, eventually), the view is dead even
though the run's committed work survives in git: the run branch on the
origin, the pull request's merge commit, the stored final patch. Live
case: a merged run's open browser tab polled the door for days, every
poll emitting docker attach ERRORs for a container that no longer
exists.

A second coupling surfaced on the way. The forge deleted every merged
run branch (`delete_branch_on_merge=true`), so the committed work of a
merged run survived only inside trunk history — reconstructable, but
only through the merge commit — while a FAILED run's unmerged branch was
deleted outright and its committed work became unrecoverable.

## Decisions

### 1. The doors fall back to git, branch-first

When a terminal run's sandbox cannot serve a read — the provider lost
it, the attach never settles, or the run never had a reachable sandbox —
the doors resolve the committed work in this order:

1. the run branch's tip on the origin (`start.run_branch`);
2. a merged pull request's merge commit: its second parent is the
   branch tip (a squash or rebase merge carries the final tree in the
   commit itself), with the SHA taken from the stored link or read from
   the forge for links that merged before the field existed;
3. the stored final patch, exactly as before.

The resolution fetches only the diff's ends into a per-request shallow
clone and checks the resolved tip out into a worktree. No rehydrate
containers: a fresh container would carry today's toolchain (ADR-0042),
not the run's, and uncommitted ephemeral workspace state is
unrecoverable once the sandbox is gone — committed state is the truth of
a terminal run. Every door keeps its own shape, caps, denylist and
read-only posture; the fallback changes only where the bytes come from.

### 2. A pull request link remembers its merge commit

`PullRequestLink` carries `merge_commit_sha` once a writer observed the
merge — the merge door, or the merged-wait's observation of an external
merge. The field is optional and serialized only when present, so stored
links predate it without a migration.

### 3. The branch lives as long as the run

The forge's `delete_branch_on_merge` flips to FALSE (operator forge
decision): a merged run branch stays on the origin. The delete door
cascades the branch's deletion after the blocker check, engine-mediated
like the publish push — the server's push credentials, fail-closed, and
idempotent for a branch already gone. The cascade never orphans an open
pull request: ADR-0057's `pr_open` blocker refuses a deletable run that
still has one. Every delete path funnels through the one door — the
single door, the batch door, the retention reap — so the bulk delete
cleans branches in bulk.

### 4. The coupling lands in one change

The setting flip and the door extension are one change with one recorded
reason (ADR-0027's posture): a delete door that cascades branch deletion
WITHOUT the setting flip would strand legacy merged runs' files views;
the setting flip WITHOUT the cascade would accumulate branch clutter
forever. Neither half is acceptable alone.

## Consequences

- Branches accumulate on the origin until their runs are deleted; a
  repo with many kept runs carries many branches. The runs board's
  delete affordance is the cleanup path.
- Deleting a run destroys its branch. Hard to reverse, and surprising
  without this record: an operator deleting "just the run row" also
  removes the published branch — after the blockers guaranteed nothing
  of value (no open PR) points at it. A run whose committed work is
  still wanted keeps its branch by staying alive, exactly like its
  records (ADR-0057).
- A FAILED run's unmerged branch now survives the run's sandbox and the
  merge it never got; its files view keeps working off the branch tip.
- Legacy merged runs whose branch is already deleted resolve through
  their merge commit; runs predating `merge_commit_sha` recover the SHA
  from the forge's pull request read.
- The degraded-envelope window narrows to terminal runs: before this
  ADR, ANY run whose sandbox answered 409/503 degraded to the stored
  final patch; now a NON-terminal run's dead-sandbox read surfaces as
  the error instead. More truthful — a running run has no final patch
  to degrade to, and its sandbox coming back is the real resolution —
  but the behavior change beyond the terminal window is recorded here.
