import { Link } from "react-router";

import { DataTable, estimatePageTotal, type DataTableColumn, type DataTableFilter } from "../components/data-table";
import { ObservationTriageDetail } from "../components/observation-triage-detail";
import { observationsApi } from "../lib/api-client";
import { formatAbsoluteDateTime } from "../lib/format";
import { categoryBadgeClass, workItemLinkClass, WORK_ITEM_LINK_STALE_TITLE } from "../components/badges";

/**
 * The global observations view (denkhaus/work#1200): every run's
 * observation records in one feed — type and triage state as dropdown
 * filters (user directive 2026-11-08: no checkboxes, no radios), the
 * pager rides the shared data table control (#1201). Table refinements
 * (denkhaus/work#1235): full run ids, absolute datetimes, the
 * server-resolved tracker URLs on linked items. The pager's total is
 * the server's EXACT count under the active filters (denkhaus/work#1296)
 * — the page-window estimate is only the skew fallback for an older
 * server. The linked items color by their LIVE state (#1298). The
 * triage filter carries `reviewed`, the State badge never wraps, and a
 * pager change skeletons (denkhaus/work#1423). The filter and badge
 * carry `archived` (work#1372): every record of an archived run derives
 * that terminal state at read time, filings included. The stage column
 * (denkhaus/work#1328) links each record to the stage that recorded it
 * — the recording stage's label, deep-linked into the run detail view.
 * The badge and filter carry `none` (work#2000): a note's birth state —
 * a note cannot be triaged, nothing owed, nothing decided.
 * The triage decision rides a row drawer (work#2031): clicking a row
 * expands the full block — decision, reason, decided clock, writing
 * run — where one exists, the dash line where none does. Never a
 * column: the remark must not appear in the table view, only the
 * detail. The decision bar (work#2057): a row whose triage decision
 * exists carries the orange vertical bar at the left row edge — the
 * decision's existence reads before any click, drawer untouched.
 */

export const handle = { wide: true };

interface FeedRow {
  id: string;
  runId: string;
  workflow: string;
  seq: number;
  stage: string | null;
  category: string;
  triage: string;
  text: string;
  recordedAt: string;
  decision: string | null;
  reason: string | null;
  decidedAt: string | null;
  byRun: string | null;
  items: Array<{ key: string; url: string | null; state: string | null; stale: boolean }>;
}

const TRIAGE_STYLE: Record<string, string> = {
  // A note's birth state (work#2000): a note cannot be triaged, so
  // nothing is owed and nothing was decided — the muted family, never
  // the untriaged amber.
  none: "border-line text-fg-muted",
  untriaged: "border-amber/40 text-amber",
  filed: "border-line text-fg-3",
  in_progress: "border-teal-500/40 text-teal-500",
  closed: "border-line text-fg-muted",
  // The park (work#1585) shares the untriaged amber family — the record
  // returns to the untriaged feed once the park TTL passes.
  filing_blocked: "border-amber/40 text-amber",
  // The archive (work#1372) is terminal like closed — the operator
  // archive IS the review decision, and the filings made before it stay
  // visible beside the state.
  archived: "border-line text-fg-muted",
};

const COLUMNS: Array<DataTableColumn<FeedRow>> = [
  {
    id: "recorded",
    header: "When",
    cell: (row) => <span className="font-mono text-fg-muted">{row.recordedAt}</span>,
    sortKey: "recorded",
  },
  {
    id: "run",
    header: "Run",
    cell: (row) => (
      <Link
        to={`/runs/${row.runId}/observations`}
        className="font-mono text-teal-500 hover:underline"
      >
        {row.runId}
      </Link>
    ),
  },
  {
    id: "stage",
    header: "Stage",
    // The recording stage's label links straight into the run detail
    // view at that stage (denkhaus/work#1328) — the same
    // `/runs/:id/stages/:stageId` deep link the run view's timeline
    // rows use. A positionless record keeps no stage and renders the
    // em dash.
    cell: (row) =>
      row.stage ? (
        <Link
          to={`/runs/${row.runId}/stages/${encodeURIComponent(row.stage)}`}
          className="font-mono text-teal-500 hover:underline"
        >
          {row.stage}
        </Link>
      ) : (
        <span className="text-fg-muted">—</span>
      ),
  },
  {
    id: "type",
    header: "Type",
    cell: (row) => <span className={categoryBadgeClass(row.category)}>{row.category}</span>,
  },
  {
    id: "state",
    header: "State",
    cell: (row) => (
      <span
        className={`whitespace-nowrap rounded-full border px-1.5 py-0.5 font-mono text-[11px] uppercase tracking-wide ${TRIAGE_STYLE[row.triage] ?? "border-line text-fg-muted"}`}
      >
        {row.triage.replace("_", " ")}
      </span>
    ),
  },
  {
    id: "text",
    header: "Observation",
    cell: (row) => (
      <span className="line-clamp-2 whitespace-pre-wrap text-fg-2">{row.text}</span>
    ),
  },
  {
    id: "items",
    header: "Work items",
    cell: (row) =>
      row.items.length ? (
        <span className="font-mono text-fg-3">
          {row.items.map((item, index) => (
            <span key={item.key}>
              {index > 0 && ", "}
              {item.url ? (
                <a
                  href={item.url}
                  target="_blank"
                  rel="noreferrer"
                  title={item.stale ? WORK_ITEM_LINK_STALE_TITLE : undefined}
                  className={`${workItemLinkClass(item.state, item.stale)} hover:underline`}
                >
                  {item.key}
                </a>
              ) : (
                <span
                  title={item.stale ? WORK_ITEM_LINK_STALE_TITLE : undefined}
                  className={workItemLinkClass(item.state, item.stale)}
                >
                  {item.key}
                </span>
              )}
            </span>
          ))}
        </span>
      ) : (
        <span className="text-fg-muted">—</span>
      ),
  },
];

const FILTERS: DataTableFilter[] = [
  {
    key: "category",
    label: "Type",
    kind: "select",
    options: [
      { value: "painpoint", label: "painpoint" },
      { value: "note", label: "note" },
      { value: "deferred", label: "deferred" },
    ],
  },
  {
    key: "triage",
    label: "Status",
    kind: "select",
    options: [
      { value: "none", label: "none" },
      { value: "untriaged", label: "untriaged" },
      { value: "filed", label: "filed" },
      { value: "in_progress", label: "in progress" },
      { value: "closed", label: "closed" },
      { value: "reviewed", label: "reviewed" },
      { value: "filing_blocked", label: "filing blocked" },
      { value: "archived", label: "archived" },
    ],
  },
  { key: "q", label: "Search", kind: "text", placeholder: "Text contains…" },
];

export default function ObservationsFeedView() {
  return (
    <DataTable<FeedRow>
      swrKey="observations-feed"
      columns={COLUMNS}
      filters={FILTERS}
      emptyLabel="No observations recorded yet."
      // The triage decision's read surface (work#2031): the drawer
      // renders the full block where a decision exists, the dash line
      // where none does — never a column.
      renderDetail={(row) => (
        <ObservationTriageDetail
          decision={row.decision}
          reason={row.reason}
          decidedAt={row.decidedAt}
          byRun={row.byRun}
        />
      )}
      // The decision bar (work#2057): the orange left edge marks
      // exactly the rows whose triage decision exists — binary, never
      // the kind (per-kind coloring is deliberately deferred).
      rowDecisionBar={(row) => row.decision != null}
      fetcher={async ({ page, limit, sort, filters }) => {
        const response = await observationsApi.listObservations(
          (filters.category as "painpoint" | "note" | "deferred") ?? undefined,
          (filters.triage as
            | "none"
            | "untriaged"
            | "filed"
            | "in_progress"
            | "closed"
            | "reviewed"
            | "filing_blocked"
            | "archived") ?? undefined,
          undefined,
          filters.q || undefined,
          (sort === "recorded" ? "recorded" : "-recorded") as "-recorded" | "recorded",
          limit,
          page,
        );
        const observations = response.data?.observations ?? [];
        const rows: FeedRow[] = observations.map((item) => ({
          id: `${item.run_id}-${item.seq}`,
          runId: item.run_id ?? "",
          workflow: item.workflow_name ?? "",
          seq: item.seq ?? 0,
          stage: item.stage ?? null,
          category: item.category ?? "",
          // An absent state (an old server before the rename) reads the
          // attention-free default — never a false "owes a decision".
          triage: item.state ?? "none",
          text: item.text ?? "",
          recordedAt: formatAbsoluteDateTime(item.recorded_at ?? null),
          // The triage decision row (work#2031). The client types the
          // block required, but a skew server predating the field omits
          // it — `?.` keeps the drawer honest instead of throwing.
          decision: item.triage?.decision ?? null,
          reason: item.triage?.reason ?? null,
          decidedAt: item.triage?.decided_at ?? null,
          byRun: item.triage?.by_run ?? null,
          items: (item.linked_work_items ?? [])
            .map((link) => ({
              key: link.item_key ?? "",
              url: link.item_url ?? null,
              state: link.item_state ?? null,
              stale: link.item_state_stale ?? false,
            }))
            .filter((linked) => linked.key),
        }));
        // The pager's total is the server's EXACT count under the active
        // filters (denkhaus/work#1296) — never a page-window guess. The
        // estimate stays only as the fallback for a server that predates
        // the field.
        const served = response.data?.total;
        const total = served ?? estimatePageTotal(rows.length, page, limit);
        return { rows, total };
      }}
    />
  );
}
