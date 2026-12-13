import { afterEach, describe, expect, mock, test } from "bun:test";
import TestRenderer from "react-test-renderer";
import { createMemoryRouter, RouterProvider } from "react-router";

import { formatAbsoluteDateTime } from "../lib/format";
import { TEST_PRINCIPAL, makeUsage } from "../lib/test-fixtures";
import type { Run, WorkItem } from "@qltysh/fabro-api-client";

let currentItem: WorkItem | null = null;
// The linked-runs door's answer (denkhaus/work#1536): the runs the
// detail panel renders as badges.
let currentRuns: Run[] | null = null;
let listResult:
  | { data: WorkItem[]; total: number | null; viewFetchedAt?: string | null }
  | undefined;
// The denkhaus/work#1665 wiring probe: the list call's filter params,
// captured for the fetcher-wiring assertions.
let listCall: { priority?: string; state?: string; sort?: unknown; direction?: unknown } | null =
  null;
// Every query text the list call received (null = no text search).
let listQueries: Array<string | null> = [];
// Every sort value the list call received (null = none).
let listSorts: Array<unknown> = [];
// Every direction the list call received (null = none).
let listDirections: Array<unknown> = [];

// The editor doors (denkhaus/work#1414): the lane and priority moves
// the detail page's dropdowns fire, captured for the wiring assertions.
const laneMoves: Array<{ projectId: string; request: { itemKey: string; lane?: string | null } }> =
  [];
const priorityMoves: Array<{ projectId: string; request: { itemKey: string; priority: number } }> =
  [];

// Partial-mock (the run-observations test's pattern): spread the REAL
// module so every export stays available to later files in the same
// run; override only the detail read and the list read.
const realApiClient = await import("../lib/api-client");
mock.module("../lib/api-client", () => ({
  ...realApiClient,
  workItemsApi: {
    ...realApiClient.workItemsApi,
    laneWorkItem: async (projectId: string, request: { itemKey: string; lane?: string | null }) => {
      laneMoves.push({ projectId, request });
      return { data: currentItem };
    },
    priorityWorkItem: async (projectId: string, request: { itemKey: string; priority: number }) => {
      priorityMoves.push({ projectId, request });
      return { data: currentItem };
    },
    getWorkItem: async (itemKey: string, _project: string) => ({
      data: currentItem && currentItem.itemKey === itemKey ? currentItem : null,
    }),
    getWorkItemRuns: async (itemKey: string, _project: string) => ({
      data: {
        runs: currentItem && currentItem.itemKey === itemKey ? (currentRuns ?? []) : [],
      },
    }),
    listWorkItems: async (
      _project: string,
      _lane?: string,
      _query?: string,
      _limit?: number,
      _label?: string,
      priority?: string,
      sort?: unknown,
      direction?: unknown,
      state?: string,
    ) => {
      listCall = { priority, state, sort, direction };
      listQueries.push(_query ?? null);
      listSorts.push(sort ?? null);
      listDirections.push(direction ?? null);
      return {
        data: {
          data: listResult?.data ?? [],
          total: listResult?.total ?? null,
          viewFetchedAt: listResult?.viewFetchedAt ?? null,
        },
      };
    },
    retrieveWorkProject: async () => ({
      data: {
        trackerRepo: "denkhaus/work",
        laneLabels: { loop: "lane:loop", develop: "lane:develop" },
      },
    }),
  },
}));

// The Markdown renderer draws through dangerouslySetInnerHTML —
// invisible to react-test-renderer's tree. Render the content as plain
// text here; the markdown formatting itself is the primitives'
// tested surface.
mock.module("../components/stage-renderers/primitives", () => ({
  Markdown: ({ content }: { content: string }) => <div>{content}</div>,
}));

const { WorkItemDetail, default: WorkItemsView, isItemKeyQuery } = await import("./work");

function renderDetail(item: WorkItem | null): TestRenderer.ReactTestRenderer {
  currentItem = item;
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

  const router = createMemoryRouter([{ path: "/work/item", element: <WorkItemDetail /> }], {
    initialEntries: [`/work/item?key=${encodeURIComponent(item?.itemKey ?? "denkhaus/work#12")}`],
  });

  let renderer: TestRenderer.ReactTestRenderer | undefined;
  TestRenderer.act(() => {
    renderer = TestRenderer.create(<RouterProvider router={router} />);
  });
  return renderer!;
}

function textFromNode(node: ReturnType<TestRenderer.ReactTestRenderer["toJSON"]>): string {
  if (!node) return "";
  if (typeof node === "string") return node;
  if (Array.isArray(node)) return node.map(textFromNode).join(" ");
  return (node.children ?? []).map(textFromNode).join(" ");
}

const ITEM: WorkItem = {
  itemKey: "denkhaus/work#12",
  title: "The collector inlines dockerfile paths",
  body: "Persist-time inlining lands the text inline.",
  state: "open",
  labels: ["project:fabro", "prio:p1", "type:bug"],
  priority: 1,
  url: "https://tracker.example/issues/12",
  updatedAt: "2026-11-10T09:00:00Z",
};

/// A linked run the runs door would answer (denkhaus/work#1536): only
/// the fields the panel's badges read — the id, the link target's
/// identity, and the title the badge tooltip carries.
function linkedRun(id: string, title: string): Run {
  return {
    id,
    goal: title,
    title,
    workflow: { slug: "test", name: "Test", graph_name: null, node_count: 0, edge_count: 0 },
    automation: null,
    repository: { name: "repo", origin_url: null, provider: "unknown" },
    created_by: TEST_PRINCIPAL,
    origin: { kind: "api" },
    labels: {},
    lifecycle: {
      status: { kind: "succeeded" as const, reason: "completed" as const },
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
      created_at: "2026-11-10T09:00:00Z",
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

/// Collects every anchor in the rendered tree with its className, title
/// and text — the work-item link pins read their state color off it.
function workItemAnchors(
  node: unknown,
): Array<{ className?: string; title?: string; text: string }> {
  const found: Array<{ className?: string; title?: string; text: string }> = [];
  function walk(node: unknown): void {
    if (!node || typeof node !== "object") return;
    if (Array.isArray(node)) {
      for (const child of node) walk(child);
      return;
    }
    const element = node as {
      type?: unknown;
      props?: { className?: string; title?: string };
      children?: unknown;
    };
    if (element.type === "a") {
      found.push({
        className: element.props?.className,
        title: element.props?.title,
        text: textFromNode(node as ReturnType<TestRenderer.ReactTestRenderer["toJSON"]>),
      });
    }
    // react-test-renderer JSON nodes keep children at the node level,
    // beside props — not inside them.
    walk(element.children);
  }
  walk(node);
  return found;
}

/// The linked-runs panel's badges (denkhaus/work#1536): every anchor
/// whose href targets a run detail view, in render order.
function runBadges(node: unknown): Array<{ href: string; title?: string; text: string }> {
  const found: Array<{ href: string; title?: string; text: string }> = [];
  function walk(node: unknown): void {
    if (!node || typeof node !== "object") return;
    if (Array.isArray(node)) {
      for (const child of node) walk(child);
      return;
    }
    const element = node as {
      type?: unknown;
      props?: { href?: string; title?: string };
      children?: unknown;
    };
    if (element.type === "a" && element.props?.href?.startsWith("/runs/")) {
      found.push({
        href: element.props.href,
        title: element.props.title,
        text: textFromNode(node as ReturnType<TestRenderer.ReactTestRenderer["toJSON"]>),
      });
    }
    walk(element.children);
  }
  walk(node);
  return found;
}

function anchorFor(
  renderer: TestRenderer.ReactTestRenderer,
  key: string,
): { className?: string; title?: string; text: string } {
  const anchor = workItemAnchors(renderer.toJSON()).find((a) => a.text === key);
  expect(anchor).toBeDefined();
  return anchor!;
}

/// The detail reads through SWR; flush its fetch promise before
/// assertions.
async function flushDetail(renderer: TestRenderer.ReactTestRenderer) {
  await TestRenderer.act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 20));
  });
  return renderer;
}

describe("WorkItemDetail", () => {
  afterEach(() => {
    currentItem = null;
    currentRuns = null;
    delete (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT;
  });

  // denkhaus/work#1235, decision 4: the detail link renders — the
  // key-addressed fetch replaces the text-query lookup that could
  // never find an item by its key.
  test("renders the item for its key", async () => {
    const renderer = await flushDetail(renderDetail(ITEM));
    const text = textFromNode(renderer.toJSON());
    expect(text).toContain("The collector inlines dockerfile paths");
    expect(text).toContain("denkhaus/work#12");
    expect(text).toContain("Persist-time inlining lands the text inline.");
    expect(text).toContain("prio:p1");
  });

  // denkhaus/work#1414: the detail page carries the editor row — the
  // lane dropdown over the project's declared lanes plus an explicit
  // "none", and the priority dropdown over p0-p4, both wired to their
  // doors.
  test("renders the lane and priority dropdowns wired to their doors", async () => {
    laneMoves.length = 0;
    priorityMoves.length = 0;
    const renderer = await flushDetail(
      renderDetail({
        ...ITEM,
        itemKey: "denkhaus/work#18",
        labels: ["project:fabro", "lane:loop", "prio:p1"],
        priority: 1,
      }),
    );

    // The lane select offers "none" plus every declared lane, and
    // shows the item's own lane; the priority select offers p0-p4 and
    // shows the item's own priority.
    const laneSelect = renderer.root.findByProps({ "aria-label": "Item lane" });
    const laneOptions = laneSelect.findAllByType("option").map((option) => option.props.value);
    expect(laneOptions).toEqual(["", "develop", "loop"]);
    expect(laneSelect.props.value).toBe("loop");
    const prioritySelect = renderer.root.findByProps({ "aria-label": "Item priority" });
    const priorityOptions = prioritySelect
      .findAllByType("option")
      .map((option) => option.props.value);
    expect(priorityOptions).toEqual(["0", "1", "2", "3", "4"]);
    expect(prioritySelect.props.value).toBe("1");

    // The moves travel as door calls with the item key: the lane move
    // carries the chosen lane, the priority move the chosen digit.
    await TestRenderer.act(async () => {
      laneSelect.props.onChange({ target: { value: "develop" } });
    });
    await TestRenderer.act(async () => {
      prioritySelect.props.onChange({ target: { value: "3" } });
    });
    expect(laneMoves).toEqual([
      { projectId: "fabro", request: { itemKey: "denkhaus/work#18", lane: "develop" } },
    ]);
    expect(priorityMoves).toEqual([
      { projectId: "fabro", request: { itemKey: "denkhaus/work#18", priority: 3 } },
    ]);

    // "none" clears the lane: the request carries a null lane.
    await TestRenderer.act(async () => {
      laneSelect.props.onChange({ target: { value: "" } });
    });
    expect(laneMoves[1]).toEqual({
      projectId: "fabro",
      request: { itemKey: "denkhaus/work#18", lane: null },
    });
  });

  test("renders the not-found state when no item answers the key", async () => {
    // A different key: SWR's global cache would replay the first test's
    // entry for the same key otherwise.
    const router = createMemoryRouter([{ path: "/work/item", element: <WorkItemDetail /> }], {
      initialEntries: ["/work/item?key=denkhaus%2Fwork%2399"],
    });
    (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
    let renderer: TestRenderer.ReactTestRenderer | undefined;
    TestRenderer.act(() => {
      renderer = TestRenderer.create(<RouterProvider router={router} />);
    });
    await flushDetail(renderer!);
    const text = textFromNode(renderer!.toJSON());
    expect(text).toContain("Work item not found");
  });

  // denkhaus/work#1536: the detail view carries the linked-runs panel —
  // one link badge per run id, each linking to the run's detail view,
  // in the door's newest-first order.
  test("renders linked run ids as badges linking to the run detail view", async () => {
    currentRuns = [
      linkedRun("01JNQVR7M0EJ5GKAT2SC4ERS20", "The collector run"),
      linkedRun("01JNQVR7M0EJ5GKAT2SC4ERS1Z", "The earlier misroute run"),
    ];
    const renderer = await flushDetail(renderDetail({ ...ITEM, itemKey: "denkhaus/work#14" }));
    const text = textFromNode(renderer.toJSON());
    expect(text).toContain("Claiming runs");
    // The badges keep the door's order (newest first): the ERS20 badge
    // renders before the ERS1Z badge.
    const badgeIds = ["01JNQVR7M0EJ5GKAT2SC4ERS20", "01JNQVR7M0EJ5GKAT2SC4ERS1Z"];
    const first = text.indexOf(badgeIds[0]);
    const second = text.indexOf(badgeIds[1]);
    expect(first).toBeGreaterThan(-1);
    expect(second).toBeGreaterThan(first);

    // Each badge is an anchor into the run's detail view, its tooltip
    // the run's title.
    const badges = runBadges(renderer.toJSON());
    expect(badges.map((badge) => badge.href)).toEqual(badgeIds.map((id) => `/runs/${id}`));
    expect(badges[0].title).toBe("The collector run");
  });

  // denkhaus/work#1536, demand 3 (renamed work#2120): an item no run
  // claimed renders the quiet empty note, not a missing section.
  test("renders the quiet no-claiming-runs note for an unclaimed item", async () => {
    currentRuns = [];
    const renderer = await flushDetail(renderDetail({ ...ITEM, itemKey: "denkhaus/work#15" }));
    const text = textFromNode(renderer.toJSON());
    expect(text).toContain("Claiming runs");
    expect(text).toContain("no claiming runs");
    expect(runBadges(renderer.toJSON())).toEqual([]);
  });

  // The operator lock's detail indicator (denkhaus/work#2058): a
  // served `locked: true` renders the badge — the live case read
  // locked-in-the-store as free-to-claim. An unlocked item (or a door
  // that omitted the field) renders nothing, never a fake verdict.
  // Distinct keys per test: SWR's global cache would replay the first
  // test's unlocked entry for the same key otherwise.
  test("renders the lock badge for a locked item", async () => {
    const renderer = await flushDetail(
      renderDetail({ ...ITEM, itemKey: "denkhaus/work#16", locked: true }),
    );
    const text = textFromNode(renderer.toJSON());
    expect(text).toContain("locked");
    // The badge's tooltip names the lock's consequence.
    expect(JSON.stringify(renderer.toJSON())).toContain("not grantable by the claim pool");
  });

  test("renders no lock badge when the item is unlocked or the field is absent", async () => {
    const unlocked = await flushDetail(
      renderDetail({ ...ITEM, itemKey: "denkhaus/work#17", locked: false }),
    );
    expect(textFromNode(unlocked.toJSON())).not.toContain("locked");
    const silent = await flushDetail(renderDetail({ ...ITEM, itemKey: "denkhaus/work#18" }));
    expect(textFromNode(silent.toJSON())).not.toContain("locked");
  });
});

describe("WorkItemsView", () => {
  afterEach(() => {
    listResult = undefined;
    delete (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT;
  });

  // denkhaus/work#1296: the pager's total is the tracker's served
  // count (GitHub search's total_count), never the page-window
  // estimate — a 2-row first page over 12 open items renders 12 items
  // and 2 pages (the estimate rendered 2 items and 1 page).
  test("renders the served exact total, not a page-window estimate", async () => {
    listResult = {
      data: [
        { ...ITEM, itemKey: "denkhaus/work#1" },
        { ...ITEM, itemKey: "denkhaus/work#2" },
      ],
      total: 12,
    };
    (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
    const router = createMemoryRouter(
      [
        { path: "/work", element: <WorkItemsView /> },
        { path: "/work/item", element: <div>detail</div> },
      ],
      { initialEntries: ["/work"] },
    );
    let renderer: TestRenderer.ReactTestRenderer | undefined;
    TestRenderer.act(() => {
      renderer = TestRenderer.create(<RouterProvider router={router} />);
    });
    await TestRenderer.act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20));
    });
    const text = textFromNode(renderer!.toJSON());
    expect(text).toMatch(/12\s+item/);
    expect(text).toMatch(/page\s+1\s+\/\s+2/);
  });

  // The operator lock's table indicator (denkhaus/work#2058): a locked
  // row wears the badge beside its key; an unlocked row stays clean.
  test("renders the lock badge beside a locked row's key", async () => {
    listResult = {
      data: [
        { ...ITEM, itemKey: "denkhaus/work#1", locked: true },
        { ...ITEM, itemKey: "denkhaus/work#2" },
      ],
      total: 2,
    };
    (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
    const router = createMemoryRouter(
      [
        { path: "/work", element: <WorkItemsView /> },
        { path: "/work/item", element: <div>detail</div> },
        // A page the SWR-key space of the other describes does not ride
        // (their dedupe windows would replay this test's rows otherwise).
      ],
      { initialEntries: ["/work?page=21"] },
    );
    let renderer: TestRenderer.ReactTestRenderer | undefined;
    TestRenderer.act(() => {
      renderer = TestRenderer.create(<RouterProvider router={router} />);
    });
    await TestRenderer.act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20));
    });
    const json = JSON.stringify(renderer!.toJSON());
    // Exactly one badge on the page: the locked row's.
    expect(json.split("not grantable by the claim pool")).toHaveLength(2);
  });
});

// denkhaus/work#1298: the work view's item table colors the key link
// by the item's own live state — the same palette the observation
// surfaces share (open amber, in_progress teal-500, merged mint as the
// violet stand-in, closed fg-muted; anything unresolved stays plain
// fg-3 — never a false color). Each test rides a distinct `?page=` so
// SWR's two-second key dedupe can't replay another test's rows.
// denkhaus/work#1665: the priority and status filters wire into the
// list call — priority rides the new `priority` param, status rides
// the `state` param. An explicit open/closed narrows; unset and "all"
// both read the census (the operator's 2026-12-05 bug: the select
// displayed "all" while unset answered the server's open-only default).
describe("WorkItemsView filter wiring", () => {
  afterEach(() => {
    listResult = undefined;
    listCall = null;
    delete (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT;
  });

  async function renderListWithFilters(
    query: string,
    page: number,
  ): Promise<TestRenderer.ReactTestRenderer> {
    listResult = { data: [{ ...ITEM, itemKey: "denkhaus/work#41" }], total: 1 };
    (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
    const router = createMemoryRouter(
      [
        { path: "/work", element: <WorkItemsView /> },
        { path: "/work/item", element: <div>detail</div> },
      ],
      { initialEntries: [`/work?${query}&page=${page}`] },
    );
    let renderer: TestRenderer.ReactTestRenderer | undefined;
    TestRenderer.act(() => {
      renderer = TestRenderer.create(<RouterProvider router={router} />);
    });
    await TestRenderer.act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20));
    });
    return renderer!;
  }

  test("priority and status filters reach the list call", async () => {
    const renderer = await renderListWithFilters("priority=p1&status=closed", 7);
    expect(textFromNode(renderer.toJSON())).toContain("denkhaus/work#41");
    expect(listCall).toEqual({ priority: "p1", state: "closed" });
  });

  test("unset filters read the census — the view never pre-filters to open", async () => {
    const renderer = await renderListWithFilters("", 8);
    expect(textFromNode(renderer.toJSON())).toContain("denkhaus/work#41");
    expect(listCall).toEqual({ priority: undefined, state: "all" });
  });
});

// A key typed into the search field never reaches the title/body query
// (which cannot match a key): it goes through the key-addressed door,
// which answers closed items too.
describe("WorkItemsView key search", () => {
  afterEach(() => {
    currentItem = null;
    listResult = undefined;
    listCall = null;
    listQueries = [];
    delete (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT;
  });

  async function renderListWithSearch(query: string): Promise<TestRenderer.ReactTestRenderer> {
    (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
    const router = createMemoryRouter(
      [
        { path: "/work", element: <WorkItemsView /> },
        { path: "/work/item", element: <div>detail</div> },
      ],
      { initialEntries: [`/work?query=${encodeURIComponent(query)}`] },
    );
    let renderer: TestRenderer.ReactTestRenderer | undefined;
    TestRenderer.act(() => {
      renderer = TestRenderer.create(<RouterProvider router={router} />);
    });
    await TestRenderer.act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20));
    });
    return renderer!;
  }

  test("a bare number and a full key are key searches, words are not", () => {
    expect(isItemKeyQuery("1514")).toBe(true);
    expect(isItemKeyQuery(" 42 ")).toBe(true);
    expect(isItemKeyQuery("denkhaus/work#1514")).toBe(true);
    expect(isItemKeyQuery("retention pass")).toBe(false);
    expect(isItemKeyQuery("work 1514")).toBe(false);
    expect(isItemKeyQuery("")).toBe(false);
  });

  test("a bare number reads the item by key, closed items included", async () => {
    currentItem = {
      ...ITEM,
      itemKey: "denkhaus/work#1514",
      state: "closed",
      title: "Retention pass becomes archive-gated",
    };
    const renderer = await renderListWithSearch("1514");
    const text = textFromNode(renderer.toJSON());
    expect(text).toContain("denkhaus/work#1514");
    expect(text).toContain("Retention pass becomes archive-gated");
    expect(listQueries).toEqual([]);
  });

  test("a key no item answers renders an empty table, not a text search", async () => {
    currentItem = null;
    const renderer = await renderListWithSearch("denkhaus/work#999999");
    expect(textFromNode(renderer.toJSON())).not.toContain("denkhaus/work#999999");
    expect(listQueries).toEqual([]);
  });

  test("words still reach the title/body query", async () => {
    listResult = { data: [ITEM], total: 1 };
    await renderListWithSearch("retention pass");
    expect(listQueries).toEqual(["retention pass"]);
  });
});

describe("WorkItemsView key link state colors", () => {
  afterEach(() => {
    listResult = undefined;
    delete (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT;
  });

  async function renderListWithState(
    state: WorkItem["state"],
    page: number,
  ): Promise<TestRenderer.ReactTestRenderer> {
    listResult = { data: [{ ...ITEM, itemKey: "denkhaus/work#41", state }], total: 1 };
    (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
    const router = createMemoryRouter(
      [
        { path: "/work", element: <WorkItemsView /> },
        { path: "/work/item", element: <div>detail</div> },
      ],
      { initialEntries: [`/work?page=${page}`] },
    );
    let renderer: TestRenderer.ReactTestRenderer | undefined;
    TestRenderer.act(() => {
      renderer = TestRenderer.create(<RouterProvider router={router} />);
    });
    await TestRenderer.act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20));
    });
    return renderer!;
  }

  test("open colors the key link amber", async () => {
    const renderer = await renderListWithState("open", 2);
    const anchor = anchorFor(renderer, "denkhaus/work#41");
    expect(anchor.className).toContain("text-amber");
    expect(anchor.className).not.toContain("text-teal-500");
  });

  test("in_progress keeps the active teal", async () => {
    const renderer = await renderListWithState("in_progress", 3);
    const anchor = anchorFor(renderer, "denkhaus/work#41");
    expect(anchor.className).toContain("text-teal-500");
  });

  test("merged colors the key link the violet stand-in accent", async () => {
    const renderer = await renderListWithState("merged", 4);
    const anchor = anchorFor(renderer, "denkhaus/work#41");
    expect(anchor.className).toContain("text-mint");
    expect(anchor.className).not.toContain("text-teal-500");
  });

  test("closed wears the same done-mint the observations table paints (work#1511)", async () => {
    // The tracker closes items COMPLETED-ONLY, so a closed item is the
    // same landed-work state the enriched vocabulary calls merged —
    // the two tables agree per state, application-wide.
    const renderer = await renderListWithState("closed", 5);
    const anchor = anchorFor(renderer, "denkhaus/work#41");
    expect(anchor.className).toContain("text-mint");
    expect(anchor.className).not.toContain("text-teal-500");
    expect(anchor.className).not.toContain("text-fg-muted");
  });

  test("an unresolved state stays plain — no false color", async () => {
    // A value outside the live-state palette (a missing field lands on
    // the same plain fallback through the route's `?? null` seam).
    const renderer = await renderListWithState("blocked", 6);
    const anchor = anchorFor(renderer, "denkhaus/work#41");
    expect(anchor.className).toContain("text-fg-3");
    expect(anchor.className).not.toContain("text-teal-500");
    expect(anchor.className).not.toContain("decoration-dotted");
  });
});

// denkhaus/work#1852: the work items table opens with a "Filed"
// column, first. Its order is the SERVER's since denkhaus/work#1853
// (the runs list's sort + direction pair, exact over the whole project);
// the page-only client sort and its "loaded page only" notices left
// with that.
describe("WorkItemsView Filed column", () => {
  afterEach(() => {
    listResult = undefined;
    delete (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT;
  });

  const filedAt = (itemKey: string, createdAt?: string, body = ITEM.body): WorkItem => ({
    ...ITEM,
    itemKey,
    title: itemKey,
    body,
    createdAt,
  });

  // Each test rides a distinct `?page=`/`?limit=` so SWR's two-second
  // key dedupe cannot replay another test's rows. A header click RESETS
  // the page (the control's own rule), so a test that clicks needs its
  // own limit to stay apart from the other clicking tests.
  async function renderFiledList(
    data: WorkItem[],
    page: number,
    limit = 10,
  ): Promise<TestRenderer.ReactTestRenderer> {
    listResult = { data, total: data.length };
    (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
    const router = createMemoryRouter(
      [
        { path: "/work", element: <WorkItemsView /> },
        { path: "/work/item", element: <div>detail</div> },
      ],
      { initialEntries: [`/work?page=${page}&limit=${limit}`] },
    );
    let renderer: TestRenderer.ReactTestRenderer | undefined;
    TestRenderer.act(() => {
      renderer = TestRenderer.create(<RouterProvider router={router} />);
    });
    await TestRenderer.act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20));
    });
    return renderer!;
  }

  /// The text of a rendered test instance.
  function textOfInstance(node: TestRenderer.ReactTestInstance): string {
    return node.children
      .map((child) => (typeof child === "string" ? child : textOfInstance(child)))
      .join("");
  }

  /// Clicks the header button whose text is `header`.
  async function clickHeader(renderer: TestRenderer.ReactTestRenderer, header: string) {
    const button = renderer.root.findAll(
      (node) => node.type === "button" && textOfInstance(node).startsWith(header),
    )[0];
    expect(button).toBeDefined();
    await TestRenderer.act(async () => {
      button!.props.onClick();
      await new Promise((resolve) => setTimeout(resolve, 20));
    });
  }

  /// The order in which the item keys appear in the rendered table.
  function keyOrder(renderer: TestRenderer.ReactTestRenderer): string[] {
    return workItemAnchors(renderer.toJSON())
      .map((anchor) => anchor.text)
      .filter((text) => text.startsWith("denkhaus/work#"));
  }

  const unordered = () => [
    filedAt("denkhaus/work#1", "2026-11-28T10:00:00Z"),
    filedAt("denkhaus/work#2", "2026-11-10T10:00:00Z"),
    filedAt("denkhaus/work#3", "2026-11-20T10:00:00Z"),
  ];

  test("Filed is the first column header", async () => {
    const renderer = await renderFiledList(unordered(), 11);
    const headers = renderer.root.findAll((node) => node.type === "th").map(textOfInstance);
    expect(headers[0]).toBe("Filed");
    expect(headers[1]).toBe("Key");
  });

  test("the Filed cell shows a relative time with the absolute date as tooltip", async () => {
    const renderer = await renderFiledList(
      [filedAt("denkhaus/work#7", "2026-11-10T10:00:00Z")],
      12,
    );
    const cell = renderer.root.findAll((node) => node.type === "td")[0];
    const text = textOfInstance(cell);
    expect(text).toMatch(/\d+d ago/);
    // The absolute date (the machine's timezone may shift the day by one).
    expect(cell.find((node) => node.type === "span").props.title).toMatch(/11\/(09|10)\/2026/);
  });

  test("the Filed header walks ascending, then descending, and the server sorts", async () => {
    const renderer = await renderFiledList(unordered(), 13, 20);
    // No sort: the rows render exactly as served.
    expect(keyOrder(renderer)).toEqual(["denkhaus/work#1", "denkhaus/work#2", "denkhaus/work#3"]);

    // The sort is the server's (denkhaus/work#1853): the control sends
    // the runs list's parameter pair and never re-orders the loaded page.
    await clickHeader(renderer, "Filed");
    expect(listCall?.sort).toBe("filed");
    expect(listCall?.direction).toBe("asc");
    expect(JSON.stringify(renderer.toJSON())).toContain("▲");
    expect(keyOrder(renderer)).toEqual(["denkhaus/work#1", "denkhaus/work#2", "denkhaus/work#3"]);

    await clickHeader(renderer, "Filed");
    expect(listCall?.sort).toBe("filed");
    expect(listCall?.direction).toBe("desc");
    expect(JSON.stringify(renderer.toJSON())).toContain("▼");
    expect(keyOrder(renderer)).toEqual(["denkhaus/work#1", "denkhaus/work#2", "denkhaus/work#3"]);
    expect(JSON.stringify(renderer.toJSON())).not.toContain("on this page only");
  });

  test("the other column sorts reach the list door as the parameter pair", async () => {
    listSorts = [];
    listDirections = [];
    const renderer = await renderFiledList(unordered(), 17, 40);
    await clickHeader(renderer, "Key");
    expect(listSorts.at(-1)).toBe("key");
    expect(listDirections.at(-1)).toBe("asc");
  });

  test("a migrated item is filed at its Original-Created date, not the import time", async () => {
    const migrated = filedAt(
      "denkhaus/work#4",
      "2026-11-29T10:00:00Z",
      "Imported from the retired tracker.\n\nOriginal-Created: 2026-01-05T12:34:56Z",
    );
    const renderer = await renderFiledList(
      [migrated, filedAt("denkhaus/work#1", "2026-11-28T10:00:00Z")],
      15,
      50,
    );
    // The Filed cell of the migrated item's row.
    const titleCell = renderer.root.findAll(
      (node) => node.type === "td" && textOfInstance(node) === "denkhaus/work#4",
    )[0]!;
    const cell = titleCell.parent.findAll((node) => node.type === "td")[0];
    expect(cell.find((node) => node.type === "span").props.title).toMatch(/01\/0[45]\/2026/);
  });

  test("an item without a date shows Not available", async () => {
    const undated = filedAt("denkhaus/work#5", undefined);
    const renderer = await renderFiledList([undated, ...unordered()], 16, 60);
    const cell = renderer.root.findAll((node) => node.type === "td")[0];
    expect(textOfInstance(cell)).toBe("Not available");
  });
});

// denkhaus/work#1853: the column sort rides the runs list's parameter
// pair (sort + direction) to the server, which orders the WHOLE project
// before cutting the page — and the header carries the view's freshness
// line, the relative time with the absolute time as its tooltip.
describe("WorkItemsView freshness line", () => {
  afterEach(() => {
    listResult = undefined;
    listCall = null;
    delete (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT;
  });

  async function renderAt(path: string): Promise<TestRenderer.ReactTestRenderer> {
    (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
    const router = createMemoryRouter([{ path: "/work", element: <WorkItemsView /> }], {
      initialEntries: [path],
    });
    let renderer: TestRenderer.ReactTestRenderer | undefined;
    TestRenderer.act(() => {
      renderer = TestRenderer.create(<RouterProvider router={router} />);
    });
    await TestRenderer.act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20));
    });
    return renderer!;
  }

  test("renders the freshness line with the relative time and the absolute tooltip", async () => {
    const fetchedAt = new Date(Date.now() - 3 * 60 * 60 * 1000).toISOString();
    listResult = { data: [ITEM], total: 1, viewFetchedAt: fetchedAt };
    const renderer = await renderAt("/work?sort=-title");
    expect(textFromNode(renderer.toJSON())).toMatch(/View refreshed\s+3h ago/);
    const note = renderer.root.findByProps({ title: formatAbsoluteDateTime(fetchedAt) });
    expect(note.children.join("")).toMatch(/^View refreshed\s+3h ago$/);
    expect(listCall?.sort).toBe("title");
    expect(listCall?.direction).toBe("desc");
  });

  test("renders no freshness line when the server serves no view", async () => {
    listResult = { data: [ITEM], total: 1, viewFetchedAt: null };
    const renderer = await renderAt("/work?sort=title");
    expect(textFromNode(renderer.toJSON())).not.toMatch(/View refreshed/);
    expect(listCall?.sort).toBe("title");
    expect(listCall?.direction).toBe("asc");
  });
});
