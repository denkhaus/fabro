import { afterEach, describe, expect, test } from "bun:test";
import type { AxiosAdapter } from "axios";
import type {
  BatchDeleteRunsResponse,
  BatchRunLifecycleResponse,
  Run,
  RunStatus,
} from "@qltysh/fabro-api-client";

import {
  archiveRun,
  archiveRuns,
  canArchive,
  canArchiveRun,
  canApprove,
  canCancel,
  canOwnerPark,
  canUnarchive,
  cancellationActionLabel,
  cancellationSuccessMessage,
  cancelRun,
  deleteErrorMessage,
  deleteRun,
  deleteRuns,
  isOwnerPark,
  isTerminalCancelledRun,
  isTerminalRunStatus,
  isCancellationPending,
  isCancellationPendingState,
  isQuotaPark,
  mapError,
  ownerParkRun,
  ownerUnparkRun,
  unarchiveRun,
  unarchiveRuns,
  canRetry,
  retryRun,
} from "./run-actions";
import { generatedAxios } from "./api-client";
import { TEST_PRINCIPAL, makeUsage } from "./test-fixtures";

type StubResponseInit = {
  status: number;
  body?: unknown;
  statusText?: string;
};

type CapturedRequest = {
  url?: string;
  method?: string;
  data?: unknown;
};

const originalAdapter = generatedAxios.defaults.adapter;

function makeRun(status: RunStatus, archived = false): Run {
  return {
    id: "run-1",
    goal: "Fix the build",
    title: "Fix the build",
    workflow: {
      slug: "fix_build",
      name: "Fix Build",
      graph_name: null,
      node_count: 0,
      edge_count: 0,
    },
    automation: null,
    repository: null,
    created_by: TEST_PRINCIPAL,
    origin: { kind: "api" },
    labels: {},
    lifecycle: {
      status,
      approval: null,
      pending_control: null,
      queue_position: null,
      error: null,
      archived,
      archived_at: archived ? "2026-04-20T12:05:00Z" : null,
    },
    sandbox: null,
    models: [],
    source_directory: null,
    timestamps: {
      created_at: "2026-04-20T12:00:00Z",
      started_at: null,
      last_event_at: null,
      completed_at: null,
    },
    usage: makeUsage(),
    size: "XS",
    diff: null,
    pull_request: null,
    current_question: null,
    superseded_by: null,
    retried_from: null,
    links: { web: null },
  };
}

function stubGeneratedAxiosOnce(init: StubResponseInit): { requests: CapturedRequest[] } {
  const requests: CapturedRequest[] = [];
  generatedAxios.defaults.adapter = (async (config) => {
    requests.push({
      url: config.url,
      method: config.method,
      data: config.data,
    });
    if (init.status >= 400) {
      throw {
        isAxiosError: true,
        message: init.statusText ?? `HTTP ${init.status}`,
        response: {
          status: init.status,
          statusText: init.statusText ?? "",
          data: init.body ?? null,
          headers: {},
        },
      };
    }
    return {
      data: init.body,
      status: init.status,
      statusText: init.statusText ?? "",
      headers: {},
      config,
    };
  }) as AxiosAdapter;
  return { requests };
}

function batchResponse(results: BatchRunLifecycleResponse["results"]): BatchRunLifecycleResponse {
  const succeeded = results.filter((result) => result.ok).length;
  return {
    results,
    summary: {
      requested: results.length,
      succeeded,
      failed: results.length - succeeded,
    },
  };
}

function batchDeleteResponse(results: BatchDeleteRunsResponse["results"]): BatchDeleteRunsResponse {
  const succeeded = results.filter((result) => result.ok).length;
  return {
    results,
    summary: {
      requested: results.length,
      succeeded,
      failed: results.length - succeeded,
    },
  };
}

function requestJsonBody(request: CapturedRequest): unknown {
  return typeof request.data === "string" ? JSON.parse(request.data) : request.data;
}

async function expectLifecycleError(
  input: Promise<unknown>,
): Promise<{ status: number; errors: Array<{ status: string; title: string; detail: string }> }> {
  try {
    await input;
    throw new Error("expected promise to reject");
  } catch (error) {
    return error as {
      status: number;
      errors: Array<{ status: string; title: string; detail: string }>;
    };
  }
}

describe("run lifecycle actions", () => {
  afterEach(() => {
    generatedAxios.defaults.adapter = originalAdapter;
    delete (globalThis as { window?: unknown }).window;
  });

  test("cancelRun parses a 200 response", async () => {
    stubGeneratedAxiosOnce({
      status: 200,
      body: makeRun({ kind: "failed", reason: "cancelled" }),
    });

    const result = await cancelRun("run-1");
    expect(result.lifecycle.status.kind).toBe("failed");
    if (result.lifecycle.status.kind === "failed") {
      expect(result.lifecycle.status.reason).toBe("cancelled");
    }
  });

  test("retryRun posts and parses the replacement run", async () => {
    const { requests } = stubGeneratedAxiosOnce({
      status: 200,
      body: makeRun({ kind: "running" }),
    });
    const result = await retryRun("run-1");
    expect(result.id).toBeTypeOf("string");
    expect(requests[0]?.url).toBe("/api/v1/runs/run-1/retry");
    expect(requests[0]?.method).toBe("post");
  });

  test("cancelRun parses a 202 response as a pending cancellation", async () => {
    const run = makeRun({ kind: "running" });
    run.lifecycle.pending_control = "cancel";
    stubGeneratedAxiosOnce({
      status: 202,
      body: run,
    });

    const result = await cancelRun("run-1");
    expect(result.lifecycle.status.kind).toBe("running");
    expect(result.lifecycle.pending_control).toBe("cancel");
    expect(cancellationSuccessMessage(result)).toBe("Cancellation requested.");
  });

  test("archiveRun parses a 200 response", async () => {
    stubGeneratedAxiosOnce({
      status: 200,
      body: makeRun({ kind: "succeeded", reason: "completed" }, true),
    });

    const result = await archiveRun("run-1");
    expect(result.lifecycle.status.kind).toBe("succeeded");
    expect(result.lifecycle.archived).toBe(true);
  });

  test("unarchiveRun parses a 200 response", async () => {
    stubGeneratedAxiosOnce({
      status: 200,
      body: makeRun({ kind: "succeeded", reason: "completed" }),
    });

    const result = await unarchiveRun("run-1");
    expect(result.lifecycle.status.kind).toBe("succeeded");
    expect(result.lifecycle.archived).toBe(false);
  });

  // work#1345: the owner-park doors — the park moves a retry-intent
  // terminal to blocked (owner_pending), the unpark restores the deferred
  // verdict.
  test("ownerParkRun posts to the owner-park door and parses the parked run", async () => {
    const { requests } = stubGeneratedAxiosOnce({
      status: 200,
      body: makeRun({ kind: "blocked", blocked_reason: "owner_pending" }),
    });
    const result = await ownerParkRun("run-1");
    expect(result.lifecycle.status.kind).toBe("blocked");
    if (result.lifecycle.status.kind === "blocked") {
      expect(result.lifecycle.status.blocked_reason).toBe("owner_pending");
    }
    expect(requests[0]?.url).toBe("/api/v1/runs/run-1/owner-park");
    expect(requests[0]?.method).toBe("post");
  });

  test("ownerUnparkRun posts to the owner-unpark door and parses the restored run", async () => {
    const { requests } = stubGeneratedAxiosOnce({
      status: 200,
      body: makeRun({ kind: "failed", reason: "workflow_error" }),
    });
    const result = await ownerUnparkRun("run-1");
    expect(result.lifecycle.status.kind).toBe("failed");
    expect(requests[0]?.url).toBe("/api/v1/runs/run-1/owner-unpark");
    expect(requests[0]?.method).toBe("post");
  });

  test("owner park doors preserve the parsed error envelope", async () => {
    stubGeneratedAxiosOnce({
      status: 409,
      body: {
        errors: [
          { status: "409", title: "Precondition", detail: "run must be failed or human_needed" },
        ],
      },
    });
    const error = await expectLifecycleError(ownerParkRun("run-1"));
    expect(error.status).toBe(409);
    expect(error.errors[0]?.detail).toBe("run must be failed or human_needed");
    // A 409 maps to the canned park copy; a teaching detail surfaces on
    // the other statuses (mapError's detail passthrough).
    expect(mapError(error, "park")).toBe("Only failed or needs-human runs can be parked.");
  });

  test("archiveRuns sends one batch request and parses results", async () => {
    const stub = stubGeneratedAxiosOnce({
      status: 200,
      body: batchResponse([
        {
          run_id: "run-1",
          ok: true,
          outcome: "archived",
          run: { ...makeRun({ kind: "succeeded", reason: "completed" }, true), id: "run-1" },
        },
        {
          run_id: "run-2",
          ok: true,
          outcome: "already_archived",
          run: { ...makeRun({ kind: "succeeded", reason: "completed" }, true), id: "run-2" },
        },
      ]),
    });

    const result = await archiveRuns(["run-1", "run-2"]);

    expect(stub.requests).toHaveLength(1);
    expect(stub.requests[0]?.method?.toUpperCase()).toBe("POST");
    expect(stub.requests[0]?.url).toBe("/api/v1/runs/archive");
    expect(requestJsonBody(stub.requests[0]!)).toEqual({ run_ids: ["run-1", "run-2"] });
    expect(result.summary).toEqual({ requested: 2, succeeded: 2, failed: 0 });
    expect(result.results.map((entry) => entry.outcome)).toEqual(["archived", "already_archived"]);
  });

  test("archiveRuns chunks selections above the 250 cap and aggregates the summary (work#1297)", async () => {
    const requests: CapturedRequest[] = [];
    generatedAxios.defaults.adapter = (async (config) => {
      requests.push({ url: config.url, method: config.method, data: config.data });
      const runIds = (requestJsonBody({ data: config.data }) as { run_ids: string[] }).run_ids;
      return {
        data: batchResponse(
          runIds.map((runId) => ({
            run_id: runId,
            ok: true,
            outcome: "archived",
            run: { ...makeRun({ kind: "succeeded", reason: "completed" }, true), id: runId },
          })),
        ),
        status: 200,
        statusText: "",
        headers: {},
        config,
      };
    }) as AxiosAdapter;

    const runIds = Array.from({ length: 252 }, (_, i) => `run-${i + 1}`);
    const result = await archiveRuns(runIds);

    expect(requests).toHaveLength(2);
    expect(requests[0]?.url).toBe("/api/v1/runs/archive");
    expect(requests[1]?.url).toBe("/api/v1/runs/archive");
    const firstBatch = requestJsonBody(requests[0]!) as { run_ids: string[] };
    const secondBatch = requestJsonBody(requests[1]!) as { run_ids: string[] };
    expect(firstBatch.run_ids).toHaveLength(250);
    expect(firstBatch.run_ids[0]).toBe("run-1");
    expect(secondBatch.run_ids).toEqual(["run-251", "run-252"]);
    expect(result.summary).toEqual({ requested: 252, succeeded: 252, failed: 0 });
    expect(result.results).toHaveLength(252);
  });

  test("deleteRuns chunks selections above the 250 cap and aggregates the summary", async () => {
    const requests: CapturedRequest[] = [];
    generatedAxios.defaults.adapter = (async (config) => {
      requests.push({ url: config.url, method: config.method, data: config.data });
      const runIds = (requestJsonBody({ data: config.data }) as { run_ids: string[] }).run_ids;
      return {
        data: batchDeleteResponse(
          runIds.map((runId) => ({ run_id: runId, ok: true, outcome: "deleted" })),
        ),
        status: 200,
        statusText: "",
        headers: {},
        config,
      };
    }) as AxiosAdapter;

    const runIds = Array.from({ length: 251 }, (_, i) => `run-${i + 1}`);
    const result = await deleteRuns(runIds);

    expect(requests).toHaveLength(2);
    expect(requests[0]?.url).toBe("/api/v1/runs/delete");
    const firstBatch = requestJsonBody(requests[0]!) as { run_ids: string[]; force: boolean };
    const secondBatch = requestJsonBody(requests[1]!) as { run_ids: string[]; force: boolean };
    expect(firstBatch.run_ids).toHaveLength(250);
    expect(secondBatch.run_ids).toEqual(["run-251"]);
    expect(firstBatch.force).toBe(false);
    expect(secondBatch.force).toBe(false);
    expect(result.summary).toEqual({ requested: 251, succeeded: 251, failed: 0 });
    expect(result.results).toHaveLength(251);
  });

  test("unarchiveRuns resolves mixed per-item results without throwing", async () => {
    stubGeneratedAxiosOnce({
      status: 200,
      body: batchResponse([
        {
          run_id: "run-1",
          ok: true,
          outcome: "unarchived",
          run: { ...makeRun({ kind: "succeeded", reason: "completed" }), id: "run-1" },
        },
        {
          run_id: "run-missing",
          ok: false,
          outcome: "not_found",
          error: { status: "404", title: "Not Found", detail: "Run not found." },
        },
      ]),
    });

    const result = await unarchiveRuns(["run-1", "run-missing"]);

    expect(result.summary).toEqual({ requested: 2, succeeded: 1, failed: 1 });
    expect(result.results[1]?.ok).toBe(false);
    expect(result.results[1]?.error?.status).toBe("404");
  });

  test("deleteRuns sends one batch request and parses results", async () => {
    const stub = stubGeneratedAxiosOnce({
      status: 200,
      body: batchDeleteResponse([
        {
          run_id: "run-1",
          ok: true,
          outcome: "deleted",
        },
        {
          run_id: "run-missing",
          ok: true,
          outcome: "already_absent",
        },
      ]),
    });

    const result = await deleteRuns(["run-1", "run-missing"]);

    expect(stub.requests).toHaveLength(1);
    expect(stub.requests[0]?.method?.toUpperCase()).toBe("POST");
    expect(stub.requests[0]?.url).toBe("/api/v1/runs/delete");
    expect(requestJsonBody(stub.requests[0]!)).toEqual({
      run_ids: ["run-1", "run-missing"],
      force: false,
    });
    expect(result.summary).toEqual({ requested: 2, succeeded: 2, failed: 0 });
    expect(result.results.map((entry) => entry.outcome)).toEqual(["deleted", "already_absent"]);
  });

  test("deleteRuns sends force when requested", async () => {
    const stub = stubGeneratedAxiosOnce({
      status: 200,
      body: batchDeleteResponse([
        {
          run_id: "run-1",
          ok: true,
          outcome: "deleted",
        },
      ]),
    });

    await deleteRuns(["run-1"], true);

    expect(stub.requests).toHaveLength(1);
    expect(requestJsonBody(stub.requests[0]!)).toEqual({
      run_ids: ["run-1"],
      force: true,
    });
  });

  test("deleteRuns preserves request-level error envelopes", async () => {
    stubGeneratedAxiosOnce({
      status: 400,
      body: {
        errors: [
          {
            status: "400",
            title: "Bad Request",
            detail: "run_ids must contain at least one run ID.",
          },
        ],
      },
    });

    const error = await expectLifecycleError(deleteRuns([]));
    expect(error).toEqual({
      status: 400,
      errors: [
        {
          status: "400",
          title: "Bad Request",
          detail: "run_ids must contain at least one run ID.",
        },
      ],
    });
  });

  test("batch lifecycle helpers preserve request-level error envelopes", async () => {
    stubGeneratedAxiosOnce({
      status: 400,
      body: {
        errors: [
          {
            status: "400",
            title: "Bad Request",
            detail: "run_ids must contain at least one run ID.",
          },
        ],
      },
    });

    const error = await expectLifecycleError(archiveRuns([]));
    expect(error).toEqual({
      status: 400,
      errors: [
        {
          status: "400",
          title: "Bad Request",
          detail: "run_ids must contain at least one run ID.",
        },
      ],
    });
  });

  test("404 and 409 preserve the parsed error envelope", async () => {
    stubGeneratedAxiosOnce({
      status: 404,
      body: {
        errors: [{ status: "404", title: "Not Found", detail: "Run not found." }],
      },
    });
    const notFound = await expectLifecycleError(cancelRun("missing-run"));
    expect(notFound).toEqual({
      status: 404,
      errors: [{ status: "404", title: "Not Found", detail: "Run not found." }],
    });

    stubGeneratedAxiosOnce({
      status: 409,
      body: {
        errors: [{ status: "409", title: "Conflict", detail: "Run is not terminal." }],
      },
    });
    const conflict = await expectLifecycleError(archiveRun("run-1"));
    expect(conflict).toEqual({
      status: 409,
      errors: [{ status: "409", title: "Conflict", detail: "Run is not terminal." }],
    });
  });

  test("non-JSON error bodies fall back to an empty error list", async () => {
    stubGeneratedAxiosOnce({
      status: 409,
      body: "<html>conflict</html>",
      statusText: "Conflict",
    });

    const error = await expectLifecycleError(unarchiveRun("run-1"));
    expect(error).toEqual({ status: 409, errors: [] });
  });

  test("mapError returns user-facing copy for lifecycle conflicts", () => {
    expect(mapError({ status: 409, errors: [] }, "cancel")).toBe(
      "This run can no longer be cancelled.",
    );
    expect(mapError({ status: 409, errors: [] }, "approve")).toBe(
      "This run is no longer pending approval.",
    );
    expect(mapError({ status: 409, errors: [] }, "deny")).toBe(
      "This run is no longer pending approval.",
    );
    expect(mapError({ status: 409, errors: [] }, "archive")).toBe(
      "Only terminal runs can be archived.",
    );
    expect(mapError({ status: 409, errors: [] }, "unarchive")).toBe(
      "Active runs can't be unarchived.",
    );
    expect(mapError({ status: 409, errors: [] }, "park")).toBe(
      "Only failed or needs-human runs can be parked.",
    );
    expect(mapError({ status: 409, errors: [] }, "unpark")).toBe("This run is not parked.");
  });

  test("deleteErrorMessage names the door's blocker reasons (denkhaus/work#1842)", () => {
    expect(
      deleteErrorMessage({
        status: 409,
        errors: [
          {
            status: "409",
            title: "Conflict",
            detail: "run run-1 is not deletable: run_active, pr_open",
            code: "run_not_deletable",
            meta: {
              deletable: false,
              deletion_blockers: [
                { code: "run_active", meaning: "The run is not terminal." },
                {
                  code: "pr_open",
                  meaning: "The run's pull request is open, or its state is unknown.",
                },
              ],
            },
          },
        ],
      }),
    ).toBe(
      "This run can't be deleted yet — the run is not terminal; the run's pull request is open, or its state is unknown.",
    );
  });

  test("deleteErrorMessage stays taught when a refusal carries no codes", () => {
    expect(
      deleteErrorMessage({
        status: 409,
        errors: [
          {
            status: "409",
            title: "Conflict",
            detail: "run run-1 is not deletable: run_active",
            code: "run_not_deletable",
          },
        ],
      }),
    ).toBe("This run can't be deleted right now.");
    expect(deleteErrorMessage({ status: 409, errors: [] })).toBe(
      "This run can't be deleted right now.",
    );
  });

  test("deleteErrorMessage keeps the detail passthrough and the fallback", () => {
    expect(
      deleteErrorMessage({
        status: 500,
        errors: [{ status: "500", title: "Internal Server Error", detail: "boom" }],
      }),
    ).toBe("boom");
    expect(deleteErrorMessage(new Error("offline"))).toBe(
      "Couldn't delete the run right now. Try again.",
    );
  });

  test("a delete refusal through the client maps to the taught message", async () => {
    stubGeneratedAxiosOnce({
      status: 409,
      body: {
        errors: [
          {
            status: "409",
            title: "Conflict",
            detail: "run run-1 is not deletable: untriaged_observations",
            code: "run_not_deletable",
            meta: {
              deletable: false,
              deletion_blockers: [
                {
                  code: "untriaged_observations",
                  meaning: "A record's derived triage state is `untriaged`.",
                },
              ],
            },
          },
        ],
      },
    });

    const error = await expectLifecycleError(deleteRun("run-1"));
    expect(deleteErrorMessage(error)).toBe(
      "This run can't be deleted yet — a record's derived triage state is `untriaged`.",
    );
  });

  test("status predicates align with the documented run statuses", () => {
    expect(canCancel("submitted")).toBe(true);
    expect(canCancel("pending")).toBe(true);
    expect(canCancel("runnable")).toBe(true);
    expect(canCancel("starting")).toBe(true);
    expect(canCancel("running")).toBe(true);
    expect(canCancel("paused")).toBe(true);
    expect(canCancel("blocked")).toBe(true);
    expect(canCancel("archived")).toBe(false);

    expect(canArchive("succeeded")).toBe(true);
    expect(canArchive("failed")).toBe(true);
    expect(canArchive("dead")).toBe(true);
    expect(canArchive("archived")).toBe(false);
    expect(isTerminalRunStatus("succeeded")).toBe(true);
    expect(isTerminalRunStatus("running")).toBe(false);

    // The archive doors key on the overlay flag, never the status
    // (work#1546): an archived run keeps its terminal state.
    expect(canArchiveRun({ lifecycleStatus: "succeeded", archived: true })).toBe(false);
    expect(canArchiveRun({ lifecycleStatus: "succeeded", archived: false })).toBe(true);
    expect(canArchiveRun({ lifecycleStatus: "running", archived: false })).toBe(false);
    expect(canUnarchive({ archived: true })).toBe(true);
    expect(canUnarchive({ archived: false })).toBe(false);
    expect(canUnarchive({})).toBe(false);
    expect(canUnarchive(null)).toBe(false);
  });

  test("the quota park is the resumable blocked shape (fabro-2c4a)", () => {
    expect(isQuotaPark({ lifecycleStatus: "blocked", blockedReason: "quota_rate_limit" })).toBe(
      true,
    );
    expect(isQuotaPark({ lifecycleStatus: "blocked", blockedReason: "human_input_required" })).toBe(
      false,
    );
    expect(isQuotaPark({ lifecycleStatus: "blocked", blockedReason: null })).toBe(false);
    expect(isQuotaPark({ lifecycleStatus: "failed", blockedReason: null })).toBe(false);
    expect(isQuotaPark({ lifecycleStatus: null, blockedReason: null })).toBe(false);
  });

  test("the owner park is the retry-intent blocked shape (work#1345)", () => {
    expect(isOwnerPark({ lifecycleStatus: "blocked", blockedReason: "owner_pending" })).toBe(true);
    expect(isOwnerPark({ lifecycleStatus: "blocked", blockedReason: "quota_rate_limit" })).toBe(
      false,
    );
    expect(isOwnerPark({ lifecycleStatus: "blocked", blockedReason: "human_input_required" })).toBe(
      false,
    );
    expect(isOwnerPark({ lifecycleStatus: "failed", blockedReason: null })).toBe(false);
    expect(isOwnerPark({ lifecycleStatus: null, blockedReason: null })).toBe(false);
  });

  test("only the retry-intent terminals can be owner-parked (work#1345)", () => {
    expect(canOwnerPark("failed")).toBe(true);
    expect(canOwnerPark("human_needed")).toBe(true);
    // dead has no retry intent to signal; the server refuses it with 409.
    expect(canOwnerPark("dead")).toBe(false);
    expect(canOwnerPark("succeeded")).toBe(false);
    expect(canOwnerPark("blocked")).toBe(false);
    expect(canOwnerPark("archived")).toBe(false);
    expect(canOwnerPark(null)).toBe(false);
  });

  test("approval predicate requires pending status and pending approval state", () => {
    expect(
      canApprove({
        ...makeRun({ kind: "pending", reason: "approval_required" }),
        lifecycle: {
          ...makeRun({ kind: "pending", reason: "approval_required" }).lifecycle,
          approval: {
            state: "pending",
            requested_at: "2026-05-23T12:00:00Z",
            decided_at: null,
            denial_reason: null,
          },
        },
      }),
    ).toBe(true);
    expect(canApprove(makeRun({ kind: "pending", reason: "approval_required" }))).toBe(false);
    expect(canApprove(makeRun({ kind: "runnable" }))).toBe(false);
  });

  test("isTerminalCancelledRun distinguishes immediate cancel success from in-flight cancellation", () => {
    expect(isTerminalCancelledRun(makeRun({ kind: "failed", reason: "cancelled" }))).toBe(true);
    expect(isTerminalCancelledRun(makeRun({ kind: "running" }, false))).toBe(false);
  });

  test("cancellation pending combines durable state with the active mutation", () => {
    const running = makeRun({ kind: "running" });
    expect(isCancellationPending(running)).toBe(false);
    expect(isCancellationPending(running, true)).toBe(true);

    running.lifecycle.pending_control = "cancel";
    expect(isCancellationPending(running)).toBe(true);

    const cancelled = makeRun({ kind: "failed", reason: "cancelled" });
    cancelled.lifecycle.pending_control = "cancel";
    expect(isCancellationPending(cancelled, true)).toBe(false);
    expect(cancellationSuccessMessage(cancelled)).toBe("Run cancelled.");
    expect(isCancellationPendingState("running", "cancel")).toBe(true);
    expect(isCancellationPendingState("failed", "cancel", true)).toBe(false);
    expect(cancellationActionLabel(true)).toBe("Cancelling…");
    expect(cancellationActionLabel(false)).toBe("Cancel");
  });
});

describe("canRetry", () => {
  test("failed and dead runs can be retried (retry is the resume)", () => {
    expect(canRetry("failed")).toBe(true);
    expect(canRetry("dead")).toBe(true);
  });

  test("nothing else can", () => {
    expect(canRetry("running")).toBe(false);
    expect(canRetry("succeeded")).toBe(false);
    expect(canRetry(null)).toBe(false);
  });
});
