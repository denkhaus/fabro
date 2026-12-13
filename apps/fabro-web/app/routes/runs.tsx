import { useState, useCallback, useMemo, useRef } from "react";
import { Link, Navigate, useNavigate } from "react-router";
import { CheckIcon, ChevronDownIcon, CommandLineIcon } from "@heroicons/react/24/outline";
import { EllipsisVerticalIcon } from "@heroicons/react/20/solid";
import { Menu, MenuButton, MenuItem, MenuItems } from "@headlessui/react";
import { useSWRConfig } from "swr";
import {
  DndContext,
  closestCenter,
  KeyboardSensor,
  PointerSensor,
  useDroppable,
  useSensor,
  useSensors,
} from "@dnd-kit/core";
import type { DragEndEvent } from "@dnd-kit/core";
import {
  SortableContext,
  sortableKeyboardCoordinates,
  useSortable,
  verticalListSortingStrategy,
  arrayMove,
} from "@dnd-kit/sortable";
import { CSS } from "@dnd-kit/utilities";

import {
  ciConfig,
  columnForRun,
  columnStatusDisplay,
  columnStatuses,
  deriveCiStatus,
  mapRunListItem,
} from "../data/runs";
import type { CiStatus, CheckRun, CheckStatus, RunItem } from "../data/runs";
import { EmptyState } from "../components/state";
import { PullRequestChip } from "../components/pull-request-chip";
import { SizeChip } from "../components/size-chip";
import { WorkItemLink, isWorkItemKey } from "../components/work-item-link";
import {
  summarizeBatchDeleteRuns,
  summarizeBatchLifecycleAction,
} from "../components/runs-list/batch-lifecycle";
import {
  createdCutoffMsFor,
  persistRunsWorkspacePreferences,
} from "../components/runs-list/preferences";
import { RunsListView } from "../components/runs-list/runs-list-view";
import { mutateRunListCaches } from "../lib/board-cache";
import { shouldRefreshBoardForEvent, useBoardEvents } from "../lib/board-events";
import { useAllRuns, useAuthConfig, useSystemInfo } from "../lib/queries";
import {
  approveRun,
  archiveRuns,
  canArchiveRun,
  canDelete,
  canOwnerPark,
  deleteRuns,
  isOwnerPark,
  isQuotaPark,
  mapError,
  ownerParkRun,
  ownerUnparkRun,
  retryRun,
} from "../lib/run-actions";
import { plural } from "../lib/plural";
import { formatAbsoluteTs, formatRelativeAge, formatTileTimestamp } from "../lib/format";
import { useToast } from "../components/toast";
import type { BoardColumn, ListRunsSortEnum, Run } from "@qltysh/fabro-api-client";
import { ConfirmDialog } from "../components/ui";
import { RunsToolbar } from "./runs/toolbar";
import { useRunsWorkspacePreferences } from "./runs/workspace-preferences";

export { shouldRefreshBoardForEvent };
export {
  loadStoredRunsWorkspaceSearchParams,
  persistRunsWorkspacePreferences,
  RUNS_PREFERENCES_STORAGE_KEY,
} from "../components/runs-list/preferences";
export function meta({}: any) {
  return [{ title: "Runs — Fabro" }];
}

interface ColumnStyle {
  actions: string[];
}

const columnStyles: Record<BoardColumn, ColumnStyle> = {
  pending: { actions: [] },
  runnable: { actions: [] },
  initializing: { actions: [] },
  running: { actions: [] },
  // work#1908 flip: human_needed is the interview column — the runs
  // waiting on a formulated question, the column the operator reads to
  // answer. blocked is the park column — deadlock exits and escalations,
  // the "not in order" signal; its disposition surface is the run
  // detail's verdict bar, so the card offers the way there.
  blocked: { actions: ["Review"] },
  human_needed: { actions: ["Answer Question"] },
  succeeded: { actions: [] },
  failed: { actions: [] },
  archived: { actions: [] },
  removing: { actions: [] },
};

const defaultColumnStyle: ColumnStyle = { actions: [] };
const defaultColumnColors = { label: "", dot: "bg-fg-muted", text: "text-fg-muted" };

interface BoardRunsResponse {
  data: Run[];
}

type Column = {
  id: BoardColumn;
  name: string;
  dot: string;
  text: string;
  actions: string[];
  items: RunItem[];
};

// The board shows no "Archived" column: an archived run sits in the
// column of its outcome and wears the archive as its card label.
function visibleBoardColumnIds(_includeArchived: boolean): readonly BoardColumn[] {
  return columnStatuses.filter((id) => id !== "removing" && id !== "archived");
}

function buildSkeletonColumns(includeArchived: boolean): Column[] {
  return visibleBoardColumnIds(includeArchived).map((id) => {
    const colors = columnStatusDisplay[id];
    return {
      id,
      name: colors.label,
      dot: colors.dot,
      text: colors.text,
      ...(columnStyles[id] ?? defaultColumnStyle),
      items: [],
    };
  });
}

export function buildBoardColumns(response: BoardRunsResponse, includeArchived: boolean): Column[] {
  const columnIds = visibleBoardColumnIds(includeArchived);
  const grouped = new Map<BoardColumn, RunItem[]>();
  for (const id of columnIds) {
    grouped.set(id, []);
  }
  for (const apiRun of response.data) {
    // The archive overlay off: archived runs stay off the board, a
    // needs-human park included (ADR-0057, decision 6, superseding the
    // work#1508 exception): archiving hides a run whatever its status.
    if (apiRun.lifecycle.archived && !includeArchived) {
      continue;
    }
    const column = columnForRun(apiRun);
    if (column != null && grouped.has(column)) {
      grouped.get(column)?.push(mapRunListItem(apiRun));
    }
  }

  return columnIds.map((id) => {
    const colors = columnStatusDisplay[id] ?? defaultColumnColors;
    return {
      id,
      name: colors.label,
      dot: colors.dot,
      text: colors.text,
      ...(columnStyles[id] ?? defaultColumnStyle),
      items: grouped.get(id) ?? [],
    };
  });
}

export function buildFilterOptions(
  items: RunItem[],
  pick: (item: RunItem) => string,
  selected: string,
): string[] {
  const values = new Set(items.map(pick));
  // Keep the active selection visible even when no loaded run matches it,
  // e.g. a stored repo filter while paginating the list view.
  if (selected !== "all") values.add(selected);
  return Array.from(values).sort();
}

// The owner-park gesture (work#1345): the columns that accept a drop —
// blocked is the park target, failed and human_needed are the unpark
// targets (the restore lands the run back on its deferred verdict).
const PARK_DROP_COLUMNS: ReadonlySet<BoardColumn> = new Set<BoardColumn>([
  "blocked",
  "failed",
  "human_needed",
]);

const COLUMN_DROP_PREFIX = "column:";

export type BoardDropAction = { kind: "park"; runId: string } | { kind: "unpark"; runId: string };

function findBoardRun(columns: Column[], runId: string): RunItem | undefined {
  for (const column of columns) {
    const item = column.items.find((item) => item.id === runId);
    if (item != null) return item;
  }
  return undefined;
}

/**
 * What a board drop means (work#1345): dropping a failed or human-needed
 * run onto the blocked column (or any card in it) parks it; dropping an
 * owner-parked run onto the failed or human_needed column clears the
 * park. Everything else — including intra-column reordering — is not a
 * park gesture and returns null so the normal sortable logic runs.
 */
export function resolveBoardDrop(
  columns: Column[],
  activeId: string,
  overId: string | number,
): BoardDropAction | null {
  const source = findBoardRun(columns, activeId);
  if (source == null) return null;
  const target =
    typeof overId === "string" && overId.startsWith(COLUMN_DROP_PREFIX)
      ? (overId.slice(COLUMN_DROP_PREFIX.length) as BoardColumn)
      : (findBoardRun(columns, String(overId))?.column ?? null);
  if (target == null || target === source.column) return null;
  if (target === "blocked" && canOwnerPark(source.lifecycleStatus)) {
    return { kind: "park", runId: source.id };
  }
  if ((target === "failed" || target === "human_needed") && isOwnerPark(source)) {
    return { kind: "unpark", runId: source.id };
  }
  return null;
}

function boardLifecycleStatusLabel(
  run: Pick<RunItem, "column" | "lifecycleStatusLabel">,
): string | null {
  if (run.lifecycleStatusLabel == null) return null;
  if (run.column === "initializing") return null;
  if (run.column != null && columnStatusDisplay[run.column]?.label === run.lifecycleStatusLabel) {
    return null;
  }
  return run.lifecycleStatusLabel;
}

function CheckStatusIcon({ status }: { status: CheckStatus }) {
  switch (status) {
    case "success":
      return (
        <svg
          viewBox="0 0 16 16"
          fill="currentColor"
          className="size-3 shrink-0 text-mint"
          aria-hidden="true"
        >
          <path d="M13.78 4.22a.75.75 0 0 1 0 1.06l-7.25 7.25a.75.75 0 0 1-1.06 0L2.22 9.28a.751.751 0 0 1 .018-1.042.751.751 0 0 1 1.042-.018L6 10.94l6.72-6.72a.75.75 0 0 1 1.06 0Z" />
        </svg>
      );
    case "failure":
      return (
        <svg
          viewBox="0 0 16 16"
          fill="currentColor"
          className="size-3 shrink-0 text-coral"
          aria-hidden="true"
        >
          <path d="M3.72 3.72a.75.75 0 0 1 1.06 0L8 6.94l3.22-3.22a.749.749 0 0 1 1.275.326.749.749 0 0 1-.215.734L9.06 8l3.22 3.22a.749.749 0 0 1-.326 1.275.749.749 0 0 1-.734-.215L8 9.06l-3.22 3.22a.751.751 0 0 1-1.042-.018.751.751 0 0 1-.018-1.042L6.94 8 3.72 4.78a.75.75 0 0 1 0-1.06Z" />
        </svg>
      );
    case "pending":
      return (
        <span className="flex size-3 shrink-0 items-center justify-center">
          <span className="size-2 rounded-full bg-amber" />
        </span>
      );
    case "queued":
      return (
        <span className="flex size-3 shrink-0 items-center justify-center">
          <span className="size-2 rounded-full border border-fg-muted" />
        </span>
      );
    case "skipped":
      return (
        <svg
          viewBox="0 0 16 16"
          fill="currentColor"
          className="size-3 shrink-0 text-fg-muted"
          aria-hidden="true"
        >
          <path d="M2 7.75A.75.75 0 0 1 2.75 7h10a.75.75 0 0 1 0 1.5h-10A.75.75 0 0 1 2 7.75Z" />
        </svg>
      );
  }
}

function SummaryStatusIcon({ status }: { status: CiStatus }) {
  switch (status) {
    case "passing":
      return (
        <svg
          viewBox="0 0 16 16"
          fill="currentColor"
          className="size-4 shrink-0 text-mint"
          aria-hidden="true"
        >
          <path
            fillRule="evenodd"
            d="M8 16A8 8 0 1 0 8 0a8 8 0 0 0 0 16Zm3.78-9.72a.75.75 0 0 0-1.06-1.06L7 8.94 5.28 7.22a.75.75 0 0 0-1.06 1.06l2.25 2.25a.75.75 0 0 0 1.06 0l4.25-4.25Z"
          />
        </svg>
      );
    case "failing":
      return (
        <svg
          viewBox="0 0 16 16"
          fill="currentColor"
          className="size-4 shrink-0 text-coral"
          aria-hidden="true"
        >
          <path
            fillRule="evenodd"
            d="M8 16A8 8 0 1 0 8 0a8 8 0 0 0 0 16ZM5.28 4.22a.75.75 0 0 0-1.06 1.06L6.94 8 4.22 10.72a.75.75 0 1 0 1.06 1.06L8 9.06l2.72 2.72a.75.75 0 1 0 1.06-1.06L9.06 8l2.72-2.72a.75.75 0 0 0-1.06-1.06L8 6.94 5.28 4.22Z"
          />
        </svg>
      );
    case "pending":
      return (
        <svg
          viewBox="0 0 16 16"
          fill="currentColor"
          className="size-4 shrink-0 text-amber"
          aria-hidden="true"
        >
          <path
            fillRule="evenodd"
            d="M8 16A8 8 0 1 0 8 0a8 8 0 0 0 0 16Zm.75-11.25a.75.75 0 0 0-1.5 0v3.69L5.22 10.47a.75.75 0 1 0 1.06 1.06l2.5-2.5a.75.75 0 0 0 .22-.53V4.75Z"
          />
        </svg>
      );
  }
}

function summarizeChecks(checks: CheckRun[]) {
  const counts = {
    success: checks.filter((c) => c.status === "success").length,
    failure: checks.filter((c) => c.status === "failure").length,
    skipped: checks.filter((c) => c.status === "skipped").length,
    pending: checks.filter((c) => c.status === "pending" || c.status === "queued").length,
  };

  let summary: string;
  const parts: string[] = [];

  if (counts.failure > 0) {
    summary = `${counts.failure} failing check${counts.failure !== 1 ? "s" : ""}`;
    if (counts.success > 0) parts.push(`${counts.success} success`);
    if (counts.skipped > 0) parts.push(`${counts.skipped} skipped`);
    if (counts.pending > 0) parts.push(`${counts.pending} pending`);
  } else if (counts.pending > 0) {
    summary = `${counts.pending} check${counts.pending !== 1 ? "s" : ""} pending`;
    if (counts.success > 0) parts.push(`${counts.success} success`);
    if (counts.skipped > 0) parts.push(`${counts.skipped} skipped`);
  } else {
    summary = "All checks passing";
    if (counts.skipped > 0) {
      parts.push(`${counts.skipped} skipped`);
      parts.push(`${counts.success} success`);
    }
  }

  return { summary, detail: parts.join(", ") };
}

function ChecksStatus({ checks }: { checks: CheckRun[] }) {
  const [expanded, setExpanded] = useState(false);
  const overallStatus = deriveCiStatus(checks);
  const config = ciConfig[overallStatus];
  const { summary } = summarizeChecks(checks);

  return (
    <div
      className="-mx-4 mt-3 overflow-hidden border-y border-line"
      onClick={(e) => {
        e.preventDefault();
        e.stopPropagation();
      }}
      onKeyDown={(e) => {
        e.stopPropagation();
      }}
    >
      <button
        type="button"
        onClick={() => setExpanded(!expanded)}
        className="flex w-full items-center gap-2 px-4 py-2 text-left transition-colors hover:bg-overlay"
      >
        <SummaryStatusIcon status={overallStatus} />
        <span className={`min-w-0 flex-1 truncate font-mono text-xs font-medium ${config.text}`}>
          {summary}
        </span>
        <ChevronDownIcon
          className={`size-3 shrink-0 text-fg-muted transition-transform duration-200 ${expanded ? "rotate-180" : ""}`}
        />
      </button>
      <div
        className={`grid transition-[grid-template-rows] duration-200 ease-out ${expanded ? "grid-rows-[1fr]" : "grid-rows-[0fr]"}`}
      >
        <div className="overflow-hidden">
          <div className="border-t border-line px-4 pb-2 pt-1.5">
            {checks.map((check) => (
              <div key={check.name} className="flex items-center gap-2 py-1 font-mono text-[11px]">
                <CheckStatusIcon status={check.status} />
                <span
                  className={
                    check.status === "skipped" || check.status === "queued"
                      ? "text-fg-muted"
                      : "text-fg-3"
                  }
                >
                  {check.name}
                </span>
                <span className="ml-auto text-fg-muted">
                  {check.duration ??
                    (check.status === "skipped"
                      ? "skipped"
                      : check.status === "queued"
                        ? "queued"
                        : "")}
                </span>
              </div>
            ))}
          </div>
        </div>
      </div>
    </div>
  );
}

export const handle = {
  wide: true,
  hideHeader: true,
  fullHeight: true,
};

// The board tile card (denkhaus/work#1164): row 1 repo · workflow · PR
// chip, row 2 title, row 3 the full run id, row 4 dot-date + work item.
export function PrCard({ pr, actions }: { pr: RunItem; actions?: string[] }) {
  const lifecycleLabel = boardLifecycleStatusLabel(pr);
  // A quota-class park (ADR-0021) has no question to answer: its action is
  // Resume (Retry keeps the committed stages and reruns the interrupted
  // one). The column's Answer Question would send the operator to an empty
  // interview, so it is suppressed for this run (fabro-2c4a). An owner
  // park (work#1345) defers the question the same way — the owner's drag
  // signaled retry intent, and the verdict bar is the disposition
  // surface — so the answer affordances stay suppressed while parked.
  const quotaPark = isQuotaPark(pr);
  const ownerParked = isOwnerPark(pr);
  const cardActions = quotaPark || ownerParked ? [] : actions;

  return (
    <div
      // The archive is a visual overlay, never a text badge
      // (work#1546, decision 2): an archived card dims and wears the
      // dashed border while its label keeps the run state.
      className={`group rounded-md border bg-panel p-4 transition-all duration-200 hover:border-line-strong hover:shadow-lg hover:shadow-black/20 ${
        pr.archived ? "border-dashed border-line-strong opacity-60" : "border-line"
      }`}
    >
      <div className="mb-2 flex items-center gap-1.5">
        <Link to={`/runs/${pr.id}`} className="font-mono text-xs font-medium text-teal-500">
          {pr.repo}
        </Link>
        <span className="font-mono text-xs text-fg-muted">{pr.workflow}</span>
        {lifecycleLabel != null && (
          <span className="rounded-full border border-line px-1.5 py-0.5 font-mono text-[11px] uppercase tracking-wide text-fg-muted">
            {lifecycleLabel}
          </span>
        )}
        {ownerParked && (
          <span className="rounded-full border border-amber/40 px-1.5 py-0.5 font-mono text-[11px] uppercase tracking-wide text-amber">
            owner pending
          </span>
        )}
        {pr.pullRequestUrl && pr.number != null && (
          <span className="ml-auto">
            <PullRequestChip
              number={pr.number}
              url={pr.pullRequestUrl}
              state={pr.pullRequestState}
              iconClassName="size-3.5 shrink-0"
            />
          </span>
        )}
      </div>

      <Link to={`/runs/${pr.id}`} className="block">
        <p className="text-sm leading-snug text-fg-2">{pr.title}</p>
      </Link>

      {/* The full run id is the one identifier an operator copies into a
          CLI: never truncated, no hover-only fallback (denkhaus/work#1164). */}
      <div className="mt-1.5 font-mono text-[11px] text-fg-3">
        <span className="select-all">{pr.id}</span>
      </div>

      {pr.createdAt != null && (
        <div className="mt-1.5 flex flex-wrap items-center gap-x-2 gap-y-1 font-mono text-[11px]">
          <span
            title={formatAbsoluteTs(pr.createdAt)}
            className={
              Date.now() - Date.parse(pr.createdAt) < 3_600_000 ? "text-fg-3" : "text-fg-muted"
            }
          >
            {formatTileTimestamp(pr.createdAt)} - {formatRelativeAge(pr.createdAt)}
          </span>
        </div>
      )}

      {pr.checks != null && <ChecksStatus checks={pr.checks} />}

      {(pr.question != null || pr.lifecycleStatus === "human_needed") &&
        !quotaPark &&
        !ownerParked &&
        // The question preview is information, not an affordance: the
        // card's "Answer Question" button is the one way onto the run
        // (operator feedback 2026-12-03 — two buttons, one destination,
        // one too many).
        pr.question != null && (
          <p className="mt-3 truncate text-xs italic text-amber/70">{pr.question}</p>
        )}

      <PrCardFooter pr={pr} actions={cardActions} />

      {quotaPark && (
        <div className="mt-3 flex items-center gap-1.5">
          <ResumeBoardButton runId={pr.id} />
        </div>
      )}

      {pr.pendingApproval && (
        <div className="mt-3 flex items-center gap-1.5">
          <ApproveBoardButton runId={pr.id} />
        </div>
      )}
    </div>
  );
}

// All inline footer metadata on PrCard belongs in this one row. Adding a new
// piece as a sibling `<div>` below the card body recreates a recurring bug
// where stats stack onto separate lines instead of sitting next to size/actions.
// Exception: the tile identity rows (full run id; dot-date + seed — fabro-3a5e,
// denkhaus/work#1164) sit above as their own lines; they are identity, not a
// stat, and always render.
function PrCardFooter({ pr, actions }: { pr: RunItem; actions?: string[] }) {
  const navigate = useNavigate();
  const hasActions = actions != null && actions.length > 0;
  const hasStats =
    pr.resources != null ||
    pr.comments != null ||
    (pr.additions != null && pr.additions !== 0) ||
    (pr.deletions != null && pr.deletions !== 0);

  if (!hasStats && !hasActions && pr.size == null && pr.claimedSeedId == null) return null;

  return (
    <div className="mt-3 flex flex-wrap items-center gap-3 font-mono text-xs">
      {pr.resources != null && <span className="text-fg-3">{pr.resources}</span>}
      {pr.comments != null && (
        <span className="inline-flex items-center gap-1 text-fg-muted">
          <svg viewBox="0 0 16 16" fill="currentColor" className="size-3" aria-hidden="true">
            <path d="M1 2.75C1 1.784 1.784 1 2.75 1h10.5c.966 0 1.75.784 1.75 1.75v7.5A1.75 1.75 0 0 1 13.25 12H9.06l-2.573 2.573A1.458 1.458 0 0 1 4 13.543V12H2.75A1.75 1.75 0 0 1 1 10.25Zm1.75-.25a.25.25 0 0 0-.25.25v7.5c0 .138.112.25.25.25h2a.75.75 0 0 1 .75.75v2.19l2.72-2.72a.749.749 0 0 1 .53-.22h4.5a.25.25 0 0 0 .25-.25v-7.5a.25.25 0 0 0-.25-.25Z" />
          </svg>
          {pr.comments}
        </span>
      )}
      {pr.additions != null && pr.additions !== 0 && (
        <span className="tabular-nums text-mint">+{pr.additions.toLocaleString()}</span>
      )}
      {pr.deletions != null && pr.deletions !== 0 && (
        <span className="tabular-nums text-coral">-{pr.deletions.toLocaleString()}</span>
      )}
      {hasActions && (
        <div className="ml-auto flex items-center gap-1.5">
          {actions.map((label) => (
            <button
              key={label}
              type="button"
              disabled={pr.actionDisabled}
              onClick={
                label === "Answer Question" || label === "Review"
                  ? () => navigate(`/runs/${pr.id}`)
                  : undefined
              }
              className={`inline-flex items-center gap-1.5 rounded-md border px-2.5 py-1 text-[11px] font-medium transition-colors disabled:cursor-not-allowed disabled:text-fg-muted disabled:border-line ${
                label === "Merge"
                  ? "border-mint/20 text-mint hover:border-mint/50 hover:text-fg"
                  : label === "Answer Question"
                    ? "border-amber/20 text-amber hover:border-amber/50 hover:text-fg"
                    : label === "Resolve"
                      ? "border-teal-500/20 text-teal-500 hover:border-teal-500/50 hover:text-fg"
                      : "border-line-strong text-fg-3 hover:border-teal-500/40 hover:text-fg"
              }`}
            >
              {label === "Answer Question" && (
                <svg viewBox="0 0 16 16" fill="currentColor" className="size-3" aria-hidden="true">
                  <path d="M1 2.75C1 1.784 1.784 1 2.75 1h10.5c.966 0 1.75.784 1.75 1.75v7.5A1.75 1.75 0 0 1 13.25 12H9.06l-2.573 2.573A1.458 1.458 0 0 1 4 13.543V12H2.75A1.75 1.75 0 0 1 1 10.25Zm1.75-.25a.25.25 0 0 0-.25.25v7.5c0 .138.112.25.25.25h2a.75.75 0 0 1 .75.75v2.19l2.72-2.72a.749.749 0 0 1 .53-.22h4.5a.25.25 0 0 0 .25-.25v-7.5a.25.25 0 0 0-.25-.25Z" />
                </svg>
              )}
              {label === "Resolve" && (
                <svg viewBox="0 0 16 16" fill="currentColor" className="size-3" aria-hidden="true">
                  <path d="M13.78 4.22a.75.75 0 0 1 0 1.06l-7.25 7.25a.75.75 0 0 1-1.06 0L2.22 9.28a.751.751 0 0 1 .018-1.042.751.751 0 0 1 1.042-.018L6 10.94l6.72-6.72a.75.75 0 0 1 1.06 0Z" />
                </svg>
              )}
              {label === "Merge" && (
                <svg viewBox="0 0 16 16" fill="currentColor" className="size-3" aria-hidden="true">
                  <path d="M5.45 5.154A4.25 4.25 0 0 0 9.25 7.5h1.378a2.251 2.251 0 1 1 0 1.5H9.25A5.734 5.734 0 0 1 5 7.123v3.505a2.25 2.25 0 1 1-1.5 0V5.372a2.25 2.25 0 1 1 1.95-.218ZM4.25 13.5a.75.75 0 1 0 0-1.5.75.75 0 0 0 0 1.5Zm8-8a.75.75 0 1 0 0-1.5.75.75 0 0 0 0 1.5ZM4.25 4a.75.75 0 1 0 0-1.5.75.75 0 0 0 0 1.5Z" />
                </svg>
              )}
              {label}
            </button>
          ))}
        </div>
      )}
      {pr.claimedSeedId != null &&
        (pr.claimedSeedId === pr.workItem ? (
          // The claimed item key is the run's current work item
          // (denkhaus/work#1511): a link colored by the item's observed
          // state — the one vocabulary every surface shares, never this
          // tile's own color.
          <WorkItemLink
            itemKey={pr.claimedSeedId}
            state={pr.workItemState}
            stale={pr.workItemStateStale}
            className="rounded-full border border-line px-1.5 py-0.5 font-mono text-[11px] uppercase tracking-wide hover:underline"
          />
        ) : isWorkItemKey(pr.claimedSeedId) ? (
          // A key-shaped seed id that is not the run's current work
          // item: the claim released or landed and the fold cleared the
          // summary's field, but the association survives in the seed
          // id (denkhaus/work#2058) — the chip stays linked and keeps
          // the neutral gray, the released claim's state is not this
          // tile's to color.
          <WorkItemLink
            itemKey={pr.claimedSeedId}
            className="rounded-full border border-line px-1.5 py-0.5 font-mono text-[11px] uppercase tracking-wide hover:underline"
          />
        ) : (
          // A seed id that is not a work-item key stays the plain
          // identity chip: it names no tracker item to link.
          <span className="rounded-full border border-line px-1.5 py-0.5 font-mono text-[11px] uppercase tracking-wide text-fg-muted">
            {pr.claimedSeedId}
          </span>
        ))}
      {pr.size != null && (
        <span className={`${hasActions ? "inline-flex" : "ml-auto inline-flex"} items-center`}>
          <SizeChip size={pr.size} totalUsdMicros={pr.totalUsdMicros} />
        </span>
      )}
    </div>
  );
}

function ApproveBoardButton({ runId }: { runId: string }) {
  const { mutate } = useSWRConfig();
  const { push } = useToast();
  const [pending, setPending] = useState(false);

  async function approveBoardRun(event: React.MouseEvent) {
    event.stopPropagation();
    event.preventDefault();
    if (pending) return;
    setPending(true);
    try {
      await approveRun(runId);
      mutateRunListCaches(mutate);
      push({ message: "Run approved." });
    } catch (error) {
      push({ message: mapError(error, "approve"), tone: "error" });
    } finally {
      setPending(false);
    }
  }

  return (
    <button
      type="button"
      onClick={approveBoardRun}
      onPointerDown={(event) => event.stopPropagation()}
      disabled={pending}
      className="inline-flex items-center gap-1.5 rounded-md bg-teal-500 px-2.5 py-1 text-[11px] font-medium text-on-primary transition-colors hover:bg-teal-300 disabled:cursor-not-allowed disabled:opacity-60 disabled:hover:bg-teal-500"
    >
      <CheckIcon className="size-3" aria-hidden="true" />
      {pending ? "Approving…" : "Approve"}
    </button>
  );
}

function ResumeBoardButton({ runId }: { runId: string }) {
  const { mutate } = useSWRConfig();
  const { push } = useToast();
  const [pending, setPending] = useState(false);

  async function resumeBoardRun(event: React.MouseEvent) {
    event.stopPropagation();
    event.preventDefault();
    if (pending) return;
    setPending(true);
    try {
      const resumed = await retryRun(runId);
      mutateRunListCaches(mutate);
      push({ message: `Resumed as run ${resumed.id} — earlier progress is kept.` });
    } catch (error) {
      push({ message: mapError(error, "resume"), tone: "error" });
    } finally {
      setPending(false);
    }
  }

  return (
    <button
      type="button"
      onClick={resumeBoardRun}
      onPointerDown={(event) => event.stopPropagation()}
      disabled={pending}
      className="inline-flex items-center gap-1.5 rounded-md border border-teal-500/20 px-2.5 py-1 text-[11px] font-medium text-teal-500 transition-colors hover:border-teal-500/50 hover:text-fg disabled:cursor-not-allowed disabled:opacity-60"
    >
      {pending ? "Resuming…" : "Resume"}
    </button>
  );
}

function SortablePrCard({ pr, actions }: { pr: RunItem; actions?: string[] }) {
  const { attributes, listeners, setNodeRef, transform, transition, isDragging } = useSortable({
    id: pr.id,
  });
  const wasDragging = useRef(false);
  if (isDragging) wasDragging.current = true;
  const style = {
    transform: CSS.Transform.toString(transform),
    transition,
    opacity: isDragging ? 0.5 : undefined,
    position: "relative" as const,
    zIndex: isDragging ? 10 : undefined,
  };
  return (
    <div
      ref={setNodeRef}
      style={style}
      {...attributes}
      {...listeners}
      onClickCapture={(e) => {
        if (wasDragging.current) {
          e.preventDefault();
          e.stopPropagation();
          wasDragging.current = false;
        }
      }}
    >
      <PrCard pr={pr} actions={actions} />
    </div>
  );
}

function archivableItems(items: RunItem[]): RunItem[] {
  return items.filter((item) => canArchiveRun(item));
}

function deletableItems(items: RunItem[]): RunItem[] {
  // Terminal runs delete plain; an archived run deletes plain too (the
  // overlay never blocks the door — work#1479, work#1546).
  return items.filter((item) => item.archived === true || canDelete(item.lifecycleStatus));
}

// Exported for the board-column-menu tests (the PrCard precedent).
// The affordance is never content-conditional (work#1546): an empty
// outcome column renders a disabled menu with an honest empty state,
// a column with actionable runs renders the working one — a menu that
// vanishes with its content reads as a regression.
export function ColumnActionsMenu({ column }: { column: Column }) {
  const archivable = archivableItems(column.items);
  const deletable = deletableItems(column.items);
  // One pending flag PER ACTION (work#1669): a shared flag relabeled
  // Remove all while Archive-all was the flight in progress. The value
  // names the in-flight action; null is idle.
  const [pendingAction, setPendingAction] = useState<"archive" | "delete" | null>(null);
  const [deleteDialogOpen, setDeleteDialogOpen] = useState(false);
  const { mutate } = useSWRConfig();
  const { push } = useToast();

  async function handleArchiveAll() {
    if (pendingAction !== null || archivable.length === 0) return;
    setPendingAction("archive");
    const total = archivable.length;
    try {
      const response = await archiveRuns(archivable.map((item) => item.id));
      push(summarizeBatchLifecycleAction("Archive", response.summary));
    } catch {
      push(
        summarizeBatchLifecycleAction("Archive", {
          requested: total,
          succeeded: 0,
          failed: total,
        }),
      );
    } finally {
      setPendingAction(null);
      mutateRunListCaches(mutate);
    }
  }

  async function handleRemoveAll() {
    if (pendingAction !== null || deletable.length === 0) return;
    setPendingAction("delete");
    const total = deletable.length;
    try {
      const response = await deleteRuns(deletable.map((item) => item.id));
      push(summarizeBatchDeleteRuns(response));
    } catch {
      push(
        summarizeBatchLifecycleAction("Delete", {
          requested: total,
          succeeded: 0,
          failed: total,
        }),
      );
    } finally {
      setPendingAction(null);
      mutateRunListCaches(mutate);
    }
  }

  // A column-wide delete is destructive: the menu click only opens the
  // confirm dialog (work#1664); the delete fires from the dialog's
  // confirm alone.
  function onClickRemoveAll() {
    if (pendingAction !== null || deletable.length === 0) return;
    setDeleteDialogOpen(true);
  }

  async function onConfirmRemoveAll() {
    await handleRemoveAll();
    setDeleteDialogOpen(false);
  }

  // Each label watches ITS OWN action's flight (work#1669): an
  // in-flight archive relabels Archive all alone.
  const archiveLabel =
    pendingAction === "archive" ? `Archiving ${archivable.length}…` : `Archive all`;
  const removeLabel = pendingAction === "delete" ? `Removing ${deletable.length}…` : `Remove all`;

  return (
    <>
      <Menu as="div" className="relative ml-auto">
        <MenuButton
          type="button"
          disabled={pendingAction !== null}
          title={`Actions for ${column.name}`}
          aria-label={`Actions for ${column.name}`}
          className="flex size-6 shrink-0 items-center justify-center rounded text-fg-muted transition-colors hover:bg-overlay hover:text-fg-3 disabled:cursor-not-allowed disabled:opacity-60"
        >
          <EllipsisVerticalIcon className="size-4" aria-hidden="true" />
        </MenuButton>
        <MenuItems
          transition
          anchor={{ to: "bottom end", gap: 4 }}
          className="z-20 w-44 origin-top-right rounded-md bg-panel py-1 outline-1 -outline-offset-1 outline-line-strong transition data-closed:scale-95 data-closed:opacity-0 data-enter:duration-100 data-enter:ease-out data-leave:duration-75 data-leave:ease-in"
        >
          <MenuItem>
            <button
              type="button"
              onClick={handleArchiveAll}
              disabled={pendingAction !== null || archivable.length === 0}
              title={
                archivable.length === 0
                  ? `Nothing to archive in ${column.name}: no unarchived terminal runs`
                  : `Archive every terminal, unarchived run in ${column.name}`
              }
              className="flex w-full items-center justify-between gap-3 px-3 py-2 text-left text-sm text-fg-3 transition-colors data-focus:bg-overlay data-focus:text-fg data-focus:outline-hidden disabled:cursor-not-allowed disabled:opacity-60"
            >
              <span>{archiveLabel}</span>
              <span className="font-mono text-xs text-fg-muted">{archivable.length}</span>
            </button>
          </MenuItem>
          <MenuItem>
            <button
              type="button"
              onClick={onClickRemoveAll}
              disabled={pendingAction !== null || deletable.length === 0}
              title={
                deletable.length === 0
                  ? `Nothing to delete in ${column.name}: no terminal or archived runs`
                  : `Delete every terminal or archived run in ${column.name} (confirmation required)`
              }
              className="flex w-full items-center justify-between gap-3 px-3 py-2 text-left text-sm text-fg-3 transition-colors data-focus:bg-overlay data-focus:text-fg data-focus:outline-hidden disabled:cursor-not-allowed disabled:opacity-60"
            >
              <span>{removeLabel}</span>
              <span className="font-mono text-xs text-fg-muted">{deletable.length}</span>
            </button>
          </MenuItem>
        </MenuItems>
      </Menu>
      <ConfirmDialog
        open={deleteDialogOpen}
        title={`Delete ${deletable.length} ${plural(deletable.length, "run", "runs")} in ${column.name} permanently?`}
        description={
          <>
            This permanently removes the {deletable.length}{" "}
            {plural(deletable.length, "run", "runs")} in the {column.name} column — each record, its
            sandbox and durable state, its salvage windows, and its observations and journal. The
            runs are unrecoverable: archive keeps the records, delete does not.
          </>
        }
        confirmLabel={`Delete ${plural(deletable.length, "run", "runs")}`}
        pendingLabel="Deleting…"
        pending={pendingAction === "delete"}
        onConfirm={() => void onConfirmRemoveAll()}
        onCancel={() => setDeleteDialogOpen(false)}
      />
    </>
  );
}

/**
 * The card body of a board column, droppable for the owner-park gesture
 * (work#1345): the park drop targets the blocked column, the unpark drop
 * targets the failed and human_needed columns. The useDroppable hook is
 * called unconditionally (rules of hooks); only the park-drop columns
 * attach the ref, so the others stay plain bodies.
 */
function ColumnDropBody({ column }: { column: Column }) {
  const droppable = PARK_DROP_COLUMNS.has(column.id);
  const { isOver, setNodeRef } = useDroppable({ id: `${COLUMN_DROP_PREFIX}${column.id}` });
  return (
    <div
      ref={droppable ? setNodeRef : undefined}
      className={`flex flex-1 flex-col gap-3 rounded-md transition-colors ${
        droppable && isOver ? "bg-amber/5 ring-1 ring-inset ring-amber/60" : ""
      }`}
    >
      {column.items.map((pr) => (
        <SortablePrCard key={pr.id} pr={pr} actions={column.actions} />
      ))}
    </div>
  );
}

// Exported for the board-column-header tests (the PrCard precedent):
// the per-column archived counter (work#1546) — with the show-archived
// toggle on, the folded archived cards stay countable per outcome
// column without flooding it; nothing to count renders nothing.
export function ColumnArchivedBadge({ count }: { count: number }) {
  if (count === 0) return null;
  return (
    <span
      title={`${count} ${plural(count, "run", "runs")} archived in this column`}
      className="rounded-full border border-dashed border-line-strong px-2 py-0.5 font-mono text-[11px] text-fg-muted"
    >
      {count} archived
    </span>
  );
}

function BoardColumnView({ column }: { column: Column }) {
  const archivedCount = column.items.filter((item) => item.archived).length;
  return (
    <div className="flex min-w-0 flex-col">
      <div className="mb-3 flex items-center gap-3">
        <div className={`h-2.5 w-2.5 rounded-full ${column.dot}`} />
        <h3 className="text-sm font-semibold tracking-wide text-fg-2">{column.name}</h3>
        <span className="rounded-full bg-overlay px-2 py-0.5 font-mono text-xs text-fg-muted">
          {column.items.length}
        </span>
        <ColumnArchivedBadge count={archivedCount} />
        <ColumnActionsMenu column={column} />
      </div>

      <SortableContext
        items={column.items.map((pr) => pr.id)}
        strategy={verticalListSortingStrategy}
      >
        <ColumnDropBody column={column} />
      </SortableContext>
    </div>
  );
}

function TerminalLine({ prompt, command }: { prompt: string; command: string }) {
  return (
    <div className="flex items-center gap-2 font-mono text-sm">
      <span className="select-none text-fg-muted">{prompt}</span>
      <span className="text-fg-2">{command}</span>
    </div>
  );
}

function CopyButton({ text }: { text: string }) {
  const [copied, setCopied] = useState(false);

  function handleCopy() {
    navigator.clipboard.writeText(text);
    setCopied(true);
    setTimeout(() => setCopied(false), 2000);
  }

  return (
    <button
      type="button"
      onClick={handleCopy}
      className="rounded p-1 text-fg-muted transition-colors hover:bg-overlay-strong hover:text-fg-3"
      title="Copy to clipboard"
    >
      {copied ? (
        <svg
          viewBox="0 0 16 16"
          fill="currentColor"
          className="size-4 text-mint"
          aria-hidden="true"
        >
          <path d="M13.78 4.22a.75.75 0 0 1 0 1.06l-7.25 7.25a.75.75 0 0 1-1.06 0L2.22 9.28a.751.751 0 0 1 .018-1.042.751.751 0 0 1 1.042-.018L6 10.94l6.72-6.72a.75.75 0 0 1 1.06 0Z" />
        </svg>
      ) : (
        <svg viewBox="0 0 16 16" fill="currentColor" className="size-4" aria-hidden="true">
          <path d="M0 6.75C0 5.784.784 5 1.75 5h1.5a.75.75 0 0 1 0 1.5h-1.5a.25.25 0 0 0-.25.25v7.5c0 .138.112.25.25.25h7.5a.25.25 0 0 0 .25-.25v-1.5a.75.75 0 0 1 1.5 0v1.5A1.75 1.75 0 0 1 9.25 16h-7.5A1.75 1.75 0 0 1 0 14.25Z" />
          <path d="M5 1.75C5 .784 5.784 0 6.75 0h7.5C15.216 0 16 .784 16 1.75v7.5A1.75 1.75 0 0 1 14.25 11h-7.5A1.75 1.75 0 0 1 5 9.25Zm1.75-.25a.25.25 0 0 0-.25.25v7.5c0 .138.112.25.25.25h7.5a.25.25 0 0 0 .25-.25v-7.5a.25.25 0 0 0-.25-.25Z" />
        </svg>
      )}
    </button>
  );
}

export function runsQuickStartCommands(hasGitHubAuth: boolean, serverUrl?: string) {
  return [
    hasGitHubAuth && serverUrl ? `fabro auth login --server ${serverUrl}` : null,
    "fabro repo init",
    "fabro run hello",
  ].filter((command): command is string => command !== null);
}

function RunsLandingEmpty({
  hasGitHubAuth,
  serverUrl,
}: {
  hasGitHubAuth: boolean;
  serverUrl?: string;
}) {
  const quickStartCommands = runsQuickStartCommands(hasGitHubAuth, serverUrl);
  return (
    <div className="mt-4 flex flex-col items-center">
      <div className="w-full max-w-xl space-y-5">
        <p className="text-center text-sm text-fg-muted">Your runs will appear here.</p>

        <div className="rounded-lg border border-line bg-panel/60 p-5">
          <div className="mb-3 flex items-center gap-2.5">
            <CommandLineIcon className="size-4 text-teal-500" />
            <span className="text-sm font-medium text-fg-2">Quick start</span>
          </div>
          <div className="flex items-start justify-between rounded-md bg-page px-4 py-3">
            <div className="space-y-1.5">
              {quickStartCommands.map((command) => (
                <TerminalLine key={command} prompt="$" command={command} />
              ))}
            </div>
            <CopyButton text={quickStartCommands.join(" && ")} />
          </div>
        </div>

        <div className="rounded-lg border border-line bg-panel/60 p-5">
          <h4 className="mb-3 text-sm font-medium text-fg-2">Resources</h4>
          <div className="grid grid-cols-2 gap-3">
            <a
              href="https://docs.fabro.sh/"
              target="_blank"
              rel="noopener noreferrer"
              className="flex items-center gap-3 rounded-md bg-page px-4 py-3 transition-colors hover:bg-overlay-strong"
            >
              <svg
                viewBox="0 0 16 16"
                fill="currentColor"
                className="size-5 shrink-0 text-teal-500"
                aria-hidden="true"
              >
                <path d="M0 1.75A.75.75 0 0 1 .75 1h4.253c1.227 0 2.317.59 3 1.501A3.744 3.744 0 0 1 11.006 1h4.245a.75.75 0 0 1 .75.75v10.5a.75.75 0 0 1-.75.75h-4.507a2.25 2.25 0 0 0-1.591.659l-.622.621a.75.75 0 0 1-1.06 0l-.622-.621A2.25 2.25 0 0 0 5.258 13H.75a.75.75 0 0 1-.75-.75Zm7.251 10.324.004-5.073-.002-2.253A2.25 2.25 0 0 0 5.003 2.5H1.5v9h3.757a3.75 3.75 0 0 1 1.994.574ZM8.755 4.75l-.004 7.322a3.752 3.752 0 0 1 1.992-.572H14.5v-9h-3.495a2.25 2.25 0 0 0-2.25 2.25Z" />
              </svg>
              <div>
                <div className="text-sm font-medium text-fg-2">Docs</div>
                <div className="text-xs text-fg-muted">Guides and reference</div>
              </div>
            </a>
            <a
              href="https://fabro.sh/discord"
              target="_blank"
              rel="noopener noreferrer"
              className="flex items-center gap-3 rounded-md bg-page px-4 py-3 transition-colors hover:bg-overlay-strong"
            >
              <svg
                viewBox="0 0 16 16"
                fill="currentColor"
                className="size-5 shrink-0 text-teal-500"
                aria-hidden="true"
              >
                <path d="M13.545 2.907a13.2 13.2 0 0 0-3.257-1.011.05.05 0 0 0-.052.025c-.141.25-.297.577-.406.833a12.2 12.2 0 0 0-3.658 0 8 8 0 0 0-.412-.833.05.05 0 0 0-.052-.025c-1.125.194-2.22.534-3.257 1.011a.04.04 0 0 0-.021.018C.356 6.024-.213 9.047.066 12.032q.003.022.021.037a13.3 13.3 0 0 0 3.995 2.02.05.05 0 0 0 .056-.019q.463-.63.818-1.329a.05.05 0 0 0-.01-.059.05.05 0 0 0-.018-.011 8.8 8.8 0 0 1-1.248-.595.05.05 0 0 1-.02-.066.05.05 0 0 1 .015-.019c.084-.063.168-.129.248-.195a.05.05 0 0 1 .051-.007c2.619 1.196 5.454 1.196 8.041 0a.05.05 0 0 1 .053.007c.08.066.164.132.248.195a.05.05 0 0 1-.004.085 8.3 8.3 0 0 1-1.249.594.05.05 0 0 0-.03.03.05.05 0 0 0 .003.041c.24.465.515.909.817 1.329a.05.05 0 0 0 .056.019 13.2 13.2 0 0 0 4.001-2.02.05.05 0 0 0 .021-.037c.334-3.451-.559-6.449-2.366-9.106a.03.03 0 0 0-.02-.019m-8.198 7.307c-.789 0-1.438-.724-1.438-1.612s.637-1.613 1.438-1.613c.807 0 1.45.73 1.438 1.613 0 .888-.637 1.612-1.438 1.612m5.316 0c-.788 0-1.438-.724-1.438-1.612s.637-1.613 1.438-1.613c.807 0 1.451.73 1.438 1.613 0 .888-.631 1.612-1.438 1.612" />
              </svg>
              <div>
                <div className="text-sm font-medium text-fg-2">Discord</div>
                <div className="text-xs text-fg-muted">Ask questions, get help</div>
              </div>
            </a>
          </div>
        </div>
      </div>
    </div>
  );
}

export default function Runs() {
  const {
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
  } = useRunsWorkspacePreferences();

  // One data basis for both views (work#1764): the full run set from
  // fetchAllPages, server-sorted per the shared sort preference. The list
  // view filters this set and paginates it client-side, so its page
  // window can no longer hide runs the board shows. Status filtering
  // stays client-side in BOTH views for the same reason.
  //
  // The Show-deletables filter (work#1969, decision 2): while it is on,
  // the board shows ALL deletable rows regardless of archived state —
  // deleting old archived runs is the main cleanup case — so the fetch
  // widens to archived runs alongside the archived toggle. The toggle
  // off restores the normal view, whose archived gating is untouched.
  const archivedScope = includeArchived || deletablesOnly;
  const boardRuns = useAllRuns({ includeArchived: archivedScope, sort, direction });
  const authConfig = useAuthConfig();
  const systemInfo = useSystemInfo();
  const isLandingReady =
    boardRuns.data !== undefined && authConfig.data !== undefined && systemInfo.data !== undefined;
  const initialColumns = useMemo(
    () =>
      boardRuns.data
        ? buildBoardColumns(boardRuns.data, archivedScope)
        : buildSkeletonColumns(archivedScope),
    [boardRuns.data, archivedScope],
  );
  // The count badge (work#1969, decision 3): the deletable rows among the
  // runs the current fetch loaded — the set the flip reveals. While the
  // archived toggle hides archived runs, those rows join the count only
  // once the flip widens the fetch (the same loaded-set boundary the
  // per-card deletion badges already live with).
  const deletableCount = useMemo(() => {
    if (boardRuns.data == null) return null;
    return boardRuns.data.data.reduce((n, run) => (run.deletable === true ? n + 1 : n), 0);
  }, [boardRuns.data]);
  // The list view shares the cleanup scoping (work#1969): while the
  // Show-deletables filter is on, it renders only the deletable rows of
  // the widened fetch; off, it renders the fetched set unchanged and the
  // archived toggle keeps governing it.
  const listData = useMemo(() => {
    if (!deletablesOnly || boardRuns.data == null) return boardRuns.data;
    return {
      ...boardRuns.data,
      data: boardRuns.data.data.filter((run) => run.deletable === true),
    };
  }, [boardRuns.data, deletablesOnly]);
  const hasGitHubAuth = authConfig.data?.methods.includes("github") === true;
  const serverUrl = systemInfo.data?.server_url;
  // Filter options come from the full run set in both views (work#1764):
  // the list no longer derives them from a single server window.
  const filterSourceItems: RunItem[] = (boardRuns.data?.data ?? []).map(mapRunListItem);
  const allRepos = buildFilterOptions(filterSourceItems, (item) => item.repo, repoFilter);
  const allWorkflows = buildFilterOptions(
    filterSourceItems,
    (item) => item.workflow,
    workflowFilter,
  );
  const [columnsState, setColumnsState] = useState(() => ({
    base: initialColumns,
    columns: initialColumns,
  }));
  const columns = columnsState.base === initialColumns ? columnsState.columns : initialColumns;
  const lowerQuery = query.toLowerCase();
  useBoardEvents();

  const sensors = useSensors(
    useSensor(PointerSensor, { activationConstraint: { distance: 5 } }),
    useSensor(KeyboardSensor, { coordinateGetter: sortableKeyboardCoordinates }),
  );

  const { mutate } = useSWRConfig();
  const { push } = useToast();

  // The owner-park drop (work#1345): park clears nothing by itself — the
  // run moves to blocked (owner_pending) and its work-item claim holds;
  // unpark restores the deferred terminal verdict. Feedback and cache
  // refresh follow the board-button convention (toast + list invalidation).
  const runBoardDrop = useCallback(
    async (action: BoardDropAction) => {
      try {
        if (action.kind === "park") {
          await ownerParkRun(action.runId);
          mutateRunListCaches(mutate);
          push({
            message: "Run parked in Blocked — its work-item claim holds until you dispose of it.",
          });
        } else {
          await ownerUnparkRun(action.runId);
          mutateRunListCaches(mutate);
          push({ message: "Park cleared — the run is back on its recorded verdict." });
        }
      } catch (error) {
        mutateRunListCaches(mutate);
        push({ message: mapError(error, action.kind), tone: "error" });
      }
    },
    [mutate, push],
  );

  const handleDragEnd = useCallback(
    (event: DragEndEvent) => {
      const { active, over } = event;
      if (!over || active.id === over.id) return;

      const drop = resolveBoardDrop(columns, String(active.id), over.id);
      if (drop != null) {
        void runBoardDrop(drop);
        return;
      }

      setColumnsState({
        base: initialColumns,
        columns: columns.map((col) => {
          const oldIndex = col.items.findIndex((item) => item.id === active.id);
          const newIndex = col.items.findIndex((item) => item.id === over.id);
          if (oldIndex === -1 || newIndex === -1) return col;
          return { ...col, items: arrayMove(col.items, oldIndex, newIndex) };
        }),
      });
    },
    [columns, initialColumns, runBoardDrop],
  );

  const totalRuns = columns.reduce((sum, col) => sum + col.items.length, 0);

  const createdCutoffMs = createdCutoffMsFor(createdFilter);
  const filteredColumns = columns.map((col) => ({
    ...col,
    items: col.items.filter(
      (item) =>
        // The Show-deletables filter (work#1969, decision 1): the board
        // empties to the cleanup set — ONLY the rows the delete door
        // stands open on. Unevaluated rows (no `deletable` verdict) are
        // not deletable claims; the fail-open display contract keeps them
        // out of the cleanup set too.
        (!deletablesOnly || item.deletable === true) &&
        (repoFilter === "all" || item.repo === repoFilter) &&
        (workflowFilter === "all" || item.workflow === workflowFilter) &&
        (createdCutoffMs == null ||
          (item.createdAt != null && Date.parse(item.createdAt) >= createdCutoffMs)) &&
        (!query ||
          item.title.toLowerCase().includes(lowerQuery) ||
          item.repo.toLowerCase().includes(lowerQuery) ||
          item.lifecycleStatusLabel?.toLowerCase().includes(lowerQuery) ||
          (item.number != null && `#${item.number}`.includes(lowerQuery))),
    ),
  }));
  const filteredRuns = filteredColumns.reduce((sum, col) => sum + col.items.length, 0);
  // Empty status filter means "show all"; otherwise only render the lanes
  // whose status the user explicitly selected.
  const statusVisibleColumns =
    statusFilter.size === 0
      ? filteredColumns
      : filteredColumns.filter((col) => statusFilter.has(col.id));
  const visibleColumns = statusVisibleColumns.filter(
    (col) => col.id !== "pending" || col.items.length > 0,
  );

  return (
    <>
      {hydratedSearch ? <Navigate to={{ search: hydratedSearch }} replace /> : null}
      <DndContext sensors={sensors} collisionDetection={closestCenter} onDragEnd={handleDragEnd}>
        <div className="flex h-full min-h-0 flex-col gap-4">
          <RunsToolbar
            query={query}
            repoFilter={repoFilter}
            workflowFilter={workflowFilter}
            createdFilter={createdFilter}
            statusFilter={statusFilter}
            includeArchived={includeArchived}
            deletablesOnly={deletablesOnly}
            deletableCount={deletableCount}
            view={view}
            hiddenColumns={hiddenColumns}
            allRepos={allRepos}
            allWorkflows={allWorkflows}
            onQueryChange={setQuery}
            onRepoFilterChange={setRepoFilter}
            onWorkflowFilterChange={setWorkflowFilter}
            onCreatedFilterChange={setCreatedFilter}
            onStatusFilterChange={setStatusFilter}
            onIncludeArchivedChange={setIncludeArchived}
            onDeletablesOnlyChange={setDeletablesOnly}
            onViewChange={setView}
            onHiddenColumnsChange={setHiddenColumns}
          />

          {view === "columns" ? (
            <>
              <div
                className={`flex min-h-0 gap-5 overflow-x-auto pb-4 ${
                  isLandingReady && totalRuns === 0 ? "" : "flex-1"
                }`}
              >
                {visibleColumns.map((col) => (
                  <div key={col.id} className="w-72 shrink-0">
                    <BoardColumnView column={col} />
                  </div>
                ))}
              </div>
              {isLandingReady && totalRuns === 0 ? (
                <RunsLandingEmpty hasGitHubAuth={hasGitHubAuth} serverUrl={serverUrl} />
              ) : totalRuns > 0 && filteredRuns === 0 ? (
                <div className="py-8">
                  {deletablesOnly ? (
                    <EmptyState
                      title="No deletable runs"
                      description="Every run on the board currently carries a deletion blocker — flip Show deletables off to return to the normal view."
                    />
                  ) : (
                    <EmptyState
                      title="No matching runs"
                      description="Try clearing the search or repo filter."
                    />
                  )}
                </div>
              ) : null}
            </>
          ) : (
            <div className="min-h-0 flex-1 overflow-y-auto">
              <RunsListView
                data={listData}
                isLoading={boardRuns.data === undefined && boardRuns.isLoading}
                paginateClientSide
                emptyState={
                  deletablesOnly ? (
                    <EmptyState
                      title="No deletable runs"
                      description="Every run currently carries a deletion blocker — flip Show deletables off to return to the normal view."
                    />
                  ) : (
                    <RunsLandingEmpty hasGitHubAuth={hasGitHubAuth} serverUrl={serverUrl} />
                  )
                }
                sort={sort}
                direction={direction}
                deletableSort={deletableSort}
                page={page}
                pageSize={pageSize}
                hiddenColumns={hiddenColumns}
                onSortClick={handleSortClick}
                onDeletableSortClick={handleDeletableSortClick}
                onPageChange={setPage}
                onPageSizeChange={setPageSize}
                query={lowerQuery}
                repoFilter={repoFilter}
                workflowFilter={workflowFilter}
                statusFilter={statusFilter}
                createdCutoffMs={createdCutoffMs}
              />
            </div>
          )}
        </div>
      </DndContext>
    </>
  );
}
