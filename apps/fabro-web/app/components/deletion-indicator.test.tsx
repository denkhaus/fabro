import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import TestRenderer, { act } from "react-test-renderer";

import { DeletionBadge, DeletionIndicatorValue } from "./deletion-indicator";
import { setupReactTestEnv } from "../lib/test-utils";
import type { DeletionBlockerDetail } from "../lib/deletion-blockers";

let teardownReactEnv: (() => void) | undefined;

/** One blocker detail as the wire carries it (work#2120): code +
 * server-rendered meaning — the badge renders the wire, no client map.
 */
function wire(
  code: string,
  meaning: string,
  blockingItems?: DeletionBlockerDetail["blocking_items"],
): DeletionBlockerDetail {
  return blockingItems == null ? { code, meaning } : { code, meaning, blocking_items: blockingItems };
}

function renderBadge(deletable?: boolean | null, blockers?: readonly DeletionBlockerDetail[] | null) {
  let renderer!: TestRenderer.ReactTestRenderer;
  act(() => {
    renderer = TestRenderer.create(
      <DeletionBadge deletable={deletable} blockers={blockers} />,
    );
  });
  return renderer;
}

beforeEach(() => {
  teardownReactEnv = setupReactTestEnv();
});

afterEach(() => {
  teardownReactEnv?.();
  teardownReactEnv = undefined;
});

describe("DeletionBadge (the runs-list chip, work#1842)", () => {
  test("absent derivation fields render nothing (fail-open display)", () => {
    for (const deletable of [undefined, null]) {
      const renderer = renderBadge(deletable, undefined);
      expect(renderer.toJSON()).toBeNull();
    }
  });

  test("a deletable run wears the quiet mint mark (work#1950: the column chip)", () => {
    const renderer = renderBadge(true, []);
    const json = renderer.toJSON() as { props: { className: string; title: string } };
    expect(json.props.title).toBe("This run can be deleted.");
    expect(json.props.className).toContain("text-mint");
    expect(json.props.className).not.toContain("text-fg-muted");
    expect(JSON.stringify(renderer.toJSON())).toContain("Deletable");
  });

  test("a blocked run wears the coral count chip with the reasons as its title", () => {
    const renderer = renderBadge(false, [
      wire("open_linked_items", "A directly linked item is open."),
      wire("pr_open", "The run's pull request is open, or its state is unknown."),
    ]);
    const json = renderer.toJSON() as { props: { className: string; title: string } };
    expect(JSON.stringify(renderer.toJSON())).toContain("Delete blocked · 2");
    expect(json.props.title).toBe(
      "This run can't be deleted yet — a directly linked item is open; the run's pull request is open, or its state is unknown.",
    );
    expect(json.props.className).toContain("text-coral");
    expect(json.props.className).not.toContain("text-fg-muted");
  });

  test("open_linked_items names its concrete items in the title", () => {
    const renderer = renderBadge(false, [
      wire("open_linked_items", "A directly linked item is open.", [
        { item_key: "denkhaus/work#5", item_state: "open" },
      ]),
    ]);
    const json = renderer.toJSON() as { props: { title: string } };
    expect(json.props.title).toContain(
      "a directly linked item is open (denkhaus/work#5 is open)",
    );
  });

  test("duplicate codes are not deduplicated here — the count is the reasons' length", () => {
    // The server names each code once (the evaluator's declaration
    // order); the badge trusts the wire and counts what it names.
    const renderer = renderBadge(false, [wire("run_active", "The run is not terminal.")]);
    expect(JSON.stringify(renderer.toJSON())).toContain("Delete blocked · 1");
  });

  test("a blocked run with no readable codes keeps the chip without a count", () => {
    const renderer = renderBadge(false, []);
    const json = renderer.toJSON() as { props: { title: string } };
    expect(JSON.stringify(renderer.toJSON())).toContain("Delete blocked");
    expect(JSON.stringify(renderer.toJSON())).not.toContain("· ");
    expect(json.props.title).toBe("The delete door refuses this run.");
  });

  test("an unknown code stays visible in the title, not dropped", () => {
    const renderer = renderBadge(false, [
      wire("pr_open", "The run's pull request is open, or its state is unknown."),
      // A legacy string entry (an older server) carries no meaning: the
      // fallback keeps the code visible.
      { code: "mystery_blocker" },
    ]);
    const json = renderer.toJSON() as { props: { title: string } };
    expect(json.props.title).toContain("another reason blocks it (mystery_blocker)");
  });
});

describe("DeletionIndicatorValue (the run overview's plain text)", () => {
  test("deletable reads quiet mint", () => {
    let renderer!: TestRenderer.ReactTestRenderer;
    act(() => {
      renderer = TestRenderer.create(<DeletionIndicatorValue deletable blockers={[]} />);
    });
    const json = renderer.toJSON() as { props: { className: string } };
    expect(JSON.stringify(renderer.toJSON())).toContain("Deletable");
    expect(json.props.className).toContain("text-mint");
  });

  test("blocked reads coral with the reasons in plain text", () => {
    let renderer!: TestRenderer.ReactTestRenderer;
    act(() => {
      renderer = TestRenderer.create(
        <DeletionIndicatorValue
          deletable={false}
          blockers={[wire("untriaged_observations", "A record's derived triage state is `untriaged`.")]}
        />,
      );
    });
    expect(JSON.stringify(renderer.toJSON())).toContain(
      "Not deletable — a record's derived triage state is `untriaged`.",
    );
  });

  test("blocked without readable codes names the refusal alone", () => {
    let renderer!: TestRenderer.ReactTestRenderer;
    act(() => {
      renderer = TestRenderer.create(
        <DeletionIndicatorValue deletable={false} blockers={null} />,
      );
    });
    expect(JSON.stringify(renderer.toJSON())).toContain("Not deletable.");
  });
});
