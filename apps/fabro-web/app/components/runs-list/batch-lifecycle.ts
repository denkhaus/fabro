import type {
  BatchDeleteRunsResult,
  BatchRunLifecycleSummary,
} from "@qltysh/fabro-api-client";

import { plural } from "../../lib/plural";
import {
  deletionRefusalBlockers,
  describeDeletionBlockers,
} from "../../lib/deletion-blockers";

export type BatchLifecycleLabel = "Archive" | "Unarchive" | "Delete" | "Approve";

export interface BatchLifecycleToast {
  message: string;
  tone?: "error";
}

/** The slice of the batch delete response the taught summary reads. */
interface BatchDeleteRunsResponseLike {
  summary: BatchRunLifecycleSummary;
  results?: BatchDeleteRunsResult[];
}

export function summarizeBatchLifecycleAction(
  label: BatchLifecycleLabel,
  summary: BatchRunLifecycleSummary,
): BatchLifecycleToast {
  const { requested, succeeded, failed } = summary;
  if (failed === 0) {
    return { message: `${label}d ${succeeded} ${plural(succeeded, "run", "runs")}.` };
  }
  if (succeeded === 0) {
    return {
      message: `Couldn't ${label.toLowerCase()} ${requested} ${plural(requested, "run", "runs")}. Try again.`,
      tone:    "error",
    };
  }
  return {
    message: `${label}d ${succeeded} of ${requested} ${plural(requested, "run", "runs")}. ${failed} failed.`,
    tone:    "error",
  };
}

/**
 * The taught Remove-all toast: refused items are counted as blocked and
 * the door's blocker codes render as their human meanings, never a raw
 * dump (ADR-0057, denkhaus/work#1842). A response without refused items
 * (or with no readable codes) falls back to the plain summary.
 */
export function summarizeBatchDeleteRuns(
  response: BatchDeleteRunsResponseLike,
): BatchLifecycleToast {
  const { requested, succeeded, failed } = response.summary;
  const blocked = (response.results ?? []).filter((item) => item.outcome === "conflict");
  const codes = blockedDeleteBlockerCodes(blocked);
  if (blocked.length === 0 || codes.length === 0) {
    return summarizeBatchLifecycleAction("Delete", response.summary);
  }
  const stem = succeeded === 0
    ? `Couldn't delete ${requested} ${plural(requested, "run", "runs")}`
    : `Deleted ${succeeded} of ${requested} ${plural(requested, "run", "runs")}`;
  const errored = failed - blocked.length;
  const erroredTail = errored > 0 ? ` ${errored} failed.` : "";
  return {
    message: `${stem}. ${blocked.length} blocked — ${describeDeletionBlockers(codes).join("; ")}.${erroredTail}`,
    tone:    "error",
  };
}

/** The deduplicated blocker codes behind a batch's refused items, in
 * first-seen order. */
function blockedDeleteBlockerCodes(blocked: BatchDeleteRunsResult[]): string[] {
  const seen = new Set<string>();
  for (const item of blocked) {
    for (const code of deletionRefusalBlockers(item.error) ?? []) {
      seen.add(code);
    }
  }
  return [...seen];
}
