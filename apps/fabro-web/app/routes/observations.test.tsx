import { afterEach, describe, expect, mock, test } from "bun:test";
import { createElement } from "react";
import TestRenderer from "react-test-renderer";
import { createMemoryRouter, RouterProvider } from "react-router";
import type { GlobalObservationList } from "@qltysh/fabro-api-client";

let currentFeed: GlobalObservationList | undefined;

// The ConfirmDialog's host (denkhaus/work#1550): headlessui's
// transition machinery needs DOM refs react-test-renderer cannot
// pass through, so the dialog renders as a plain tree here (the
// automations test's pattern) — open renders, closed renders null.
mock.module("@headlessui/react", () => ({
  Dialog: ({ open, children }: { open?: boolean; children?: unknown }) =>
    open ? createElement("div", { role: "dialog" }, children as never) : null,
  DialogPanel: ({ children, ...props }: { children?: unknown }) =>
    createElement("div", props, children as never),
  DialogTitle: ({ children, ...props }: { children?: unknown }) =>
    createElement("h2", props, children as never),
}));

/// The remove calls the confirmation dialog issues (the per-row remove
/// action, denkhaus/work#1550): each entry is the payload the API
/// client received.
const removeCalls: Array<{ runId: string; seq: number }> = [];

// Partial-mock (the run-observations test's pattern): spread the REAL
// module so every export stays available to later files in the same
// run; override only what this test needs.
const realApiClient = await import("../lib/api-client");
mock.module("../lib/api-client", () => ({
  ...realApiClient,
  observationsApi: {
    listObservations: async () => ({
      data: currentFeed,
    }),
    removeObservation: async (request: { runId: string; seq: number }) => {
      removeCalls.push(request);
      // The server-side state the revalidation reads back: the removed
      // record is gone, the others stay.
      currentFeed = {
        ...currentFeed,
        observations: (currentFeed?.observations ?? []).filter(
          (item) => !(item.run_id === request.runId && item.seq === request.seq),
        ),
      } as GlobalObservationList;
      return { data: { run_id: request.runId, seq: request.seq } };
    },
  },
}));

const { default: ObservationsFeedView } = await import("./observations");

let activeRenderer: TestRenderer.ReactTestRenderer | null = null;

function renderFeed(
  observations: unknown[],
  initialEntry: string,
  total?: number,
): TestRenderer.ReactTestRenderer {
  currentFeed = { observations, total } as GlobalObservationList;
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

  const router = createMemoryRouter(
    [
      { path: "/observations", element: <ObservationsFeedView /> },
      { path: "/runs/:id/observations", element: <div>run observations</div> },
    ],
    { initialEntries: [initialEntry] },
  );

  let renderer: TestRenderer.ReactTestRenderer | undefined;
  TestRenderer.act(() => {
    renderer = TestRenderer.create(<RouterProvider router={router} />);
  });
  activeRenderer = renderer;
  return renderer!;
}

/// The DataTable reads through SWR; flush its fetch promise so the rows
/// render before assertions.
async function flushRows(renderer: TestRenderer.ReactTestRenderer) {
  await TestRenderer.act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 20));
  });
  return renderer;
}

function textFromNode(node: ReturnType<TestRenderer.ReactTestRenderer["toJSON"]>): string {
  if (!node) return "";
  if (typeof node === "string") return node;
  if (Array.isArray(node)) return node.map(textFromNode).join(" ");
  return (node.children ?? []).map(textFromNode).join(" ");
}

/// Collects every anchor in the rendered tree with its className, title,
/// href and text — the work-item link pins read their state color off
/// it, the stage-column pin reads its deep link off it.
function workItemAnchors(
  node: unknown,
): Array<{ className?: string; title?: string; href?: string; text: string }> {
  const found: Array<{ className?: string; title?: string; href?: string; text: string }> = [];
  function walk(node: unknown): void {
    if (!node || typeof node !== "object") return;
    if (Array.isArray(node)) {
      for (const child of node) walk(child);
      return;
    }
    const element = node as {
      type?: unknown;
      props?: { className?: string; title?: string; href?: string };
      children?: unknown;
    };
    if (element.type === "a") {
      found.push({
        className: element.props?.className,
        title: element.props?.title,
        href: element.props?.href,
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

function anchorFor(
  renderer: TestRenderer.ReactTestRenderer,
  key: string,
): { className?: string; title?: string; href?: string; text: string } {
  const anchor = workItemAnchors(renderer.toJSON()).find((a) => a.text === key);
  expect(anchor).toBeDefined();
  return anchor!;
}

/// Finds a rendered button node by aria-label, or by its rendered text
/// when no label is given — the remove-action pins click through the
/// real rendered nodes instead of re-finding by position.
function findButtonNode(
  node: unknown,
  ariaLabel?: string,
  text?: string,
): { props?: { onClick?: () => void } } | undefined {
  function walk(node: unknown): { props?: { onClick?: () => void } } | undefined {
    if (!node || typeof node !== "object") return undefined;
    if (Array.isArray(node)) {
      for (const child of node) {
        const hit = walk(child);
        if (hit) return hit;
      }
      return undefined;
    }
    const element = node as {
      type?: unknown;
      props?: { "aria-label"?: string; onClick?: () => void; children?: unknown };
      children?: unknown;
    };
    if (element.type === "button") {
      const label = element.props?.["aria-label"];
      const buttonText = textFromNode(node as ReturnType<TestRenderer.ReactTestRenderer["toJSON"]>);
      if ((ariaLabel != null && label === ariaLabel) || (text != null && buttonText === text)) {
        return element as { props?: { onClick?: () => void } };
      }
    }
    return walk(element.children) ?? walk(element.props?.children);
  }
  return walk(node);
}

describe("ObservationsFeedView", () => {
  afterEach(() => {
    currentFeed = undefined;
    removeCalls.length = 0;
    // Unmount AND distinct `?page=` per test: the DataTable's SWR key is
    // fixed otherwise, and SWR dedupes an identical key within two
    // seconds — the next test would read this test's cached rows.
    activeRenderer?.unmount();
    activeRenderer = null;
    delete (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT;
  });

  // work#1775: the third category rides the feed's type filter and
  // wears its own badge style — the select offers deferred beside
  // painpoint and note, and a deferred row's badge carries the ice
  // tone (badges.ts CATEGORY_STYLES).
  test("the type filter offers deferred and the badge carries its style", async () => {
    const renderer = await flushRows(
      renderFeed(
        [
          {
            run_id: "01M6SGVZ4V1DABCDEFGH",
            seq: 1,
            category: "deferred",
            state: "untriaged",
            text: "deferred: bump the toolchain image after the release",
            recorded_at: "2026-12-11T10:38:44Z",
            linked_work_items: [],
          },
        ],
        "/observations?page=21",
      ),
    );
    const json = renderer.toJSON();
    const text = textFromNode(json);
    expect(text).toContain("deferred: bump the toolchain image after the release");
    const tree = JSON.stringify(json);
    expect(tree).toContain('"value":"deferred"');
    expect(tree).toContain("border-ice-300/50");
  });

  // denkhaus/work#1235, decision 7: the feed NEVER abbreviates run ids
  // (the old slice to 13 characters is gone).
  test("renders the full run id, never the 13-character slice", async () => {
    const renderer = await flushRows(
      renderFeed(
        [
          {
            run_id: "01M6SGVZ4V1DABCDEFGH",
            seq: 1,
            category: "painpoint",
            state: "untriaged",
            text: "something hurt",
            recorded_at: "2026-12-11T11:38:44Z",
            linked_work_items: [],
          },
        ],
        "/observations?page=1",
      ),
    );
    const json = renderer.toJSON();
    const text = textFromNode(json);
    expect(text).toContain("01M6SGVZ4V1DABCDEFGH");
    expect(text).not.toContain("…");
    // The run id links into the run's observations tab.
    expect(JSON.stringify(json)).toContain("/runs/01M6SGVZ4V1DABCDEFGH/observations");
  });

  // work#1585: the park renders in the untriaged amber family — the
  // board shows the parked state honestly (filing blocked) and the
  // record returns to the untriaged feed after the park TTL.
  test("renders a filing_blocked park in the amber family", async () => {
    const renderer = await flushRows(
      renderFeed(
        [
          {
            run_id: "01M6SGVZ4V1D",
            seq: 2,
            category: "painpoint",
            state: "filing_blocked",
            text: "filing rate-limited; parks for the TTL",
            recorded_at: "2026-12-11T11:38:44Z",
            linked_work_items: [],
          },
        ],
        "/observations?page=1",
      ),
    );
    const text = textFromNode(renderer.toJSON());
    expect(text).toContain("filing blocked");
    expect(JSON.stringify(renderer.toJSON())).toContain("border-amber/40");
  });

  // work#1372: the archive renders terminal (the muted family, like
  // closed) with its own filter option — the operator archive IS the
  // review decision, and the filings made before it stay visible
  // beside the state.
  test("renders an archived record in the muted family and offers the filter", async () => {
    const renderer = await flushRows(
      renderFeed(
        [
          {
            run_id: "01M6SGVZ4V1D",
            seq: 3,
            category: "painpoint",
            state: "archived",
            text: "the operator took this run out of circulation",
            recorded_at: "2026-12-11T11:38:44Z",
            linked_work_items: [],
          },
        ],
        "/observations?page=22",
      ),
    );
    const json = renderer.toJSON();
    const text = textFromNode(json);
    expect(text).toContain("archived");
    const tree = JSON.stringify(json);
    expect(tree).toContain("border-line text-fg-muted");
    expect(tree).toContain('"value":"archived"');
  });

  // denkhaus/work#1296: the pager's total is the server's EXACT count,
  // never the page-window estimate — a short first page over a 25-record
  // feed renders 25 items and 3 pages (the estimate showed 2 items).
  test("renders the served exact total, not a page-window estimate", async () => {
    const renderer = await flushRows(
      renderFeed(
        [
          {
            run_id: "01M6SGVZ4V1D",
            seq: 1,
            category: "note",
            state: "untriaged",
            text: "one of many",
            recorded_at: "2026-12-11T11:38:44Z",
            linked_work_items: [],
          },
          {
            run_id: "01M6SGVZ4V1E",
            seq: 1,
            category: "painpoint",
            state: "untriaged",
            text: "another of many",
            recorded_at: "2026-12-11T11:39:44Z",
            linked_work_items: [],
          },
        ],
        "/observations?page=4",
        25,
      ),
    );
    const text = textFromNode(renderer.toJSON());
    expect(text).toMatch(/25\s+item/);
    // The requested page 4 clamps to the last page of the 25-record feed.
    expect(text).toMatch(/page\s+3\s+\/\s+3/);
  });

  // denkhaus/work#1235, decision 5: absolute `dd.MM.yyyy HH:mm:ss`
  // datetimes, never relative.
  test("renders absolute datetimes with seconds", async () => {
    const before = Date.now();
    const renderer = await flushRows(
      renderFeed(
        [
          {
            run_id: "01M6SGVZ4V1D",
            seq: 1,
            category: "note",
            state: "filed",
            text: "a note",
            recorded_at: new Date("2026-12-11T10:38:44Z").toISOString(),
            linked_work_items: [],
          },
        ],
        "/observations?page=2",
      ),
    );
    const text = textFromNode(renderer.toJSON());
    // The rendered datetime is local time assembled from explicit parts;
    // assert the SHAPE (dd.dd.dddd dd:dd:dd), not the zone offset.
    expect(text).toMatch(/\d{2}\.\d{2}\.\d{4} \d{2}:\d{2}:\d{2}/);
    expect(text).not.toContain("ago");
    expect(Date.now() - before).toBeGreaterThanOrEqual(0);
  });

  // denkhaus/work#1235, decision 3: linked items anchor to the
  // server-resolved tracker URL.
  test("linked work items anchor to the server-resolved tracker URL", async () => {
    const renderer = await flushRows(
      renderFeed(
        [
          {
            run_id: "01M6SGVZ4V1D",
            seq: 2,
            category: "painpoint",
            state: "filed",
            text: "filed an item",
            recorded_at: "2026-12-11T10:38:44Z",
            linked_work_items: [
              {
                item_key: "denkhaus/work#12",
                item_state: "open",
                item_url: "https://tracker.example/issues/12",
              },
            ],
          },
        ],
        "/observations?page=3",
      ),
    );
    const json = renderer.toJSON();
    const text = textFromNode(json);
    expect(text).toContain("denkhaus/work#12");
    expect(JSON.stringify(json)).toContain("https://tracker.example/issues/12");
  });

  // denkhaus/work#1328: the stage column links each record to the
  // recording stage — the label the run timeline names (`node@visit`),
  // deep-linked into the run detail view at that stage via the
  // `/runs/:id/stages/:stageId` target the timeline rows already use.
  // A positionless record renders no stage link.
  test("the stage column links to the recording stage in the run detail view", async () => {
    const renderer = await flushRows(
      renderFeed(
        [
          {
            run_id: "01M6SGVZ4V1D",
            seq: 4,
            stage: "planner@1",
            category: "painpoint",
            state: "untriaged",
            text: "a positioned painpoint",
            recorded_at: "2026-12-11T10:38:44Z",
            linked_work_items: [],
          },
          {
            run_id: "01M6SGVZ4V1E",
            seq: 5,
            stage: null,
            category: "note",
            state: "untriaged",
            text: "a positionless note",
            recorded_at: "2026-12-11T10:39:44Z",
            linked_work_items: [],
          },
        ],
        "/observations?page=17",
      ),
    );
    const anchors = workItemAnchors(renderer.toJSON());
    const stageAnchor = anchors.find((a) => a.text === "planner@1");
    expect(stageAnchor).toBeDefined();
    // The href carries the stage id URL-encoded (the react-router route
    // decodes its :stageId param back to `planner@1` — the same shape
    // the run-observations view's stage links produce).
    expect(stageAnchor!.href).toBe("/runs/01M6SGVZ4V1D/stages/planner%401");
    expect(stageAnchor!.className).toContain("text-teal-500");
    // The positionless record keeps no stage link — the stage cell
    // renders the em dash, and no second stages deep link exists.
    expect(anchors.filter((a) => (a.href ?? "").includes("/stages/"))).toHaveLength(1);
    expect(anchors.find((a) => a.text === "a positionless note")).toBeUndefined();
  });
});

// denkhaus/work#1298: every link to a work item renders color-coded by
// its LIVE state — open amber (demands work), in_progress teal-500
// (active), merged mint (no violet token exists in the theme; the
// closest existing accent stands in), closed fg-muted (settled), null
// plain fg-3. A null state whose read FAILED (item_state_stale) keeps
// the plain color but gains a dotted underline and a tooltip naming
// the degradation — never a false color for an unresolved state.
describe("ObservationsFeedView work-item link state colors", () => {
  afterEach(() => {
    currentFeed = undefined;
    activeRenderer?.unmount();
    activeRenderer = null;
    delete (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT;
  });

  function observationWithLink(itemState: unknown, stale?: boolean) {
    return {
      run_id: "01M6SGVZ4V1D",
      seq: 7,
      category: "painpoint",
      state: "filed",
      text: "the state colors pin",
      recorded_at: "2026-12-11T10:38:44Z",
      linked_work_items: [
        {
          item_key: "denkhaus/work#21",
          item_state: itemState,
          item_state_stale: stale,
          item_url: "https://tracker.example/issues/21",
        },
      ],
    };
  }

  test("open colors the link amber", async () => {
    const renderer = await flushRows(
      renderFeed([observationWithLink("open")], "/observations?page=11"),
    );
    const anchor = anchorFor(renderer, "denkhaus/work#21");
    expect(anchor.className).toContain("text-amber");
    expect(anchor.className).not.toContain("text-teal-500");
    expect(anchor.title).toBeUndefined();
  });

  test("in_progress keeps the active teal", async () => {
    const renderer = await flushRows(
      renderFeed([observationWithLink("in_progress")], "/observations?page=12"),
    );
    const anchor = anchorFor(renderer, "denkhaus/work#21");
    expect(anchor.className).toContain("text-teal-500");
    expect(anchor.title).toBeUndefined();
  });

  test("merged colors the link the violet stand-in accent", async () => {
    const renderer = await flushRows(
      renderFeed([observationWithLink("merged")], "/observations?page=13"),
    );
    const anchor = anchorFor(renderer, "denkhaus/work#21");
    expect(anchor.className).toContain("text-mint");
    expect(anchor.className).not.toContain("text-teal-500");
    expect(anchor.title).toBeUndefined();
  });

  test("closed settles the link to the muted foreground", async () => {
    const renderer = await flushRows(
      renderFeed([observationWithLink("closed")], "/observations?page=14"),
    );
    const anchor = anchorFor(renderer, "denkhaus/work#21");
    expect(anchor.className).toContain("text-fg-muted");
    expect(anchor.className).not.toContain("text-teal-500");
    expect(anchor.title).toBeUndefined();
  });

  test("a stale null state underlines dotted and names the degradation", async () => {
    const renderer = await flushRows(
      renderFeed([observationWithLink(null, true)], "/observations?page=15"),
    );
    const anchor = anchorFor(renderer, "denkhaus/work#21");
    expect(anchor.className).toContain("text-fg-3");
    expect(anchor.className).toContain("decoration-dotted");
    expect(anchor.title).toBe("live state stale — tracker read failed");
    expect(anchor.className).not.toContain("text-teal-500");
  });

  test("a null state without staleness stays plain — no false color, no underline", async () => {
    const renderer = await flushRows(
      renderFeed([observationWithLink(null)], "/observations?page=16"),
    );
    const anchor = anchorFor(renderer, "denkhaus/work#21");
    expect(anchor.className).toContain("text-fg-3");
    expect(anchor.className).not.toContain("decoration-dotted");
    expect(anchor.title).toBeUndefined();
  });
});

// denkhaus/work#2031: the triage decision rides a ROW DRAWER on the
// feed — clicking a row expands the full block (decision, reason,
// decided clock, writing run) where one exists, the dash line where
// none does. The drawer starts closed (the remark is never in the
// table view) and no column is added.
describe("ObservationsFeedView triage decision drawer (work#2031)", () => {
  afterEach(() => {
    currentFeed = undefined;
    activeRenderer?.unmount();
    activeRenderer = null;
    delete (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT;
  });

  const DECIDED = {
    run_id: "01M6SGVZ4V1D",
    seq: 9,
    category: "painpoint",
    state: "reviewed",
    text: "the triager judged no item needed",
    recorded_at: "2026-12-07T09:00:00Z",
    linked_work_items: [],
    triage: {
      decision: "no_filing",
      reason: "the friction is the run-end hook's own noise",
      decided_at: "2026-12-07T09:05:00Z",
      by_run: "01JTRIAGER000000000000000",
    },
  };

  function dataRows(renderer: TestRenderer.ReactTestRenderer) {
    return renderer.root.findAll(
      (node) =>
        node.type === "tr" && typeof (node.props as { onClick?: unknown }).onClick === "function",
    );
  }

  test("the drawer starts closed — the reason is not in the table view — and no column was added", async () => {
    const renderer = await flushRows(renderFeed([DECIDED], "/observations?page=31"));
    const text = textFromNode(renderer.toJSON());
    expect(text).not.toContain("the friction is the run-end hook's own noise");
    // No reason column: the headers stay the seven the feed named
    // before the drawer (When, Run, Stage, Type, State, Observation,
    // Work items) — plus the remove action's icon column
    // (denkhaus/work#1550), which carries no header text.
    const headers = renderer.root.findAll((node) => node.type === "th");
    expect(headers).toHaveLength(8);
    expect(text).not.toContain("Reason");
  });

  test("expanding the row shows decision, reason, decided clock and writing run", async () => {
    const renderer = await flushRows(renderFeed([DECIDED], "/observations?page=32"));
    const row = dataRows(renderer)[0]!;
    await TestRenderer.act(async () => {
      (row.props as { onClick: (event: unknown) => void }).onClick({ target: {} });
    });
    const text = textFromNode(renderer.toJSON());
    expect(text).toContain("no_filing");
    expect(text).toContain("the friction is the run-end hook's own noise");
    expect(text).toContain("01JTRIAGER000000000000000");
    // The decided clock renders absolute with seconds (the #1235 rule).
    expect(text).toMatch(/\d{2}\.\d{2}\.\d{4} \d{2}:\d{2}:\d{2}/);
  });

  test("a record without a decision reads the dash line in the drawer", async () => {
    const renderer = await flushRows(
      renderFeed(
        [
          {
            run_id: "01M6SGVZ4V1E",
            seq: 10,
            category: "painpoint",
            state: "untriaged",
            text: "fresh painpoint",
            recorded_at: "2026-12-07T09:00:00Z",
            linked_work_items: [],
            triage: { decision: null, reason: null, decided_at: null, by_run: null },
          },
        ],
        "/observations?page=33",
      ),
    );
    const row = dataRows(renderer)[0]!;
    await TestRenderer.act(async () => {
      (row.props as { onClick: (event: unknown) => void }).onClick({ target: {} });
    });
    expect(textFromNode(renderer.toJSON())).toContain("No triage decision recorded.");
  });
});

// denkhaus/work#2057: the decision bar — a feed row whose triage
// decision exists carries the visible orange vertical bar at the left
// row edge; a row without one carries the same-width border
// transparent. Binary: the bar names only the decision's existence,
// never its kind (per-kind coloring is deliberately deferred). The
// bar is purely visual — the drawer contract is untouched.
describe("ObservationsFeedView decision bar (work#2057)", () => {
  afterEach(() => {
    currentFeed = undefined;
    activeRenderer?.unmount();
    activeRenderer = null;
    delete (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT;
  });

  function rowWithTriage(triage: unknown) {
    return {
      run_id: "01M6SGVZ4V1D",
      seq: 11,
      category: "painpoint",
      state: "reviewed",
      text: "the bar marks the decision",
      recorded_at: "2026-12-07T09:00:00Z",
      linked_work_items: [],
      triage,
    };
  }

  test("a decided row carries the orange left-edge bar", async () => {
    const renderer = await flushRows(
      renderFeed(
        [
          rowWithTriage({
            decision: "no_filing",
            reason: "own noise",
            decided_at: "2026-12-07T09:05:00Z",
            by_run: "01JTRIAGER000000000000000",
          }),
        ],
        "/observations?page=34",
      ),
    );
    const rows = renderer.root.findAll(
      (node) =>
        node.type === "tr" &&
        String((node.props as { className?: string }).className ?? "").includes("align-top"),
    );
    expect(rows).toHaveLength(1);
    const className = String((rows[0]!.props as { className?: string }).className);
    expect(className).toContain("border-l-[3px]");
    expect(className).toContain("border-l-orange-500");
    expect(className).not.toContain("border-l-transparent");
  });

  test("a row without a decision carries no orange — the equal transparent border keeps the columns aligned", async () => {
    const renderer = await flushRows(
      renderFeed(
        [rowWithTriage({ decision: null, reason: null, decided_at: null, by_run: null })],
        "/observations?page=35",
      ),
    );
    const rows = renderer.root.findAll(
      (node) =>
        node.type === "tr" &&
        String((node.props as { className?: string }).className ?? "").includes("align-top"),
    );
    expect(rows).toHaveLength(1);
    const className = String((rows[0]!.props as { className?: string }).className);
    expect(className).toContain("border-l-[3px]");
    expect(className).toContain("border-l-transparent");
    expect(className).not.toContain("border-l-orange-500");
  });

  /// The per-row remove action (denkhaus/work#1550): every row carries
  /// a trash icon that only ARMS an explicit confirmation — the delete
  /// fires on the dialog's confirm alone, carries the row's (run id,
  /// seq) identity, and the row disappears once the feed revalidates.
  test("the remove action deletes a record only after the confirmation", async () => {
    const renderer = await flushRows(
      renderFeed(
        [
          {
            run_id: "01M6SGVZ4V1D",
            seq: 2,
            category: "note",
            state: "none",
            text: "noise to clear",
            recorded_at: "2026-12-11T10:38:44Z",
            linked_work_items: [],
          },
          {
            run_id: "01M6SGVZ4V1D",
            seq: 3,
            category: "painpoint",
            state: "untriaged",
            text: "signal to keep",
            recorded_at: "2026-12-11T10:39:44Z",
            linked_work_items: [],
          },
        ],
        "/observations?page=41",
        2,
      ),
    );

    // The trash icon is the row's remove control, labeled by the
    // record's identity.
    function buttons(node: unknown): Array<{ label?: string; text: string }> {
      const found: Array<{ label?: string; text: string }> = [];
      function walk(node: unknown): void {
        if (!node || typeof node !== "object") return;
        if (Array.isArray(node)) {
          for (const child of node) walk(child);
          return;
        }
        const element = node as {
          type?: unknown;
          props?: { "aria-label"?: string };
          children?: unknown;
        };
        if (element.type === "button") {
          found.push({
            label: element.props?.["aria-label"],
            text: textFromNode(node as ReturnType<TestRenderer.ReactTestRenderer["toJSON"]>),
          });
        }
        walk(element.children);
      }
      walk(node);
      return found;
    }
    const trash = buttons(renderer.toJSON()).find(
      (button) => button.label === "Remove observation 01M6SGVZ4V1D 2",
    );
    expect(trash).toBeDefined();

    // Clicking the icon arms the confirmation dialog — nothing is
    // deleted yet.
    const json = renderer.toJSON();
    expect(textFromNode(json)).not.toContain("Remove observation record?");
    const trashNode = findButtonNode(renderer.toJSON(), "Remove observation 01M6SGVZ4V1D 2");
    await TestRenderer.act(async () => {
      trashNode?.props?.onClick?.();
    });
    expect(textFromNode(renderer.toJSON())).toContain("Remove observation record?");
    expect(removeCalls).toHaveLength(0);

    // The confirm fires the delete with the row's identity; the row
    // disappears once the feed revalidates against the served state.
    const confirm = findButtonNode(renderer.toJSON(), undefined, "Remove record");
    expect(confirm).toBeDefined();
    await TestRenderer.act(async () => {
      confirm?.props?.onClick?.();
    });
    expect(removeCalls).toEqual([{ runId: "01M6SGVZ4V1D", seq: 2 }]);
    await flushRows(renderer);
    const text = textFromNode(renderer.toJSON());
    expect(text).not.toContain("noise to clear");
    expect(text).toContain("signal to keep");
  });
});
