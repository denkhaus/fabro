import { describeDeletionBlockers, type DeletionBlockerDetail } from "../lib/deletion-blockers";

/**
 * The deletion indicator (denkhaus/work#1842, ADR-0057; the runs-list
 * column re-work is work#1950): the run summary's
 * `deletable`/`deletion_blockers` rendered for the two surfaces the
 * design records name. Both components are fail-open: when the
 * derivation fields are ABSENT (the indicator was not evaluated for the
 * row) they render nothing extra and never fake data — the delete door
 * stays the fail-closed authority.
 */

/** The runs-list column's chip (work#1950: the column is the list's
 * only indicator surface — the badge left the title cell): a quiet mint
 * mark when the delete door stands open; a coral count chip whose title
 * carries the human meanings when the run is blocked. */
export function DeletionBadge({
  deletable,
  blockers,
}: {
  deletable?: boolean | null;
  blockers?: readonly DeletionBlockerDetail[] | null;
}) {
  if (deletable == null) return null;
  if (deletable) {
    return (
      <span
        className="relative z-10 rounded-full border border-line px-1.5 py-0.5 font-mono text-[11px] uppercase tracking-wide text-mint"
        title="This run can be deleted."
      >
        Deletable
      </span>
    );
  }
  const meanings = describeDeletionBlockers(blockers ?? []);
  return (
    <span
      className="relative z-10 rounded-full border border-coral/40 bg-coral/5 px-1.5 py-0.5 font-mono text-[11px] uppercase tracking-wide text-coral"
      title={
        meanings.length > 0
          ? `This run can't be deleted yet — ${meanings.join("; ")}.`
          : "The delete door refuses this run."
      }
    >
      {meanings.length > 0 ? `Delete blocked · ${meanings.length}` : "Delete blocked"}
    </span>
  );
}

/** The run overview's plain-text value (#1842: "the reasons in plain
 * text"): "Deletable" in the quiet mint, or "Not deletable —" followed
 * by the active reasons. */
export function DeletionIndicatorValue({
  deletable,
  blockers,
}: {
  deletable: boolean;
  blockers?: readonly DeletionBlockerDetail[] | null;
}) {
  if (deletable) {
    return <span className="text-sm text-mint">Deletable</span>;
  }
  const meanings = describeDeletionBlockers(blockers ?? []);
  return (
    <span className="text-sm text-coral">
      {meanings.length > 0 ? `Not deletable — ${meanings.join("; ")}.` : "Not deletable."}
    </span>
  );
}
