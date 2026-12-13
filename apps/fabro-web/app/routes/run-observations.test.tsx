import { afterEach, describe, expect, mock, test } from "bun:test";
import TestRenderer from "react-test-renderer";
import { createMemoryRouter, RouterProvider } from "react-router";

import type { RunObservationList } from "@qltysh/fabro-api-client";

let currentObservations: RunObservationList | undefined;
let currentLoading = false;
let currentError: unknown = undefined;

// Partial-mock: bun's mock.module is process-wide (restore does not
// undo it) — spread the REAL module so every export stays available
// to later files in the same run; override only what this test needs.
const realQueries = await import("../lib/queries");
mock.module("../lib/queries", () => ({
  ...realQueries,
  useRunObservations: () => ({
    data: currentObservations,
    isLoading: currentLoading,
    error: currentError,
  }),
}));

const { default: RunObservationsRoute } = await import("./run-observations");

function renderObservations(observations: unknown[]): TestRenderer.ReactTestRenderer {
  currentObservations = { observations } as RunObservationList;
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

  const router = createMemoryRouter(
    [
      { path: "/runs/:id/observations", element: <RunObservationsRoute /> },
      { path: "/runs/:id/stages/:stageId", element: <div>stage view</div> },
    ],
    { initialEntries: ["/runs/run_1/observations"] },
  );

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

function anchorFor(
  renderer: TestRenderer.ReactTestRenderer,
  key: string,
): { className?: string; title?: string; text: string } {
  const anchor = workItemAnchors(renderer.toJSON()).find((a) => a.text === key);
  expect(anchor).toBeDefined();
  return anchor!;
}

describe("RunObservations", () => {
  afterEach(() => {
    currentObservations = undefined;
    currentLoading = false;
    currentError = undefined;
    delete (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT;
  });

  test("renders an empty state when the run recorded nothing", () => {
    const renderer = renderObservations([]);
    const text = textFromNode(renderer.toJSON());
    expect(text).toContain("No observations");
  });

  test("renders stage, type, triage state, data, and the linked work item per record", () => {
    const renderer = renderObservations([
      {
        seq: 1,
        category: "painpoint",
        text: "the gate re-ran a cold cache",
        execution: 3,
        firing: 1,
        recorded_at: "2026-11-08T00:00:00Z",
        stage: "reviewer@3",
        linked_work_items: [{ item_key: "denkhaus/work#9", item_state: "in_progress" }],
      },
      {
        seq: 2,
        category: "note",
        text: "nothing durable to record",
        execution: 9,
        firing: 4,
        recorded_at: "2026-11-08T00:01:00Z",
        stage: null,
        linked_work_items: [],
      },
    ]);
    const json = renderer.toJSON();
    const text = textFromNode(json);
    expect(text).toContain("Stage");
    expect(text).toContain("Type");
    expect(text).toContain("State");
    expect(text).toContain("reviewer@3");
    expect(text).toContain("the gate re-ran a cold cache");
    expect(text).toContain("denkhaus/work#9");
    expect(text).toContain("in progress");
    // The triage badge of a linked, in-progress painpoint (the badge
    // renders uppercase through CSS; the text content stays lowercase).
    expect(text).toContain("in progress");
    // User decision 2026-11-10: the dropdown filters default to
    // type=all + status=all — everything visible, the note included.
    expect(text).toMatch(/2\s+of\s+2\s+observations/);
    expect(text).toContain("type: all");
    expect(text).toContain("status: all");
    // The stage cell links into the run's stage view.
    const stageLink = JSON.stringify(json).includes("/stages/reviewer%403");
    expect(stageLink).toBe(true);
  });

  test("everything stays visible under the all/all defaults", () => {
    const renderer = renderObservations([
      {
        seq: 1,
        category: "painpoint",
        text: "untriaged painpoint",
        execution: 1,
        firing: 1,
        recorded_at: "2026-11-08T00:00:00Z",
        stage: null,
        linked_work_items: [],
      },
      {
        seq: 2,
        category: "painpoint",
        text: "closed painpoint",
        execution: 2,
        firing: 1,
        recorded_at: "2026-11-08T00:01:00Z",
        stage: null,
        linked_work_items: [{ item_key: "denkhaus/work#9", item_state: "closed" }],
      },
      {
        seq: 3,
        category: "note",
        text: "plain note",
        execution: 3,
        firing: 1,
        recorded_at: "2026-11-08T00:02:00Z",
        stage: null,
        linked_work_items: [],
      },
    ]);
    const text = textFromNode(renderer.toJSON());
    // User decision 2026-11-10: the filters narrow, they never surprise —
    // untriaged, closed, and notes all render until a filter is chosen.
    expect(text).toContain("untriaged painpoint");
    expect(text).toContain("closed painpoint");
    expect(text).toContain("plain note");
    expect(text).toMatch(/3\s+of\s+3\s+observations/);
  });

  // work#1775: the third category renders on the run tab — the badge
  // carries the deferred category, and the type filter offers it.
  test("a deferred observation renders its badge and the filter offers the category", () => {
    const renderer = renderObservations([
      {
        seq: 1,
        category: "deferred",
        text: "deferred: bump the toolchain image after the release",
        execution: 1,
        firing: 1,
        recorded_at: "2026-11-28T09:00:00Z",
        stage: null,
        linked_work_items: [],
      },
    ]);
    const json = renderer.toJSON();
    const text = textFromNode(json);
    expect(text).toContain("deferred: bump the toolchain image after the release");
    expect(text).toContain("type: deferred");
    expect(JSON.stringify(json)).toContain("border-ice-300/50");
  });

  // denkhaus/work#1235: the tracker URL resolves server-side — the
  // linked key anchors to the tracker, never a client-built forge URL;
  // a null URL keeps plain text.
  test("linked items anchor to the server-resolved tracker URL", () => {
    function keysInsideAnchors(node: unknown, insideAnchor: boolean, found: Set<string>): void {
      if (typeof node === "string") {
        if (insideAnchor) found.add(node);
        return;
      }
      if (!node || typeof node !== "object") return;
      if (Array.isArray(node)) {
        for (const child of node) keysInsideAnchors(child, insideAnchor, found);
        return;
      }
      const element = node as {
        type?: string;
        props?: { href?: string };
        children?: unknown;
      };
      const isAnchor = insideAnchor || element.type === "a";
      const href = element.props?.href;
      if (isAnchor && typeof href === "string") found.add(href);
      keysInsideAnchors(element.children, isAnchor, found);
    }

    const renderer = renderObservations([
      {
        seq: 1,
        category: "painpoint",
        text: "linked twice",
        execution: 1,
        firing: 1,
        recorded_at: "2026-11-08T00:00:00Z",
        stage: null,
        linked_work_items: [
          {
            item_key: "denkhaus/work#12",
            item_state: "open",
            item_url: "https://tracker.example/issues/12",
          },
          { item_key: "denkhaus/work#13", item_state: null, item_url: null },
        ],
      },
    ]);
    const json = renderer.toJSON();
    const text = textFromNode(json);
    expect(text).toContain("denkhaus/work#12");
    expect(text).toContain("denkhaus/work#13");
    const anchored = new Set<string>();
    keysInsideAnchors(json, false, anchored);
    expect(anchored.has("https://tracker.example/issues/12")).toBe(true);
    expect(anchored.has("denkhaus/work#12")).toBe(true);
    expect(anchored.has("denkhaus/work#13")).toBe(false);
  });
});

// denkhaus/work#1298: the run tab's linked items color by their LIVE
// state (the same palette the global feed and the work view share) —
// open amber, in_progress teal-500, merged mint (the violet stand-in),
// closed fg-muted, null plain fg-3; a stale null state (the tracker
// read failed) adds a dotted underline and the degradation tooltip.
describe("RunObservations work-item link state colors", () => {
  afterEach(() => {
    currentObservations = undefined;
    currentLoading = false;
    currentError = undefined;
    delete (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT;
  });

  function observationWithLink(itemState: unknown, stale?: boolean) {
    return {
      seq: 5,
      category: "painpoint",
      text: "the state colors pin",
      execution: 1,
      firing: 1,
      recorded_at: "2026-11-08T00:00:00Z",
      stage: null,
      linked_work_items: [
        {
          item_key: "denkhaus/work#31",
          item_state: itemState,
          item_state_stale: stale,
          item_url: "https://tracker.example/issues/31",
        },
      ],
    };
  }

  test("open colors the link amber", () => {
    const renderer = renderObservations([observationWithLink("open")]);
    const anchor = anchorFor(renderer, "denkhaus/work#31");
    expect(anchor.className).toContain("text-amber");
    expect(anchor.className).not.toContain("text-teal-500");
    expect(anchor.title).toBeUndefined();
  });

  test("in_progress keeps the active teal", () => {
    const renderer = renderObservations([observationWithLink("in_progress")]);
    const anchor = anchorFor(renderer, "denkhaus/work#31");
    expect(anchor.className).toContain("text-teal-500");
    expect(anchor.title).toBeUndefined();
  });

  test("merged colors the link the violet stand-in accent", () => {
    const renderer = renderObservations([observationWithLink("merged")]);
    const anchor = anchorFor(renderer, "denkhaus/work#31");
    expect(anchor.className).toContain("text-mint");
    expect(anchor.className).not.toContain("text-teal-500");
    expect(anchor.title).toBeUndefined();
  });

  test("closed settles the link to the muted foreground", () => {
    const renderer = renderObservations([observationWithLink("closed")]);
    const anchor = anchorFor(renderer, "denkhaus/work#31");
    expect(anchor.className).toContain("text-fg-muted");
    expect(anchor.className).not.toContain("text-teal-500");
    expect(anchor.title).toBeUndefined();
  });

  test("a stale null state underlines dotted and names the degradation", () => {
    const renderer = renderObservations([observationWithLink(null, true)]);
    const anchor = anchorFor(renderer, "denkhaus/work#31");
    expect(anchor.className).toContain("text-fg-3");
    expect(anchor.className).toContain("decoration-dotted");
    expect(anchor.title).toBe("live state stale — tracker read failed");
    expect(anchor.className).not.toContain("text-teal-500");
  });

  test("a null state without staleness stays plain — no false color, no underline", () => {
    const renderer = renderObservations([observationWithLink(null)]);
    const anchor = anchorFor(renderer, "denkhaus/work#31");
    expect(anchor.className).toContain("text-fg-3");
    expect(anchor.className).not.toContain("decoration-dotted");
    expect(anchor.title).toBeUndefined();
  });
});

// denkhaus/work#1344: the run observations tab shows the shared busy
// skeleton (the DataTable's own visual) while its rows fetch, and an
// error renders its own visible state — never a stuck skeleton.
describe("RunObservations busy and error states (denkhaus/work#1344)", () => {
  afterEach(() => {
    currentObservations = undefined;
    currentLoading = false;
    currentError = undefined;
    delete (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT;
  });

  test("an in-flight fetch renders skeleton rows on an aria-busy table, not the empty state", () => {
    currentLoading = true;
    currentObservations = undefined;
    const renderer = renderObservations([]);
    const json = renderer.toJSON();
    const jsonText = JSON.stringify(json);
    expect(jsonText).toContain("animate-pulse");
    expect(textFromNode(json)).not.toContain("No observations");
    expect(textFromNode(json)).toContain("Stage");
    const tables = renderer.root.findAll((node) => node.type === "table");
    expect(tables).toHaveLength(1);
    expect((tables[0]!.props as Record<string, unknown>)["aria-busy"]).toBe(true);
  });

  test("a failed fetch renders its own error state, not a stuck skeleton", () => {
    currentError = new Error("the feed exploded");
    currentObservations = undefined;
    const renderer = renderObservations([]);
    const jsonText = JSON.stringify(renderer.toJSON());
    const text = textFromNode(renderer.toJSON());
    expect(text).toContain("Observations failed to load");
    expect(text).toContain("the feed exploded");
    expect(jsonText).not.toContain("animate-pulse");
  });
});

// denkhaus/work#2031: the run tab renders the SERVER's derived state —
// a decided-and-linkless record reads `reviewed` (the retired
// client-side links-only guess rendered it untriaged, the drift this
// slice fixes), `filing_blocked` is supported — and the row drawer
// carries the triage block (decision, reason, decided clock, writing
// run) where one exists, the dash line where none does. The remark
// never rides a table column.
describe("RunObservations server-derived state and triage drawer (work#2031)", () => {
  afterEach(() => {
    currentObservations = undefined;
    currentLoading = false;
    currentError = undefined;
    delete (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT;
  });

  function instanceText(node: TestRenderer.ReactTestInstance | string): string {
    if (typeof node === "string") return node;
    return node.children
      .map((child) => (typeof child === "string" ? child : instanceText(child)))
      .join("");
  }

  /// The state badges (rounded-full spans): the triage state and the
  /// category wear one each; the filter options are not spans.
  function badgeTexts(renderer: TestRenderer.ReactTestRenderer): string[] {
    return renderer.root
      .findAll(
        (node) =>
          node.type === "span" &&
          String((node.props as { className?: string }).className ?? "").includes("rounded-full"),
      )
      .map(instanceText);
  }

  function dataRows(renderer: TestRenderer.ReactTestRenderer) {
    return renderer.root.findAll(
      (node) =>
        node.type === "tr" && typeof (node.props as { onClick?: unknown }).onClick === "function",
    );
  }

  function reviewedObservation() {
    return {
      seq: 1,
      category: "painpoint",
      text: "the triager judged no item needed",
      execution: 1,
      firing: 1,
      recorded_at: "2026-12-07T09:00:00Z",
      stage: null,
      linked_work_items: [],
      state: "reviewed",
      triage: {
        decision: "no_filing",
        reason: "the friction is the run-end hook's own noise",
        decided_at: "2026-12-07T09:05:00Z",
        by_run: "01JTRIAGER000000000000000",
      },
    };
  }

  test("a reviewed record renders the server-derived reviewed badge, never untriaged", () => {
    const renderer = renderObservations([reviewedObservation()]);
    const badges = badgeTexts(renderer);
    expect(badges).toContain("reviewed");
    expect(badges).not.toContain("untriaged");
    // The drawer starts closed: the reason is NOT on the table — it
    // never rides a column.
    expect(textFromNode(renderer.toJSON())).not.toContain(
      "the friction is the run-end hook's own noise",
    );
  });

  test("expanding the row shows the full triage block; collapsing hides it", () => {
    const renderer = renderObservations([reviewedObservation()]);
    const row = dataRows(renderer)[0]!;
    TestRenderer.act(() => {
      (row.props as { onClick: (event: unknown) => void }).onClick({ target: {} });
    });
    const text = textFromNode(renderer.toJSON());
    expect(text).toContain("no_filing");
    expect(text).toContain("the friction is the run-end hook's own noise");
    expect(text).toContain("01JTRIAGER000000000000000");
    // The decided clock renders absolute with seconds (the #1235 rule).
    expect(text).toMatch(/\d{2}\.\d{2}\.\d{4} \d{2}:\d{2}:\d{2}/);
    // A second click collapses the drawer.
    TestRenderer.act(() => {
      (row.props as { onClick: (event: unknown) => void }).onClick({ target: {} });
    });
    expect(textFromNode(renderer.toJSON())).not.toContain(
      "the friction is the run-end hook's own noise",
    );
  });

  test("a record without a decision reads the dash line in the drawer", () => {
    const renderer = renderObservations([
      {
        seq: 2,
        category: "painpoint",
        text: "fresh painpoint",
        execution: 1,
        firing: 1,
        recorded_at: "2026-12-07T09:00:00Z",
        stage: null,
        linked_work_items: [],
        state: "untriaged",
        triage: { decision: null, reason: null, decided_at: null, by_run: null },
      },
    ]);
    const row = dataRows(renderer)[0]!;
    TestRenderer.act(() => {
      (row.props as { onClick: (event: unknown) => void }).onClick({ target: {} });
    });
    expect(textFromNode(renderer.toJSON())).toContain("No triage decision recorded.");
  });

  test("a click on a link inside the row never toggles the drawer", () => {
    const renderer = renderObservations([
      {
        seq: 3,
        category: "painpoint",
        text: "filed painpoint",
        execution: 1,
        firing: 1,
        recorded_at: "2026-12-07T09:00:00Z",
        stage: null,
        linked_work_items: [
          {
            item_key: "denkhaus/work#9",
            item_state: "open",
            item_url: "https://tracker.example/issues/9",
          },
        ],
        state: "filed",
        triage: { decision: null, reason: null, decided_at: null, by_run: null },
      },
    ]);
    const row = dataRows(renderer)[0]!;
    // The guard walks event.target.closest — a target inside an anchor
    // bails before the expansion state moves.
    const target = { closest: () => true };
    TestRenderer.act(() => {
      (row.props as { onClick: (event: unknown) => void }).onClick({ target });
    });
    expect(textFromNode(renderer.toJSON())).not.toContain("No triage decision recorded.");
  });

  test("the filing_blocked park badge is supported", () => {
    const renderer = renderObservations([
      {
        seq: 4,
        category: "painpoint",
        text: "the filing write failed; the record parks",
        execution: 1,
        firing: 1,
        recorded_at: "2026-12-07T09:00:00Z",
        stage: null,
        linked_work_items: [],
        state: "filing_blocked",
        triage: {
          decision: "filing_blocked",
          reason: "GitHub filing rate-limited (403); the record parks for the TTL",
          decided_at: "2026-12-07T09:05:00Z",
          by_run: "01JTRIAGER000000000000000",
        },
      },
    ]);
    expect(badgeTexts(renderer)).toContain("filing blocked");
  });

  // denkhaus/work#1927: the archive dimension on the run tab — an
  // archived run's records read the server's terminal `archived` state
  // (the same read-time archive overlay the global feed applies,
  // work#1372), so the two surfaces agree: the badge wears the muted
  // family the feed's archived record wears, and the status filter
  // offers the state.
  test("an archived run's record renders the terminal archived badge, consistent with the global feed", () => {
    const renderer = renderObservations([
      {
        seq: 5,
        category: "painpoint",
        text: "the operator took this run out of circulation",
        execution: 1,
        firing: 1,
        recorded_at: "2026-12-11T11:38:44Z",
        stage: null,
        linked_work_items: [],
        state: "archived",
        triage: { decision: null, reason: null, decided_at: null, by_run: null },
      },
    ]);
    const badges = badgeTexts(renderer);
    expect(badges).toContain("archived");
    // The same muted family the global feed's archived record wears
    // (observations.tsx TRIAGE_STYLE, work#1372).
    const tree = JSON.stringify(renderer.toJSON());
    expect(tree).toContain("border-line text-fg-muted");
    expect(textFromNode(renderer.toJSON())).toContain("status: archived");
  });
});

// denkhaus/work#2057: the decision bar on the run tab — a record whose
// triage decision exists carries the visible orange vertical bar at
// the left row edge; a record without one carries the same-width
// border transparent. Binary existence, never the kind (per-kind
// coloring is deliberately deferred), and the bar is purely visual —
// the drawer's click contract stays intact.
describe("RunObservations decision bar (work#2057)", () => {
  afterEach(() => {
    currentObservations = undefined;
    currentLoading = false;
    currentError = undefined;
    delete (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT;
  });

  function barRows(renderer: TestRenderer.ReactTestRenderer) {
    return renderer.root
      .findAll((node) => node.type === "tr")
      .filter((node) =>
        String((node.props as { className?: string }).className ?? "").includes("border-l-[3px]"),
      );
  }

  test("a decided record's row carries the orange bar, an undecided one the equal transparent border", () => {
    const renderer = renderObservations([
      {
        seq: 1,
        category: "painpoint",
        text: "decided here",
        execution: 1,
        firing: 1,
        recorded_at: "2026-12-07T09:00:00Z",
        stage: null,
        linked_work_items: [],
        state: "reviewed",
        triage: {
          decision: "no_filing",
          reason: "own noise",
          decided_at: "2026-12-07T09:05:00Z",
          by_run: "01JTRIAGER000000000000000",
        },
      },
      {
        seq: 2,
        category: "painpoint",
        text: "undecided here",
        execution: 1,
        firing: 1,
        recorded_at: "2026-12-07T09:01:00Z",
        stage: null,
        linked_work_items: [],
        state: "untriaged",
        triage: { decision: null, reason: null, decided_at: null, by_run: null },
      },
    ]);
    const rows = barRows(renderer);
    expect(rows).toHaveLength(2);
    const classOf = (node: TestRenderer.ReactTestInstance) =>
      String((node.props as { className?: string }).className);
    expect(classOf(rows[0]!)).toContain("border-l-orange-500");
    expect(classOf(rows[0]!)).not.toContain("border-l-transparent");
    expect(classOf(rows[1]!)).toContain("border-l-transparent");
    expect(classOf(rows[1]!)).not.toContain("border-l-orange-500");
  });

  test("the bar never breaks the drawer — clicking the decided row still expands the triage block", () => {
    const renderer = renderObservations([
      {
        seq: 1,
        category: "painpoint",
        text: "the bar rides the expandable row",
        execution: 1,
        firing: 1,
        recorded_at: "2026-12-07T09:00:00Z",
        stage: null,
        linked_work_items: [],
        state: "reviewed",
        triage: {
          decision: "no_filing",
          reason: "own noise",
          decided_at: "2026-12-07T09:05:00Z",
          by_run: "01JTRIAGER000000000000000",
        },
      },
    ]);
    const row = barRows(renderer)[0]!;
    TestRenderer.act(() => {
      (row.props as { onClick: (event: unknown) => void }).onClick({ target: {} });
    });
    const text = textFromNode(renderer.toJSON());
    expect(text).toContain("no_filing");
    expect(text).toContain("own noise");
  });
});
