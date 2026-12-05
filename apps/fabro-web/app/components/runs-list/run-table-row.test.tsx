import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import TestRenderer, { act } from "react-test-renderer";
import { MemoryRouter } from "react-router";

import type { RunWithStatus } from "../../data/runs";
import { setupReactTestEnv } from "../../lib/test-utils";
import { TEST_PRINCIPAL } from "../../lib/test-fixtures";
import { RunTableRow } from "./run-table-row";
import type { ToggleableColumn } from "./toggleable-column";

let teardownReactEnv: (() => void) | undefined;

beforeEach(() => {
  teardownReactEnv = setupReactTestEnv();
});

afterEach(() => {
  teardownReactEnv?.();
  teardownReactEnv = undefined;
});

function row(overrides: Partial<RunWithStatus>): RunWithStatus {
  return {
    id: "run-1",
    repo: "repo",
    title: "A run",
    workflow: "test",
    status: "succeeded",
    statusLabel: "Succeeded",
    lifecycleStatus: "succeeded",
    lifecycleStatusLabel: "Succeeded",
    createdBy: TEST_PRINCIPAL,
    ...overrides,
  };
}

// Renders the row and returns the text of each <td> in order, so tests
// can assert a cell's POSITION under its header, not just its presence
// (which cell carries the status, the archived mark, painpoints, notes).
function renderCells(run: RunWithStatus, hidden: ToggleableColumn[] = []): string[] {
  let renderer!: TestRenderer.ReactTestRenderer;
  act(() => {
    renderer = TestRenderer.create(
      <MemoryRouter>
        <table>
          <tbody>
            <RunTableRow
              run={run}
              hiddenColumns={new Set(hidden)}
              selected={false}
              onToggleSelected={() => {}}
            />
          </tbody>
        </table>
      </MemoryRouter>,
    );
  });
  const json = renderer.toJSON();
  const text = (node: unknown): string => {
    if (node == null || typeof node === "boolean") return "";
    if (typeof node === "string" || typeof node === "number") return String(node);
    if (Array.isArray(node)) return node.map(text).join(" ");
    const element = node as { children?: unknown; props?: { children?: unknown } };
    return text(element.children);
  };
  // toJSON() returns the topmost host element (the <table> wrapper);
  // find the row's <tr> beneath it before reading its <td> children.
  const findTr = (node: unknown): { type?: string; children?: unknown[] } | undefined => {
    if (node == null || typeof node !== "object") return undefined;
    if (Array.isArray(node)) {
      for (const child of node) {
        const found = findTr(child);
        if (found != null) return found;
      }
      return undefined;
    }
    const element = node as { type?: string; children?: unknown[] };
    if (element.type === "tr") return element;
    return findTr(element.children);
  };
  const cells = (findTr(json)?.children ?? [])
    .filter(
      (child): child is { children?: unknown } =>
        typeof child === "object" &&
        child !== null &&
        (child as { type?: string }).type === "td",
    )
    .map((td) => text(td).trim().replace(/\s+/g, " "));
  act(() => renderer.unmount());
  return cells;
}

function renderRow(run: RunWithStatus, hidden: ToggleableColumn[] = []): string {
  return renderCells(run, hidden).join(" ");
}

// The status column shows the OUTCOME; the archive is a column of its
// own (operator decision 2026-11-29): an archived success reads
// "Succeeded" beside "Archived", never "Archived" as its status.
// Assertions pin cell POSITION against the header order (checkbox,
// Status, Archived, By, Repo, Title, ...) — presence-only assertions
// would let a header/body column swap pass.
describe("RunTableRow archived attribute", () => {
  test("an archived success shows its outcome under Status and the Archived mark under Archived", () => {
    const cells = renderCells(
      row({
        archived: true,
        lifecycleStatus: "archived",
        lifecycleStatusLabel: "Archived",
      }),
    );
    // Header order with every column shown: checkbox | Status | Archived |
    // By | Repo | Title | Work item | Painpoints | Notes | Deferred | ... (18 cells)
    expect(cells).toHaveLength(18);
    expect(cells[0]).toBe(""); // the checkbox cell leads the row
    expect(cells[1]).toContain("Succeeded");
    expect(cells[1]).not.toContain("Archived");
    expect(cells[2]).toContain("Archived");
    expect(cells[2]).not.toContain("Succeeded");
  });

  test("a run that is not archived leaves the Archived cell empty", () => {
    const cells = renderCells(row({ archived: false }));
    expect(cells[1]).toContain("Succeeded");
    expect(cells[2]).toBe("");
  });

  test("with the Archived column hidden, the mark moves into the title cell", () => {
    const cells = renderCells(
      row({ archived: true, lifecycleStatus: "archived", lifecycleStatusLabel: "Archived" }),
      ["archived"],
    );
    // Header order without Archived: checkbox | Status | By | Repo | Title | ...
    expect(cells).toHaveLength(17);
    expect(cells[1]).toContain("Succeeded");
    expect(cells[1]).not.toContain("Archived");
    expect(cells[4]).toContain("A run");
    expect(cells[4]).toContain("Archived");
  });
});

describe("RunTableRow work item column", () => {
  test("the claimed work item is a link to the item detail, its key opaque in a query parameter", () => {
    let renderer!: TestRenderer.ReactTestRenderer;
    act(() => {
      renderer = TestRenderer.create(
        <MemoryRouter>
          <table>
            <tbody>
              <RunTableRow
                run={row({ workItem: "denkhaus/work#1514" })}
                hiddenColumns={new Set()}
                selected={false}
                onToggleSelected={() => {}}
              />
            </tbody>
          </table>
        </MemoryRouter>,
      );
    });
    const hrefs: string[] = [];
    const walk = (node: unknown): void => {
      if (node == null || typeof node !== "object") return;
      if (Array.isArray(node)) {
        node.forEach(walk);
        return;
      }
      const element = node as { type?: unknown; props?: { href?: string }; children?: unknown };
      if (element.type === "a" && element.props?.href != null) hrefs.push(element.props.href);
      walk(element.children);
    };
    walk(renderer.toJSON());
    act(() => renderer.unmount());
    expect(hrefs).toContain("/work/item?key=denkhaus%2Fwork%231514");
    expect(hrefs).toContain("/runs/run-1");
  });

  test("a run without a claim shows a dash", () => {
    const text = renderRow(row({ workItem: undefined }));
    expect(text).toContain("—");
    expect(text).not.toContain("/work/item");
  });
});

describe("RunTableRow painpoints and notes columns", () => {
  const counts = {
    total: 6,
    untriaged: 2,
    painpoints: { total: 3, untriaged: 1 },
    notes: { total: 1, untriaged: 1 },
    deferred: { total: 2, untriaged: 0 },
  };

  test("the painpoints cell carries the painpoint category's triaged share before its total", () => {
    const cells = renderCells(row({ observationCounts: counts }));
    expect(cells).toContain("2 / 3");
    expect(cells).not.toContain("3 / 4");
    expect(cells).not.toContain("2 / 4");
  });

  test("the notes cell carries the note category's triaged share before its total", () => {
    const cells = renderCells(row({ observationCounts: counts }));
    expect(cells).toContain("0 / 1");
  });

  test("the deferred cell carries the deferred category's triaged share before its total (work#1775)", () => {
    const cells = renderCells(row({ observationCounts: counts }));
    expect(cells).toContain("2 / 2");
  });

  test("a fully triaged category shows its full count", () => {
    const cells = renderCells(
      row({
        observationCounts: {
          ...counts,
          painpoints: { total: 3, untriaged: 0 },
        },
      }),
    );
    expect(cells).toContain("3 / 3");
  });

  test("every category cell reads a dash when the list read no counts", () => {
    const cells = renderCells(row({ observationCounts: undefined }), ["work_item"]);
    const dashes = cells.filter((cell) => cell === "—");
    expect(dashes.length).toBe(3);
    expect(cells.join(" ")).not.toMatch(/\d\s*\/\s*\d/);
  });
});

// The deletion indicator (denkhaus/work#1842) rides the TITLE cell
// beside the lifecycle chip — fail-open: absent derivation fields add
// nothing to the row, never fake data.
describe("RunTableRow deletion badge", () => {
  test("absent indicator fields add nothing to the row", () => {
    const text = renderRow(row({ deletable: undefined, deletionBlockers: undefined }));
    expect(text).not.toContain("Deletable");
    expect(text).not.toContain("Delete blocked");
  });

  test("a deletable run wears the subtle Deletable chip in the title cell", () => {
    const cells = renderCells(row({ deletable: true, deletionBlockers: [] }));
    const titleCell = cells.find((cell) => cell.includes("A run"));
    expect(titleCell).toBeDefined();
    expect(titleCell).toContain("Deletable");
    expect(cells.join(" ")).not.toContain("Delete blocked");
  });

  test("a blocked run carries the count chip beside the title", () => {
    const cells = renderCells(
      row({ deletable: false, deletionBlockers: ["pr_open", "live_claim"] }),
    );
    const titleCell = cells.find((cell) => cell.includes("A run"));
    expect(titleCell).toBeDefined();
    expect(titleCell).toContain("Delete blocked · 2");
    expect(titleCell).not.toContain("Deletable");
  });
});
