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
// can assert a cell's POSITION under its header, not just its presence.
function renderRowCells(run: RunWithStatus, hidden: ToggleableColumn[] = []): string[] {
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
    .map((td) => text(td));
  act(() => renderer.unmount());
  return cells;
}

function renderRow(run: RunWithStatus, hidden: ToggleableColumn[] = []): string {
  return renderRowCells(run, hidden).join(" ");
}

// The status column shows the OUTCOME; the archive is a column of its
// own (operator decision 2026-11-29): an archived success reads
// "Succeeded" beside "Archived", never "Archived" as its status.
// Assertions pin cell POSITION against the header order (checkbox,
// Status, Archived, By, Repo, Title, ...) — presence-only assertions
// would let a header/body column swap pass.
describe("RunTableRow archived attribute", () => {
  test("an archived success shows its outcome under Status and the Archived mark under Archived", () => {
    const cells = renderRowCells(
      row({
        archived: true,
        lifecycleStatus: "archived",
        lifecycleStatusLabel: "Archived",
      }),
    );
    expect(cells).toHaveLength(16);
    expect(cells[0]).toBe(""); // the checkbox cell leads the row
    expect(cells[1]).toContain("Succeeded");
    expect(cells[1]).not.toContain("Archived");
    expect(cells[2]).toContain("Archived");
    expect(cells[2]).not.toContain("Succeeded");
  });

  test("a run that is not archived leaves the Archived cell empty", () => {
    const cells = renderRowCells(row({ archived: false }));
    expect(cells[1]).toContain("Succeeded");
    expect(cells[2]).toBe("");
  });

  test("with the Archived column hidden, the mark moves into the title cell", () => {
    const cells = renderRowCells(
      row({ archived: true, lifecycleStatus: "archived", lifecycleStatusLabel: "Archived" }),
      ["archived"],
    );
    // Header order without Archived: checkbox | Status | By | Repo | Title | ...
    expect(cells).toHaveLength(15);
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

describe("RunTableRow observations column", () => {
  test("shows the untriaged share before the total", () => {
    const text = renderRow(row({ observationCounts: { total: 12, untriaged: 3 } }));
    expect(text).toMatch(/3\s*\/\s*12/);
  });

  test("shows a dash when the list read no counts", () => {
    const text = renderRow(row({ observationCounts: undefined }));
    expect(text).toContain("—");
    expect(text).not.toMatch(/\d\s*\/\s*\d/);
  });
});
