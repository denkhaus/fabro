import { Link, useParams } from "react-router";
import type { ObservationWorkItemLink, RunObservation } from "@qltysh/fabro-api-client";
import { Fragment, useMemo, useState } from "react";

type TypeFilter = "all" | "painpoint" | "note" | "deferred";
type StatusFilter =
  | "all"
  | "open"
  | "none"
  | "untriaged"
  | "filed"
  | "in_progress"
  | "closed"
  | "reviewed"
  | "filing_blocked"
  | "archived";

import { EmptyState, ErrorState } from "../components/state";
import { TableSkeletonRows } from "../components/data-table";
import { ObservationTriageDetail } from "../components/observation-triage-detail";
import { useRunObservations } from "../lib/queries";
import {
  categoryBadgeClass,
  workItemLinkClass,
  WORK_ITEM_LINK_STALE_TITLE,
} from "../components/badges";

const EMPTY_VALUE = "—";

/**
 * One observation's triage state — the full vocabulary the server
 * derives (work#2000). As of denkhaus/work#2031 the row's `state` IS
 * the server's read-time derivation (links and decision row beside the
 * archive overlay): a reviewed record renders `reviewed`, and
 * `filing_blocked` / `archived` / `none` are supported — the old
 * client-side links-only guess (which rendered a reviewed record
 * untriaged and knew four states) is retired to a skew fallback only.
 */
type TriageState =
  | "none"
  | "untriaged"
  | "filed"
  | "in_progress"
  | "closed"
  | "reviewed"
  | "filing_blocked"
  | "archived";

/**
 * The skew fallback for a server that predates the run list's `state`
 * field: links only, the retired client-side derivation. A state-bearing
 * record NEVER derives client-side — the server's word is the truth
 * (work#2031 decision 4).
 */
function leadingLinkState(links: Array<ObservationWorkItemLink>): TriageState {
  if (!links.length) return "untriaged";
  const states = links.map((link) => link.item_state ?? null);
  if (states.some((state) => state === "in_progress")) return "in_progress";
  if (states.some((state) => state === null || state === "open")) return "filed";
  return "closed";
}

function triageStateOf(observation: RunObservation): TriageState {
  // An absent state (an old server behind a skew) falls back to the
  // links-only derivation; anything the server sends is served as-is.
  return (
    (observation.state as TriageState | undefined) ??
    leadingLinkState(observation.linked_work_items ?? [])
  );
}

// The badge palette the global feed's TRIAGE_STYLE shares (the feed
// named it first; the run tab renders the same vocabulary the same
// way): none/archived/closed muted, untriaged and the park amber,
// in progress the active teal, filed plain, reviewed fg-3.
const TRIAGE_BADGE_CLASS: Record<TriageState, string> = {
  none: "border-line text-fg-muted",
  untriaged: "border-amber/40 text-amber",
  filed: "border-line text-fg-3",
  in_progress: "border-teal-500/40 text-teal-500",
  closed: "border-line text-fg-muted",
  reviewed: "border-line text-fg-3",
  filing_blocked: "border-amber/40 text-amber",
  archived: "border-line text-fg-muted",
};

const TRIAGE_LABEL: Record<TriageState, string> = {
  none: "none",
  untriaged: "untriaged",
  filed: "filed",
  in_progress: "in progress",
  closed: "closed",
  reviewed: "reviewed",
  filing_blocked: "filing blocked",
  archived: "archived",
};

const ITEM_STATE_LABEL: Record<string, string> = {
  open: "open",
  in_progress: "in progress",
  merged: "merged",
  closed: "closed",
};

// #1235: the shell escape stays (the tab's own container bounds at
// 96rem like the other two tables); the old own `max-w-5xl` is gone.
// The triage decision rides a row drawer (work#2031), and the state
// badge serves the server's derivation — the client-side links-only
// model is retired to a skew fallback. The decision bar (work#2057):
// a row whose triage decision exists carries the orange vertical bar
// at the left row edge — drawer untouched.
export const handle = { wide: true };

export default function RunObservations() {
  const { id } = useParams();
  const query = useRunObservations(id);
  // User decision 2026-11-10: everything visible by default — the
  // filters narrow, they never surprise.
  const [typeFilter, setTypeFilter] = useState<TypeFilter>("all");
  const [statusFilter, setStatusFilter] = useState<StatusFilter>("all");
  // The triage decision's drawer (work#2031): one record expanded at a
  // time, keyed by seq — the record's per-run identity.
  const [expandedSeq, setExpandedSeq] = useState<number | null>(null);

  const observations = useMemo<RunObservation[]>(
    () => query.data?.observations ?? [],
    [query.data],
  );
  const visible = useMemo(() => {
    return observations.filter((observation) => {
      if (typeFilter !== "all" && observation.category !== typeFilter) return false;
      if (statusFilter !== "all") {
        const triage = triageStateOf(observation);
        if (statusFilter === "open") {
          if (triage === "closed") return false;
        } else if (triage !== statusFilter) {
          return false;
        }
      }
      return true;
    });
  }, [observations, typeFilter, statusFilter]);

  // Errors get their own visible state, never a stuck skeleton
  // (denkhaus/work#1344); the busy skeleton rides the table itself.
  if (query.error) {
    return <ErrorState title="Observations failed to load" description={String(query.error)} />;
  }
  const loading = query.isLoading;
  if (!loading && !observations.length) {
    return (
      <div className="py-12">
        <EmptyState
          title="No observations"
          description="This run's stages have not recorded any observations."
        />
      </div>
    );
  }
  return (
    <div className="mx-auto max-w-[96rem] space-y-6">
      <div className="flex items-center justify-between">
        <p className="text-xs text-fg-muted">
          {visible.length} of {observations.length} observations
        </p>
        <div className="flex items-center gap-2">
          <select
            aria-label="Type filter"
            value={typeFilter}
            onChange={(event) => setTypeFilter(event.target.value as TypeFilter)}
            className="rounded-md border border-line bg-panel px-2 py-1 text-xs text-fg"
          >
            <option value="all">type: all</option>
            <option value="painpoint">type: painpoint</option>
            <option value="note">type: note</option>
            <option value="deferred">type: deferred</option>
          </select>
          <select
            aria-label="Status filter"
            value={statusFilter}
            onChange={(event) => setStatusFilter(event.target.value as StatusFilter)}
            className="rounded-md border border-line bg-panel px-2 py-1 text-xs text-fg"
          >
            <option value="all">status: all</option>
            <option value="open">status: open</option>
            <option value="none">status: none</option>
            <option value="untriaged">status: untriaged</option>
            <option value="filed">status: filed</option>
            <option value="in_progress">status: in progress</option>
            <option value="closed">status: closed</option>
            <option value="reviewed">status: reviewed</option>
            <option value="filing_blocked">status: filing blocked</option>
            <option value="archived">status: archived</option>
          </select>
        </div>
      </div>
      <div className="overflow-hidden rounded-md border border-line bg-panel">
        <table className="w-full text-sm" aria-busy={loading}>
          <thead>
            <tr className="border-b border-line bg-panel-alt text-left text-xs font-medium text-fg-3">
              <th className="px-4 py-2.5 font-medium">Stage</th>
              <th className="px-4 py-2.5 font-medium">Type</th>
              <th className="px-4 py-2.5 font-medium">State</th>
              <th className="px-4 py-2.5 font-medium">Data</th>
              <th className="px-4 py-2.5 font-medium">Work item</th>
            </tr>
          </thead>
          <tbody>
            {loading ? (
              <TableSkeletonRows columnCount={5} />
            ) : (
              visible.map((observation) => {
                const triage = triageStateOf(observation);
                // The drawer (work#2031): the row expands in place under a
                // click outside a link or control. Never a column — the
                // remark appears only in the detail.
                const expanded = expandedSeq === observation.seq;
                const toggle = () =>
                  setExpandedSeq((current) =>
                    current === observation.seq ? null : observation.seq,
                  );
                return (
                  <Fragment key={observation.seq}>
                    <tr
                      className={`cursor-pointer border-b border-line align-top last:border-b-0 border-l-[3px] ${observation.triage?.decision != null ? "border-l-orange-500" : "border-l-transparent"}`}
                      onClick={(event) => {
                        const target = event.target as HTMLElement | null;
                        if (target?.closest?.("a, button, select, input, textarea, label")) return;
                        toggle();
                      }}
                      aria-expanded={expanded}
                      title="Click to show the triage decision"
                    >
                      <td className="px-4 py-3 whitespace-nowrap font-mono text-fg-2">
                        {observation.stage ? (
                          <Link
                            to={`/runs/${encodeURIComponent(id ?? "")}/stages/${encodeURIComponent(observation.stage)}`}
                            className="text-teal-500 hover:underline"
                          >
                            {observation.stage}
                          </Link>
                        ) : (
                          EMPTY_VALUE
                        )}
                      </td>
                      <td className="px-4 py-3 whitespace-nowrap">
                        <span className={categoryBadgeClass(observation.category)}>
                          {observation.category}
                        </span>
                      </td>
                      <td className="px-4 py-3 whitespace-nowrap">
                        <span
                          className={`rounded-full border px-1.5 py-0.5 font-mono text-[11px] uppercase tracking-wide ${TRIAGE_BADGE_CLASS[triage]}`}
                        >
                          {TRIAGE_LABEL[triage]}
                        </span>
                      </td>
                      <td className="px-4 py-3 text-fg-2">
                        <span className="whitespace-pre-wrap">{observation.text}</span>
                      </td>
                      <td className="px-4 py-3 whitespace-nowrap font-mono text-fg-2">
                        {(observation.linked_work_items ?? []).length
                          ? (observation.linked_work_items ?? []).map((link) => (
                              <span key={link.item_key} className="mr-2 inline-block">
                                {link.item_url ? (
                                  <a
                                    href={link.item_url}
                                    target="_blank"
                                    rel="noreferrer"
                                    title={
                                      link.item_state_stale ? WORK_ITEM_LINK_STALE_TITLE : undefined
                                    }
                                    className={`${workItemLinkClass(link.item_state ?? null, link.item_state_stale)} hover:underline`}
                                  >
                                    {link.item_key}
                                  </a>
                                ) : (
                                  <span
                                    title={
                                      link.item_state_stale ? WORK_ITEM_LINK_STALE_TITLE : undefined
                                    }
                                    className={workItemLinkClass(
                                      link.item_state ?? null,
                                      link.item_state_stale,
                                    )}
                                  >
                                    {link.item_key}
                                  </span>
                                )}
                                {link.item_state && (
                                  <span className="ml-1 text-fg-muted">
                                    ({ITEM_STATE_LABEL[link.item_state] ?? link.item_state})
                                  </span>
                                )}
                              </span>
                            ))
                          : EMPTY_VALUE}
                      </td>
                    </tr>
                    {expanded && (
                      <tr className="border-b border-line bg-panel-alt last:border-b-0">
                        <td colSpan={5} className="px-4 py-3">
                          <ObservationTriageDetail
                            decision={observation.triage?.decision ?? null}
                            reason={observation.triage?.reason ?? null}
                            decidedAt={observation.triage?.decided_at ?? null}
                            byRun={observation.triage?.by_run ?? null}
                          />
                        </td>
                      </tr>
                    )}
                  </Fragment>
                );
              })
            )}
          </tbody>
        </table>
      </div>
    </div>
  );
}
