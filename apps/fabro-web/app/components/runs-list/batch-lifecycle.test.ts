import { describe, expect, test } from "bun:test";
import type { BatchDeleteRunsResult, BatchRunLifecycleSummary } from "@qltysh/fabro-api-client";

import {
  summarizeBatchDeleteRuns,
  summarizeBatchLifecycleAction,
} from "./batch-lifecycle";

const summary = (
  requested: number,
  succeeded: number,
  failed: number,
): BatchRunLifecycleSummary => ({ requested, succeeded, failed });

const conflict = (id: string, codes: string[]): BatchDeleteRunsResult => ({
  run_id:  id,
  ok:      false,
  outcome: "conflict",
  error: {
    status: "409",
    title:  "Conflict",
    detail: `run ${id} is not deletable: ${codes.join(", ")}`,
    code:   "run_not_deletable",
    meta:   { deletable: false, deletion_blockers: codes },
  },
});

const deleted = (id: string): BatchDeleteRunsResult => ({
  run_id:  id,
  ok:      true,
  outcome: "deleted",
});

describe("summarizeBatchLifecycleAction", () => {
  test("all succeeded, all failed, and partial keep their plain copy", () => {
    expect(summarizeBatchLifecycleAction("Delete", summary(3, 3, 0)).message).toBe("Deleted 3 runs.");
    expect(summarizeBatchLifecycleAction("Delete", summary(2, 0, 2))).toEqual({
      message: "Couldn't delete 2 runs. Try again.",
      tone:    "error",
    });
    expect(summarizeBatchLifecycleAction("Archive", summary(5, 4, 1)).message).toBe(
      "Archived 4 of 5 runs. 1 failed.",
    );
  });
});

describe("summarizeBatchDeleteRuns (the taught Remove-all toast)", () => {
  test("a clean batch keeps the plain summary", () => {
    expect(
      summarizeBatchDeleteRuns({
        summary: summary(2, 2, 0),
        results: [deleted("a"), deleted("b")],
      }).message,
    ).toBe("Deleted 2 runs.");
  });

  test("refusals render as deduplicated human reasons, never a raw dump", () => {
    const toast = summarizeBatchDeleteRuns({
      summary: summary(2, 0, 2),
      results: [
        conflict("a", ["open_linked_items", "pr_open"]),
        conflict("b", ["pr_open"]),
      ],
    });
    expect(toast.tone).toBe("error");
    expect(toast.message).toBe(
      "Couldn't delete 2 runs. 2 blocked — a linked work item is still open; its pull request is open.",
    );
  });

  test("a partial batch counts blocked beside the deleted", () => {
    const toast = summarizeBatchDeleteRuns({
      summary: summary(3, 1, 2),
      results: [deleted("a"), conflict("b", ["run_active"]), conflict("c", ["run_active"])],
    });
    expect(toast.message).toBe(
      "Deleted 1 of 3 runs. 2 blocked — the run is still active.",
    );
  });

  test("blocked and errored failures are counted separately", () => {
    const errored: BatchDeleteRunsResult = {
      run_id:  "c",
      ok:      false,
      outcome: "error",
      error:   { status: "500", title: "Internal Server Error", detail: "boom" },
    };
    const toast = summarizeBatchDeleteRuns({
      summary: summary(3, 0, 3),
      results: [conflict("a", ["live_claim"]), conflict("b", ["live_claim"]), errored],
    });
    expect(toast.message).toBe(
      "Couldn't delete 3 runs. 2 blocked — it holds a live work-item claim. 1 failed.",
    );
  });

  test("failures without readable blocker codes fall back to the plain summary", () => {
    const opaqueConflict: BatchDeleteRunsResult = {
      run_id:  "a",
      ok:      false,
      outcome: "conflict",
      error:   { status: "409", title: "Conflict", detail: "not deletable" },
    };
    expect(
      summarizeBatchDeleteRuns({
        summary: summary(1, 0, 1),
        results: [opaqueConflict],
      }),
    ).toEqual({
      message: "Couldn't delete 1 run. Try again.",
      tone:    "error",
    });
  });

  test("a response without results tolerates the plain-summary shape", () => {
    expect(summarizeBatchDeleteRuns({ summary: summary(1, 1, 0) }).message).toBe("Deleted 1 run.");
  });
});
