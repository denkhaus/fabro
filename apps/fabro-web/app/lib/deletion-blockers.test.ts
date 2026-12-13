import { describe, expect, test } from "bun:test";

import {
  RUN_NOT_DELETABLE_CODE,
  deletionBlockersFromMeta,
  deletionRefusalBlockers,
  deletionRefusalMessage,
  describeDeletionBlocker,
  describeDeletionBlockers,
  type DeletionBlockerDetail,
} from "./deletion-blockers";

/** One wire detail as the server sends it (work#2120). */
function detail(
  code: string,
  meaning: string,
  blockingItems?: DeletionBlockerDetail["blocking_items"],
): DeletionBlockerDetail {
  return blockingItems == null
    ? { code, meaning }
    : { code, meaning, blocking_items: blockingItems };
}

function refusal(meta: Record<string, unknown>) {
  return { status: "409", title: "Conflict", detail: "no", code: RUN_NOT_DELETABLE_CODE, meta };
}

describe("deletion blocker vocabulary (denkhaus/work#2120)", () => {
  test("reads the wire details from meta.deletion_blockers", () => {
    expect(
      deletionBlockersFromMeta({
        deletable: false,
        deletion_blockers: [
          { code: "run_active", meaning: "The run is not terminal." },
          {
            code: "open_linked_items",
            meaning: "A directly linked item is open.",
            blocking_items: [{ item_key: "denkhaus/work#12", item_state: "open" }],
          },
        ],
      }),
    ).toEqual([
      { code: "run_active", meaning: "The run is not terminal.", blocking_items: null },
      {
        code: "open_linked_items",
        meaning: "A directly linked item is open.",
        blocking_items: [{ item_key: "denkhaus/work#12", item_state: "open" }],
      },
    ]);
    // Garbage entries are dropped, never crash the parse; a non-array
    // bag reads as no blockers at all.
    expect(deletionBlockersFromMeta({ deletion_blockers: [1, { code: "pr_open" }, null] })).toEqual(
      [{ code: "pr_open", meaning: null, blocking_items: null }],
    );
    expect(deletionBlockersFromMeta({ deletion_blockers: "run_active" })).toEqual([]);
    expect(deletionBlockersFromMeta(undefined)).toEqual([]);
  });

  test("a legacy string entry from an older server parses as a bare code", () => {
    expect(deletionBlockersFromMeta({ deletion_blockers: ["run_active", "pr_open"] })).toEqual([
      { code: "run_active", meaning: null, blocking_items: null },
      { code: "pr_open", meaning: null, blocking_items: null },
    ]);
  });

  test("the refusal reader answers null for non-refusals and codes for refusals", () => {
    expect(deletionRefusalBlockers(undefined)).toBeNull();
    expect(
      deletionRefusalBlockers({
        status: "409",
        title: "Conflict",
        detail: "no",
        code: "stale_token",
        meta: {},
      }),
    ).toBeNull();
    expect(
      deletionRefusalBlockers(refusal({ deletable: false, deletion_blockers: ["run_active"] })),
    ).toEqual([{ code: "run_active", meaning: null, blocking_items: null }]);
  });

  test("describe renders the SERVER meaning — the client map is gone", () => {
    expect(
      describeDeletionBlocker(
        detail("untriaged_observations", "A record's derived triage state is `untriaged`."),
      ),
    ).toBe("a record's derived triage state is `untriaged`");
    // The missing-10th-code drift dies with the map: a code the client
    // has never heard of renders its server meaning (work#2120's
    // open_current_work_item case).
    expect(
      describeDeletionBlocker(
        detail("open_current_work_item", "The run's current work item resolves to an open item."),
      ),
    ).toBe("the run's current work item resolves to an open item");
    // A detail without a meaning (a legacy string entry) stays
    // visible, never dropped.
    expect(describeDeletionBlocker({ code: "mystery_blocker" })).toBe(
      "another reason blocks it (mystery_blocker)",
    );
  });

  test("open_linked_items names its concrete items with their states", () => {
    expect(
      describeDeletionBlocker(
        detail("open_linked_items", "A directly linked item is open.", [
          { item_key: "denkhaus/work#5", item_state: "open" },
          { item_key: "denkhaus/work#7", item_state: "in_progress" },
        ]),
      ),
    ).toBe(
      "a directly linked item is open (denkhaus/work#5 is open, denkhaus/work#7 is in progress)",
    );
    // An items-less open_linked_items detail (a legacy entry) renders
    // its meaning without the evidence parenthetical.
    expect(
      describeDeletionBlocker(detail("open_linked_items", "A directly linked item is open.")),
    ).toBe("a directly linked item is open");
  });

  test("describeDeletionBlockers maps every detail", () => {
    expect(
      describeDeletionBlockers([
        detail("run_active", "The run is not terminal."),
        detail("pr_open", "The run's pull request is open, or its state is unknown."),
      ]),
    ).toEqual([
      "the run is not terminal",
      "the run's pull request is open, or its state is unknown",
    ]);
  });

  test("the taught refusal composes the server meanings", () => {
    expect(
      deletionRefusalMessage([
        detail("run_active", "The run is not terminal."),
        detail("pr_open", "The run's pull request is open, or its state is unknown."),
      ]),
    ).toBe(
      "This run can't be deleted yet — the run is not terminal; the run's pull request is open, or its state is unknown.",
    );
    expect(deletionRefusalMessage([])).toBe("This run can't be deleted right now.");
  });
});
