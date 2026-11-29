/**
 * Colored badge styles for the tracker's label vocabulary
 * (denkhaus/work#1235, user review 2026-11-10): type and priority get
 * color gradations — bug red, task blue; prio shades from p0 red to
 * p4 green; the observation categories badge like the triage states.
 * The palette rides the theme tokens (coral/amber/ice/teal/mint).
 */

const BADGE_BASE =
  "rounded-full border px-1.5 py-0.5 font-mono text-[11px] tracking-wide";

const TYPE_STYLES: Record<string, string> = {
  bug: "border-coral/50 text-coral",
  task: "border-teal-500/50 text-teal-300",
  feature: "border-mint/50 text-mint",
  epic: "border-amber/50 text-amber",
};

const PRIO_STYLES: Record<string, string> = {
  p0: "border-coral/60 text-coral",
  p1: "border-coral/40 text-amber",
  p2: "border-line text-ice-300",
  p3: "border-teal-500/40 text-teal-500",
  p4: "border-mint/50 text-mint",
};

const CATEGORY_STYLES: Record<string, string> = {
  painpoint: "border-amber/50 text-amber",
  note: "border-line text-fg-3",
  deferred: "border-ice-300/50 text-ice-300",
};

/** `type:bug` → red, `type:task` → blue, … unknown types stay neutral. */
export function typeBadgeClass(type: string): string {
  return `${BADGE_BASE} ${TYPE_STYLES[type] ?? "border-line text-fg-muted"}`;
}

/** `p0` → red through `p4` → green; unknown priorities stay neutral. */
export function prioBadgeClass(prio: string): string {
  return `${BADGE_BASE} ${PRIO_STYLES[prio] ?? "border-line text-fg-muted"}`;
}

/** `painpoint` → amber, `deferred` → ice, `note` → neutral — the observation type badge. */
export function categoryBadgeClass(category: string): string {
  return `${BADGE_BASE} ${CATEGORY_STYLES[category] ?? "border-line text-fg-muted"}`;
}

/**
 * Styles a raw tracker label for the detail view's badge row: the
 * `prio:`/`type:` families take their colors, everything else stays
 * the neutral label chip.
 */
export function labelBadgeClass(label: string): string {
  if (label.startsWith("prio:")) {
    return prioBadgeClass(label.slice("prio:".length));
  }
  if (label.startsWith("type:")) {
    return typeBadgeClass(label.slice("type:".length));
  }
  return `${BADGE_BASE} border-line text-fg-muted`;
}

/**
 * The work-item link state colors (denkhaus/work#1298, unified per the
 * 2026-11-20 directive): every link to a work item renders color-coded
 * by its state, and the SAME logical state wears the SAME color on
 * every surface. One vocabulary feeds this map — the enriched live
 * state (open, in_progress, merged, closed; #1237/#1173). The raw
 * tracker state (open/closed) joins it through trackerItemState():
 * the tracker closes items COMPLETED-ONLY (the provider hardcodes
 * state_reason completed), so a tracker `closed` IS the landed-work
 * state the enriched vocabulary calls `merged`. open amber (demands
 * work), in_progress teal-500 (active), merged mint (done), closed
 * fg-muted (settled without landing). An unresolved state stays plain
 * fg-3 — never a false color for a state the tracker could not
 * resolve.
 */
const WORK_ITEM_STATE_TEXT: Record<string, string> = {
  open: "text-amber",
  in_progress: "text-teal-500",
  merged: "text-mint",
  closed: "text-fg-muted",
};

/**
 * The raw tracker state → the shared live-state vocabulary
 * (work#1511's one-vocabulary rule). The tracker closes items
 * COMPLETED-ONLY, so its `closed` maps to `merged` — the work table's
 * done-links wear the same mint the observations table paints for the
 * same landed work. Unknown states pass through unchanged.
 */
export function trackerItemState(state: string | null | undefined): string | null {
  if (state == null) return null;
  return state === "closed" ? "merged" : state;
}

/** Tooltip naming the degradation behind a stale null state (#1298). */
export const WORK_ITEM_LINK_STALE_TITLE =
  "live state stale — tracker read failed";

/**
 * The className for one work-item link (anchor or plain key text),
 * colored by its live state. A null state whose `stale` flag is set —
 * the tracker read FAILED rather than resolved (decision D, #1298) —
 * keeps the plain color but gains a persistent dotted underline so the
 * degradation reads as degraded, not as a verdict.
 */
export function workItemLinkClass(
  itemState: string | null | undefined,
  stale?: boolean | null,
): string {
  if (itemState == null) {
    return stale
      ? "text-fg-3 underline decoration-dotted underline-offset-2"
      : "text-fg-3";
  }
  return WORK_ITEM_STATE_TEXT[itemState] ?? "text-fg-3";
}
