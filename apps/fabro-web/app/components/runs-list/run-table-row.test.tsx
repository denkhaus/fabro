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

function renderRow(run: RunWithStatus, hidden: ToggleableColumn[] = []): string {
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
  const out = text(json);
  act(() => renderer.unmount());
  return out;
}

// The status column shows the OUTCOME; the archive is a column of its
// own (operator decision 2026-11-29): an archived success reads
// "Succeeded" beside "Archived", never "Archived" as its status.
describe("RunTableRow archived attribute", () => {
  test("an archived success shows its outcome in the status column and the Archived mark", () => {
    const text = renderRow(
      row({
        archived: true,
        lifecycleStatus: "archived",
        lifecycleStatusLabel: "Archived",
      }),
    );
    expect(text).toContain("Succeeded");
    expect(text).toContain("Archived");
  });

  test("a run that is not archived leaves the Archived cell empty", () => {
    const text = renderRow(row({ archived: false }));
    expect(text).toContain("Succeeded");
    expect(text).not.toContain("Archived");
  });

  test("with the Archived column hidden, the title chip keeps the mark", () => {
    const text = renderRow(
      row({ archived: true, lifecycleStatus: "archived", lifecycleStatusLabel: "Archived" }),
      ["archived"],
    );
    expect(text).toContain("Archived");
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
