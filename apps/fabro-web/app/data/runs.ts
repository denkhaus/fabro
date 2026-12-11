import { formatDurationMs } from "../lib/format";
import {
  BoardColumn,
  type DeletionBlocker,
  type Principal,
  type Run,
  type RunControlAction,
  type RunSize,
  type BlockedReason,
  type RunStatus as ApiRunStatus,
} from "@qltysh/fabro-api-client";
import { sandboxRuntime } from "../lib/run-sandbox-lifecycle";
import type { PullRequestState } from "../components/pull-request-chip";

export type CiStatus = "passing" | "failing" | "pending";

export type CheckStatus = "success" | "failure" | "skipped" | "pending" | "queued";

export interface CheckRun {
  name: string;
  status: CheckStatus;
  duration?: string;
}

export interface RunItem {
  id: string;
  repo: string;
  /** The seed this run works on (the claiming planner's context lift);
   * absent until a run claims. */
  claimedSeedId?: string | null;
  /** The work item the run owns, as its claim declared it (ADR-0032;
   * the provider-stable key); absent until the run claims. */
  workItem?: string | null;
  /** The current work item's live state in the shared vocabulary
   * (denkhaus/work#1511): open, in_progress, merged, closed — the
   * state every work-item link surface colors by. Absent when the
   * decoration did not run or the tracker could not resolve the item. */
  workItemState?: string;
  /** True when the absent `workItemState` is a degradation, not a
   * verdict (the tracker read failed — denkhaus/work#1364). */
  workItemStateStale?: boolean;
  /** The run's observation records, counted (ADR-0038): the total and
   * the untriaged share (linked to no work item), and each again per
   * category — the painpoints, notes and deferred columns; absent when
   * the list read no counts. */
  observationCounts?: {
    total: number;
    untriaged: number;
    painpoints: { total: number; untriaged: number };
    notes: { total: number; untriaged: number };
    deferred: { total: number; untriaged: number };
  } | null;
  /** The archive is an attribute of the run, never its status: an
   * archived run keeps its outcome column and wears this flag. */
  archived?: boolean;
  /** The deletion indicator (denkhaus/work#1842): whether the delete
   * door stands open for the run, and which blockers it names. Both
   * absent when the indicator was not evaluated for the row — the
   * fail-open display contract: render nothing extra, never fake data;
   * the delete door stays the fail-closed authority. */
  deletable?: boolean;
  deletionBlockers?: DeletionBlocker[] | null;
  title: string;
  workflow: string;
  column?: BoardColumn;
  lifecycleStatus?: RunStatus | null;
  lifecycleStatusLabel?: string;
  /** The block reason of a blocked run (a quota-class park resumes; an
   * active block waits for an answer). */
  blockedReason?: BlockedReason | null;
  pendingControl?: RunControlAction | null;
  number?: number;
  pullRequestUrl?: string;
  /** The PR state driving the chip colour; absent = unknown (muted
   * chip) — the platform has not observed a terminal outcome yet
   * (denkhaus/work#1173 records merged/closed at the doors and the
   * merged-wait). */
  pullRequestState?: PullRequestState;
  additions?: number;
  deletions?: number;
  checks?: CheckRun[];
  elapsed?: string;
  resources?: string;
  actionDisabled?: boolean;
  comments?: number;
  question?: string;
  pendingApproval?: boolean;
  sandboxId?: string;
  sandboxWorkingDirectory?: string;
  sourceDirectory?: string;
  createdAt?: string;
  createdBy: Principal;
  lastEventAt?: string;
  size?: RunSize;
  totalUsdMicros?: number;
}

export const columnStatuses = [
  BoardColumn.PENDING,
  BoardColumn.RUNNABLE,
  BoardColumn.INITIALIZING,
  BoardColumn.RUNNING,
  BoardColumn.BLOCKED,
  BoardColumn.HUMAN_NEEDED,
  BoardColumn.SUCCEEDED,
  BoardColumn.FAILED,
  BoardColumn.ARCHIVED,
  BoardColumn.REMOVING,
] as const satisfies readonly BoardColumn[];

export const columnStatusDisplay: Record<BoardColumn, { label: string; dot: string; text: string }> = {
  pending:      { label: "Pending",      dot: "bg-fg-muted",  text: "text-fg-muted" },
  runnable:     { label: "Runnable",     dot: "bg-cyan-500",  text: "text-cyan-500" },
  initializing: { label: "Initializing", dot: "bg-amber",     text: "text-amber" },
  running:      { label: "Running",      dot: "bg-teal-500",  text: "text-teal-500" },
  blocked:      { label: "Blocked",      dot: "bg-amber",     text: "text-amber" },
  human_needed: { label: "Needs human",  dot: "bg-amber",     text: "text-amber" },
  succeeded:    { label: "Succeeded",    dot: "bg-teal-300",  text: "text-teal-300" },
  failed:       { label: "Failed",       dot: "bg-coral",     text: "text-coral" },
  archived:     { label: "Archived",     dot: "bg-fg-muted",  text: "text-fg-muted" },
  removing:     { label: "Removing",     dot: "bg-fg-muted",  text: "text-fg-muted" },
};

export interface RunWithStatus extends RunItem {
  status: BoardColumn;
  statusLabel: string;
}

function displayRunTitle(title: string | null | undefined): string {
  return title?.trim() ? title : "Untitled run";
}

function displayRepoName(name: string): string {
  const slash = name.lastIndexOf("/");
  return slash >= 0 ? name.slice(slash + 1) : name;
}

function runStatusKind(status: ApiRunStatus | null | undefined): RunStatus | null {
  return status?.kind ?? null;
}

/** Read the PR state defensively: the generated client type does not
 * carry it yet (its regen is a local step), while the projection ships
 * the field (denkhaus/work#1173) — anything but the three known states
 * maps to unknown. */
function pullRequestStateOf(raw: unknown): PullRequestState | undefined {
  return raw === "open" || raw === "merged" || raw === "closed" ? raw : undefined;
}

/** Read the current work item's live state defensively
 * (denkhaus/work#1511): anything but the four vocabulary states maps to
 * unknown — never a false color for a value the tracker did not say. */
function workItemLiveStateOf(raw: unknown): string | undefined {
  return raw === "open" || raw === "in_progress" || raw === "merged" || raw === "closed"
    ? raw
    : undefined;
}

export function mapRunListItem(item: Run): RunItem {
  // The state is the card's label; the archive is the overlay
  // (work#1546, decision 2): the lifecycle status carries the run's
  // actual state even under the archive, and the archived flag stays
  // the one archive surface — never a status, never a text badge.
  const lifecycleStatus = runStatusKind(item.lifecycle.status);
  const runtime = sandboxRuntime(item.sandbox);
  return {
    id: item.id,
    repo: displayRepoName(item.repository?.name ?? "unknown"),
    claimedSeedId: item.claimed_seed_id ?? undefined,
    workItem: item.current_work_item ?? undefined,
    workItemState: workItemLiveStateOf(item.current_work_item_state?.state),
    workItemStateStale: item.current_work_item_state?.state_stale ?? false,
    observationCounts: item.observation_counts ?? undefined,
    deletable: item.deletable ?? undefined,
    deletionBlockers: item.deletion_blockers ?? undefined,
    archived: item.lifecycle.archived,
    title: displayRunTitle(item.title),
    workflow: item.workflow.name ?? item.workflow.graph_name ?? item.workflow.slug ?? "unknown",
    column: columnForRun(item) ?? undefined,
    lifecycleStatus,
    lifecycleStatusLabel: lifecycleStatusLabel(item.lifecycle.status),
    blockedReason:
      item.lifecycle.status.kind === "blocked"
        ? item.lifecycle.status.blocked_reason
        : null,
    pendingControl: item.lifecycle.pending_control,
    number: item.pull_request?.number,
    pullRequestUrl: item.pull_request?.html_url,
    pullRequestState: pullRequestStateOf(
      (item.pull_request as { state?: unknown } | null | undefined)?.state,
    ),
    elapsed: item.timing != null ? formatDurationMs(item.timing.wall_time_ms) : undefined,
    resources: undefined,
    question: item.current_question?.text,
    pendingApproval:
      item.lifecycle.status.kind === "pending"
      && item.lifecycle.approval?.state === "pending",
    sandboxId: runtime?.id ?? undefined,
    sandboxWorkingDirectory: runtime?.working_directory ?? undefined,
    sourceDirectory: item.source_directory ?? undefined,
    createdAt: item.timestamps.created_at,
    createdBy: item.created_by,
    lastEventAt: item.timestamps.last_event_at ?? undefined,
    additions: item.diff?.additions,
    deletions: item.diff?.deletions,
    size: item.size,
    totalUsdMicros: item.usage.cost?.usd_micros,
  };
}

export type { Run };

export function mapRunToRunItem(run: Run): RunItem {
  return mapRunListItem(run);
}

export function columnForStatus(status: ApiRunStatus | null | undefined): BoardColumn | null {
  switch (status?.kind) {
    case "submitted":
    case "pending":
      return "pending";
    case "runnable":
      return "runnable";
    case "starting":
      return "initializing";
    case "running":
    case "paused":
      return "running";
    case "blocked":
      return "blocked";
    case "human_needed":
      return "human_needed";
    case "succeeded":
      return "succeeded";
    case "failed":
    case "dead":
      return "failed";
    case "removing":
      return "removing";
    default:
      return null;
  }
}

export function columnForRun(run: Run): BoardColumn | null {
  // The board buckets a run by its OUTCOME, archived or not (operator
  // decision 2026-11-29): one "Archived" column mixed every terminal
  // state into one pile, so an archived failure was indistinguishable
  // from an archived success. The archive is an overlay on the item
  // (lifecycleStatus, the card's label), never a column. A needs-human
  // park stays a Needs-human citizen under the overlay too (ADR-0045,
  // work#1508).
  return columnForStatus(run.lifecycle.status);
}

export function toRunWithStatus(run: Run): RunWithStatus {
  const item = mapRunListItem(run);
  const column = columnForRun(run) ?? "pending";
  return {
    ...item,
    status: column,
    statusLabel: columnStatusDisplay[column].label,
  };
}

export function deriveCiStatus(checks: CheckRun[]): CiStatus {
  if (checks.some((c) => c.status === "failure")) return "failing";
  if (checks.some((c) => c.status === "pending" || c.status === "queued")) return "pending";
  return "passing";
}

export type RunStatus =
  | "submitted"
  | "pending"
  | "runnable"
  | "starting"
  | "running"
  | "blocked"
  | "paused"
  | "removing"
  | "succeeded"
  | "failed"
  | "human_needed"
  | "dead"
  | "archived";

export const runStatusDisplay: Record<RunStatus, { label: string; dot: string; text: string }> = {
  submitted: { label: "Submitted", dot: "bg-fg-muted", text: "text-fg-muted" },
  pending: { label: "Pending", dot: "bg-fg-muted", text: "text-fg-muted" },
  runnable: { label: "Runnable", dot: "bg-cyan-500", text: "text-cyan-500" },
  starting: { label: "Starting", dot: "bg-amber", text: "text-amber" },
  running: { label: "Running", dot: "bg-teal-500", text: "text-teal-500" },
  blocked: { label: "Blocked", dot: "bg-amber", text: "text-amber" },
  paused: { label: "Paused", dot: "bg-amber", text: "text-amber" },
  removing: { label: "Removing", dot: "bg-fg-muted", text: "text-fg-muted" },
  succeeded: { label: "Succeeded", dot: "bg-mint", text: "text-mint" },
  failed: { label: "Failed", dot: "bg-coral", text: "text-coral" },
  human_needed: { label: "Needs human", dot: "bg-amber", text: "text-amber" },
  dead: { label: "Dead", dot: "bg-coral", text: "text-coral" },
  archived: { label: "Archived", dot: "bg-fg-muted", text: "text-fg-muted" },
};

const knownRunStatuses = new Set<string>(Object.keys(runStatusDisplay));

export function isRunStatus(s: string): s is RunStatus {
  return knownRunStatuses.has(s);
}

function lifecycleStatusLabel(status: ApiRunStatus | null | undefined): string | undefined {
  const kind = runStatusKind(status);
  if (!kind) return undefined;
  return runStatusDisplay[kind].label;
}

/** Graph control nodes hidden from stage lists in the UI. */
const hiddenStageIds = new Set(["start", "exit"]);

export function isVisibleStage(id: string): boolean {
  return !hiddenStageIds.has(id);
}

export const ciConfig: Record<CiStatus, { label: string; dot: string; text: string }> = {
  passing: { label: "Passing", dot: "bg-mint", text: "text-mint" },
  failing: { label: "Changes needed", dot: "bg-coral", text: "text-coral" },
  pending: { label: "Pending", dot: "bg-amber", text: "text-amber" },
};
