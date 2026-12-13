import { afterEach, describe, expect, mock, test } from "bun:test";
import TestRenderer from "react-test-renderer";
import { MemoryRouter, useLocation } from "react-router";

const fetchCalls: Array<{
  page: number;
  limit: number;
  sort: string | null;
  filters: Record<string, string>;
}> = [];

mock.module("swr", () => ({
  default: (_key: unknown, fetcher: () => Promise<unknown>) => {
    // The real hook invokes the fetcher; the fake does too (the test
    // fetcher records its arguments synchronously before resolving).
    void fetcher();
    return { data: currentData, isLoading: currentLoading, error: undefined };
  },
}));

let currentData:
  | {
      rows: Array<{ id: string; key: string; title: string }>;
      total: number;
      note?: React.ReactNode;
    }
  | undefined;
let currentLoading = false;

const { DataTable } = await import("./data-table");

function renderTable(initialEntry = "/") {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  let renderer: TestRenderer.ReactTestRenderer | undefined;
  TestRenderer.act(() => {
    renderer = TestRenderer.create(
      <MemoryRouter initialEntries={[initialEntry]}>
        <DataTable
          swrKey="test"
          columns={[
            { id: "key", header: "Key", cell: (row) => row.key, sortKey: "key" },
            { id: "title", header: "Title", cell: (row) => row.title },
          ]}
          filters={[{ key: "lane", label: "Lane", kind: "text" }]}
          fetcher={async (args) => {
            fetchCalls.push(args);
            return currentData ?? { rows: [], total: 0 };
          }}
          emptyLabel="Nothing here."
        />
      </MemoryRouter>,
    );
  });
  return renderer!;
}

function textOf(renderer: TestRenderer.ReactTestRenderer): string {
  const walk = (
    node:
      | TestRenderer.ReactTestRendererJSON
      | null
      | Array<TestRenderer.ReactTestRendererJSON | null>
      | string,
  ): string => {
    if (node == null) return "";
    if (typeof node === "string") return node;
    if (Array.isArray(node)) return node.map(walk).join(" ");
    return (node.children ?? []).map(walk).join(" ");
  };
  return walk(renderer.toJSON());
}

/**
 * Every rendered anchor with its href and its OWN text (direct string
 * children — anchors in the pager never nest). Lets a test tell the
 * jump links apart from the numbered window: the first/last links are
 * the ones whose text reads "first"/"last".
 */
function anchorsOf(
  renderer: TestRenderer.ReactTestRenderer,
): Array<{ href: string; text: string }> {
  const walk = (
    node:
      | TestRenderer.ReactTestRendererJSON
      | null
      | Array<TestRenderer.ReactTestRendererJSON | null>
      | string,
  ): Array<{ href: string; text: string }> => {
    if (node == null) return [];
    if (typeof node === "string") return [];
    if (Array.isArray(node)) return node.flatMap(walk);
    const text = (node.children ?? [])
      .filter((child): child is string => typeof child === "string")
      .join(" ")
      .trim();
    const own = node.type === "a" ? [{ href: String(node.props.href ?? ""), text }] : [];
    return [...own, ...(node.children ?? []).flatMap(walk)];
  };
  return walk(renderer.toJSON());
}

describe("DataTable (denkhaus/work#1201)", () => {
  afterEach(() => {
    fetchCalls.length = 0;
    currentData = undefined;
    currentLoading = false;
  });

  test("renders rows and pages with the default items-per-page of 10", async () => {
    currentData = {
      rows: [{ id: "1", key: "denkhaus/work#1", title: "one" }],
      total: 23,
    };
    const renderer = renderTable();
    const text = textOf(renderer);
    expect(text).toContain("denkhaus/work#1");
    expect(text).toMatch(/23\s+item/);
    expect(text).toMatch(/page\s+1\s+\/\s+3/);
    expect(fetchCalls.at(-1)?.limit).toBe(10);
  });

  test("URL params drive page, limit and sort through the fetcher", async () => {
    currentData = { rows: [], total: 0 };
    renderTable("/?page=2&limit=25&sort=-key");
    const last = fetchCalls.at(-1)!;
    expect(last.page).toBe(2);
    expect(last.limit).toBe(25);
    expect(last.sort).toBe("-key");
  });

  test("renders the empty state and names filters when they excluded everything", async () => {
    currentData = { rows: [], total: 0 };
    const plain = renderTable();
    expect(textOf(plain)).toContain("Nothing here.");
    const filtered = renderTable("/?lane=loop");
    expect(textOf(filtered)).toContain("No items match the filters.");
  });

  test("a sortKey column renders the sort button and the active direction marker", async () => {
    currentData = { rows: [{ id: "1", key: "k", title: "t" }], total: 1 };
    const ascending = renderTable("/?sort=key");
    expect(JSON.stringify(ascending.toJSON())).toContain("▲");
    const descending = renderTable("/?sort=-key");
    expect(JSON.stringify(descending.toJSON())).toContain("▼");
  });

  // denkhaus/work#1296: the pager's total and page window come from the
  // fetcher's SERVED total and stay STABLE across a full walk to the
  // last page — no number appears mid-walk that was not there on load
  // (the estimate defect: every visited full page grew the count).
  test("keeps the served total and page count stable across a full walk", async () => {
    const rowsOf = (page: number) =>
      Array.from({ length: 10 }, (_, index) => {
        const n = (page - 1) * 10 + index + 1;
        return { id: `row-${n}`, key: `k${n}`, title: `row ${n}` };
      });
    const walk: Array<{ page: number; rows: Array<{ id: string; key: string; title: string }> }> = [
      { page: 1, rows: rowsOf(1) },
      { page: 2, rows: rowsOf(2) },
      { page: 3, rows: rowsOf(3).slice(0, 5) },
    ];
    for (const step of walk) {
      currentData = { rows: step.rows, total: 25 };
      const renderer = renderTable(`/?page=${step.page}`);
      const text = textOf(renderer);
      expect(text).toMatch(/25\s+item/);
      expect(text).toMatch(new RegExp(`page\\s+${step.page}\\s+/\\s+3`));
    }
  });
});

// denkhaus/work#1767: the data-table pager carries first/last jump
// links beside prev/next, matching the runs list pager's semantics —
// first targets page 1, last targets the last page, and both hide on
// their boundary exactly like prev/next do.
describe("DataTable pager first/last (denkhaus/work#1767)", () => {
  afterEach(() => {
    fetchCalls.length = 0;
    currentData = undefined;
    currentLoading = false;
  });

  test("renders first/last links that jump to page 1 and the last page", async () => {
    currentData = { rows: [], total: 25 };
    const anchors = anchorsOf(renderTable("/?page=2"));
    const first = anchors.find((anchor) => anchor.text === "first");
    const last = anchors.find((anchor) => anchor.text === "last");
    expect(first?.href).toContain("page=1");
    expect(last?.href).toContain("page=3");
  });

  test("first/last keep the other URL params intact", async () => {
    currentData = { rows: [], total: 75 };
    const anchors = anchorsOf(renderTable("/?page=2&limit=25&sort=-key&lane=loop"));
    const first = anchors.find((anchor) => anchor.text === "first");
    const last = anchors.find((anchor) => anchor.text === "last");
    for (const anchor of [first, last]) {
      expect(anchor?.href).toContain("limit=25");
      expect(anchor?.href).toContain("sort=-key");
      expect(anchor?.href).toContain("lane=loop");
    }
    expect(first?.href).toContain("page=1");
    expect(last?.href).toContain("page=3");
  });

  test("first and prev are absent on page 1 while last remains", async () => {
    currentData = { rows: [], total: 25 };
    const anchors = anchorsOf(renderTable("/?page=1"));
    expect(anchors.find((anchor) => anchor.text === "first")).toBeUndefined();
    expect(anchors.find((anchor) => anchor.text === "prev")).toBeUndefined();
    expect(anchors.find((anchor) => anchor.text === "last")?.href).toContain("page=3");
  });

  test("last and next are absent on the last page while first remains", async () => {
    currentData = { rows: [], total: 25 };
    const anchors = anchorsOf(renderTable("/?page=3"));
    expect(anchors.find((anchor) => anchor.text === "last")).toBeUndefined();
    expect(anchors.find((anchor) => anchor.text === "next")).toBeUndefined();
    expect(anchors.find((anchor) => anchor.text === "first")?.href).toContain("page=1");
  });
});

// denkhaus/work#1853: the control is server-sort only. Rows render as
// served under a sort — never re-ordered in the browser (the page-only
// sort of denkhaus/work#1852 left with the server-side `filed` sort) —
// and a fetcher's `note` line renders in the header beside the count.
describe("DataTable server sort and note (denkhaus/work#1853)", () => {
  afterEach(() => {
    fetchCalls.length = 0;
    currentData = undefined;
    currentLoading = false;
  });

  type Row = { id: string; key: string; title: string; filed: number | null };

  function renderFiledTable(initialEntry: string) {
    (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
    let renderer: TestRenderer.ReactTestRenderer | undefined;
    TestRenderer.act(() => {
      renderer = TestRenderer.create(
        <MemoryRouter initialEntries={[initialEntry]}>
          <DataTable<Row>
            swrKey="filed-test"
            columns={[
              { id: "filed", header: "Filed", cell: (row) => String(row.filed), sortKey: "filed" },
              { id: "title", header: "Title", cell: (row) => row.title },
            ]}
            filters={[]}
            fetcher={async (args) => {
              fetchCalls.push(args);
              return currentData ?? { rows: [], total: 0 };
            }}
            emptyLabel="Nothing here."
          />
        </MemoryRouter>,
      );
    });
    return renderer!;
  }

  const row = (n: number, filed: number | null): Row => ({
    id: String(n),
    key: `k${n}`,
    title: `title ${n}`,
    filed,
  });

  test("renders the served order under a sort, and the sort param reaches the fetcher", () => {
    currentData = { rows: [row(1, 30), row(2, 10), row(3, null)], total: 3 };
    const renderer = renderFiledTable("/?sort=-filed");
    // Cell text precedes the title cell of the same row: the served
    // order, untouched.
    expect(textOf(renderer)).toMatch(/30\s+title 1\s+10\s+title 2\s+null\s+title 3/);
    expect(textOf(renderer)).not.toContain("on this page only");
    expect(textOf(renderer)).toContain("▼");
    expect(fetchCalls.at(-1)?.sort).toBe("-filed");
  });

  test("renders a fetcher's note beside the item count, and nothing without one", () => {
    currentData = { rows: [row(1, 30)], total: 1, note: <span>View refreshed 3h ago</span> };
    expect(textOf(renderFiledTable("/"))).toMatch(/View refreshed 3h ago\s+1\s+item/);
    currentData = { rows: [row(1, 30)], total: 1 };
    expect(textOf(renderFiledTable("/"))).not.toContain("View refreshed");
  });
});

// denkhaus/work#2057: the decision bar is a per-row marker a surface
// opts into via rowDecisionBar — rows whose predicate holds carry the
// orange left-edge border, the others the same-width border
// transparent. Every row gets the border (the equal geometry keeps the
// first column aligned across both row kinds), and a surface without
// the prop renders no border at all — the other tables stay unchanged.
describe("DataTable decision bar (denkhaus/work#2057)", () => {
  afterEach(() => {
    fetchCalls.length = 0;
    currentData = undefined;
    currentLoading = false;
  });

  type BarRow = { id: string; key: string; title: string; decided: boolean };

  function renderBarTable() {
    (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
    let renderer: TestRenderer.ReactTestRenderer | undefined;
    TestRenderer.act(() => {
      renderer = TestRenderer.create(
        <MemoryRouter initialEntries={["/"]}>
          <DataTable<BarRow>
            swrKey="bar-test"
            columns={[
              { id: "key", header: "Key", cell: (row) => row.key },
              { id: "title", header: "Title", cell: (row) => row.title },
            ]}
            filters={[]}
            fetcher={async () => currentData as { rows: BarRow[]; total: number }}
            emptyLabel="Nothing here."
            rowDecisionBar={(row) => row.decided}
          />
        </MemoryRouter>,
      );
    });
    return renderer!;
  }

  function dataRowsOf(renderer: TestRenderer.ReactTestRenderer) {
    return renderer.root
      .findAll((node) => node.type === "tr")
      .filter((node) =>
        String((node.props as { className?: string }).className ?? "").includes("align-top"),
      );
  }

  test("decided rows carry the orange bar, undecided rows the equal transparent border", () => {
    currentData = {
      rows: [
        { id: "1", key: "k1", title: "decided", decided: true },
        { id: "2", key: "k2", title: "undecided", decided: false },
      ],
      total: 2,
    };
    const renderer = renderBarTable();
    const rows = dataRowsOf(renderer);
    expect(rows).toHaveLength(2);
    const classOf = (node: TestRenderer.ReactTestInstance) =>
      String((node.props as { className?: string }).className);
    // Both rows share the 3px left border — the columns never shift
    // between marked and unmarked rows.
    expect(classOf(rows[0]!)).toContain("border-l-[3px]");
    expect(classOf(rows[1]!)).toContain("border-l-[3px]");
    // Exactly one border-left-color class per row: orange where the
    // predicate held, transparent where not.
    expect(classOf(rows[0]!)).toContain("border-l-orange-500");
    expect(classOf(rows[0]!)).not.toContain("border-l-transparent");
    expect(classOf(rows[1]!)).toContain("border-l-transparent");
    expect(classOf(rows[1]!)).not.toContain("border-l-orange-500");
  });

  test("without the prop no row carries the bar border at all", () => {
    currentData = { rows: [{ id: "1", key: "k1", title: "plain", decided: true }], total: 1 };
    const renderer = renderTable();
    const rowClasses = renderer.root
      .findAll((node) => node.type === "tr")
      .map((node) => String((node.props as { className?: string }).className ?? ""));
    expect(rowClasses.every((className) => !className.includes("border-l-"))).toBe(true);
  });
});

// denkhaus/work#1344: the control OWNS the one shared table busy
// state — skeleton rows ride every in-flight rows fetch (over stale
// rows, never freezing them) behind an aria-busy table region, and
// clear on arrival.
describe("DataTable loading skeleton (denkhaus/work#1344)", () => {
  afterEach(() => {
    fetchCalls.length = 0;
    currentData = undefined;
    currentLoading = false;
  });

  function tablePropsOf(renderer: TestRenderer.ReactTestRenderer): Record<string, unknown> {
    const tables = renderer.root.findAll((node) => node.type === "table");
    expect(tables).toHaveLength(1);
    return tables[0]!.props as Record<string, unknown>;
  }

  test("an in-flight fetch shows skeleton rows on an aria-busy table, hiding rows and the empty state", () => {
    // Stale rows from the previous page stay in `data` — the skeleton
    // still rides the fetch instead of freezing them (work#1423).
    currentData = { rows: [{ id: "1", key: "k1", title: "stale row" }], total: 1 };
    currentLoading = true;
    const renderer = renderTable();
    const json = JSON.stringify(renderer.toJSON());
    expect(json).toContain("animate-pulse");
    expect(textOf(renderer)).not.toContain("stale row");
    expect(textOf(renderer)).not.toContain("Nothing here.");
    expect(tablePropsOf(renderer)["aria-busy"]).toBe(true);
  });

  test("arrival clears the skeleton and the busy marker, showing the rows", () => {
    currentData = { rows: [{ id: "1", key: "k1", title: "fresh row" }], total: 1 };
    currentLoading = false;
    const renderer = renderTable();
    const json = JSON.stringify(renderer.toJSON());
    expect(json).not.toContain("animate-pulse");
    expect(textOf(renderer)).toContain("fresh row");
    expect(tablePropsOf(renderer)["aria-busy"]).toBe(false);
  });
});
