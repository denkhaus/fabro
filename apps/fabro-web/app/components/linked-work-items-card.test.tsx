import { beforeEach, describe, expect, mock, test } from "bun:test";
import TestRenderer, { act } from "react-test-renderer";
import { MemoryRouter } from "react-router";

import { setupReactTestEnv } from "../lib/test-utils";
import { LinkedWorkItemsCard, linkedWorkItemsOf } from "./linked-work-items-card";

// Partial-mock: spread the REAL module so every export stays available
// to later files in the same run; override only what this test needs.
const realQueries = await import("../lib/queries");
let currentObservations: { observations: Array<Record<string, unknown>> } | undefined;
let currentLoading = false;
mock.module("../lib/queries", () => ({
  ...realQueries,
  useRunObservations: () => ({
    data: currentObservations,
    isLoading: currentLoading,
  }),
}));

const { LinkedWorkItemsCard: Card } = await import("./linked-work-items-card");

let teardownReactEnv: (() => void) | undefined;

beforeEach(() => {
  teardownReactEnv = setupReactTestEnv();
  currentObservations = undefined;
  currentLoading = false;
});

type Observation = Parameters<typeof linkedWorkItemsOf>[0] extends (infer T)[] | undefined
  ? T
  : never;

function observation(seq: number, links: Array<Record<string, unknown>>): Observation {
  return { seq, linked_work_items: links } as Observation;
}

function link(
  item_key: string,
  item_state: string | null,
  linked_at: string | null,
  item_state_stale = false,
): Record<string, unknown> {
  return { item_key, item_state, linked_at, item_state_stale };
}

function instanceText(node: ReturnType<TestRenderer.ReactTestRenderer["toJSON"]>): string {
  if (!node) return "";
  if (typeof node === "string") return node;
  if (Array.isArray(node)) return node.map(instanceText).join(" ");
  return (node.children ?? []).map(instanceText).join(" ");
}

function renderCard(): TestRenderer.ReactTestRenderer {
  let renderer!: TestRenderer.ReactTestRenderer;
  act(() => {
    renderer = TestRenderer.create(
      <MemoryRouter>
        <Card runId="run-1" />
      </MemoryRouter>,
    );
  });
  return renderer;
}

describe("linkedWorkItemsOf (the card's aggregation, work#2120)", () => {
  test("collects every linked item across the run's records, deduplicated by key with the newest link winning", () => {
    const items = linkedWorkItemsOf([
      observation(1, [link("denkhaus/work#1", "closed", "2026-12-01T10:00:00Z")]),
      observation(2, [
        link("denkhaus/work#2", "open", "2026-12-02T10:00:00Z"),
        link("denkhaus/work#2", "in_progress", "2026-12-03T10:00:00Z"),
      ]),
    ]);
    expect(items).toHaveLength(2);
    const second = items.find((item) => item.itemKey === "denkhaus/work#2");
    // The durable rule (work#2058), generalized: the newest link for a
    // key wins — not the highest-seq record's edge alone.
    expect(second?.state).toBe("in_progress");
    expect(second?.linkedAt).toBe("2026-12-03T10:00:00Z");
  });

  test("sorts open items first, then newest linked_at", () => {
    const items = linkedWorkItemsOf([
      observation(1, [
        link("denkhaus/work#closed", "closed", "2026-12-05T10:00:00Z"),
        link("denkhaus/work#merged", "merged", "2026-12-04T10:00:00Z"),
      ]),
      observation(2, [
        link("denkhaus/work#open-old", "open", "2026-12-01T10:00:00Z"),
        link("denkhaus/work#open-new", "open", "2026-12-02T10:00:00Z"),
        link("denkhaus/work#progress", "in_progress", "2026-12-03T10:00:00Z"),
        link("denkhaus/work#unknown", null, "2026-12-06T10:00:00Z"),
      ]),
    ]);
    expect(items.map((item) => item.itemKey)).toEqual([
      // Open (with or without a live claim) and unresolvable states
      // lead — the blocking evidence; newest first inside the group.
      "denkhaus/work#unknown",
      "denkhaus/work#progress",
      "denkhaus/work#open-new",
      "denkhaus/work#open-old",
      // Settled states trail, newest first.
      "denkhaus/work#closed",
      "denkhaus/work#merged",
    ]);
  });

  test("linkless observations answer an empty set", () => {
    expect(linkedWorkItemsOf([observation(1, [])])).toEqual([]);
    expect(linkedWorkItemsOf(undefined)).toEqual([]);
  });
});

describe("LinkedWorkItemsCard (the run overview's evidence surface, work#2120)", () => {
  test("renders while the door answers nothing yet — never a premature empty state", () => {
    currentLoading = true;
    currentObservations = undefined;
    expect(renderCard().toJSON()).toBeNull();
  });

  test("renders every linked item with its state and a link to the item page", () => {
    currentObservations = {
      observations: [
        observation(1, [
          link("denkhaus/work#1", "open", "2026-12-01T10:00:00Z"),
          link("denkhaus/work#2", "closed", "2026-12-02T10:00:00Z"),
          link("denkhaus/work#3", null, "2026-12-03T10:00:00Z", true),
        ]),
      ],
    };
    const renderer = renderCard();
    const text = instanceText(renderer.toJSON());
    expect(text).toContain("Linked work items");
    expect(text).toContain("denkhaus/work#1");
    expect(text).toContain("(open)");
    expect(text).toContain("denkhaus/work#2");
    expect(text).toContain("(closed)");
    expect(text).toContain("denkhaus/work#3");
    expect(text).toContain("(state unknown)");
    // Every key links to the tracker item's page.
    const hrefs = renderer.root
      .findAll((node) => node.type === "a" && typeof node.props?.href === "string")
      .map((node) => node.props.href as string);
    expect(hrefs).toContain("/work/item?key=denkhaus%2Fwork%231");
    expect(hrefs).toContain("/work/item?key=denkhaus%2Fwork%232");
    expect(hrefs).toContain("/work/item?key=denkhaus%2Fwork%233");
  });

  test("a link-less run renders the explicit empty state — absence is information", () => {
    currentObservations = { observations: [observation(1, [])] };
    const text = instanceText(renderCard().toJSON());
    expect(text).toContain("no linked work items");
  });
});
