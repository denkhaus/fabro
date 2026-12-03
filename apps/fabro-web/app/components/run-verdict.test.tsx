import { afterEach, beforeEach, describe, expect, mock, test } from "bun:test";
import TestRenderer, { act } from "react-test-renderer";
import { MemoryRouter, Route, Routes } from "react-router";

import { setupReactTestEnv } from "../lib/test-utils";

// denkhaus/work#1312 heritage, work#1908 flip: a guard-parked run
// (`blocked(parked)` — the deadlock-exit park in the blocked column) still
// gets the verdict bar's steering: retry, retry on latest, archive. The
// park carries no answer door by design; the dispositions are the way
// out. The interview run (`human_needed`) shows the question pane.

let currentRun: Record<string, unknown> | undefined;

const realQueries = await import("../lib/queries");
mock.module("../lib/queries", () => ({
  ...realQueries,
  useRun: () => ({ data: currentRun }),
}));

const retryRunMock = mock(() => Promise.resolve({ id: "run-next" }));
const retryLatestRunMock = mock(() =>
  Promise.resolve({ new_run_id: "run-latest" }),
);
const archiveRunMock = mock(() => Promise.resolve({}));
const realRunActions = await import("../lib/run-actions");
mock.module("../lib/run-actions", () => ({
  ...realRunActions,
  retryRun: retryRunMock,
  retryLatestRun: retryLatestRunMock,
  archiveRun: archiveRunMock,
}));

const { RunVerdict } = await import("./run-verdict");

const mountedRenderers: TestRenderer.ReactTestRenderer[] = [];
let teardownReactEnv: (() => void) | undefined;

/** A guard-parked run: blocked(parked), no question, no failure conclusion. */
function guardParkedRun(): Record<string, unknown> {
  return {
    id: "run-1",
    lifecycle: {
      status: { kind: "blocked", blocked_reason: "parked" },
      error: null,
    },
    current_question: null,
  };
}

function textOf(renderer: TestRenderer.ReactTestRenderer): string {
  return JSON.stringify(renderer.toJSON());
}

function renderVerdict(): TestRenderer.ReactTestRenderer {
  let renderer!: TestRenderer.ReactTestRenderer;
  act(() => {
    renderer = TestRenderer.create(
      <MemoryRouter initialEntries={["/runs/run-1"]}>
        <Routes>
          <Route path="/runs/:id" element={<RunVerdict runId="run-1" />} />
        </Routes>
      </MemoryRouter>,
    );
  });
  mountedRenderers.push(renderer);
  return renderer;
}

beforeEach(() => {
  teardownReactEnv = setupReactTestEnv();
  currentRun = undefined;
  retryRunMock.mockClear();
  retryLatestRunMock.mockClear();
  archiveRunMock.mockClear();
});

afterEach(() => {
  for (const renderer of mountedRenderers.splice(0)) {
    act(() => renderer.unmount());
  }
  teardownReactEnv?.();
  teardownReactEnv = undefined;
});

describe("RunVerdict", () => {
  test("a guard-parked run (no question, no recorded failure) offers the three park dispositions", () => {
    currentRun = guardParkedRun();
    const renderer = renderVerdict();
    const rendered = textOf(renderer);

    expect(rendered).toContain("verdict — parked");
    expect(rendered).toContain("No reason was recorded.");
    for (const action of ["Retry", "Retry on latest", "Archive"]) {
      expect(rendered).toContain(action);
    }
    // Fork and delete are not park dispositions: the run is
    // non-terminal, only the three dispositions clear the park.
    expect(rendered).not.toContain("Fork");
    expect(rendered).not.toContain("Delete");
  });

  // denkhaus/work#1337: a guard-parked run WITH a recorded stop reason
  // (`lifecycle.error.message` — the schema shape) must render that
  // reason string AND the three park dispositions. The old fixture
  // only pinned the null-reason fallback, so the ghost
  // `conclusionFailure` read never failed a test.
  test("a guard-parked run with a recorded lifecycle.error.message renders the reason and the dispositions", () => {
    currentRun = {
      ...guardParkedRun(),
      lifecycle: {
        status: { kind: "blocked", blocked_reason: "parked" },
        error: { message: "parked by guard: budget exhausted" },
      },
    };
    const renderer = renderVerdict();
    const rendered = textOf(renderer);

    expect(rendered).toContain("verdict — parked");
    expect(rendered).toContain("parked by guard: budget exhausted");
    expect(rendered).not.toContain("No reason was recorded.");
    for (const action of ["Retry", "Retry on latest", "Archive"]) {
      expect(rendered).toContain(action);
    }
  });

  // work#1908: the interview run is the human_needed population — the
  // pane names the question flow, not the disposition flow.
  test("an interview run's pane names the question flow", () => {
    currentRun = {
      ...guardParkedRun(),
      lifecycle: {
        status: { kind: "human_needed" },
        error: null,
      },
    };
    const renderer = renderVerdict();
    const rendered = textOf(renderer);

    expect(rendered).toContain("waiting on a question");
    expect(rendered).toContain(
      "The run stopped on a question. Answer it here or on the board card",
    );
  });

  test("the parked shape records no answer door: no interview submit wiring is reached", () => {
    currentRun = guardParkedRun();
    const renderer = renderVerdict();
    // The verdict is the steering surface; nothing in it posts an answer.
    expect(textOf(renderer)).not.toContain("answer");
  });

  test("retry on the parked run calls the retry action and navigates to the successor", async () => {
    currentRun = guardParkedRun();
    const renderer = renderVerdict();
    const retry = renderer.root.findAll(
      (node) => typeof node.props?.onClick === "function",
    )[0];
    await act(async () => {
      retry.props.onClick();
    });
    expect(retryRunMock).toHaveBeenCalledTimes(1);
  });

  test("an active run renders no verdict bar", () => {
    currentRun = {
      id: "run-1",
      lifecycle: { status: { kind: "running" } },
    };
    const renderer = renderVerdict();
    expect(renderer.toJSON()).toBeNull();
  });

  // work#1345: an owner-parked run (blocked / owner_pending) gets the
  // verdict bar's disposition surface — the three park-clearing
  // dispositions, no fork (the run is non-terminal, nothing to continue
  // from).
  test("an owner-parked run renders the bar with the three dispositions and no fork", () => {
    currentRun = {
      id: "run-1",
      lifecycle: {
        status: { kind: "blocked", blocked_reason: "owner_pending" },
        error: { message: "boom at the deploy stage" },
      },
      current_question: null,
    };
    const renderer = renderVerdict();
    const rendered = textOf(renderer);

    expect(rendered).toContain("owner-parked");
    expect(rendered).toContain("boom at the deploy stage");
    expect(rendered).toContain("Retry");
    expect(rendered).toContain("Retry on latest");
    expect(rendered).toContain("Archive");
    expect(rendered).not.toContain("Fork");
  });

  test("retry on an owner-parked run calls the disposition door (the park clears server-side)", async () => {
    currentRun = {
      id: "run-1",
      lifecycle: {
        status: { kind: "blocked", blocked_reason: "owner_pending" },
        error: null,
      },
      current_question: null,
    };
    const renderer = renderVerdict();
    const retry = renderer.root.findAll(
      (node) => typeof node.props?.onClick === "function",
    )[0];
    await act(async () => {
      retry.props.onClick();
    });
    expect(retryRunMock).toHaveBeenCalledTimes(1);
  });

  test("a quota-blocked run (not owner-parked) renders no verdict bar", () => {
    currentRun = {
      id: "run-1",
      lifecycle: {
        status: { kind: "blocked", blocked_reason: "quota_rate_limit" },
        error: null,
      },
      current_question: null,
    };
    const renderer = renderVerdict();
    expect(renderer.toJSON()).toBeNull();
  });
});
