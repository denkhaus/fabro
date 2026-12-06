import type {
  BatchDeleteRunsRequest,
  BatchDeleteRunsResponse,
  BatchRunLifecycleRequest,
  BatchRunLifecycleResponse,
  BatchRunLifecycleSummary,
  ErrorResponseEntry,
  RetryLatestResponse,
  Run,
  RunControlAction,
} from "@qltysh/fabro-api-client";

import {
  ApiError,
  apiData,
  apiResponse,
  requestSignalOptions,
  runsApi,
} from "./api-client";
import { deletionRefusalBlockers, deletionRefusalMessage } from "./deletion-blockers";
import type { RunItem, RunStatus } from "../data/runs";

export type LifecycleAction =
  | "cancel"
  | "approve"
  | "deny"
  | "archive"
  | "unarchive";

export interface LifecycleActionError {
  status: number;
  errors: ErrorResponseEntry[];
}

const CANCELABLE_STATUSES = new Set<RunStatus>([
  "submitted",
  "pending",
  "runnable",
  "starting",
  "running",
  "paused",
  "blocked",
]);

const TERMINAL_RUN_STATUSES = new Set<RunStatus>([
  "succeeded",
  "failed",
  "human_needed",
  "dead",
]);

/**
 * Retry a terminal failed run: the engine re-runs only the failed stage
 * on the files of the stage before it (rerun_last) and keeps every
 * committed stage — retry IS the resume (fabro-5eed user decision
 * 2026-09-22). Returns the replacement run.
 */
export async function retryRun(id: string, request?: Request): Promise<Run> {
  return apiData(() => runsApi.retryRun(id, undefined, requestSignalOptions(request)));
}

/**
 * Retry a terminal run on current bases (work#1320): the workflow's
 * current version is admitted fresh and the source run branch's
 * checkpoint commits are cherry-picked onto the target branch's current
 * tip — so a fault fixed and merged after the source was created
 * reaches the re-drive, which a plain retry cannot. The successor
 * starts at the graph's start; its earlier stages re-run on the carried
 * files.
 */
export async function retryLatestRun(id: string, request?: Request): Promise<RetryLatestResponse> {
  return apiData(() =>
    runsApi.retryLatestRun(id, undefined, requestSignalOptions(request)),
  );
}

export async function cancelRun(id: string, request?: Request): Promise<Run> {
  return runLifecycleAction(id, "cancel", request);
}

export async function approveRun(id: string, request?: Request): Promise<Run> {
  return runLifecycleAction(id, "approve", request);
}

export async function denyRun(id: string, request?: Request): Promise<Run> {
  return runLifecycleAction(id, "deny", request);
}

export async function archiveRun(id: string, request?: Request): Promise<Run> {
  return runLifecycleAction(id, "archive", request);
}

export async function unarchiveRun(id: string, request?: Request): Promise<Run> {
  return runLifecycleAction(id, "unarchive", request);
}

/**
 * Owner park (work#1345): park a failed or human-needed run as
 * `blocked` with reason `owner_pending` — the drag into the blocked
 * column. While parked the run is non-terminal and its work-item claim
 * holds. Refused with 409 when the run is not failed or human_needed,
 * or is archived.
 */
export async function ownerParkRun(id: string, request?: Request): Promise<Run> {
  try {
    return await apiData(() => runsApi.ownerParkRun(id, requestSignalOptions(request)));
  } catch (error) {
    throw lifecycleActionErrorFromError(error);
  }
}

/**
 * Owner unpark (work#1345): clear an owner park and restore the
 * terminal verdict the park deferred (the reverse gesture). Refused
 * with 409 when the run is not owner-parked.
 */
export async function ownerUnparkRun(id: string, request?: Request): Promise<Run> {
  try {
    return await apiData(() => runsApi.ownerUnparkRun(id, requestSignalOptions(request)));
  } catch (error) {
    throw lifecycleActionErrorFromError(error);
  }
}

// Client-side batch summary for actions that don't have a server-side batch
// endpoint yet (currently: approve). Shape matches the server's batch
// responses so it slots into the same toolbar plumbing.
export interface BatchActionSummary {
  summary: BatchRunLifecycleSummary;
}

export async function archiveRuns(
  runIds: string[],
  request?: Request,
): Promise<BatchRunLifecycleResponse> {
  return batchRunLifecycleAction(runIds, "archive", request);
}

export async function approveRuns(
  runIds: string[],
  request?: Request,
): Promise<BatchActionSummary> {
  const settled = await Promise.allSettled(
    runIds.map((id) => approveRun(id, request)),
  );
  const succeeded = settled.filter((r) => r.status === "fulfilled").length;
  return {
    summary: {
      requested: settled.length,
      succeeded,
      failed:    settled.length - succeeded,
    },
  };
}

export async function unarchiveRuns(
  runIds: string[],
  request?: Request,
): Promise<BatchRunLifecycleResponse> {
  return batchRunLifecycleAction(runIds, "unarchive", request);
}

export async function deleteRuns(
  runIds: string[],
  force = false,
  request?: Request,
): Promise<BatchDeleteRunsResponse> {
  try {
    const batches = chunkRunIds(runIds);
    const responses: BatchDeleteRunsResponse[] = [];
    for (const batch of batches) {
      const body: BatchDeleteRunsRequest = { run_ids: batch, force };
      responses.push(await apiData(() => runsApi.batchDeleteRuns(body, requestSignalOptions(request))));
    }
    return mergeBatchDeleteResponses(responses);
  } catch (error) {
    throw lifecycleActionErrorFromError(error);
  }
}

export async function deleteRun(id: string, request?: Request): Promise<void> {
  try {
    await apiResponse(() => runsApi.deleteRun(id, undefined, requestSignalOptions(request)));
  } catch (error) {
    if (error instanceof ApiError && error.status === 404) return;
    throw lifecycleActionErrorFromError(error);
  }
}

/**
 * A failed or dead run can be retried: the engine re-runs the failed
 * stage from the run's last checkpoint and keeps every committed stage.
 * A succeeded run has nothing failed to re-run (use a timeline fork for
 * time travel).
 */
export function canRetry(status: string | null | undefined): boolean {
  return status === "failed" || status === "dead";
}

/**
 * Whether the run is a quota-class park (ADR-0021): its provider window
 * closed in flight, its worker finished, and its work is preserved. The
 * resume IS Retry — the engine reruns the interrupted stage and keeps
 * every committed stage (fabro-5eed, extended by fabro-2c4a). The server
 * gates the retry on provider readiness, so a resume while the window is
 * still closed is refused with a teaching error.
 */
export function isQuotaPark(run: Pick<RunItem, "lifecycleStatus" | "blockedReason">): boolean {
  return run.lifecycleStatus === "blocked" && run.blockedReason === "quota_rate_limit";
}

/**
 * Whether the run is an owner park (work#1345): the owner dragged it into
 * the blocked column to signal retry intent. While parked the run is
 * non-terminal and its work-item claim holds; the park clears on a
 * disposition (retry, retry-latest, archive) or the reverse gesture.
 */
export function isOwnerPark(run: Pick<RunItem, "lifecycleStatus" | "blockedReason">): boolean {
  return run.lifecycleStatus === "blocked" && run.blockedReason === "owner_pending";
}

/**
 * The park gesture is valid from a terminal failed or human-needed run —
 * exactly the retry-intent terminals (the server refuses a succeeded or
 * dead run with 409: no retry intent to signal). Dead is deliberately
 * excluded: the park door accepts FAILED or HUMAN_NEEDED only.
 */
export function canOwnerPark(status: string | null | undefined): boolean {
  return status === "failed" || status === "human_needed";
}

export function canCancel(status: string | null | undefined): boolean {
  return !!status && CANCELABLE_STATUSES.has(status as RunStatus);
}

export function canApprove(run: Run | null | undefined): boolean {
  return run?.lifecycle.status.kind === "pending" && run.lifecycle.approval?.state === "pending";
}

export function canArchive(status: string | null | undefined): boolean {
  return isTerminalRunStatus(status);
}

/**
 * Archive is offered for terminal runs that do not already wear the
 * archive overlay (work#1546): the status owns this door, the archived
 * flag owns the unarchive door — one state vocabulary, the archive is
 * never a status.
 */
export function canArchiveRun(
  run: Pick<RunItem, "lifecycleStatus" | "archived">,
): boolean {
  return run.archived !== true && canArchive(run.lifecycleStatus);
}

/**
 * Unarchive keys on the archive overlay, never on the status: an
 * archived run keeps its terminal outcome as its state (work#1546,
 * decision 2 — the state is the card's label, the archive is the
 * overlay), so the affordance reads the flag the mapping preserves.
 */
export function canUnarchive(run: Pick<RunItem, "archived"> | null | undefined): boolean {
  return run?.archived === true;
}

export function isTerminalRunStatus(
  status: string | null | undefined,
): boolean {
  return !!status && TERMINAL_RUN_STATUSES.has(status as RunStatus);
}

/**
 * Delete is offered for terminal runs and for archived ones (work#1479:
 * the menu entry must appear for terminal runs, not only archived ones).
 * This mirrors the server's guard class — active runs refuse deletion
 * without `force` (409), while terminal and archived runs delete plain.
 */
export function canDelete(status: string | null | undefined): boolean {
  return isTerminalRunStatus(status) || status === "archived";
}

export function isTerminalCancelledRun(run: Pick<Run, "lifecycle">): boolean {
  const status = run.lifecycle.status;
  return status.kind === "failed" && status.reason === "cancelled";
}

export function isCancellationPending(
  run: Pick<Run, "lifecycle"> | null | undefined,
  mutationPending = false,
): boolean {
  return isCancellationPendingState(
    run?.lifecycle.status.kind,
    run?.lifecycle.pending_control,
    mutationPending,
  );
}

export function isCancellationPendingState(
  status: string | null | undefined,
  pendingControl: RunControlAction | null | undefined,
  mutationPending = false,
): boolean {
  return canCancel(status) && (mutationPending || pendingControl === "cancel");
}

export function cancellationSuccessMessage(run: Pick<Run, "lifecycle">): string {
  return isTerminalCancelledRun(run)
    ? "Run cancelled."
    : "Cancellation requested.";
}

export function cancellationActionLabel(pending: boolean): string {
  return pending ? "Cancelling…" : "Cancel";
}

export function deleteErrorMessage(error: unknown): string {
  if (isLifecycleActionError(error)) {
    if (error.status === 409) {
      // The door refuses with 409 run_not_deletable and the active
      // codes in the entry's meta.deletion_blockers (ADR-0057): the
      // taught error names the reasons in plain text, never a raw dump.
      const blockers = error.errors
        .map((entry) => deletionRefusalBlockers(entry))
        .find((codes) => codes !== null);
      if (blockers != null) return deletionRefusalMessage(blockers);
      return "This run can't be deleted right now.";
    }
    const detail = error.errors[0]?.detail?.trim();
    if (detail) return detail;
  }
  return "Couldn't delete the run right now. Try again.";
}

export function mapError(error: unknown, action: LifecycleAction | "resume" | "park" | "unpark"): string {
  if (isLifecycleActionError(error)) {
    if (error.status === 404) {
      return "This run no longer exists.";
    }
    if (error.status === 409) {
      switch (action) {
        case "cancel":
          return "This run can no longer be cancelled.";
        case "approve":
        case "deny":
          return "This run is no longer pending approval.";
        case "archive":
          return "Only terminal runs can be archived.";
        case "unarchive":
          return "Active runs can't be unarchived.";
        case "resume":
          return "The provider window is still closed — resume once it reopens.";
        case "park":
          return "Only failed or needs-human runs can be parked.";
        case "unpark":
          return "This run is not parked.";
      }
    }

    const detail = error.errors[0]?.detail?.trim();
    if (detail) {
      return detail;
    }
  }

  switch (action) {
    case "cancel":
      return "Couldn't cancel the run right now. Try again.";
    case "approve":
      return "Couldn't approve the run right now. Try again.";
    case "deny":
      return "Couldn't deny the run right now. Try again.";
    case "archive":
      return "Couldn't archive the run right now. Try again.";
    case "unarchive":
      return "Couldn't unarchive the run right now. Try again.";
    case "resume":
      return "Couldn't resume the run right now. Try again.";
    case "park":
      return "Couldn't park the run right now. Try again.";
    case "unpark":
      return "Couldn't clear the park right now. Try again.";
  }
}

async function runLifecycleAction(
  id: string,
  action: LifecycleAction,
  request?: Request,
): Promise<Run> {
  try {
    switch (action) {
      case "cancel":
        return await apiData(() => runsApi.cancelRun(id, requestSignalOptions(request)));
      case "approve":
        return await apiData(() => runsApi.approveRun(id, requestSignalOptions(request)));
      case "deny":
        return await apiData(() => runsApi.denyRun(id, undefined, requestSignalOptions(request)));
      case "archive":
        return await apiData(() => runsApi.archiveRun(id, requestSignalOptions(request)));
      case "unarchive":
        return await apiData(() => runsApi.unarchiveRun(id, requestSignalOptions(request)));
    }
  } catch (error) {
    throw lifecycleActionErrorFromError(error);
  }
}

async function batchRunLifecycleAction(
  runIds: string[],
  action: "archive" | "unarchive",
  request?: Request,
): Promise<BatchRunLifecycleResponse> {
  try {
    const batches = chunkRunIds(runIds);
    const responses: BatchRunLifecycleResponse[] = [];
    for (const batch of batches) {
      const body: BatchRunLifecycleRequest = { run_ids: batch };
      switch (action) {
        case "archive":
          responses.push(
            await apiData(() => runsApi.batchArchiveRuns(body, requestSignalOptions(request))),
          );
          break;
        case "unarchive":
          responses.push(
            await apiData(() => runsApi.batchUnarchiveRuns(body, requestSignalOptions(request))),
          );
          break;
      }
    }
    return mergeBatchLifecycleResponses(responses);
  } catch (error) {
    throw lifecycleActionErrorFromError(error);
  }
}

/**
 * The batch lifecycle/delete endpoints cap every request at 250 run IDs and
 * reject larger bodies wholesale (work#1297: archiving 252 runs from the UI
 * failed with nothing archived). Chunk oversized selections into cap-sized
 * requests; a selection at or under the cap — including an empty one, whose
 * server-side validation error callers rely on — stays a single request.
 */
export const BATCH_RUN_IDS_CAP = 250;

function chunkRunIds(runIds: string[]): string[][] {
  if (runIds.length <= BATCH_RUN_IDS_CAP) return [runIds];
  const chunks: string[][] = [];
  for (let i = 0; i < runIds.length; i += BATCH_RUN_IDS_CAP) {
    chunks.push(runIds.slice(i, i + BATCH_RUN_IDS_CAP));
  }
  return chunks;
}

function mergeBatchLifecycleResponses(
  responses: BatchRunLifecycleResponse[],
): BatchRunLifecycleResponse {
  return {
    results: responses.flatMap((response) => response.results),
    summary: sumBatchSummaries(responses.map((response) => response.summary)),
  };
}

function mergeBatchDeleteResponses(
  responses: BatchDeleteRunsResponse[],
): BatchDeleteRunsResponse {
  return {
    results: responses.flatMap((response) => response.results),
    summary: sumBatchSummaries(responses.map((response) => response.summary)),
  };
}

function sumBatchSummaries(
  summaries: BatchRunLifecycleSummary[],
): BatchRunLifecycleSummary {
  return summaries.reduce(
    (total, summary) => ({
      requested: total.requested + summary.requested,
      succeeded: total.succeeded + summary.succeeded,
      failed:    total.failed + summary.failed,
    }),
    { requested: 0, succeeded: 0, failed: 0 },
  );
}

function lifecycleActionErrorFromError(error: unknown): LifecycleActionError {
  if (!(error instanceof ApiError)) throw error;
  return {
    status: error.status,
    errors: parseLifecycleErrors(error.body),
  };
}

function parseLifecycleErrors(body: unknown): ErrorResponseEntry[] {
  if (!body || typeof body !== "object") return [];
  const errors = (body as { errors?: unknown }).errors;
  if (!Array.isArray(errors)) return [];
  return errors.filter(isErrorResponseEntry);
}

export function isLifecycleActionError(value: unknown): value is LifecycleActionError {
  if (!value || typeof value !== "object") return false;
  const record = value as Record<string, unknown>;
  return typeof record.status === "number" && Array.isArray(record.errors);
}

function isErrorResponseEntry(value: unknown): value is ErrorResponseEntry {
  if (!value || typeof value !== "object") return false;
  const record = value as Record<string, unknown>;
  return (
    typeof record.status === "string"
    && typeof record.title === "string"
    && typeof record.detail === "string"
  );
}
