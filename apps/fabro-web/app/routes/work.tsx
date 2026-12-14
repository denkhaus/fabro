import { Link, useOutlet, useSearchParams } from "react-router";
import { useState } from "react";
import useSWR, { useSWRConfig } from "swr";

import { workItemsApi } from "../lib/api-client";
import { ListWorkItemsPriorityEnum } from "@qltysh/fabro-api-client";
import type {
  ListWorkItemsDirectionEnum,
  ListWorkItemsSortEnum,
  ListWorkItemsStateEnum,
  Run,
  WorkItem,
} from "@qltysh/fabro-api-client";
import {
  DataTable,
  estimatePageTotal,
  type DataTableColumn,
  type DataTableFilter,
} from "../components/data-table";
import { EmptyState, ErrorState, LoadingState } from "../components/state";
import { Markdown } from "../components/stage-renderers/primitives";
import { WorkItemLockBadge } from "../components/work-item-lock-badge";
import { formatAbsoluteDateTime, formatAbsoluteTs, formatRelativeTime } from "../lib/format";
import {
  labelBadgeClass,
  prioBadgeClass,
  trackerItemState,
  typeBadgeClass,
  workItemLinkClass,
} from "../components/badges";

/**
 * The work items view (denkhaus/work#1199): the tracker's read surface
 * in the web app — read-only (mutations stay on the CLI in v1), paged
 * and filtered through the shared data table control (#1201), with the
 * lane/priority/type filters the tracker's labels carry and the status
 * (open/closed/all) door the state param serves (denkhaus/work#1665).
 * The first column is Filed — when the item was created — ordering
 * the loaded page (denkhaus/work#1852).
 * The key link colors by the item's own live state (#1298 — the same
 * palette the observation surfaces share).
 */

export const handle = { wide: true };

const LANE_OPTIONS = [
  { value: "loop", label: "loop" },
  { value: "develop", label: "develop" },
  { value: "architect", label: "architect" },
  { value: "conductor", label: "conductor" },
];

const TYPE_OPTIONS = [
  { value: "type:bug", label: "bug" },
  { value: "type:feature", label: "feature" },
  { value: "type:task", label: "task" },
  { value: "type:epic", label: "epic" },
];

interface WorkItemRow {
  id: string;
  key: string;
  title: string;
  priority: string;
  lane: string;
  type: string;
  state: string | null;
  /** The operator lock (denkhaus/work#1420) as the door stamped it:
   * undefined when the door omitted the field — the badge renders
   * nothing, never a fake verdict. */
  locked?: boolean;
  url: string;
  updatedAt: string;
  /** The filed instant as epoch milliseconds; null when no date is known. */
  filedAt: number | null;
}

/**
 * The creation date an item carries from the retired seeds tracker
 * (ADR-0032): migrated items carry the IMPORT time as their tracker
 * creation date, and the date they were really filed as this body
 * trailer — the same read the friction score does. The list answer
 * already carries every body, so reading it costs one regex per row
 * and no extra request.
 */
const ORIGINAL_CREATED = /Original-Created: (\d{4}-\d{2}-\d{2}T[\d:.]+Z)/;

/** When an item was filed: the Original-Created trailer, else the tracker's creation date. */
export function filedDate(item: Pick<WorkItem, "body" | "createdAt">): string | null {
  const original = item.body?.match(ORIGINAL_CREATED)?.[1];
  if (original) return original;
  return item.createdAt ?? null;
}

function filedCell(row: WorkItemRow): React.ReactNode {
  if (row.filedAt == null) {
    return <span className="text-fg-muted">Not available</span>;
  }
  const iso = new Date(row.filedAt).toISOString();
  return (
    <span
      className="whitespace-nowrap font-mono text-xs text-fg-muted"
      title={formatAbsoluteTs(iso)}
    >
      {formatRelativeTime(iso)}
    </span>
  );
}

/**
 * The data-table control's sort string (`<key>`, `-<key>` for
 * descending) as the list door's parameter pair: the column, and the
 * direction (`asc` unless the control asked for descending).
 */
export function splitSort(
  sort: string | null | undefined,
): [string | undefined, "asc" | "desc" | undefined] {
  if (!sort) return [undefined, undefined];
  return sort.startsWith("-") ? [sort.slice(1), "desc"] : [sort, "asc"];
}

/**
 * The freshness line (denkhaus/work#1853): the work-item view is
 * write-invalidation only — a foreign edit stays invisible until the
 * refresh door runs — so the header names when the view was last
 * refreshed, the relative time with the absolute time as its tooltip.
 * Nothing when the server serves no view.
 */
export function viewFreshnessNote(viewFetchedAt: string | null | undefined): React.ReactNode {
  if (!viewFetchedAt) return null;
  return (
    <span title={formatAbsoluteDateTime(viewFetchedAt)}>
      View refreshed {formatRelativeTime(viewFetchedAt)}
    </span>
  );
}

function labelValue(labels: string[], prefix: string): string {
  return labels.find((label) => label.startsWith(prefix))?.slice(prefix.length) ?? "—";
}

/** The project whose items the table lists. */
const PROJECT = "fabro";

/**
 * Whether a search text is an item key rather than a title/body search:
 * a bare number (relative to the project's tracker repository) or a
 * full key (`owner/repo#12`). The list's text query searches title and
 * body only, so a key goes through the key-addressed door instead —
 * which also finds closed items whatever the status filter says.
 */
export function isItemKeyQuery(query: string): boolean {
  const trimmed = query.trim();
  return (
    (trimmed.length > 0 && [...trimmed].every((char) => char >= "0" && char <= "9")) ||
    /^[\w.-]+\/[\w.-]+#\d+$/.test(trimmed)
  );
}

/** One item by key search text; null when no item answers. */
async function fetchItemRow(query: string): Promise<WorkItemRow | null> {
  let key = query.trim();
  if (!key.includes("#")) {
    const project = await workItemsApi.retrieveWorkProject(PROJECT);
    key = `${project.data.trackerRepo ?? ""}#${key}`;
  }
  try {
    const item = (await workItemsApi.getWorkItem(key, PROJECT)).data;
    return item ? toRow(item) : null;
  } catch {
    return null;
  }
}

function toRow(item: WorkItem): WorkItemRow {
  return {
    id: item.itemKey ?? item.url,
    key: item.itemKey ?? "",
    title: item.title ?? "",
    priority: labelValue(item.labels ?? [], "prio:"),
    lane: labelValue(item.labels ?? [], "lane:"),
    type: labelValue(item.labels ?? [], "type:"),
    // work#1511: the raw tracker state joins the shared live-state
    // vocabulary (completed-only closures ARE merged work) so the
    // table's links wear the observations table's per-state colors.
    state: trackerItemState(item.state ?? null),
    locked: item.locked,
    url: item.url ?? "",
    updatedAt: item.updatedAt ?? "",
    filedAt: epochMillis(filedDate(item)),
  };
}

function epochMillis(iso: string | null): number | null {
  if (iso == null) return null;
  const millis = Date.parse(iso);
  return Number.isNaN(millis) ? null : millis;
}

const COLUMNS: Array<DataTableColumn<WorkItemRow>> = [
  {
    id: "filed",
    header: "Filed",
    cell: filedCell,
    // The door has no creation sort (its enum is priority and updated),
    // so the header orders the LOADED PAGE in the browser — and the
    // control says so while it is active.
    // The server sorts `filed` over the whole project (denkhaus/work#1853);
    // the page-only client sort of #1852 left with it.
    sortKey: "filed",
  },
  {
    id: "key",
    header: "Key",
    cell: (row) => (
      // The key rides a QUERY parameter (the same decision as the API
      // door): it is opaque (`owner/repo#n`), and a slash inside a path
      // segment is not routable — the router decodes before matching
      // and the segment splits (the live deep link fell back to the
      // list, 2026-11-10).
      <span className="inline-flex items-center gap-1.5">
        <Link
          to={`/work/item?key=${encodeURIComponent(row.key)}`}
          className={`font-mono ${workItemLinkClass(row.state)} hover:underline`}
        >
          {row.key}
        </Link>
        {/* The operator lock's table indicator (denkhaus/work#2058):
            beside the identity, so a locked item reads as locked where
            the operator scans for claimable work. */}
        <WorkItemLockBadge locked={row.locked} />
      </span>
    ),
    // The key is an opaque string: the column sorts by it (work#1853).
    sortKey: "key",
  },
  { id: "title", header: "Title", cell: (row) => row.title, sortKey: "title" },
  {
    id: "priority",
    header: "Prio",
    cell: (row) =>
      row.priority === "—" ? (
        ""
      ) : (
        <span className={prioBadgeClass(row.priority)}>{row.priority}</span>
      ),
    sortKey: "priority",
  },
  {
    id: "type",
    header: "Type",
    cell: (row) =>
      row.type === "—" ? "" : <span className={typeBadgeClass(row.type)}>{row.type}</span>,
  },
  {
    id: "lane",
    header: "Lane",
    cell: (row) => (row.lane === "—" ? "" : <span className="font-mono">{row.lane}</span>),
  },
];

// The select's options format from the generated client enum
// (work#2234): the spec's priority family is the one owner — a
// hand-written literal list here is the drift the item removed.
const PRIORITY_OPTIONS = Object.values(ListWorkItemsPriorityEnum).map((value) => ({
  value,
  label: value,
}));

const STATUS_OPTIONS = [
  { value: "open", label: "open" },
  { value: "closed", label: "closed" },
  { value: "all", label: "all" },
];

// Selects first, free-text Search last — the observations table's
// toolbar order.
const FILTERS: DataTableFilter[] = [
  { key: "lane", label: "Lane", kind: "select", options: LANE_OPTIONS },
  { key: "label", label: "Type", kind: "select", options: TYPE_OPTIONS },
  { key: "priority", label: "Priority", kind: "select", options: PRIORITY_OPTIONS },
  { key: "status", label: "Status", kind: "select", options: STATUS_OPTIONS },
  { key: "query", label: "Search", kind: "text", placeholder: "Search title, body, or key…" },
];

export default function WorkItemsView() {
  // A child route (/work/item?key=…) replaces the list when active —
  // the parent must render the Outlet for the child to appear at all
  // (the detail silently never showed while the list had no Outlet).
  const outlet = useOutlet();
  if (outlet) {
    return outlet;
  }
  return (
    <DataTable<WorkItemRow>
      swrKey="work-items"
      columns={COLUMNS}
      filters={FILTERS}
      emptyLabel="No open work items."
      fetcher={async ({ page, limit, sort, filters }) => {
        if (filters.query && isItemKeyQuery(filters.query)) {
          const row = await fetchItemRow(filters.query);
          return { rows: row ? [row] : [], total: row ? 1 : 0 };
        }
        // The sort rides the runs list's parameter pair (denkhaus/work#1853):
        // the control's `<key>` / `-<key>` splits into the column and the
        // direction, and the server orders the WHOLE project before it
        // cuts the page — no client-side re-order of the loaded page. The
        // pager's total is the server's exact count (denkhaus/work#1296).
        const [column, direction] = splitSort(sort);
        const response = await workItemsApi.listWorkItems(
          "fabro",
          filters.query ? undefined : filters.lane,
          filters.query || undefined,
          limit,
          filters.label || undefined,
          // The priority filter rides the prio: label prefix server-side
          // (denkhaus/work#1665) — the same label mechanism as the lane
          // and raw label filters. The spec enum (work#1669) types the
          // client parameter; the select's options are exactly p0-p4
          // (work#2234 — the read side carries the full family).
          filters.priority ? (filters.priority as ListWorkItemsPriorityEnum) : undefined,
          column as ListWorkItemsSortEnum | undefined,
          direction as ListWorkItemsDirectionEnum | undefined,
          // The status filter is the state param (denkhaus/work#1665).
          // The census read is THIS view's default (the operator's 2026-12-05
          // bug: the select displayed "all" while unset stayed the server's
          // OPEN default — 588 shown, 1617 existing). Only an explicit
          // open/closed narrows; unset and "all" both read the census.
          (filters.status === "open" || filters.status === "closed"
            ? filters.status
            : "all") as ListWorkItemsStateEnum,
          undefined,
          page,
        );
        const items = response.data?.data ?? [];
        const rows: WorkItemRow[] = items.map(toRow);
        const served = response.data?.total;
        const total = served ?? estimatePageTotal(rows.length, page, limit);
        return { rows, total, note: viewFreshnessNote(response.data?.viewFetchedAt) };
      }}
    />
  );
}

/**
 * The claiming-runs panel (denkhaus/work#1536, renamed work#2120 — it
 * reads the CLAIM ledger, so "linked" was a concept mislabel against
 * the glossary): the runs that claimed this item as link badges — one
 * badge per run id, each linking to the run's detail view, ordered
 * newest first (the door's own order; the whole claim history,
 * released claims included). An item no run ever claimed renders the
 * quiet "no claiming runs" note, never a missing section; a door
 * failure degrades to the same quiet note so the panel never blocks
 * the item read.
 */
function LinkedRunsPanel({ itemKey }: { itemKey: string }) {
  const { data, error } = useSWR(
    ["work-item-runs", itemKey],
    async () => (await workItemsApi.getWorkItemRuns(itemKey, "fabro")).data.runs,
  );
  // While the door answers, no panel yet — it appears with its badges
  // (or its quiet note), never a premature "no claiming runs".
  if (!data && !error) {
    return null;
  }
  const runs: Run[] = error ? [] : (data ?? []);
  return (
    <div className="rounded-md border border-line bg-panel/60 px-4 py-3">
      <h2 className="mb-2 text-xs font-medium uppercase tracking-wide text-fg-muted">
        Claiming runs
      </h2>
      {runs.length === 0 ? (
        // The empty state AND the degraded state share one quiet note:
        // neither a missing section nor an error banner on the panel.
        <p className="text-xs text-fg-muted">
          {error ? "claiming runs unavailable" : "no claiming runs"}
        </p>
      ) : (
        <div className="flex flex-wrap gap-1.5">
          {runs.map((run) => (
            <Link
              key={run.id}
              to={`/runs/${encodeURIComponent(run.id)}`}
              title={run.title}
              className="rounded border border-line bg-panel px-2 py-1 font-mono text-xs text-teal-500 hover:underline"
            >
              {run.id}
            </Link>
          ))}
        </div>
      )}
    </div>
  );
}

/**
 * The detail page's editor row (denkhaus/work#1414): the lane dropdown
 * (the project's declared lanes + an explicit "none") wired to
 * `laneWorkItem`, and the priority dropdown (0-4) wired to the priority
 * door — both USER-surface moves the server refuses for run workers,
 * so the web is the operator's click surface for them. A move
 * refreshes the detail read through the same SWR key, so the labels
 * follow immediately; a failed move degrades to a title-tooltipped
 * note instead of an error banner (the read never blocks on it).
 */
function WorkItemEditors({ item }: { item: WorkItem }) {
  const itemKey = item.itemKey ?? "";
  const { data: project } = useSWR(
    itemKey ? ["work-item-project", itemKey] : null,
    async () => (await workItemsApi.retrieveWorkProject(PROJECT)).data ?? null,
  );
  const { mutate } = useSWRConfig();
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  async function apply(move: () => Promise<unknown>) {
    setBusy(true);
    setError(null);
    try {
      await move();
      await mutate(["work-item", itemKey]);
    } catch (cause) {
      setError(String(cause));
    } finally {
      setBusy(false);
    }
  }

  // The lane the item's own label carries ("—" carries no lane label);
  // the priority the item's own field carries, defaulting like the
  // tracker's read (2) so the select always shows a valid option.
  const lane = labelValue(item.labels ?? [], "lane:");
  const priority = item.priority ?? 2;
  const lanes = Object.keys(project?.laneLabels ?? {}).sort();

  return (
    <div className="flex flex-wrap items-center gap-3 text-xs">
      <label className="flex items-center gap-1.5 text-fg-muted">
        Lane
        <select
          aria-label="Item lane"
          value={lane === "—" ? "" : lane}
          disabled={busy || itemKey === ""}
          onChange={(event) =>
            void apply(() =>
              workItemsApi.laneWorkItem(PROJECT, {
                itemKey,
                lane: event.target.value === "" ? null : event.target.value,
              }),
            )
          }
          className="rounded border border-line bg-panel px-1.5 py-1 font-mono text-fg"
        >
          <option value="">none</option>
          {lanes.map((name) => (
            <option key={name} value={name}>
              {name}
            </option>
          ))}
        </select>
      </label>
      <label className="flex items-center gap-1.5 text-fg-muted">
        Priority
        <select
          aria-label="Item priority"
          value={String(priority)}
          disabled={busy || itemKey === ""}
          onChange={(event) =>
            void apply(() =>
              workItemsApi.priorityWorkItem(PROJECT, {
                itemKey,
                priority: Number(event.target.value),
              }),
            )
          }
          className="rounded border border-line bg-panel px-1.5 py-1 font-mono text-fg"
        >
          {[0, 1, 2, 3, 4].map((level) => (
            <option key={level} value={String(level)}>
              p{level}
            </option>
          ))}
        </select>
      </label>
      {error && (
        <span className="text-red-400" title={error}>
          move failed — see the tracker
        </span>
      )}
    </div>
  );
}

export function WorkItemDetail() {
  const [searchParams] = useSearchParams();
  const key = searchParams.get("key");
  // Key-addressed fetch (denkhaus/work#1235): the list's text query
  // searches title and body, so the detail reads its own door. The
  // generated client orders the QUERY param first: (itemKey, projectId).
  const {
    data: item,
    isLoading,
    error,
  } = useSWR(
    ["work-item", key],
    async () => (await workItemsApi.getWorkItem(key ?? "", "fabro")).data ?? null,
  );

  if (isLoading) {
    return <LoadingState label="Loading work item…" />;
  }
  if (error) {
    return <ErrorState title="Work item failed to load" description={String(error)} />;
  }
  if (!item || (item.itemKey && key && item.itemKey !== key)) {
    return (
      <div className="py-12">
        <EmptyState
          title="Work item not found"
          description={`No item matches ${key ?? "this key"}.`}
        />
      </div>
    );
  }
  return (
    <div className="mx-auto max-w-4xl space-y-4">
      <div className="flex flex-wrap items-baseline gap-3">
        <h1 className="text-lg font-medium text-fg">{item.title}</h1>
        <span className="font-mono text-sm text-teal-500">{item.itemKey}</span>
        {/* The operator lock's detail indicator (denkhaus/work#2058):
            the live case (work#1682) read locked-in-the-store as
            free-to-claim in the web. */}
        <WorkItemLockBadge locked={item.locked} />
        <Link
          to={`/work?${new URLSearchParams(searchParams).toString()}`}
          className="ml-auto text-xs text-fg-muted hover:text-fg"
        >
          back to the list
        </Link>
      </div>
      <div className="flex flex-wrap gap-1.5">
        {(item.labels ?? []).map((label) => (
          <span key={label} className={labelBadgeClass(label)}>
            {label}
          </span>
        ))}
      </div>
      <WorkItemEditors item={item} />
      {item.itemKey && <LinkedRunsPanel itemKey={item.itemKey} />}
      <div className="rounded-md border border-line bg-panel/60 px-4 py-3 text-sm">
        <Markdown content={item.body ?? ""} />
      </div>
      {item.url && (
        <a
          href={item.url}
          target="_blank"
          rel="noreferrer"
          className="inline-block text-xs text-teal-500 hover:underline"
        >
          open in the tracker ↗
        </a>
      )}
    </div>
  );
}
