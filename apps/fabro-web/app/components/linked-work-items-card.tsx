import type { RunObservation } from "@qltysh/fabro-api-client";

import { useRunObservations } from "../lib/queries";
import { WorkItemLink } from "./work-item-link";

/**
 * The linked work items card (denkhaus/work#2120): the run overview's
 * read-only view of the FULL observation-link set (ADR-0038 chain run
 * → observation → work item) — every item the run's records link to,
 * with its live state, linking to the item page. The card is the
 * evidence surface: an operator staring at an `open_linked_items`
 * deletion blocker sees WHICH items stand behind it, and an empty card
 * proves no linked item can block the run. The "Work item" cell stays
 * the possession surface (current item + claim echo) — the glossary's
 * claim-vs-link separation stays visible in the UI.
 */

/** One linked item as the card aggregates it: the link's item key, its
 * live state, and when the link was written. */
export interface LinkedWorkItem {
  itemKey: string;
  /** The linked item's live state at read time (the link's
   * `item_state`): open, in progress, merged, closed — or null when the
   * tracker could not resolve the item. */
  state: string | null;
  /** True when the null state is a degradation, not a verdict. */
  stale: boolean;
  /** When the link was written (the link's `linked_at`), null when the
   * link carries no timestamp. */
  linkedAt: string | null;
}

const LINKED_AT_EPOCH = "";

function linkedAtRank(linkedAt: string | null): string {
  // ISO-8601 date-times compare lexicographically; a null timestamp
  // ranks as the oldest, never the newest.
  return linkedAt ?? LINKED_AT_EPOCH;
}

/** Whether an item's state still blocks a delete: open (with or
 * without a live claim) and unresolvable states count — merged and
 * closed are settled. */
function itemBlocks(state: string | null): boolean {
  return state == null || state === "open" || state === "in_progress";
}

/**
 * The full link set of a run's observations, aggregated client-side
 * (work#2120): deduplicated by item key — the newest link wins, the
 * durable-fallback rule (work#2058) generalized to every item, not one
 * highest-seq edge — sorted open items first (verifiability: the
 * blocking evidence leads), then newest `linked_at`.
 */
export function linkedWorkItemsOf(
  observations: ReadonlyArray<RunObservation> | undefined,
): LinkedWorkItem[] {
  const byKey = new Map<string, LinkedWorkItem>();
  for (const observation of observations ?? []) {
    for (const link of observation.linked_work_items ?? []) {
      const item: LinkedWorkItem = {
        itemKey: link.item_key,
        state: link.item_state ?? null,
        stale: link.item_state_stale ?? false,
        linkedAt: link.linked_at ?? null,
      };
      const existing = byKey.get(item.itemKey);
      if (existing == null || linkedAtRank(item.linkedAt) >= linkedAtRank(existing.linkedAt)) {
        byKey.set(item.itemKey, item);
      }
    }
  }
  return [...byKey.values()].sort((a, b) => {
    const aBlocks = itemBlocks(a.state);
    const bBlocks = itemBlocks(b.state);
    if (aBlocks !== bBlocks) return aBlocks ? -1 : 1;
    return linkedAtRank(b.linkedAt).localeCompare(linkedAtRank(a.linkedAt));
  });
}

const ITEM_STATE_LABEL: Record<string, string> = {
  open: "open",
  in_progress: "in progress",
  merged: "merged",
  closed: "closed",
};

function LinkedWorkItemRow({ item }: { item: LinkedWorkItem }) {
  return (
    <span className="inline-flex items-baseline gap-2 font-mono text-sm">
      <WorkItemLink
        itemKey={item.itemKey}
        state={item.state}
        stale={item.stale}
        className="hover:underline"
      />
      <span
        className="text-xs text-fg-muted"
        title={
          item.stale
            ? "The item's state could not be read — this is a degradation, not a verdict."
            : undefined
        }
      >
        {item.state != null ? `(${ITEM_STATE_LABEL[item.state] ?? item.state})` : "(state unknown)"}
      </span>
    </span>
  );
}

export function LinkedWorkItemsCard({ runId }: { runId: string }) {
  const { data, isLoading } = useRunObservations(runId);
  // While the door answers, no card yet — it appears with its rows (or
  // its empty state), never a premature "no linked work items".
  if (isLoading && !data) return null;
  const items = linkedWorkItemsOf(data?.observations);
  return (
    <div className="rounded-md border border-line bg-panel/60 px-4 py-3">
      <h2 className="mb-2 text-xs font-medium uppercase tracking-wide text-fg-muted">
        Linked work items
      </h2>
      {items.length === 0 ? (
        // The explicit empty state (work#2120): absence is information —
        // it proves no observation-linked item can block this run's
        // deletion (the open_linked_items blocker cannot stand).
        <p className="text-xs text-fg-muted">no linked work items</p>
      ) : (
        <div className="flex flex-wrap gap-x-4 gap-y-1.5">
          {items.map((item) => (
            <LinkedWorkItemRow key={item.itemKey} item={item} />
          ))}
        </div>
      )}
    </div>
  );
}
