import { describe, expect, test } from "bun:test";
import TestRenderer, { act } from "react-test-renderer";
import { MemoryRouter } from "react-router";

import {
  RunSummaryPanelView,
  durableWorkItemOf,
  type RunSummaryPanelViewProps,
} from "./run-summary-panel";
import { TEST_PRINCIPAL, makeUsage } from "../lib/test-fixtures";

function instanceText(instance: TestRenderer.ReactTestInstance): string {
  const parts: string[] = [];
  for (const child of instance.children) {
    if (typeof child === "string") parts.push(child);
    else parts.push(instanceText(child));
  }
  return parts.join("");
}

function render(props: Partial<RunSummaryPanelViewProps> = {}) {
  const full: RunSummaryPanelViewProps = {
    run:              null,
    runLoading:       false,
    sandboxState:     null,
    sandboxResources: null,
    sandboxLoading:   false,
    artifactsCount:   null,
    artifactsLoading: false,
    durableWorkItem:  null,
    ...props,
  };
  let tree: TestRenderer.ReactTestRenderer | undefined;
  act(() => {
    tree = TestRenderer.create(<RunSummaryPanelView {...full} />);
  });
  return tree!;
}

function cellAfterLabel(
  tree: TestRenderer.ReactTestRenderer,
  label: string,
): TestRenderer.ReactTestInstance {
  const labelNode = tree.root.find(
    (node) =>
      node.type === "div" &&
      node.children.length === 1 &&
      typeof node.children[0] === "string" &&
      node.children[0] === label,
  );
  const parent = labelNode.parent;
  if (!parent) throw new Error(`Could not find parent of label "${label}"`);
  return parent.children[1] as TestRenderer.ReactTestInstance;
}

function makeRun(overrides: Record<string, any> = {}) {
  return {
    id:         "run_1",
    created_by: TEST_PRINCIPAL,
    diff:       null,
    usage:      makeUsage(),
    ...overrides,
  } as any;
}

const EMPTY_VALUE = "Not available";

describe("RunSummaryPanelView", () => {
  test("renders all six column labels", () => {
    const tree = render();
    const rendered = JSON.stringify(tree.toJSON());
    for (const label of ["Created by", "Work item", "Changes", "Sandbox", "Cost", "Artifacts"]) {
      expect(rendered).toContain(label);
    }
  });

  test("shows creator and unavailable copy for optional missing run fields after load", () => {
    const tree = render({ run: makeRun() });
    expect(instanceText(cellAfterLabel(tree, "Created by"))).toBe("Ttest");
    expect(instanceText(cellAfterLabel(tree, "Changes"))).toBe(EMPTY_VALUE);
    expect(instanceText(cellAfterLabel(tree, "Cost"))).toBe(EMPTY_VALUE);
  });

  test("shows unavailable copy when sandbox is absent", () => {
    const tree = render({ run: makeRun(), sandboxResources: null });
    expect(instanceText(cellAfterLabel(tree, "Sandbox"))).toBe(EMPTY_VALUE);
  });

  test("renders planned sandbox on a failed run as not created", () => {
    const tree = render({
      run: makeRun({
        lifecycle: { status: { kind: "failed", reason: "sandbox_init_failed" } },
        sandbox: {
          kind: "planned",
          plan: { provider: "docker", image: null, snapshot: null },
        },
      }),
      sandboxState: null,
      sandboxResources: null,
    });

    expect(instanceText(cellAfterLabel(tree, "Sandbox"))).toBe("Not created");
  });

  test("renders sandbox lifecycle state before details are available", () => {
    const tree = render({
      run: makeRun({
        sandbox: {
          kind: "initializing",
          plan: { provider: "docker", image: null, snapshot: null },
        },
      }),
      sandboxState: null,
      sandboxResources: null,
    });

    expect(instanceText(cellAfterLabel(tree, "Sandbox"))).toBe("Initializing");
  });

  test("renders failed sandbox lifecycle error before details are available", () => {
    const tree = render({
      run: makeRun({
        sandbox: {
          kind: "failed",
          plan: { provider: "docker", image: null, snapshot: null },
          failure: {
            provider: "docker",
            error: "Docker daemon unavailable",
            causes: [],
            duration_ms: 42,
          },
        },
      }),
      sandboxState: null,
      sandboxResources: null,
    });

    expect(instanceText(cellAfterLabel(tree, "Sandbox"))).toBe("Failed");
  });

  test("shows unavailable copy when artifacts count is zero", () => {
    const tree = render({ run: makeRun(), artifactsCount: 0 });
    expect(instanceText(cellAfterLabel(tree, "Artifacts"))).toBe(EMPTY_VALUE);
  });

  test("renders diff additions/deletions/files with correct formatting", () => {
    const tree = render({
      run: makeRun({
        diff: { additions: 124, deletions: 37, files_changed: 7 },
      }),
    });
    expect(instanceText(cellAfterLabel(tree, "Changes"))).toBe(
      "+124 −37in 7 files",
    );
  });

  test("singular 'file' when files_changed is 1", () => {
    const tree = render({
      run: makeRun({
        diff: { additions: 3, deletions: 0, files_changed: 1 },
      }),
    });
    expect(instanceText(cellAfterLabel(tree, "Changes"))).toBe(
      "+3 −0in 1 file",
    );
  });

  test("renders cost from the run's usage", () => {
    const tree = render({
      run: makeRun({ usage: makeUsage({}, 840_000) }),
    });
    expect(instanceText(cellAfterLabel(tree, "Cost"))).toBe("$0.84");
  });

  test("renders sandbox CPU and memory", () => {
    const tree = render({
      run:              makeRun(),
      sandboxState:     "running",
      sandboxResources: { cpu_cores: 4, memory_mb: 8 * 1024 },
    });
    expect(instanceText(cellAfterLabel(tree, "Sandbox"))).toBe("4 CPU · 8 GiB");
  });

  test("renders sandbox status dot and falls back to state label without resources", () => {
    const tree = render({ run: makeRun(), sandboxState: "stopped" });
    const cell = cellAfterLabel(tree, "Sandbox");
    expect(instanceText(cell)).toBe("Stopped");
    const dot = cell.find(
      (node) =>
        typeof node.props.className === "string" &&
        node.props.className.includes("bg-fg-muted"),
    );
    expect(dot.props["aria-hidden"]).toBe("true");
    expect(dot.props.className).toContain("bg-fg-muted");
  });

  test("renders artifacts count when positive", () => {
    const tree = render({ run: makeRun(), artifactsCount: 3 });
    expect(instanceText(cellAfterLabel(tree, "Artifacts"))).toBe("3");
  });

  test("renders the claimed work item as a link to the tracker item", () => {
    let tree: TestRenderer.ReactTestRenderer | undefined;
    act(() => {
      tree = TestRenderer.create(
        <MemoryRouter>
          <RunSummaryPanelView
            run={makeRun({ current_work_item: "owner/repo#123" })}
            runLoading={false}
            sandboxState={null}
            sandboxResources={null}
            sandboxLoading={false}
            artifactsCount={null}
            artifactsLoading={false}
            durableWorkItem={null}
          />
        </MemoryRouter>,
      );
    });
    const cell = cellAfterLabel(tree!, "Work item");
    const link = cell.find((node) => node.type === "a");
    expect(link.props.href).toBe("/work/item?key=owner%2Frepo%23123");
    expect(instanceText(link)).toBe("owner/repo#123");
  });

  // The run detail's work-item link colors by the item's observed state
  // through the one shared vocabulary (denkhaus/work#1511) — the old
  // hardcoded teal is gone.
  test("colors the work item link by the item's observed state, not a panel-local choice (work#1511)", () => {
    let tree: TestRenderer.ReactTestRenderer | undefined;
    act(() => {
      tree = TestRenderer.create(
        <MemoryRouter>
          <RunSummaryPanelView
            run={makeRun({
              current_work_item: "owner/repo#123",
              current_work_item_state: {
                state: "merged",
                state_stale: false,
                url: null,
              },
            })}
            runLoading={false}
            sandboxState={null}
            sandboxResources={null}
            sandboxLoading={false}
            artifactsCount={null}
            artifactsLoading={false}
            durableWorkItem={null}
          />
        </MemoryRouter>,
      );
    });
    const link = cellAfterLabel(tree!, "Work item").find((node) => node.type === "a");
    expect(link.props.className).toContain("text-mint");
    expect(link.props.className).not.toContain("text-teal-500");
  });

  test("shows unavailable copy when the run claimed no work item", () => {
    const tree = render({ run: makeRun() });
    expect(instanceText(cellAfterLabel(tree, "Work item"))).toBe(EMPTY_VALUE);
  });

  // The durable association (denkhaus/work#2058): the live claim ended
  // at the exit (the run-end-claim-blind design, work#1774/1958), but
  // the run's observation link chain still names the item — the cell
  // renders the key from that chain instead of blanking.
  test("renders the observation-derived association when the live claim is absent (work#2058)", () => {
    let tree: TestRenderer.ReactTestRenderer | undefined;
    act(() => {
      tree = TestRenderer.create(
        <MemoryRouter>
          <RunSummaryPanelView
            run={makeRun({ claimed_seed_id: "denkhaus/work#1682" })}
            runLoading={false}
            sandboxState={null}
            sandboxResources={null}
            sandboxLoading={false}
            artifactsCount={null}
            artifactsLoading={false}
            durableWorkItem={{ itemKey: "denkhaus/work#1682", state: "open", stale: false }}
          />
        </MemoryRouter>,
      );
    });
    const cell = cellAfterLabel(tree!, "Work item");
    const link = cell.find((node) => node.type === "a");
    expect(link.props.href).toBe("/work/item?key=denkhaus%2Fwork%231682");
    expect(instanceText(link)).toBe("denkhaus/work#1682");
    // The item's live tracker state colors the link (open amber) — the
    // same shared vocabulary, never a claim-colored fake.
    expect(link.props.className).toContain("text-amber");
    expect(instanceText(cell)).toContain("(claim ended)");
  });

  test("the durable association alone carries no ended-claim note", () => {
    // A run whose observation chain links an item it never claimed:
    // nothing ended, nothing to note.
    let tree: TestRenderer.ReactTestRenderer | undefined;
    act(() => {
      tree = TestRenderer.create(
        <MemoryRouter>
          <RunSummaryPanelView
            run={makeRun()}
            runLoading={false}
            sandboxState={null}
            sandboxResources={null}
            sandboxLoading={false}
            artifactsCount={null}
            artifactsLoading={false}
            durableWorkItem={{ itemKey: "denkhaus/work#42", state: null, stale: false }}
          />
        </MemoryRouter>,
      );
    });
    expect(instanceText(cellAfterLabel(tree!, "Work item"))).not.toContain("(claim ended)");
  });

  test("the claim-backed work item wins over the durable association (work#2058)", () => {
    let tree: TestRenderer.ReactTestRenderer | undefined;
    act(() => {
      tree = TestRenderer.create(
        <MemoryRouter>
          <RunSummaryPanelView
            run={makeRun({ current_work_item: "owner/repo#123" })}
            runLoading={false}
            sandboxState={null}
            sandboxResources={null}
            sandboxLoading={false}
            artifactsCount={null}
            artifactsLoading={false}
            durableWorkItem={{ itemKey: "denkhaus/work#1682", state: "open", stale: false }}
          />
        </MemoryRouter>,
      );
    });
    const link = cellAfterLabel(tree!, "Work item").find((node) => node.type === "a");
    expect(link.props.href).toBe("/work/item?key=owner%2Frepo%23123");
    expect(instanceText(cellAfterLabel(tree!, "Work item"))).not.toContain("(claim ended)");
  });

  test("durableWorkItemOf picks the highest-seq linked record's last link", () => {
    const observation = (seq: number, keys: string[]) => ({
      seq,
      linked_work_items: keys.map((item_key) => ({ item_key, item_state: "open" })),
    });
    expect(durableWorkItemOf(undefined)).toBeNull();
    expect(durableWorkItemOf([])).toBeNull();
    expect(durableWorkItemOf([{ seq: 1, linked_work_items: [] }])).toBeNull();
    // The latest linked record wins over an earlier one.
    const latest = durableWorkItemOf([observation(22, ["denkhaus/work#1682"]), observation(30, ["denkhaus/work#1700"])]);
    expect(latest?.itemKey).toBe("denkhaus/work#1700");
    // Within one record, the most recently written link.
    const within = durableWorkItemOf([observation(22, ["denkhaus/work#1682", "denkhaus/work#1601"])]);
    expect(within?.itemKey).toBe("denkhaus/work#1601");
    // The resolved state rides along; an unresolved one reads null.
    const resolved = durableWorkItemOf([
      { seq: 22, linked_work_items: [{ item_key: "denkhaus/work#1682", item_state: "open", item_state_stale: false }] },
    ]);
    expect(resolved).toEqual({ itemKey: "denkhaus/work#1682", state: "open", stale: false });
    expect(
      durableWorkItemOf([
        { seq: 22, linked_work_items: [{ item_key: "denkhaus/work#1682", item_state: null, item_state_stale: true }] },
      ]),
    ).toEqual({ itemKey: "denkhaus/work#1682", state: null, stale: true });
  });

  test("renders Retried from link when present", () => {
    let tree: TestRenderer.ReactTestRenderer | undefined;
    act(() => {
      tree = TestRenderer.create(
        <MemoryRouter>
          <RunSummaryPanelView
            run={makeRun({ retried_from: "01KRETRYFROMRUNID" })}
            runLoading={false}
            sandboxState={null}
            sandboxResources={null}
            sandboxLoading={false}
            artifactsCount={null}
            artifactsLoading={false}
          />
        </MemoryRouter>,
      );
    });
    const cell = cellAfterLabel(tree!, "Retried from");
    const link = cell.find((node) => node.type === "a");
    expect(link.props.href).toBe("/runs/01KRETRYFROMRUNID");
    expect(instanceText(link)).toBe("01KRETRY");
  });

  test("renders user actor with login initial", () => {
    const tree = render({
      run: makeRun({
        created_by: {
          kind:        "user",
          identity:    { issuer: "github", subject: "1" },
          login:       "brynary",
          auth_method: "github",
        },
      }),
    });
    expect(instanceText(cellAfterLabel(tree, "Created by"))).toBe("Bbrynary");
  });

  test("renders user actor avatar when avatar_url is set", () => {
    const tree = render({
      run: makeRun({
        created_by: {
          kind:        "user",
          identity:    { issuer: "github", subject: "1" },
          login:       "brynary",
          auth_method: "github",
          avatar_url:  "https://example.com/brynary.png",
        },
      }),
    });
    const cell = cellAfterLabel(tree, "Created by");
    const img = cell.find((node) => node.type === "img");
    expect(img.props.src).toBe("https://example.com/brynary.png");
    expect(instanceText(cell)).toBe("brynary");
  });

  test("renders non-user actor with kind label", () => {
    for (const kind of ["agent", "system", "slack", "webhook", "worker"]) {
      const tree = render({ run: makeRun({ created_by: { kind } as any }) });
      expect(instanceText(cellAfterLabel(tree, "Created by"))).toContain(kind);
    }
  });

  test("shows skeleton placeholders while queries are loading", () => {
    const tree = render({
      runLoading:       true,
      sandboxLoading:   true,
      artifactsLoading: true,
    });
    const rendered = JSON.stringify(tree.toJSON());
    expect(rendered).toContain("animate-pulse");
    expect(instanceText(cellAfterLabel(tree, "Created by"))).not.toContain(EMPTY_VALUE);
    expect(instanceText(cellAfterLabel(tree, "Sandbox"))).not.toContain(EMPTY_VALUE);
    expect(instanceText(cellAfterLabel(tree, "Artifacts"))).not.toContain(EMPTY_VALUE);
  });

  // The deletion indicator (denkhaus/work#1842) is data-conditional:
  // absent derivation fields render NO cell (fail-open display), a
  // deletable run reads quiet mint, a blocked run the reasons in plain
  // text.
  test("absent derivation fields render no Deletion cell at all", () => {
    const tree = render({ run: makeRun({ deletable: undefined, deletion_blockers: undefined }) });
    expect(JSON.stringify(tree.toJSON())).not.toContain("Deletion");
  });

  test("a deletable run shows the quiet Deletable value", () => {
    const tree = render({ run: makeRun({ deletable: true, deletion_blockers: [] }) });
    expect(instanceText(cellAfterLabel(tree, "Deletion"))).toBe("Deletable");
  });

  test("a blocked run shows the reasons in plain text", () => {
    const tree = render({
      run: makeRun({
        deletable:          false,
        deletion_blockers:  ["open_linked_items", "in_progress_linked_items"],
      }),
    });
    expect(instanceText(cellAfterLabel(tree, "Deletion"))).toBe(
      "Not deletable — a linked work item is still open; a linked work item is in progress.",
    );
  });

  test("a blocked run without readable codes names the refusal alone", () => {
    const tree = render({ run: makeRun({ deletable: false, deletion_blockers: [] }) });
    expect(instanceText(cellAfterLabel(tree, "Deletion"))).toBe("Not deletable.");
  });
});
