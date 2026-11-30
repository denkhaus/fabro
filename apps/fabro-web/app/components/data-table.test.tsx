import { afterEach, describe, expect, mock, test } from "bun:test";
import TestRenderer from "react-test-renderer";
import { MemoryRouter, useLocation } from "react-router";

const fetchCalls: Array<{ page: number; limit: number; sort: string | null; filters: Record<string, string> }> = [];

mock.module("swr", () => ({
  default: (_key: unknown, fetcher: () => Promise<unknown>) => {
    // The real hook invokes the fetcher; the fake does too (the test
    // fetcher records its arguments synchronously before resolving).
    void fetcher();
    return { data: currentData, isLoading: false, error: undefined };
  },
}));

let currentData: { rows: Array<{ id: string; key: string; title: string }>; total: number } | undefined;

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
  const walk = (node: TestRenderer.ReactTestRendererJSON | null | Array<TestRenderer.ReactTestRendererJSON | null> | string): string => {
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
function anchorsOf(renderer: TestRenderer.ReactTestRenderer): Array<{ href: string; text: string }> {
  const walk = (
    node: TestRenderer.ReactTestRendererJSON | null | Array<TestRenderer.ReactTestRendererJSON | null> | string,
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

// denkhaus/work#1852: a column with a clientSort orders the LOADED page
// in the browser — ascending first, then descending, undated rows last
// in both directions — and the control names the one-page limit while
// that sort is active.
describe("DataTable page-only sort (denkhaus/work#1852)", () => {
  afterEach(() => {
    fetchCalls.length = 0;
    currentData = undefined;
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
              { id: "filed", header: "Filed", cell: (row) => String(row.filed), clientSort: { key: "filed", value: (row) => row.filed } },
              { id: "title", header: "Title", cell: (row) => row.title },
            ]}
            filters={[]}
            fetcher={async (args) => {
              fetchCalls.push(args);
              return { rows: [], total: 0 };
            }}
            emptyLabel="Nothing here."
          />
        </MemoryRouter>,
      );
    });
    return renderer!;
  }

  const row = (n: number, filed: number | null): Row => ({ id: String(n), key: `k${n}`, title: `title ${n}`, filed });

  test("renders the served order until the sort is active, and names the limit once it is", () => {
    currentData = { rows: [row(1, 30), row(2, 10), row(3, null), row(4, 20)], total: 4 };
    expect(textOf(renderFiledTable("/"))).not.toContain("on this page only");
    const ascending = renderFiledTable("/?sort=filed");
    // Cell text precedes the title cell of the same row.
    expect(textOf(ascending)).toMatch(/10\s+title 2\s+20\s+title 4\s+30\s+title 1\s+null\s+title 3/);
    expect(textOf(ascending)).toMatch(/Ordered by\s+filed\s+on this page only/);
    expect(textOf(ascending)).toContain("▲");
  });

  test("descending keeps undated rows last", () => {
    currentData = { rows: [row(1, 30), row(2, 10), row(3, null), row(4, 20)], total: 4 };
    const renderer = renderFiledTable("/?sort=-filed");
    expect(textOf(renderer)).toMatch(/30\s+title 1\s+20\s+title 4\s+10\s+title 2\s+null\s+title 3/);
    expect(textOf(renderer)).toContain("▼");
  });

  test("the sort button walks ascending, then descending, then back", () => {
    currentData = { rows: [row(1, 30), row(2, 10)], total: 2 };
    const searches: string[] = [];
    function LocationProbe() {
      const location = useLocation();
      searches.push(location.search);
      return null;
    }
    (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
    let renderer: TestRenderer.ReactTestRenderer | undefined;
    TestRenderer.act(() => {
      renderer = TestRenderer.create(
        <MemoryRouter initialEntries={["/"]}>
          <LocationProbe />
          <DataTable<Row>
            swrKey="filed-click-test"
            columns={[
              { id: "filed", header: "Filed", cell: (row) => String(row.filed), clientSort: { key: "filed", value: (row) => row.filed } },
              { id: "title", header: "Title", cell: (row) => row.title },
            ]}
            filters={[]}
            fetcher={async (args) => {
              fetchCalls.push(args);
              return { rows: [], total: 0 };
            }}
            emptyLabel="Nothing here."
          />
        </MemoryRouter>,
      );
    });
    const filedButton = () => renderer!.root.findAll((node) => node.type === "button")[0]!;
    expect(filedButton().props.title).toBe("Sorts the loaded page only");
    expect(filedButton().props.onClick).toBeFunction();
    TestRenderer.act(() => filedButton().props.onClick());
    TestRenderer.act(() => filedButton().props.onClick());
    TestRenderer.act(() => filedButton().props.onClick());
    // None -> ascending -> descending -> ascending: the toggle stays on
    // the column, it never clears the sort.
    expect(searches.slice(1)).toEqual(["?sort=filed", "?sort=-filed", "?sort=filed"]);
  });
});
