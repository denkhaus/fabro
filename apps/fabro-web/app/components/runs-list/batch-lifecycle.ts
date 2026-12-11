import type {
  BatchDeleteRunsResult,
  BatchRunLifecycleSummary,
} from "@qltysh/fabro-api-client";

import { plural } from "../../lib/plural";
import {
  type DeletionBlockerDetail,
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
  const details = blockedDeleteBlockers(blocked);
  if (blocked.length === 0 || details.length === 0) {
    return summarizeBatchLifecycleAction("Delete", response.summary);
  }
  const stem = succeeded === 0
    ? `Couldn't delete ${requested} ${plural(requested, "run", "runs")}`
    : `Deleted ${succeeded} of ${requested} ${plural(requested, "run", "runs")}`;
  const errored = failed - blocked.length;
  const erroredTail = errored > 0 ? ` ${errored} failed.` : "";
  return {
    message: `${stem}. ${blocked.length} blocked — ${describeDeletionBlockers(details).join("; ")}.${erroredTail}`,
    tone:    "error",
  };
}

/** The deduplicated blocker details behind a batch's refused items, in
 * first-seen order — the first refusal's evidence (the
 * `open_linked_items` items) stands for every run naming the code. */
function blockedDeleteBlockers(blocked: BatchDeleteRunsResult[]): DeletionBlockerDetail[] {
  const seen = new Map<string, DeletionBlockerDetail>();
  for (const item of blocked) {
    for (const detail of deletionRefusalBlockers(item.error) ?? []) {
      if (!seen.has(detail.code)) seen.set(detail.code, detail);
    }
  }
  return [...seen.values()];
}
