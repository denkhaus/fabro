import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import TestRenderer, { act } from "react-test-renderer";
import { MemoryRouter } from "react-router";
import type { BoardColumn, Run } from "@qltysh/fabro-api-client";
import { createElement } from "react";

import { TEST_PRINCIPAL, makeUsage } from "../../lib/test-fixtures";
import { setupReactTestEnv, textContent } from "../../lib/test-utils";
import { RunsListView } from "./runs-list-view";
import type { RunsListViewProps } from "./runs-list-view";
import type { ToggleableColumn } from "./toggleable-column";

let teardownReactEnv: (() => void) | undefined;

beforeEach(() => {
  teardownReactEnv = setupReactTestEnv();
});

afterEach(() => {
  teardownReactEnv?.();
  teardownReactEnv = undefined;
});

function run(
  id: string,
  repo = "qlty/fabro",
  status: "succeeded" | "failed" = "succeeded",
  extra: Partial<Run> = {},
): Run {
  return {
    id,
    goal: `Run ${id}`,
    title: `Run ${id}`,
    workflow: { slug: "test", name: "Test", graph_name: null, node_count: 0, edge_count: 0 },
    automation: null,
    repository: { name: repo, origin_url: null, provider: "github" },
    created_by: TEST_PRINCIPAL,
    origin: { kind: "api" },
    labels: {},
    lifecycle: {
      status:
        status === "succeeded"
          ? { kind: "succeeded", reason: "completed" }
          : { kind: "failed", reason: "workflow_error" },
      approval: null,
      pending_control: null,
      queue_position: null,
      error: null,
      archived: false,
      archived_at: null,
    },
    sandbox: null,
    models: [],
    source_directory: null,
    timestamps: {
      created_at: "2026-04-19T12:00:00Z",
      started_at: "2026-04-19T12:01:00Z",
      last_event_at: "2026-04-19T12:04:00Z",
      completed_at: "2026-04-19T12:05:00Z",
    },
    usage: makeUsage(),
    size: "XS",
    diff: null,
    pull_request: null,
    current_question: null,
    superseded_by: null,
    retried_from: null,
    links: { web: null },
    ...extra,
  };
}

/** The full run set as fetchAllPages returns it: every matching run, one envelope. */
function fullSet(runs: Run[], hasMore = false) {
  return { data: runs, meta: { has_more: hasMore } };
}

const NOOP = () => {};

function baseProps(runs: Run[], overrides: Partial<RunsListViewProps> = {}): RunsListViewProps {
  return {
    data: fullSet(runs),
    isLoading: false,
    emptyState: createElement("div", null, "landing-empty-marker"),
    sort: "created_at",
    direction: "desc",
    page: 1,
    pageSize: 10,
    hiddenColumns: new Set<ToggleableColumn>(),
    onSortClick: NOOP,
    onPageChange: NOOP,
    onPageSizeChange: NOOP,
    query: "",
    repoFilter: "all",
    workflowFilter: "all",
    createdCutoffMs: null,
    paginateClientSide: true,
    ...overrides,
  };
}

function renderList(props: RunsListViewProps) {
  let renderer!: TestRenderer.ReactTestRenderer;
  act(() => {
    renderer = TestRenderer.create(
      <MemoryRouter>
        <RunsListView {...props} />
      </MemoryRouter>,
    );
  });
  return renderer;
}

function rowIdsOf(renderer: TestRenderer.ReactTestRenderer): string[] {
  return renderer.root
    .findAll((node) => typeof node.type === "function" && node.type.name === "RunTableRow")
    .map((node) => node.props.run.id as string);
}

function pagersOf(renderer: TestRenderer.ReactTestRenderer) {
  return renderer.root.findAll(
    (node) => typeof node.type === "function" && node.type.name === "ListPager",
  );
}

function pagerOf(renderer: TestRenderer.ReactTestRenderer) {
  const pagers = pagersOf(renderer);
  expect(pagers.length).toBe(1);
  return pagers[0]!.props as { page: number; pageCount: number; hasMore: boolean };
}

function tablePropsOf(renderer: TestRenderer.ReactTestRenderer): Record<string, unknown> {
  const tables = renderer.root.findAll((node) => node.type === "table");
  expect(tables).toHaveLength(1);
  return tables[0]!.props as Record<string, unknown>;
}

// denkhaus/work#1344: the runs board tables (this view serves the
// board, the child-run lists, and the automation run lists) adopt the
// shared busy skeleton the data table control owns — skeleton rows on
// an aria-busy table while the fetch is in flight, cleared on arrival.
describe("RunsListView loading skeleton (denkhaus/work#1344)", () => {
  test("an in-flight fetch shows skeleton rows on an aria-busy table, not the empty state", () => {
    const renderer = renderList(baseProps([], { data: undefined, isLoading: true }));
    const jsonText = JSON.stringify(renderer.toJSON());
    expect(jsonText).toContain("animate-pulse");
    expect(jsonText).not.toContain("landing-empty-marker");
    expect(rowIdsOf(renderer)).toEqual([]);
    expect(tablePropsOf(renderer)["aria-busy"]).toBe(true);
  });

  test("a landed fetch clears the skeleton and the busy marker, showing rows", () => {
    const renderer = renderList(baseProps([run("run-1")]));
    const jsonText = JSON.stringify(renderer.toJSON());
    expect(jsonText).not.toContain("animate-pulse");
    expect(rowIdsOf(renderer)).toEqual(["run-1"]);
    expect(tablePropsOf(renderer)["aria-busy"]).toBe(false);
  });

  test("the skeleton mirrors the hidden-columns set, keeping the table's shape", () => {
    const hidden = new Set<ToggleableColumn>([
      "archived",
      "work_item",
      "painpoints",
      "notes",
      "deferred",
      "repo",
      "workflow",
      "created",
      "updated",
      "elapsed",
      "size",
      "changes",
      "pr",
    ]);
    const renderer = renderList(
      baseProps([], { data: undefined, isLoading: true, hiddenColumns: hidden }),
    );
    // 4 fixed columns (checkbox, status, deletion, actions) + the one
    // surviving toggleable column (created_by) × 5 skeleton rows.
    const skeletonCells = renderer.root.findAll(
      (node) =>
        node.type === "td" &&
        String((node.props as { className?: string }).className ?? "").includes("px-4 py-3"),
    );
    expect(skeletonCells.length).toBe(5 * 5);
  });
});

// work#1764: the list view filters the FULL run set (the same set the
// kanban board sees) and paginates it client-side. Under the old
// server-window behavior the first page hid every matching run beyond the
// fetched window, so the list showed fewer runs than the board.
describe("RunsListView client-side pagination over the filtered full set (work#1764)", () => {
  const twelveRuns = Array.from({ length: 12 }, (_, i) =>
    run(
      `run-${i}`,
      i === 11 || i % 2 === 0 ? "qlty/fabro" : "qlty/other",
      i % 4 === 0 ? "succeeded" : "failed",
    ),
  );

  test("page 1 fills up to pageSize rows and the pager counts the full set", () => {
    const renderer = renderList(baseProps(twelveRuns, { pageSize: 10 }));

    expect(rowIdsOf(renderer)).toEqual([
      "run-0",
      "run-1",
      "run-2",
      "run-3",
      "run-4",
      "run-5",
      "run-6",
      "run-7",
      "run-8",
      "run-9",
    ]);
    expect(pagerOf(renderer).pageCount).toBe(2);
  });

  test("a filter selects matches from the WHOLE set, including runs beyond the first window", () => {
    // The display repo "fabro" matches run-0,2,4,6,8,10 AND run-11 — the
    // last one sits beyond the first 10 runs of the full set, where a
    // server window of size 10 would never have delivered it to the filter.
    const renderer = renderList(baseProps(twelveRuns, { pageSize: 10, repoFilter: "fabro" }));

    expect(rowIdsOf(renderer)).toEqual([
      "run-0",
      "run-2",
      "run-4",
      "run-6",
      "run-8",
      "run-10",
      "run-11",
    ]);
    // Seven filtered runs fit one page: no pager at all. Under the old
    // server-window accounting (meta.total = 12 unfiltered) a second page
    // was advertised that did not exist for the filtered set.
    expect(pagersOf(renderer)).toEqual([]);
  });

  test("the pager reflects the FILTERED total, not the unfiltered run count", () => {
    // Every title contains "run-": twelve matches at pageSize 5 → three pages.
    const renderer = renderList(baseProps(twelveRuns, { pageSize: 5, query: "run-" }));
    expect(pagerOf(renderer).pageCount).toBe(3);

    // The status filter keeps only three of the twelve runs: the pager
    // collapses to nothing even though the unfiltered total spans pages.
    const filtered = renderList(
      baseProps(twelveRuns, {
        pageSize: 5,
        statusFilter: new Set<BoardColumn>(["succeeded"]),
      }),
    );
    expect(rowIdsOf(filtered).length).toBe(3);
    expect(pagersOf(filtered)).toEqual([]);
  });

  test("a page past the filtered set renders the different-page hint, not the clear-filters hint", () => {
    const renderer = renderList(baseProps(twelveRuns, { pageSize: 10, page: 3 }));

    expect(rowIdsOf(renderer)).toEqual([]);
    expect(textContent(renderer.root)).toContain(
      "Try a different page, sort, or filter combination.",
    );
  });

  test("filters that keep nothing show the clear-filters empty state", () => {
    const renderer = renderList(baseProps(twelveRuns, { repoFilter: "qlty/absent" }));

    const text = textContent(renderer.root);
    expect(text).toContain("No matching runs");
    expect(text).toContain("Try clearing the search, repo, or workflow filter.");
  });

  test("an empty full set shows the landing empty state, like the board", () => {
    const renderer = renderList(baseProps([]));

    expect(textContent(renderer.root)).toContain("landing-empty-marker");
  });

  test("server-window mode still renders its whole window and pagers from meta.total", () => {
    // Child runs and automation runs hand in the server window for `page`
    // (limit = pageSize, offset = (page - 1) * pageSize). The client-side
    // slice must NOT apply to that window, or page 2 would render empty.
    const windowForPage2 = Array.from({ length: 10 }, (_, i) => run(`child-${i + 10}`));
    const renderer = renderList(
      baseProps([], {
        paginateClientSide: false,
        page: 2,
        pageSize: 10,
        data: {
          data: windowForPage2,
          meta: { has_more: true, total: 25 },
        },
      }),
    );

    expect(rowIdsOf(renderer).length).toBe(10);
    const pager = pagerOf(renderer);
    expect(pager.pageCount).toBe(3);
    expect(pager.hasMore).toBe(true);
  });
});

// The deletable column's three-state sort (work#1950): a CLIENT-side
// stable partition over the filtered set — blocked-first, then
// deletable-first, then null (the natural order). Unevaluated rows
// (fields absent) never fabricate a group of their own; they keep the
// natural order behind the sorted group.
describe("RunsListView deletable column sort (work#1950)", () => {
  // Natural positions: 0 unevaluated, 1 blocked, 2 unevaluated, 3
  // deletable, 4 unevaluated, 5 blocked.
  const mixedSet = [
    run("unevaluated-a"),
    run("blocked-a", "qlty/fabro", "succeeded", {
      deletable: false,
      deletion_blockers: [
        { code: "pr_open", meaning: "The run's pull request is open, or its state is unknown." },
      ],
    }),
    run("unevaluated-b"),
    run("deletable-a", "qlty/fabro", "succeeded", { deletable: true, deletion_blockers: [] }),
    run("unevaluated-c"),
    run("blocked-b", "qlty/fabro", "succeeded", {
      deletable: false,
      deletion_blockers: [{ code: "run_active", meaning: "The run is not terminal." }],
    }),
  ];

  test("no state (natural) keeps the server-delivered order untouched", () => {
    const renderer = renderList(baseProps(mixedSet, { deletableSort: null }));
    expect(rowIdsOf(renderer)).toEqual([
      "unevaluated-a",
      "blocked-a",
      "unevaluated-b",
      "deletable-a",
      "unevaluated-c",
      "blocked-b",
    ]);
  });

  test("omitting the state entirely behaves as natural", () => {
    const renderer = renderList(baseProps(mixedSet));
    expect(rowIdsOf(renderer)).toEqual([
      "unevaluated-a",
      "blocked-a",
      "unevaluated-b",
      "deletable-a",
      "unevaluated-c",
      "blocked-b",
    ]);
  });

  test("blocked-first floats the blocked runs to the top, the rest keep their order", () => {
    const renderer = renderList(baseProps(mixedSet, { deletableSort: "blocked" }));
    expect(rowIdsOf(renderer)).toEqual([
      "blocked-a",
      "blocked-b",
      "unevaluated-a",
      "unevaluated-b",
      "deletable-a",
      "unevaluated-c",
    ]);
  });

  test("deletable-first floats the deletable runs to the top, the rest keep their order", () => {
    const renderer = renderList(baseProps(mixedSet, { deletableSort: "deletable" }));
    expect(rowIdsOf(renderer)).toEqual([
      "deletable-a",
      "unevaluated-a",
      "blocked-a",
      "unevaluated-b",
      "unevaluated-c",
      "blocked-b",
    ]);
  });

  test("the overlay re-orders the filtered set BEFORE the page slice", () => {
    // Twelve runs with a blocked run at each end: under blocked-first the
    // second page must not hide the blocked run that naturally sits last.
    const wideSet = [
      run("blocked-first", "qlty/fabro", "succeeded", {
        deletable: false,
        deletion_blockers: [
          { code: "pr_open", meaning: "The run's pull request is open, or its state is unknown." },
        ],
      }),
      ...Array.from({ length: 10 }, (_, i) => run(`middle-${i}`)),
      run("blocked-last", "qlty/fabro", "succeeded", {
        deletable: false,
        deletion_blockers: [{ code: "run_active", meaning: "The run is not terminal." }],
      }),
    ];
    const renderer = renderList(baseProps(wideSet, { deletableSort: "blocked", pageSize: 10 }));
    expect(rowIdsOf(renderer)).toEqual([
      "blocked-first",
      "blocked-last",
      "middle-0",
      "middle-1",
      "middle-2",
      "middle-3",
      "middle-4",
      "middle-5",
      "middle-6",
      "middle-7",
    ]);
  });

  test("the wired header reflects the state and cycles through the caller", () => {
    const calls: string[] = [];
    const spy = () => {
      calls.push("click");
    };

    const headerOf = (r: TestRenderer.ReactTestRenderer) =>
      r.root
        .findAll((node) => typeof node.type === "function" && node.type.name === "SortHeader")
        .find((node) => node.props.sortKey === "deletable");

    // Natural: the header is sortable but inactive.
    const natural = renderList(
      baseProps(mixedSet, { deletableSort: null, onDeletableSortClick: spy }),
    );
    const naturalHeader = headerOf(natural);
    expect(naturalHeader).toBeDefined();
    expect(naturalHeader!.props.activeSort).toBe("");
    act(() => naturalHeader!.props.onClick("deletable"));
    expect(calls).toEqual(["click"]);
    act(() => natural.unmount());

    // Blocked-first rides the descending chevron, deletable-first the ascending one.
    const blocked = renderList(
      baseProps(mixedSet, { deletableSort: "blocked", onDeletableSortClick: spy }),
    );
    const blockedHeader = headerOf(blocked);
    expect(blockedHeader!.props.activeSort).toBe("deletable");
    expect(blockedHeader!.props.direction).toBe("desc");
    act(() => blocked.unmount());

    const deletableHeader = headerOf(
      renderList(baseProps(mixedSet, { deletableSort: "deletable", onDeletableSortClick: spy })),
    );
    expect(deletableHeader!.props.direction).toBe("asc");
  });

  test("without the wiring the column renders a plain header, like the PR column", () => {
    const renderer = renderList(baseProps(mixedSet));
    expect(
      renderer.root
        .findAll((node) => typeof node.type === "function" && node.type.name === "SortHeader")
        .some((node) => node.props.sortKey === "deletable"),
    ).toBe(false);
    expect(textContent(renderer.root)).toContain("Deletion");
  });
});
