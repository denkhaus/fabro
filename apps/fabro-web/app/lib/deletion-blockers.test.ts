import { describe, expect, test } from "bun:test";

import {
  DELETION_BLOCKER_CODES,
  DELETION_BLOCKER_MEANINGS,
  describeDeletionBlocker,
  describeDeletionBlockers,
  deletionBlockerCodesFromMeta,
  deletionRefusalBlockers,
  RUN_NOT_DELETABLE_CODE,
} from "./deletion-blockers";

describe("deletion blocker vocabulary (denkhaus/work#1842)", () => {
  test("every code carries a human meaning", () => {
    expect(DELETION_BLOCKER_CODES).toHaveLength(9);
    for (const code of DELETION_BLOCKER_CODES) {
      const meaning = DELETION_BLOCKER_MEANINGS[code];
      expect(meaning.length).toBeGreaterThan(0);
      expect(meaning).not.toEqual(code);
    }
  });

  test("codes known to the design record all resolve", () => {
    expect(describeDeletionBlocker("run_active")).toBe("the run is still active");
    expect(describeDeletionBlocker("human_needed")).toBe("it waits for a human answer");
    expect(describeDeletionBlocker("live_claim")).toBe("it holds a live work-item claim");
    expect(describeDeletionBlocker("untriaged_observations")).toBe("it has untriaged observations");
    expect(describeDeletionBlocker("filing_blocked")).toBe("an observation's filing is blocked");
    expect(describeDeletionBlocker("open_linked_items")).toBe("a linked work item is still open");
    expect(describeDeletionBlocker("in_progress_linked_items")).toBe("a linked work item is in progress");
    expect(describeDeletionBlocker("pr_open")).toBe("its pull request is open");
    expect(describeDeletionBlocker("publish_without_pr")).toBe("it published a branch without a pull request");
  });

  test("an unknown code stays visible instead of being dropped", () => {
    expect(describeDeletionBlocker("mystery_blocker")).toBe(
      "another reason blocks it (mystery_blocker)",
    );
    expect(describeDeletionBlockers(["pr_open", "mystery_blocker"])).toEqual([
      "its pull request is open",
      "another reason blocks it (mystery_blocker)",
    ]);
  });
});

describe("deletionBlockerCodesFromMeta", () => {
  test("reads the string codes from meta.deletion_blockers", () => {
    expect(
      deletionBlockerCodesFromMeta({
        deletable: false,
        deletion_blockers: ["run_active", "pr_open"],
      }),
    ).toEqual(["run_active", "pr_open"]);
  });

  test("ignores non-string entries and non-array bags", () => {
    expect(deletionBlockerCodesFromMeta({ deletion_blockers: [1, "pr_open", null] })).toEqual(["pr_open"]);
    expect(deletionBlockerCodesFromMeta({ deletion_blockers: "run_active" })).toEqual([]);
    expect(deletionBlockerCodesFromMeta({ deletable: false })).toEqual([]);
    expect(deletionBlockerCodesFromMeta(undefined)).toEqual([]);
    expect(deletionBlockerCodesFromMeta(null)).toEqual([]);
    expect(deletionBlockerCodesFromMeta("run_active")).toEqual([]);
  });
});

describe("deletionRefusalBlockers", () => {
  const refusal = (meta: unknown) => ({
    status: "409",
    title:  "Conflict",
    detail: "run r1 is not deletable: run_active",
    code:   RUN_NOT_DELETABLE_CODE,
    meta,
  });

  test("a run_not_deletable entry yields its codes", () => {
    expect(deletionRefusalBlockers(refusal({ deletable: false, deletion_blockers: ["run_active"] })))
      .toEqual(["run_active"]);
  });

  test("a refusal without readable codes yields an empty list, not null", () => {
    expect(deletionRefusalBlockers(refusal(undefined))).toEqual([]);
    expect(deletionRefusalBlockers(refusal({}))).toEqual([]);
  });

  test("null for any other error shape", () => {
    expect(deletionRefusalBlockers(undefined)).toBeNull();
    expect(deletionRefusalBlockers(null)).toBeNull();
    expect(
      deletionRefusalBlockers({ status: "409", title: "Conflict", detail: "no", code: "stale_token", meta: {} }),
    ).toBeNull();
  });
});
