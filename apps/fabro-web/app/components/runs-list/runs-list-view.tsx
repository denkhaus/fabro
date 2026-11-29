import { useCallback, useMemo, useState } from "react";
import type { ReactNode } from "react";
import type {
  BoardColumn,
  ListRunsDirectionEnum,
  ListRunsSortEnum,
  PaginatedRunList,
} from "@qltysh/fabro-api-client";

import { toRunWithStatus } from "../../data/runs";
import type { RunWithStatus } from "../../data/runs";
import { EmptyState } from "../state";
import { BulkActionToolbar } from "./bulk-action-toolbar";
import { ListPager } from "./list-pager";
import { RunTableRow } from "./run-table-row";
import { SelectionCheckbox } from "./selection-checkbox";
import { SortHeader } from "./sort-header";
import type { ToggleableColumn } from "./toggleable-column";

const EMPTY_SELECTION = new Set<string>();
const EMPTY_STATUS_FILTER: ReadonlySet<BoardColumn> = new Set();

export type RunsListViewProps = {
  /** `PaginatedRunList` covers both shapes handed in: the runs board
   * route passes fetchAllPages' envelope (meta.has_more only), the
   * server-paginated consumers pass the full meta (total optional). */
  data:             PaginatedRunList | undefined;
  isLoading:        boolean;
  emptyState:       ReactNode;
  sort:             ListRunsSortEnum;
  direction:        ListRunsDirectionEnum;
  page:             number;
  pageSize:         number;
  hiddenColumns:    Set<ToggleableColumn>;
  onSortClick:      (key: ListRunsSortEnum) => void;
  onPageChange:     (page: number) => void;
  onPageSizeChange: (size: number) => void;
  query:            string;
  repoFilter:       string;
  workflowFilter:   string;
  statusFilter?:    ReadonlySet<BoardColumn>;
  createdCutoffMs:  number | null;
  /** When true, `data` carries the FULL run set (work#1764) and this
   * component filters it and slices the page window itself, so the pager
   * derives from the FILTERED total. When false, `data` is the server
   * window for `page` (child runs, automation runs) and renders whole. */
  paginateClientSide?: boolean;
};

export function RunsListView({
  data,
  isLoading,
  emptyState,
  sort,
  direction,
  page,
  pageSize,
  hiddenColumns,
  onSortClick,
  onPageChange,
  onPageSizeChange,
  query,
  repoFilter,
  workflowFilter,
  statusFilter = EMPTY_STATUS_FILTER,
  createdCutoffMs,
  paginateClientSide = false,
}: RunsListViewProps) {
  const show = (col: ToggleableColumn) => !hiddenColumns.has(col);
  // The filter runs over the whole of `data` — the FULL run set in the
  // client-pagination mode (work#1764), the server window otherwise.
  const rows: RunWithStatus[] = useMemo(() => {
    const apiRuns = data?.data ?? [];
    const next: RunWithStatus[] = [];
    const filterStatuses = statusFilter.size > 0;
    for (const run of apiRuns) {
      const item = toRunWithStatus(run);
      if (
        (!filterStatuses || statusFilter.has(item.status)) &&
        (repoFilter === "all" || item.repo === repoFilter) &&
        (workflowFilter === "all" || item.workflow === workflowFilter) &&
        (createdCutoffMs == null ||
          (item.createdAt != null && Date.parse(item.createdAt) >= createdCutoffMs)) &&
        (!query ||
          item.title.toLowerCase().includes(query) ||
          item.repo.toLowerCase().includes(query) ||
          (item.lifecycleStatusLabel?.toLowerCase().includes(query) ??
            false) ||
          (item.workItem?.toLowerCase().includes(query) ?? false) ||
          (item.number != null && `#${item.number}`.includes(query)))
      ) {
        next.push(item);
      }
    }
    return next;
  }, [data, repoFilter, workflowFilter, statusFilter, createdCutoffMs, query]);

  // Client-pagination mode (work#1764): slice the FILTERED full set by
  // page, so page 1 always fills up to `pageSize` matching rows and the
  // pager never counts runs the filters hide. `has_more` only stays true
  // when the fetch hit the fetchAllPages safety cap and truncated the set.
  // Server mode: `data` is already the window for `page`; render it whole
  // and derive the pager from the server's meta, as before.
  const filteredTotal = rows.length;
  const clientPageRows = useMemo(
    () => rows.slice((page - 1) * pageSize, page * pageSize),
    [rows, page, pageSize],
  );
  const pageRows = paginateClientSide ? clientPageRows : rows;
  const hasRows = pageRows.length > 0;
  const hasMore = data?.meta.has_more ?? false;
  const serverTotal = data?.meta.total ?? null;
  const pageCount = paginateClientSide
    ? Math.max(1, Math.ceil(filteredTotal / pageSize))
    : serverTotal != null
      ? Math.max(1, Math.ceil(serverTotal / pageSize))
      : null;
  const fetchedCount = data?.data.length ?? 0;
  const isEmptyRunSet = data !== undefined && fetchedCount === 0 && page === 1;

  const statusScopeKey = [...statusFilter].sort().join(",");
  const selectionScopeKey = `${page}:${sort}:${direction}:${query}:${repoFilter}:${workflowFilter}:${statusScopeKey}:${createdCutoffMs ?? ""}`;
  const [selection, setSelection] = useState<{
    scopeKey: string;
    ids: Set<string>;
  }>(() => ({ scopeKey: selectionScopeKey, ids: new Set() }));
  const selectedIds = selection.scopeKey === selectionScopeKey ? selection.ids : EMPTY_SELECTION;
  const visibleIds = useMemo(() => pageRows.map((r) => r.id), [pageRows]);
  const selectedVisibleCount = visibleIds.reduce(
    (n, id) => (selectedIds.has(id) ? n + 1 : n),
    0,
  );
  const allOnPageSelected = visibleIds.length > 0 && selectedVisibleCount === visibleIds.length;
  const someOnPageSelected = selectedVisibleCount > 0 && !allOnPageSelected;
  const toggleAllOnPage = useCallback(() => {
    setSelection((prev) => {
      const next = new Set(prev.scopeKey === selectionScopeKey ? prev.ids : []);
      if (allOnPageSelected) {
        for (const id of visibleIds) next.delete(id);
      } else {
        for (const id of visibleIds) next.add(id);
      }
      return { scopeKey: selectionScopeKey, ids: next };
    });
  }, [allOnPageSelected, selectionScopeKey, visibleIds]);
  const toggleOne = useCallback((id: string) => {
    setSelection((prev) => {
      const next = new Set(prev.scopeKey === selectionScopeKey ? prev.ids : []);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return { scopeKey: selectionScopeKey, ids: next };
    });
  }, [selectionScopeKey]);
  const clearSelection = useCallback(
    () => setSelection({ scopeKey: selectionScopeKey, ids: new Set() }),
    [selectionScopeKey],
  );
  const selectedRuns = useMemo(
    () => pageRows.filter((r) => selectedIds.has(r.id)),
    [pageRows, selectedIds],
  );

  if (isEmptyRunSet && !isLoading) {
    return <>{emptyState}</>;
  }

  return (
    <div className="space-y-3">
      <div className="-mx-4 -my-2 overflow-x-auto whitespace-nowrap sm:-mx-6 lg:-mx-8">
        <div className="inline-block min-w-full px-4 py-2 align-middle sm:px-6 lg:px-8">
          <table className="w-full text-sm">
            <thead>
              <tr className="border-b border-line text-xs font-medium text-fg-3">
                <th scope="col" className="w-8 whitespace-nowrap px-3 py-2.5">
                  <SelectionCheckbox
                    checked={allOnPageSelected}
                    indeterminate={someOnPageSelected}
                    onChange={toggleAllOnPage}
                    ariaLabel={allOnPageSelected ? "Deselect all runs on this page" : "Select all runs on this page"}
                    disabled={visibleIds.length === 0}
                  />
                </th>
                <SortHeader label="Status" sortKey="status" activeSort={sort} direction={direction} onClick={onSortClick} />
                {show("archived") && (
                  <th scope="col" className="whitespace-nowrap px-3 py-2.5 font-medium">Archived</th>
                )}
                {show("created_by") && (
                  <th scope="col" className="w-8 whitespace-nowrap px-3 py-2.5 font-medium">
                    By
                  </th>
                )}
                {show("repo") && (
                  <SortHeader label="Repo" sortKey="repo" activeSort={sort} direction={direction} onClick={onSortClick} />
                )}
                <SortHeader label="Title" sortKey="title" activeSort={sort} direction={direction} onClick={onSortClick} />
                {show("work_item") && (
                  <th scope="col" className="whitespace-nowrap px-3 py-2.5 font-medium">Work item</th>
                )}
                {show("painpoints") && (
                  <th scope="col" className="whitespace-nowrap px-3 py-2.5 text-right font-medium" title="Triaged painpoint observations (linked to a work item) and the category's total">Painpoints</th>
                )}
                {show("notes") && (
                  <th scope="col" className="whitespace-nowrap px-3 py-2.5 text-right font-medium" title="Triaged note observations (linked to a work item) and the category's total">Notes</th>
                )}
                {show("deferred") && (
                  <th scope="col" className="whitespace-nowrap px-3 py-2.5 text-right font-medium" title="Triaged deferred observations (linked to a work item) and the category's total">Deferred</th>
                )}
                {show("workflow") && (
                  <SortHeader label="Workflow" sortKey="workflow" activeSort={sort} direction={direction} onClick={onSortClick} />
                )}
                {show("created") && (
                  <SortHeader label="Created" sortKey="created_at" activeSort={sort} direction={direction} onClick={onSortClick} />
                )}
                {show("updated") && (
                  <SortHeader label="Updated" sortKey="updated_at" activeSort={sort} direction={direction} align="right" onClick={onSortClick} />
                )}
                {show("elapsed") && (
                  <SortHeader label="Elapsed" sortKey="elapsed" activeSort={sort} direction={direction} align="right" onClick={onSortClick} />
                )}
                {show("size") && (
                  <SortHeader label="Size" sortKey="size" activeSort={sort} direction={direction} align="center" onClick={onSortClick} />
                )}
                {show("changes") && (
                  <SortHeader label="Changes" sortKey="changes" activeSort={sort} direction={direction} align="right" onClick={onSortClick} />
                )}
                {show("pr") && (
                  <th scope="col" className="whitespace-nowrap px-3 py-2.5 text-right font-medium">PR</th>
                )}
                <th scope="col" className="w-10 whitespace-nowrap px-3 py-2.5">
                  <span className="sr-only">Actions</span>
                </th>
              </tr>
            </thead>
            <tbody>
              {pageRows.map((run) => (
                <RunTableRow
                  key={run.id}
                  run={run}
                  hiddenColumns={hiddenColumns}
                  selected={selectedIds.has(run.id)}
                  onToggleSelected={toggleOne}
                />
              ))}
            </tbody>
          </table>
        </div>
      </div>
      {!hasRows && !isLoading && (
        <div className="py-8">
          <EmptyState
            title="No matching runs"
            description={
              paginateClientSide
                ? filteredTotal > 0
                  ? "Try a different page, sort, or filter combination."
                  : "Try clearing the search, repo, or workflow filter."
                : fetchedCount === 0
                  ? "Try a different page, sort, or filter combination."
                  : "Try clearing the search, repo, or workflow filter."
            }
          />
        </div>
      )}
      {(hasMore || pageCount > 1 || page > 1) && (
        <ListPager
          page={page}
          pageSize={pageSize}
          pageCount={pageCount}
          hasMore={hasMore}
          disabled={isLoading}
          onPageChange={onPageChange}
          onPageSizeChange={onPageSizeChange}
        />
      )}
      <BulkActionToolbar selectedRuns={selectedRuns} onClear={clearSelection} />
    </div>
  );
}
