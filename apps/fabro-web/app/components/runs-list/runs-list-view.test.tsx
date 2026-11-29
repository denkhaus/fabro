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

function run(id: string, repo = "qlty/fabro", status: "succeeded" | "failed" = "succeeded"): Run {
  return {
    id,
    goal:             `Run ${id}`,
    title:            `Run ${id}`,
    workflow:         { slug: "test", name: "Test", graph_name: null, node_count: 0, edge_count: 0 },
    automation:       null,
    repository:       { name: repo, origin_url: null, provider: "github" },
    created_by:       TEST_PRINCIPAL,
    origin:           { kind: "api" },
    labels:           {},
    lifecycle:        {
      status:
        status === "succeeded"
          ? { kind: "succeeded", reason: "completed" }
          : { kind: "failed", reason: "workflow_error" },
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
  };
}

/** The full run set as fetchAllPages returns it: every matching run, one envelope. */
function fullSet(runs: Run[], hasMore = false) {
  return { data: runs, meta: { has_more: hasMore } };
}

const NOOP = () => {};

function baseProps(runs: Run[], overrides: Partial<RunsListViewProps> = {}): RunsListViewProps {
  return {
    data:             fullSet(runs),
    isLoading:        false,
    emptyState:       createElement("div", null, "landing-empty-marker"),
    sort:             "created_at",
    direction:        "desc",
    page:             1,
    pageSize:         10,
    hiddenColumns:    new Set<ToggleableColumn>(),
    onSortClick:      NOOP,
    onPageChange:     NOOP,
    onPageSizeChange: NOOP,
    query:            "",
    repoFilter:       "all",
    workflowFilter:   "all",
    createdCutoffMs:  null,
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
      "run-0", "run-1", "run-2", "run-3", "run-4",
      "run-5", "run-6", "run-7", "run-8", "run-9",
    ]);
    expect(pagerOf(renderer).pageCount).toBe(2);
  });

  test("a filter selects matches from the WHOLE set, including runs beyond the first window", () => {
    // The display repo "fabro" matches run-0,2,4,6,8,10 AND run-11 — the
    // last one sits beyond the first 10 runs of the full set, where a
    // server window of size 10 would never have delivered it to the filter.
    const renderer = renderList(baseProps(twelveRuns, { pageSize: 10, repoFilter: "fabro" }));

    expect(rowIdsOf(renderer)).toEqual([
      "run-0", "run-2", "run-4", "run-6", "run-8", "run-10", "run-11",
    ]);
    // Seven filtered runs fit one page: no pager at all. Under the old
    // server-window accounting (meta.total = 12 unfiltered) a second page
    // was advertised that did not exist for the filtered set.
    expect(pagersOf(renderer)).toEqual([]);
  });

  test("the pager reflects the FILTERED total, not the unfiltered run count", () => {
    // Every title contains "run-": twelve matches at pageSize 5 → three pages.
    const renderer = renderList(
      baseProps(twelveRuns, { pageSize: 5, query: "run-" }),
    );
    expect(pagerOf(renderer).pageCount).toBe(3);

    // The status filter keeps only three of the twelve runs: the pager
    // collapses to nothing even though the unfiltered total spans pages.
    const filtered = renderList(
      baseProps(twelveRuns, {
        pageSize:     5,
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
    const renderer = renderList(baseProps([], {
      paginateClientSide: false,
      page:               2,
      pageSize:           10,
      data:               {
        data: windowForPage2,
        meta: { has_more: true, total: 25 },
      },
    }));

    expect(rowIdsOf(renderer).length).toBe(10);
    const pager = pagerOf(renderer);
    expect(pager.pageCount).toBe(3);
    expect(pager.hasMore).toBe(true);
  });
});
