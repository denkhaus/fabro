import { afterEach, beforeEach, describe, expect, mock, test } from "bun:test";
import TestRenderer, { act } from "react-test-renderer";
import { createMemoryRouter, RouterProvider } from "react-router";
import type { PaginatedRunList, Run } from "@qltysh/fabro-api-client";

import { ToastProvider } from "../components/toast";
import { CHILD_RUNS_LIST_PREFERENCES_STORAGE_KEY } from "../components/runs-list/preferences";
import { TEST_PRINCIPAL, makeUsage } from "../lib/test-fixtures";
import { setupReactTestEnv } from "../lib/test-utils";

class MemoryStorage {
  values = new Map<string, string>();

  getItem(key: string) {
    return this.values.get(key) ?? null;
  }

  setItem(key: string, value: string) {
    this.values.set(key, value);
  }
}

let storage: MemoryStorage;
let teardownReactEnv: (() => void) | undefined;
let previousWindow: unknown;
let hadWindow = false;
let previousElement: unknown;
let hadElement = false;
const mountedRenderers: TestRenderer.ReactTestRenderer[] = [];

function run(
  id: string,
  repo = "qlty/fabro",
  workflow = "release",
  deletable?: boolean,
  deletionBlockers?: Array<{ code: string; meaning: string }>,
): Run {
  return {
    id,
    goal:             `Run ${id}`,
    title:            `Run ${id}`,
    workflow:         { slug: workflow, name: workflow, graph_name: null, node_count: 0, edge_count: 0 },
    automation:       null,
    repository:       { name: repo, origin_url: null, provider: "github" },
    created_by:       TEST_PRINCIPAL,
    origin:           { kind: "api" },
    labels:           {},
    lifecycle:        {
      status:          { kind: "succeeded", reason: "completed" },
      approval:        null,
      pending_control: null,
      queue_position:  null,
      error:           null,
      archived:        false,
      archived_at:     null,
    },
    sandbox:          null,
    models:           [],
    source_directory: null,
    timestamps:       {
      created_at:     "2026-04-19T12:00:00Z",
      started_at:     "2026-04-19T12:01:00Z",
      last_event_at:  "2026-04-19T12:04:00Z",
      completed_at:   "2026-04-19T12:05:00Z",
    },
    usage:          makeUsage(),
    size:             "XS",
    diff:             null,
    pull_request:     null,
    current_question: null,
    superseded_by:    null,
    retried_from:     null,
    links:            { web: null },
    ...(deletable === undefined
      ? {}
      : {
          deletable,
          deletion_blockers: deletionBlockers ?? [],
        }),
  };
}

// `let`: tests swap the mocked run set per scenario (the mock closure
// below reads it at render time).
let allRuns: {
  data: Run[];
  meta: { has_more: boolean };
} = {
  data: [run("run-1"), run("run-2", "qlty/docs", "docs")],
  meta: { has_more: false },
};
const pageRuns: PaginatedRunList = {
  data: [run("run-1")],
  meta: { has_more: false, total: 1 },
};

const queryCalls: Array<{ hook: string; args: unknown[] }> = [];
const BOARD_REFRESH_EVENTS = new Set([
  "run.submitted",
  "run.start_requested",
  "run.pending",
  "run.approved",
  "run.denied",
  "run.runnable",
  "run.starting",
  "run.running",
  "run.removing",
  "run.paused",
  "run.unpaused",
  "run.blocked",
  "run.unblocked",
  "run.completed",
  "run.failed",
  "run.archived",
  "run.unarchived",
  "run.title.updated",
  "interview.started",
  "interview.completed",
  "interview.timeout",
  "interview.interrupted",
  "pull_request.created",
  "pull_request.linked",
  "pull_request.unlinked",
]);

// Partial-mock: bun's mock.module is process-wide (restore does not
// undo it) — spread the REAL module so every export stays available
// to later files in the same run; override only what this test needs.
const realQueries = await import("../lib/queries");
mock.module("../lib/queries", () => ({
  ...realQueries,
  useAllRuns: (...args: unknown[]) => {
    queryCalls.push({ hook: "useAllRuns", args });
    return { data: allRuns, isLoading: false };
  },
  useRun: (...args: unknown[]) => {
    queryCalls.push({ hook: "useRun", args });
    return {
      data:      run(String(args[0] ?? "run-1")),
      isLoading: false,
      mutate:    () => Promise.resolve(undefined),
    };
  },
  useRunsPage: (...args: unknown[]) => {
    queryCalls.push({ hook: "useRunsPage", args });
    return {
      data:         pageRuns,
      isLoading:    false,
      isValidating: false,
      mutate:       () => Promise.resolve(pageRuns),
    };
  },
  useAuthConfig: () => ({ data: { methods: ["github"] } }),
  useSystemInfo: () => ({ data: { server_url: "http://127.0.0.1:32276" } }),
}));

const reallibboardevents = await import("../lib/board-events");
mock.module("../lib/board-events", () => ({
  ...reallibboardevents,
  shouldRefreshBoardForEvent: (event: string) => BOARD_REFRESH_EVENTS.has(event),
  useBoardEvents: () => {},
}));

const realswr = await import("swr");
mock.module("swr", () => ({
  ...realswr,
  useSWRConfig: () => ({ mutate: () => Promise.resolve(undefined) }),
}));

const {
  default: Runs,
  RUNS_PREFERENCES_STORAGE_KEY,
} = await import("./runs");
const { default: RunChildren } = await import("./run-children");
mock.restore();

function installWindow() {
  class TestElement {}
  const globals = globalThis as { Element?: unknown; window?: unknown };
  hadWindow = "window" in globals;
  previousWindow = globals.window;
  hadElement = "Element" in globals;
  previousElement = globals.Element;
  globals.Element = TestElement;
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value:        { Element: TestElement, localStorage: storage },
  });
}

function restoreWindow() {
  const globals = globalThis as { Element?: unknown; window?: unknown };
  if (hadWindow) {
    Object.defineProperty(globalThis, "window", {
      configurable: true,
      value:        previousWindow,
    });
  } else {
    delete globals.window;
  }
  if (hadElement) {
    globals.Element = previousElement;
  } else {
    delete globals.Element;
  }
}

async function renderRuns(initialEntry: string) {
  const router = createMemoryRouter(
    [{ path: "/runs", element: <Runs /> }],
    { initialEntries: [initialEntry] },
  );
  let renderer!: TestRenderer.ReactTestRenderer;
  await act(async () => {
    renderer = TestRenderer.create(
      <ToastProvider>
        <RouterProvider router={router} />
      </ToastProvider>,
    );
  });
  mountedRenderers.push(renderer);
  return { renderer, router };
}

async function renderChildRuns(initialEntry: string) {
  const router = createMemoryRouter(
    [{ path: "/runs/:id/children", element: <RunChildren /> }],
    { initialEntries: [initialEntry] },
  );
  let renderer!: TestRenderer.ReactTestRenderer;
  await act(async () => {
    renderer = TestRenderer.create(
      <ToastProvider>
        <RouterProvider router={router} />
      </ToastProvider>,
    );
  });
  mountedRenderers.push(renderer);
  return { renderer, router };
}

async function flushEffects() {
  await act(async () => {});
}

function buttonByLabel(renderer: TestRenderer.ReactTestRenderer, label: string) {
  return renderer.root.findByProps({ "aria-label": label });
}

function compositeByName(
  renderer: TestRenderer.ReactTestRenderer,
  name: string,
  predicate: (props: Record<string, unknown>) => boolean = () => true,
) {
  return renderer.root.findAll(
    (node) =>
      typeof node.type === "function" &&
      node.type.name === name &&
      predicate(node.props),
  )[0];
}

beforeEach(() => {
  storage = new MemoryStorage();
  teardownReactEnv = setupReactTestEnv();
  installWindow();
  queryCalls.length = 0;
});

afterEach(() => {
  for (const renderer of mountedRenderers.splice(0)) {
    act(() => renderer.unmount());
  }
  restoreWindow();
  teardownReactEnv?.();
  teardownReactEnv = undefined;
});

describe("Runs workspace preference restoration", () => {
  test("/runs with stored list view renders list mode", async () => {
    storage.setItem(
      RUNS_PREFERENCES_STORAGE_KEY,
      JSON.stringify({ version: 1, view: "list" }),
    );

    const { renderer, router } = await renderRuns("/runs");
    await flushEffects();

    expect(router.state.location.search).toBe("?view=list");
    expect(buttonByLabel(renderer, "List view").props["aria-pressed"]).toBe(true);
  });

  test("/runs applies stored list+archived prefs on the first render (no Quick Start flash)", async () => {
    storage.setItem(
      RUNS_PREFERENCES_STORAGE_KEY,
      JSON.stringify({ version: 1, view: "list", archived: true }),
    );

    await renderRuns("/runs");

    // Both views now share ONE full-set fetch (work#1764), so on the
    // first frame it must already carry the stored archived flag.
    // Before this was fixed, the route briefly rendered the columns view
    // with includeArchived=false (default state) before a post-commit URL
    // repair restored the URL, flashing the Quick Start empty state for
    // users whose only runs were archived.
    const firstAllRuns = queryCalls.find((c) => c.hook === "useAllRuns");
    expect(firstAllRuns?.args).toEqual([
      { includeArchived: true, sort: "created_at", direction: "desc" },
    ]);
  });

  test("child runs applies stored list prefs on the first render and hydrates the URL", async () => {
    storage.setItem(
      CHILD_RUNS_LIST_PREFERENCES_STORAGE_KEY,
      JSON.stringify({
        version:   1,
        sort:      "title",
        direction: "asc",
        size:      50,
      }),
    );

    const { router } = await renderChildRuns("/runs/parent-run/children");

    const firstRunsPage = queryCalls.find((c) => c.hook === "useRunsPage");
    expect(firstRunsPage?.args[0]).toMatchObject({
      parentId:  "parent-run",
      sort:      "title",
      direction: "asc",
      limit:     50,
      offset:    0,
    });
    expect(firstRunsPage?.args[1]).toBe(true);

    await flushEffects();
    expect(router.state.location.search).toBe("?sort=title&direction=asc&size=50");
  });

  test("/runs?view=columns ignores stored list view", async () => {
    storage.setItem(
      RUNS_PREFERENCES_STORAGE_KEY,
      JSON.stringify({ version: 1, view: "list" }),
    );

    const { renderer, router } = await renderRuns("/runs?view=columns");
    await flushEffects();

    expect(router.state.location.search).toBe("?view=columns");
    expect(buttonByLabel(renderer, "Columns view").props["aria-pressed"]).toBe(true);
  });

  test("switching from list to columns stores columns while removing view from the URL", async () => {
    const { renderer, router } = await renderRuns("/runs?view=list");

    await act(async () => {
      buttonByLabel(renderer, "Columns view").props.onClick();
    });

    expect(router.state.location.search).toBe("");
    expect(JSON.parse(storage.getItem(RUNS_PREFERENCES_STORAGE_KEY) ?? "{}").view).toBe("columns");
  });

  test("clicking a sort header in list view updates the URL while preserving other params", async () => {
    const { renderer, router } = await renderRuns("/runs?view=list&archived=1");

    await act(async () => {
      compositeByName(renderer, "SortHeader", (props) => props.sortKey === "status").props.onClick("status");
    });

    expect(router.state.location.search).toContain("sort=status");
    expect(router.state.location.search).toContain("view=list");
    expect(router.state.location.search).toContain("archived=1");

    // Clicking the same header again toggles direction to ascending.
    await act(async () => {
      compositeByName(renderer, "SortHeader", (props) => props.sortKey === "status").props.onClick("status");
    });

    expect(router.state.location.search).toContain("sort=status");
    expect(router.state.location.search).toContain("direction=asc");
    expect(router.state.location.search).toContain("view=list");
    expect(router.state.location.search).toContain("archived=1");
  });

  test("changing filters and hidden columns persists them", async () => {
    const { renderer } = await renderRuns("/runs?view=list");

    await act(async () => {
      renderer.root.findByProps({ "aria-label": "Search runs" }).props.onChange({
        target: { value: "release fix" },
      });
    });
    await act(async () => {
      compositeByName(renderer, "FilterButton", (props) => props.label === "Repo").props.onChange("qlty/docs");
    });
    await act(async () => {
      compositeByName(renderer, "FilterButton", (props) => props.label === "Workflow").props.onChange("docs");
    });
    await act(async () => {
      compositeByName(renderer, "FilterButton", (props) => props.label === "Time").props.onChange("7d");
    });
    await act(async () => {
      compositeByName(renderer, "StatusFilterButton").props.onChange(new Set(["running", "blocked"]));
    });
    await act(async () => {
      renderer.root.findByProps({ title: "Show archived runs" }).props.onClick();
    });
    await act(async () => {
      compositeByName(renderer, "ColumnPickerButton").props.onChange(new Set(["repo", "workflow"]));
    });

    expect(JSON.parse(storage.getItem(RUNS_PREFERENCES_STORAGE_KEY) ?? "{}")).toMatchObject({
      view:     "list",
      search:   "release fix",
      repo:     "qlty/docs",
      workflow: "docs",
      created:  "7d",
      status:   "running,blocked",
      archived: true,
      hide:     "repo,workflow",
    });
  });
});

// ---------------------------------------------------------------------------
// The Show-deletables cleanup filter (work#1969). Decisions under test:
// 1. FILTER semantics — the board shows ONLY the `deletable: true` rows.
// 2. Deletables overrides archived — archived deletable rows render even
//    while the archived toggle is off; the archived state itself survives.
// 3. The count badge carries the deletable count before the flip.
function prCardIds(renderer: TestRenderer.ReactTestRenderer): string[] {
  return renderer.root
    .findAll((node) => typeof node.type === "function" && node.type.name === "PrCard")
    .map((node) => (node.props as { pr: { id: string } }).pr.id);
}

describe("Show-deletables filter (work#1969)", () => {
  test("?deletables=1 empties the board to the deletable rows — archived included — and widens the fetch", async () => {
    const liveDeletable = run("live-deletable", "qlty/fabro", "release", true);
    const liveBlocked = run("live-blocked", "qlty/fabro", "release", false, [{ code: "pr_open", meaning: "The run's pull request is open, or its state is unknown." }]);
    const archivedDeletable = run("archived-deletable", "qlty/fabro", "release", true);
    archivedDeletable.lifecycle.archived = true;
    archivedDeletable.lifecycle.archived_at = "2026-11-19T00:52:27Z";
    const archivedBlocked = run("archived-blocked", "qlty/fabro", "release", false, [{ code: "run_active", meaning: "The run is not terminal." }]);
    archivedBlocked.lifecycle.archived = true;
    archivedBlocked.lifecycle.archived_at = "2026-11-19T00:52:27Z";
    allRuns = {
      data: [liveDeletable, liveBlocked, archivedDeletable, archivedBlocked],
      meta: { has_more: false },
    };

    const { renderer } = await renderRuns("/runs?deletables=1");

    // Decision 2: the fetch widens to archived runs while the archived
    // toggle itself stays off.
    const call = queryCalls.find((entry) => entry.hook === "useAllRuns");
    expect(call).toBeDefined();
    expect((call!.args[0] as { includeArchived: boolean }).includeArchived).toBe(true);

    // Decision 1: the board empties to the cleanup set — the archived
    // deletable among them, both blocked rows out.
    expect(prCardIds(renderer).sort()).toEqual(["archived-deletable", "live-deletable"]);
  });

  test("without the filter the board keeps the normal view and the fetch stays narrow", async () => {
    const liveDeletable = run("live-deletable", "qlty/fabro", "release", true);
    const liveBlocked = run("live-blocked", "qlty/fabro", "release", false, [{ code: "pr_open", meaning: "The run's pull request is open, or its state is unknown." }]);
    const archivedDeletable = run("archived-deletable", "qlty/fabro", "release", true);
    archivedDeletable.lifecycle.archived = true;
    archivedDeletable.lifecycle.archived_at = "2026-11-19T00:52:27Z";
    allRuns = {
      data: [liveDeletable, liveBlocked, archivedDeletable],
      meta: { has_more: false },
    };

    const { renderer } = await renderRuns("/runs");

    const call = queryCalls.find((entry) => entry.hook === "useAllRuns");
    expect((call!.args[0] as { includeArchived: boolean }).includeArchived).toBe(false);
    // The normal view: both live rows, no archived row.
    expect(prCardIds(renderer).sort()).toEqual(["live-blocked", "live-deletable"]);
  });

  test("flipping the toggle writes deletables=1 and the archived toggle's state survives", async () => {
    const { renderer, router } = await renderRuns("/runs?archived=1");

    await act(async () => {
      renderer.root.findByProps({ title: "Show only deletable runs" }).props.onClick();
    });
    expect(router.state.location.search).toContain("deletables=1");
    expect(router.state.location.search).toContain("archived=1");
    expect(JSON.parse(storage.getItem(RUNS_PREFERENCES_STORAGE_KEY) ?? "{}")).toMatchObject({
      deletables: true,
      archived:   true,
    });

    // Flip off restores the normal view; the archived toggle's state is
    // exactly where the operator left it (decision 2).
    await act(async () => {
      renderer.root.findByProps({ title: "Show all runs" }).props.onClick();
    });
    expect(router.state.location.search).not.toContain("deletables=1");
    expect(router.state.location.search).toContain("archived=1");
  });

  test("the toggle carries the count of currently deletable rows before the flip", async () => {
    allRuns = {
      data: [
        run("deletable-a", "qlty/fabro", "release", true),
        run("blocked-a", "qlty/fabro", "release", false, ["pr_open", "publish_without_pr"]),
        run("unevaluated-a", "qlty/docs", "docs"),
      ],
      meta: { has_more: false },
    };

    const { renderer } = await renderRuns("/runs");
    const toggle = renderer.root.findByProps({ title: "Show only deletable runs" });
    const badge = toggle.findByProps({ className: "font-mono text-xs text-fg-muted" });
    // One deletable row; the unevaluated row is not counted as one.
    expect(badge.props.children).toEqual(["· ", 1]);
  });
});
