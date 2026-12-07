import { formatAbsoluteDateTime } from "../lib/format";

/**
 * One observation record's triage decision block (ADR-0044's read
 * surface, denkhaus/work#2031): the decision, the mandatory reason, the
 * clock and the writing run, as the row drawers of the observation
 * tables render them. A record without a decision reads the honest
 * dash line — the record's birth stays fieldless, nothing is invented.
 */
export function ObservationTriageDetail({
  decision,
  reason,
  decidedAt,
  byRun,
}: {
  decision: string | null;
  reason: string | null;
  decidedAt: string | null;
  byRun: string | null;
}) {
  if (!decision) {
    return <p className="text-xs text-fg-muted">No triage decision recorded.</p>;
  }
  return (
    <dl className="grid grid-cols-[7rem_1fr] gap-x-3 gap-y-1 text-xs">
      <dt className="text-fg-muted">Decision</dt>
      <dd className="font-mono text-fg-2">{decision}</dd>
      <dt className="text-fg-muted">Reason</dt>
      <dd className="whitespace-pre-wrap text-fg">{reason ?? "—"}</dd>
      <dt className="text-fg-muted">Decided</dt>
      <dd className="font-mono text-fg-2">{formatAbsoluteDateTime(decidedAt)}</dd>
      <dt className="text-fg-muted">By run</dt>
      <dd className="font-mono text-fg-2">{byRun ?? "—"}</dd>
    </dl>
  );
}
