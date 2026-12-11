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
// "Succeeded" beside "Archived", never "Archived" as its status. The
// Deletion column follows the status column directly (work#1950).
// Assertions pin cell POSITION against the header order (checkbox,
// Status, Deletion, Archived, By, Repo, Title, ...) — presence-only
// assertions would let a header/body column swap pass.
describe("RunTableRow archived attribute", () => {
  test("an archived success shows its outcome under Status and the Archived mark under Archived", () => {
    const cells = renderCells(
      row({
        archived: true,
        lifecycleStatus: "archived",
        lifecycleStatusLabel: "Archived",
      }),
    );
    // Header order with every column shown: checkbox | Status | Deletion |
    // Archived | By | Repo | Title | Work item | Painpoints | Notes | Deferred | ... (19 cells)
    expect(cells).toHaveLength(19);
    expect(cells[0]).toBe(""); // the checkbox cell leads the row
    expect(cells[1]).toContain("Succeeded");
    expect(cells[1]).not.toContain("Archived");
    expect(cells[3]).toContain("Archived");
    expect(cells[3]).not.toContain("Succeeded");
  });

  test("a run that is not archived leaves the Archived cell empty", () => {
    const cells = renderCells(row({ archived: false }));
    expect(cells[1]).toContain("Succeeded");
    expect(cells[3]).toBe("");
  });

  test("with the Archived column hidden, the mark moves into the title cell", () => {
    const cells = renderCells(
      row({ archived: true, lifecycleStatus: "archived", lifecycleStatusLabel: "Archived" }),
      ["archived"],
    );
    // Header order without Archived: checkbox | Status | Deletion | By | Repo | Title | ...
    expect(cells).toHaveLength(18);
    expect(cells[1]).toContain("Succeeded");
    expect(cells[1]).not.toContain("Archived");
    expect(cells[5]).toContain("A run");
    expect(cells[5]).toContain("Archived");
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

  // The durable association (denkhaus/work#2058): the claim released
  // and the summary's `current_work_item` cleared, but the key-shaped
  // seed id still names the item — the cell renders it linked in the
  // neutral color instead of the dash. A non-key seed id keeps the
  // dash: it names no tracker item.
  test("a released claim's key-shaped seed id renders as the linked item (work#2058)", () => {
    const cells = renderCells(
      row({ workItem: undefined, claimedSeedId: "denkhaus/work#1682" }),
    );
    const workItemCell = cells.find((cell) => cell.includes("denkhaus/work#1682"));
    expect(workItemCell).toBeDefined();
    // The cell carries the linked key, not the dash.
    expect(workItemCell).not.toContain("—");
    let renderer!: TestRenderer.ReactTestRenderer;
    act(() => {
      renderer = TestRenderer.create(
        <MemoryRouter>
          <table>
            <tbody>
              <RunTableRow
                run={row({ workItem: undefined, claimedSeedId: "denkhaus/work#1682" })}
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
    expect(hrefs).toContain("/work/item?key=denkhaus%2Fwork%231682");
    const plain = renderCells(
      row({ workItem: undefined, claimedSeedId: "seed-fabro-9711" }),
    );
    const plainCell = plain.find((cell) => cell.includes("seed-fabro-9711"));
    expect(plainCell).toBeUndefined();
    expect(plain.some((cell) => cell.includes("—"))).toBe(true);
  });

  // The work-item link color rides the ONE state vocabulary
  // (denkhaus/work#1511): the row never paints its own color — the
  // old hardcoded teal read as "green" beside the board's muted tiles.
  test("the work item link colors by the item's observed state, not the row's own choice (work#1511)", () => {
    const classNameOf = (run: Partial<RunWithStatus>): string => {
      let renderer!: TestRenderer.ReactTestRenderer;
      act(() => {
        renderer = TestRenderer.create(
          <MemoryRouter>
            <table>
              <tbody>
                <RunTableRow
                  run={row(run)}
                  hiddenColumns={new Set()}
                  selected={false}
                  onToggleSelected={() => {}}
                />
              </tbody>
            </table>
          </MemoryRouter>,
        );
      });
      const classNames: string[] = [];
      const walk = (node: unknown): void => {
        if (node == null || typeof node !== "object") return;
        if (Array.isArray(node)) {
          node.forEach(walk);
          return;
        }
        const element = node as { type?: unknown; props?: { className?: string; href?: string } };
        if (element.type === "a" && element.props?.href?.includes("/work/item")) {
          classNames.push(element.props.className ?? "");
        }
        walk((node as { children?: unknown }).children);
      };
      walk(renderer.toJSON());
      act(() => renderer.unmount());
      expect(classNames).toHaveLength(1);
      return classNames[0]!;
    };

    // merged is done — mint, the #1164 vocabulary the PR chip shares.
    expect(
      classNameOf({ workItem: "denkhaus/work#1511", workItemState: "merged" }),
    ).toContain("text-mint");
    // An unknown state keeps the shared neutral look, never teal.
    expect(classNameOf({ workItem: "denkhaus/work#1511" })).toContain("text-fg-3");
    expect(classNameOf({ workItem: "denkhaus/work#1511" })).not.toContain("text-teal-500");
    // A stale read (the tracker failed — #1364) keeps the neutral color
    // but gains the dotted degradation underline.
    expect(
      classNameOf({ workItem: "denkhaus/work#1511", workItemStateStale: true }),
    ).toContain("underline decoration-dotted");
  });

  test("the title cell carries no claimed-item chip — the work_item column is the single surface (work#1950)", () => {
    // The develop planner declares the work-item key verbatim as the
    // seed id, so the old title-cell chip (claimed_seed_id) duplicated
    // the work_item column's link. Removed; the column carries the item.
    const cells = renderCells(
      row({ claimedSeedId: "denkhaus/work#1472", workItem: "denkhaus/work#1472" }),
    );
    const titleCell = cells.find((cell) => cell.includes("A run"));
    expect(titleCell).toBeDefined();
    expect(titleCell).not.toContain("#1472");
    const workItemCell = cells.find((cell) => cell.includes("#1472"));
    expect(workItemCell).toBeDefined();
    expect(workItemCell).not.toContain("A run");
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

  test("the notes cell carries the plain total — a note is born none, it cannot be triaged, so no triage fraction (work#2000)", () => {
    const cells = renderCells(row({ observationCounts: counts }));
    expect(cells).not.toContain("0 / 1");
    // The row reads painpoints `2 / 3`, then the notes PLAIN TOTAL (the
    // cell ignores the untriaged count entirely), then deferred `2 / 2`.
    expect(renderRow(row({ observationCounts: counts }))).toContain("2 / 3 1 2 / 2");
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

// The deletion indicator (denkhaus/work#1842) has its own column since
// work#1950 — directly after the status column, the list's only
// indicator surface (the badge left the title cell). Fail-open: absent
// derivation fields leave the cell empty, never fake data.
describe("RunTableRow deletion column", () => {
  test("absent indicator fields leave the Deletion cell empty", () => {
    const cells = renderCells(row({ deletable: undefined, deletionBlockers: undefined }));
    expect(cells[2]).toBe("");
    expect(cells.join(" ")).not.toContain("Deletable");
    expect(cells.join(" ")).not.toContain("Delete blocked");
  });

  test("a deletable run wears the mint Deletable chip under Deletion", () => {
    const cells = renderCells(row({ deletable: true, deletionBlockers: [] }));
    expect(cells[1]).toContain("Succeeded"); // status stays at its column
    expect(cells[2]).toContain("Deletable");
    expect(cells[2]).not.toContain("Delete blocked");
    expect(cells.find((cell) => cell.includes("A run"))).not.toContain("Deletable");
  });

  test("a blocked run carries the count chip under Deletion", () => {
    const cells = renderCells(
      row({
        deletable: false,
        deletionBlockers: [
          { code: "pr_open", meaning: "The run's pull request is open, or its state is unknown." },
          { code: "live_claim", meaning: "The run holds a claim in state granted or active." },
        ],
      }),
    );
    expect(cells[2]).toContain("Delete blocked · 2");
    expect(cells[2]).not.toContain("Deletable");
    expect(cells.find((cell) => cell.includes("A run"))).not.toContain("Delete blocked");
  });
});
