import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { MemoryRouter } from "react-router";
import TestRenderer, { act } from "react-test-renderer";

import { setupReactTestEnv } from "../lib/test-utils";
import { WorkItemLink, isWorkItemKey } from "./work-item-link";

let teardownReactEnv: (() => void) | undefined;

beforeEach(() => {
  teardownReactEnv = setupReactTestEnv();
});

afterEach(() => {
  teardownReactEnv?.();
  teardownReactEnv = undefined;
});

function renderLinkClass(props: {
  state?: string | null;
  stale?: boolean | null;
}): string {
  let renderer!: TestRenderer.ReactTestRenderer;
  act(() => {
    renderer = TestRenderer.create(
      <MemoryRouter>
        <WorkItemLink
          itemKey="denkhaus/work#1511"
          className="font-mono text-xs hover:underline"
          state={props.state}
          stale={props.stale}
        />
      </MemoryRouter>,
    );
  });
  const link = renderer.toJSON() as { type: string; props: { className: string } };
  act(() => renderer.unmount());
  expect(link.type).toBe("a");
  return link.props.className;
}

// The one vocabulary (denkhaus/work#1511): the link's color comes from
// the shared state map (badges.ts) — never a surface-local choice.
describe("WorkItemLink state colors", () => {
  test("open is amber (demands work), in_progress teal-500, merged mint, closed muted", () => {
    expect(renderLinkClass({ state: "open" })).toContain("text-amber");
    expect(renderLinkClass({ state: "in_progress" })).toContain("text-teal-500");
    expect(renderLinkClass({ state: "merged" })).toContain("text-mint");
    expect(renderLinkClass({ state: "closed" })).toContain("text-fg-muted");
  });

  test("an unknown state keeps the neutral look and never a false color", () => {
    const neutral = renderLinkClass({ state: null });
    expect(neutral).toContain("text-fg-3");
    expect(neutral).not.toContain("text-mint");
    expect(neutral).not.toContain("text-teal-500");
  });

  test("a stale read keeps the neutral color but marks the degradation (work#1364)", () => {
    const stale = renderLinkClass({ state: null, stale: true });
    expect(stale).toContain("text-fg-3");
    expect(stale).toContain("underline decoration-dotted");
  });
});

// The key-form predicate the claim-association surfaces run before they
// treat a seed id as an item association (denkhaus/work#2058): the same
// shape the work view's key search accepts for a full key.
describe("isWorkItemKey", () => {
  test("full provider-stable keys match, everything else stays out", () => {
    expect(isWorkItemKey("denkhaus/work#1682")).toBe(true);
    expect(isWorkItemKey("DENKHAUS/WORK#1145")).toBe(true);
    expect(isWorkItemKey(" owner/repo#123 ")).toBe(true);
    expect(isWorkItemKey("seed-fabro-9711")).toBe(false);
    expect(isWorkItemKey("denkhaus/work")).toBe(false);
    expect(isWorkItemKey("denkhaus/work#")).toBe(false);
    expect(isWorkItemKey("denkhaus#1682")).toBe(false);
    expect(isWorkItemKey("")).toBe(false);
  });
});
