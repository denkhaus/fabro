import { Fragment, useCallback, useMemo, useState } from "react";
import { Link, useSearchParams } from "react-router";
import useSWR from "swr";

/**
 * One column of the data table (denkhaus/work#1201). `sortKey` absent —
 * the column renders without the sort affordance; sorting is a REQUEST
 * parameter (the fetcher carries it), never a client-side re-order of
 * the current page.
 */
export interface DataTableColumn<Row> {
  id: string;
  header: string;
  cell: (row: Row) => React.ReactNode;
  sortKey?: string;
  align?: "left" | "right";
  className?: string;
}

/**
 * One filter the toolbar renders beside the pager: a free-text input or
 * a select; the value rides the URL search params under `key`.
 */
export interface DataTableFilter {
  key: string;
  label: string;
  kind: "text" | "select";
  options?: Array<{ value: string; label: string }>;
  placeholder?: string;
}

/**
 * The fetcher contract: server-paged rows plus the total that pages the
 * pager. `sort` is `<key>` or `-<key>` for descending. `note` is an
 * optional line the header shows beside the item count — a list's own
 * honesty line (the work items name when their view was refreshed,
 * denkhaus/work#1853); absent renders nothing.
 */
export type DataTableFetcher<Row> = (args: {
  page: number;
  limit: number;
  sort: string | null;
  filters: Record<string, string>;
}) => Promise<{ rows: Row[]; total: number; note?: React.ReactNode }>;

/**
 * A click (or Enter) on a row lands on a link, button or form control —
 * the interaction inside the cell wins, the expand never fires. The
 * drawer itself is reached by clicking the row anywhere else.
 */
function clickedInteractiveControl(event: React.MouseEvent<HTMLTableRowElement>): boolean {
  const target = event.target as HTMLElement | null;
  return Boolean(target?.closest?.("a, button, select, input, textarea, label"));
}

/**
 * The page-window total estimate a fetcher falls back to when the
 * backend names NO total — an older server behind a skew, or a provider
 * without a counting read. Both real feeds carry exact totals since
 * denkhaus/work#1296 (the observations feed's SQL count, the tracker's
 * total_count); this estimate must never mask a served total.
 */
export function estimatePageTotal(rowsOnPage: number, page: number, limit: number): number {
  return rowsOnPage < limit ? (page - 1) * limit + rowsOnPage : (page + 1) * limit;
}

const PAGE_SIZES = [10, 25, 50, 100];

/** How many skeleton rows every table's busy state shows. */
export const TABLE_SKELETON_ROW_COUNT = 5;

/**
 * The one shared table busy state (denkhaus/work#1344): pulsing
 * placeholder rows shown while a table's rows are in flight — over
 * stale rows when the fetcher keeps them — and cleared on arrival or
 * error (the error renders its own visible state, never a stuck
 * skeleton). The reusable data table control owns the visual; the
 * table surfaces that predate the control import it until they
 * migrate. Pair with `aria-busy` on the table element.
 */
export function TableSkeletonRows({
  columnCount,
  rowCount = TABLE_SKELETON_ROW_COUNT,
}: {
  columnCount: number;
  rowCount?: number;
}) {
  return Array.from({ length: rowCount }, (_, index) => (
    <tr
      key={`table-skeleton-${index}`}
      className="border-b border-line last:border-b-0"
      aria-hidden="true"
    >
      {Array.from({ length: columnCount }, (_, column) => (
        <td key={column} className="px-4 py-3">
          <span className="inline-block h-3 w-24 animate-pulse rounded bg-line" />
        </td>
      ))}
    </tr>
  ));
}

export function DataTable<Row extends { id: string }>({
  columns,
  filters,
  fetcher,
  emptyLabel,
  swrKey,
  renderDetail,
  rowDecisionBar,
}: {
  columns: Array<DataTableColumn<Row>>;
  filters: DataTableFilter[];
  fetcher: DataTableFetcher<Row>;
  emptyLabel: string;
  swrKey: string;
  /**
   * Optional row drawer (work#2031): when given, a row expands in
   * place — a full-width row under it renders `renderDetail(row)`.
   * A drawer, never a column: the remark appears only in the detail.
   * One row is open at a time; clicking another row moves it. Clicks
   * on links and controls inside a row never toggle.
   */
  renderDetail?: (row: Row) => React.ReactNode;
  /**
   * Optional decision-bar marker (work#2057): names the rows whose
   * triage decision exists. A marked row carries a visible orange
   * vertical bar at the left row edge (~3px, full row height); every
   * other row carries the same-width border transparent, so both row
   * kinds keep the identical first-column geometry and only the color
   * is binary. The bar is purely visual — the click/Enter drawer
   * contract is untouched. Surfaces without the prop render no border
   * at all.
   */
  rowDecisionBar?: (row: Row) => boolean;
}) {
  const [searchParams, setSearchParams] = useSearchParams();
  const [expandedId, setExpandedId] = useState<string | null>(null);
  const page = Math.max(1, Number(searchParams.get("page") ?? "1") || 1);
  const limit = Number(searchParams.get("limit") ?? "10") || 10;
  const sort = searchParams.get("sort");

  const filterValues = useMemo(() => {
    const values: Record<string, string> = {};
    for (const filter of filters) {
      const value = searchParams.get(filter.key);
      if (value) values[filter.key] = value;
    }
    return values;
  }, [filters, searchParams]);

  const requestArgs = { page, limit, sort, filters: filterValues };
  const { data, isLoading, error } = useSWR(
    [swrKey, page, limit, sort, JSON.stringify(filterValues)],
    () => fetcher(requestArgs),
    { keepPreviousData: true },
  );

  const updateParams = useCallback(
    (mutate: (params: URLSearchParams) => void) => {
      setSearchParams(
        (previous) => {
          const next = new URLSearchParams(previous);
          mutate(next);
          return next;
        },
        { replace: false },
      );
    },
    [setSearchParams],
  );

  const total = data?.total ?? 0;
  const pageCount = Math.max(1, Math.ceil(total / limit));
  const currentPage = Math.min(page, pageCount);
  const windowStart = Math.max(1, Math.min(currentPage - 2, pageCount - 4));
  const windowEnd = Math.min(pageCount, windowStart + 4);

  const setSort = (column: DataTableColumn<Row>) => {
    if (column.sortKey == null) return;
    updateParams((params) => {
      const nextSort = sort === column.sortKey ? `-${column.sortKey}` : column.sortKey;
      params.set("sort", nextSort);
      params.delete("page");
    });
  };

  const rows = data?.rows ?? [];
  const filtered = filters.some((filter) => filterValues[filter.key] != null);

  return (
    <div className="mx-auto max-w-[96rem] space-y-3">
      <div className="flex flex-wrap items-center gap-2">
        {filters.map((filter) =>
          filter.kind === "text" ? (
            <input
              key={filter.key}
              type="search"
              placeholder={filter.placeholder ?? filter.label}
              aria-label={filter.label}
              defaultValue={filterValues[filter.key] ?? ""}
              onChange={(event) =>
                updateParams((params) => {
                  if (event.target.value) params.set(filter.key, event.target.value);
                  else params.delete(filter.key);
                  params.delete("page");
                })
              }
              className="w-48 rounded-md border border-line bg-panel px-2.5 py-1.5 text-sm text-fg outline-none focus:border-line-strong"
            />
          ) : (
            <select
              key={filter.key}
              aria-label={filter.label}
              value={filterValues[filter.key] ?? ""}
              onChange={(event) =>
                updateParams((params) => {
                  if (event.target.value) params.set(filter.key, event.target.value);
                  else params.delete(filter.key);
                  params.delete("page");
                })
              }
              className="rounded-md border border-line bg-panel px-2.5 py-1.5 text-sm text-fg outline-none focus:border-line-strong"
            >
              <option value="">{filter.label}: all</option>
              {(filter.options ?? []).map((option) => (
                <option key={option.value} value={option.value}>
                  {option.label}
                </option>
              ))}
            </select>
          ),
        )}
        <span className="ml-auto flex items-baseline gap-3 font-mono text-xs text-fg-muted">
          {data?.note}
          <span>
            {total} item{total === 1 ? "" : "s"}
          </span>
        </span>
      </div>

      <div className="overflow-hidden rounded-md border border-line bg-panel">
        <div className="max-h-[70vh] overflow-y-auto">
          <table className="w-full text-sm" aria-busy={isLoading}>
            <thead className="sticky top-0 z-10 bg-panel-alt">
              <tr className="border-b border-line text-left text-xs font-medium text-fg-3">
                {columns.map((column) => (
                  <th
                    key={column.id}
                    className={`px-4 py-2.5 font-medium ${column.align === "right" ? "text-right" : ""} ${column.className ?? ""}`}
                  >
                    {column.sortKey == null ? (
                      column.header
                    ) : (
                      <button
                        type="button"
                        onClick={() => setSort(column)}
                        className="inline-flex items-center gap-1 hover:text-fg"
                      >
                        {column.header}
                        {sort === column.sortKey && <span aria-hidden>▲</span>}
                        {sort === `-${column.sortKey}` && <span aria-hidden>▼</span>}
                      </button>
                    )}
                  </th>
                ))}
              </tr>
            </thead>
            <tbody>
              {/* The skeleton rides EVERY in-flight rows fetch
                  (denkhaus/work#1423): a pager page or filter change
                  skeletons over the stale rows instead of freezing them.
                  keepPreviousData holds the old rows in `data`, so the
                  old `rows.length === 0` gate hid the skeleton past the
                  initial load; SWR's isLoading stays true for the new
                  key until its own data lands, and false during a
                  same-key revalidation — those keep the rows visible. */}
              {isLoading ? (
                <TableSkeletonRows columnCount={columns.length} />
              ) : (
                rows.map((row) => {
                  const expanded = renderDetail != null && expandedId === row.id;
                  // The decision bar (work#2057): the marker's rows
                  // carry the orange left edge, the rest the same
                  // width transparent — equal geometry, binary color.
                  // Exactly one border-left-color class lands per row.
                  const decisionBarClass = rowDecisionBar
                    ? `border-l-[3px] ${rowDecisionBar(row) ? "border-l-orange-500" : "border-l-transparent"}`
                    : "";
                  return (
                    <Fragment key={row.id}>
                      <tr
                        className={`border-b border-line align-top hover:bg-overlay/40 last:border-b-0 ${decisionBarClass}`}
                        onClick={
                          renderDetail
                            ? (event) => {
                                if (clickedInteractiveControl(event)) return;
                                setExpandedId((current) => (current === row.id ? null : row.id));
                              }
                            : undefined
                        }
                        onKeyDown={
                          renderDetail
                            ? (event) => {
                                if (event.key !== "Enter") return;
                                setExpandedId((current) => (current === row.id ? null : row.id));
                              }
                            : undefined
                        }
                        tabIndex={renderDetail ? 0 : undefined}
                        aria-expanded={renderDetail ? expanded : undefined}
                        aria-controls={renderDetail ? `${row.id}-detail` : undefined}
                        style={renderDetail ? { cursor: "pointer" } : undefined}
                      >
                        {columns.map((column) => (
                          <td
                            key={column.id}
                            className={`px-4 py-3 ${column.align === "right" ? "text-right" : ""} ${column.className ?? ""}`}
                          >
                            {column.cell(row)}
                          </td>
                        ))}
                      </tr>
                      {expanded && renderDetail && (
                        <tr
                          id={`${row.id}-detail`}
                          className="border-b border-line bg-panel-alt last:border-b-0"
                        >
                          <td colSpan={columns.length} className="px-4 py-3">
                            {renderDetail(row)}
                          </td>
                        </tr>
                      )}
                    </Fragment>
                  );
                })
              )}
            </tbody>
          </table>
          {rows.length === 0 && !isLoading && (
            <div className="px-4 py-10 text-center text-sm text-fg-muted">
              {filtered ? `No items match the filters.` : emptyLabel}
            </div>
          )}
        </div>
      </div>

      <div className="flex flex-wrap items-center gap-3 font-mono text-xs text-fg-muted">
        <select
          aria-label="Items per page"
          value={String(limit)}
          onChange={(event) =>
            updateParams((params) => {
              params.set("limit", event.target.value);
              params.delete("page");
            })
          }
          className="rounded border border-line bg-panel px-1.5 py-1 text-fg"
        >
          {PAGE_SIZES.map((size) => (
            <option key={size} value={size}>
              {size}
            </option>
          ))}
        </select>
        {currentPage > 1 && (
          <Link
            to={`?${new URLSearchParams({ ...Object.fromEntries(searchParams), page: "1" }).toString()}`}
            className="rounded border border-line px-2 py-1 hover:text-fg"
          >
            first
          </Link>
        )}
        {currentPage > 1 && (
          <Link
            to={`?${new URLSearchParams({ ...Object.fromEntries(searchParams), page: String(currentPage - 1) }).toString()}`}
            className="rounded border border-line px-2 py-1 hover:text-fg"
          >
            prev
          </Link>
        )}
        {Array.from({ length: windowEnd - windowStart + 1 }, (_, index) => windowStart + index).map(
          (number) => (
            <Link
              key={number}
              to={`?${new URLSearchParams({ ...Object.fromEntries(searchParams), page: String(number) }).toString()}`}
              className={`rounded px-2 py-1 ${number === currentPage ? "bg-panel text-fg" : "hover:text-fg"}`}
            >
              {number}
            </Link>
          ),
        )}
        {currentPage < pageCount && (
          <Link
            to={`?${new URLSearchParams({ ...Object.fromEntries(searchParams), page: String(currentPage + 1) }).toString()}`}
            className="rounded border border-line px-2 py-1 hover:text-fg"
          >
            next
          </Link>
        )}
        {currentPage < pageCount && (
          <Link
            to={`?${new URLSearchParams({ ...Object.fromEntries(searchParams), page: String(pageCount) }).toString()}`}
            className="rounded border border-line px-2 py-1 hover:text-fg"
          >
            last
          </Link>
        )}
        <span>
          page {currentPage} / {pageCount}
        </span>
      </div>
    </div>
  );
}
