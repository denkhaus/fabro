import { useCallback, useMemo } from "react";
import { useSearchParams } from "react-router";
import type { BoardColumn, ListRunsSortEnum } from "@qltysh/fabro-api-client";

import {
  hiddenColumnsFromSearchParams,
  parseCreatedFilter,
  parseDeletableSort,
  parseDirection,
  parsePage,
  parsePageSize,
  parseSort,
  parseView,
  persistRunsWorkspacePreferences,
  resolveRunsWorkspaceSearchParams,
  runsWorkspacePreferencesFromSearchParams,
  runsWorkspacePreferencesToSearchParams,
  type CreatedFilter,
  type DeletableSortState,
  type RunsWorkspacePreferences,
  type ViewMode,
} from "../../components/runs-list/preferences";
import { serializeHiddenColumns } from "../../components/runs-list/toggleable-column";
import type { ToggleableColumn } from "../../components/runs-list/toggleable-column";

export function useRunsWorkspacePreferences() {
  const [urlSearchParams, setSearchParams] = useSearchParams();
  const searchParams = useMemo(
    () => resolveRunsWorkspaceSearchParams(urlSearchParams),
    [urlSearchParams],
  );
  const hydratedSearch = searchParams === urlSearchParams ? null : `?${searchParams.toString()}`;
  const preferences = useMemo(
    () => runsWorkspacePreferencesFromSearchParams(searchParams),
    [searchParams],
  );
  const query = preferences.search;
  const repoFilter = preferences.repo;
  const workflowFilter = preferences.workflow;
  const createdFilter = preferences.created;
  const statusFilter = preferences.status;
  const includeArchived = preferences.archived;
  // The Show-deletables cleanup filter (work#1969): while on, the board
  // scopes to deletable rows — archived included — so the fetch widens
  // with it (decision 2); the archived toggle keeps its own state.
  const deletablesOnly = preferences.deletables;
  const view = parseView(searchParams.get("view"));
  const sort = parseSort(searchParams.get("sort"));
  const direction = parseDirection(searchParams.get("direction"));
  const deletableSort = parseDeletableSort(searchParams.get("deletable"));
  const page = parsePage(searchParams.get("page"));
  const pageSize = parsePageSize(searchParams.get("size"));
  const hiddenColumns = useMemo(() => hiddenColumnsFromSearchParams(searchParams), [searchParams]);

  const updatePreferences = useCallback(
    (updater: (prev: RunsWorkspacePreferences) => RunsWorkspacePreferences) => {
      setSearchParams(
        (prevParams) => {
          const next = updater(runsWorkspacePreferencesFromSearchParams(prevParams));
          persistRunsWorkspacePreferences(next);
          return runsWorkspacePreferencesToSearchParams(next);
        },
        { replace: true },
      );
    },
    [setSearchParams],
  );

  const setQuery = (value: string) => updatePreferences((prev) => ({ ...prev, search: value }));
  const setRepoFilter = (value: string) => updatePreferences((prev) => ({ ...prev, repo: value }));
  const setWorkflowFilter = (value: string) =>
    updatePreferences((prev) => ({ ...prev, workflow: value }));
  const setCreatedFilter = (value: CreatedFilter) =>
    updatePreferences((prev) => ({ ...prev, created: value }));
  const setStatusFilter = (value: Set<BoardColumn>) =>
    updatePreferences((prev) => ({ ...prev, status: value }));
  const setIncludeArchived = (value: boolean) =>
    updatePreferences((prev) => ({ ...prev, archived: value }));
  const setDeletablesOnly = (value: boolean) =>
    updatePreferences((prev) => ({ ...prev, deletables: value }));
  const setView = (value: ViewMode) => updatePreferences((prev) => ({ ...prev, view: value }));
  const setPage = useCallback(
    (next: number) => updatePreferences((prev) => ({ ...prev, page: next })),
    [updatePreferences],
  );
  const setPageSize = useCallback(
    (next: number) => updatePreferences((prev) => ({ ...prev, size: next, page: 1 })),
    [updatePreferences],
  );
  const setHiddenColumns = useCallback(
    (next: Set<ToggleableColumn>) =>
      updatePreferences((prev) => ({ ...prev, hide: serializeHiddenColumns(next) ?? "" })),
    [updatePreferences],
  );
  const handleSortClick = useCallback(
    (key: ListRunsSortEnum) =>
      updatePreferences((prev) =>
        prev.sort === key
          ? {
              ...prev,
              direction: prev.direction === "asc" ? "desc" : "asc",
              deletableSort: null,
              page: 1,
            }
          : { ...prev, sort: key, direction: "desc", deletableSort: null, page: 1 },
      ),
    [updatePreferences],
  );
  // The deletable header's three-state cycle (work#1950): blocked-first,
  // then deletable-first, then back to the natural order. It is an
  // overlay on the server sort, so prev.sort stays untouched; a click on
  // any other column's header (handleSortClick) ends the overlay.
  const handleDeletableSortClick = useCallback(
    () =>
      updatePreferences((prev) => ({
        ...prev,
        deletableSort:
          prev.deletableSort == null
            ? "blocked"
            : prev.deletableSort === "blocked"
              ? "deletable"
              : null,
        page: 1,
      })),
    [updatePreferences],
  );

  return {
    hydratedSearch,
    query,
    repoFilter,
    workflowFilter,
    createdFilter,
    statusFilter,
    includeArchived,
    deletablesOnly,
    view,
    sort,
    direction,
    deletableSort,
    page,
    pageSize,
    hiddenColumns,
    setQuery,
    setRepoFilter,
    setWorkflowFilter,
    setCreatedFilter,
    setStatusFilter,
    setIncludeArchived,
    setDeletablesOnly,
    setView,
    setPage,
    setPageSize,
    setHiddenColumns,
    handleSortClick,
    handleDeletableSortClick,
  };
}
