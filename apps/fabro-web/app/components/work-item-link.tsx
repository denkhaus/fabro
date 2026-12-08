import { Link } from "react-router";

import { workItemLinkClass } from "./badges";

/** The in-app route of one tracker item. The key rides a query parameter
 * and stays opaque (the work table's decision). */
export function workItemPath(itemKey: string): string {
  return `/work/item?key=${encodeURIComponent(itemKey)}`;
}

/** The provider-stable work-item key form (`owner/repo#123`): the
 * shape test every surface that holds a claimed seed id runs before it
 * treats the id as an item association — a seed id that only looks
 * like a project-local seed stays an identity chip, never a link into
 * the tracker view. The same shape the work view's key search accepts
 * (work.tsx `isItemKeyQuery`'s full-key arm). */
export function isWorkItemKey(value: string): boolean {
  return /^[\w.-]+\/[\w.-]+#\d+$/.test(value.trim());
}

export interface WorkItemLinkProps {
  itemKey:  string;
  /** The link's own layout classes (font, size, chip shape) — no color:
   * the color always comes from the state vocabulary below. */
  className: string;
  /** The item's live state in the shared vocabulary (badges.ts,
   * denkhaus/work#1298/#1511): open, in_progress, merged, closed.
   * Absent when the state is unknown — the neutral look, never a
   * surface-specific color. */
  state?: string | null;
  /** True when an absent `state` is a degradation (the tracker read
   * failed — #1364): the link keeps the neutral color but gains the
   * dotted underline. */
  stale?: boolean | null;
}

/** A provider-stable work-item key (`owner/repo#123`) as a link to the
 * tracker item — the one place the app formats that route. The link's
 * color rides the ONE application-wide work-item state vocabulary
 * (denkhaus/work#1511): the same `workItemLinkClass` the observations
 * and work-table surfaces use, so a state wears the same color on every
 * surface. */
export function WorkItemLink({
  itemKey,
  className,
  state,
  stale,
}: WorkItemLinkProps) {
  return (
    <Link
      to={workItemPath(itemKey)}
      className={`${className} ${workItemLinkClass(state, stale)}`}
    >
      {itemKey}
    </Link>
  );
}
