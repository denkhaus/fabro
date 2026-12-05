import type { ErrorResponseEntry } from "@qltysh/fabro-api-client";

/**
 * The nine deletion blocker codes (ADR-0057, denkhaus/work#1842). The
 * delete door refuses a blocked run with `409`, code
 * `run_not_deletable`, and lists the active codes in the error entry's
 * `meta.deletion_blockers` — the same codes ride the batch delete's
 * per-item `error` entries. The web surface never dumps the raw
 * envelope: every code renders through its human meaning here, so the
 * list badge, the detail reasons, and the taught refusal all speak the
 * same vocabulary.
 */
export type DeletionBlockerCode =
  | "run_active"
  | "human_needed"
  | "live_claim"
  | "untriaged_observations"
  | "filing_blocked"
  | "open_linked_items"
  | "in_progress_linked_items"
  | "pr_open"
  | "publish_without_pr";

export const DELETION_BLOCKER_CODES = [
  "run_active",
  "human_needed",
  "live_claim",
  "untriaged_observations",
  "filing_blocked",
  "open_linked_items",
  "in_progress_linked_items",
  "pr_open",
  "publish_without_pr",
] as const satisfies readonly DeletionBlockerCode[];

/**
 * The human meaning of each code (the #1842 design record). Phrased as
 * clauses that compose after a "can't be deleted yet —" stem, and read
 * as plain-text reasons on the run detail.
 */
export const DELETION_BLOCKER_MEANINGS: Record<DeletionBlockerCode, string> = {
  run_active:                 "the run is still active",
  human_needed:               "it waits for a human answer",
  live_claim:                 "it holds a live work-item claim",
  untriaged_observations:     "it has untriaged observations",
  filing_blocked:             "an observation's filing is blocked",
  open_linked_items:          "a linked work item is still open",
  in_progress_linked_items:   "a linked work item is in progress",
  pr_open:                    "its pull request is open",
  publish_without_pr:         "it published a branch without a pull request",
};

/** The delete door's machine-readable refusal code. */
export const RUN_NOT_DELETABLE_CODE = "run_not_deletable";

export function isDeletionBlockerCode(value: unknown): value is DeletionBlockerCode {
  return typeof value === "string"
    && (DELETION_BLOCKER_CODES as readonly string[]).includes(value);
}

/**
 * The blocker codes carried by an error entry's `meta` bag, in server
 * order. Strings only; anything else the server might put in `meta` is
 * ignored. A newer server may name a code this client doesn't know —
 * unknown codes pass through so no reason is silently dropped.
 */
export function deletionBlockerCodesFromMeta(
  meta: ErrorResponseEntry["meta"] | undefined,
): string[] {
  if (meta == null || typeof meta !== "object") return [];
  const raw = (meta as Record<string, unknown>).deletion_blockers;
  if (!Array.isArray(raw)) return [];
  return raw.filter((code): code is string => typeof code === "string");
}

/**
 * The blocker codes behind a delete refusal, or null when the error is
 * not one. A refusal with no readable codes returns an empty list — the
 * caller then speaks of the refusal without naming reasons.
 */
export function deletionRefusalBlockers(
  error: Pick<ErrorResponseEntry, "code" | "meta"> | undefined | null,
): string[] | null {
  if (error == null || error.code !== RUN_NOT_DELETABLE_CODE) return null;
  return deletionBlockerCodesFromMeta(error.meta);
}

/** One code as a taught clause; unknown codes stay visible, not dropped. */
export function describeDeletionBlocker(code: string): string {
  return isDeletionBlockerCode(code)
    ? DELETION_BLOCKER_MEANINGS[code]
    : `another reason blocks it (${code})`;
}

export function describeDeletionBlockers(codes: readonly string[]): string[] {
  return codes.map(describeDeletionBlocker);
}

/**
 * The taught refusal for a blocked run: the reasons in plain text,
 * never a raw dump of the envelope. An empty code list (a refusal whose
 * meta carried nothing readable) speaks of the refusal without naming
 * reasons.
 */
export function deletionRefusalMessage(codes: string[]): string {
  if (codes.length === 0) return "This run can't be deleted right now.";
  return `This run can't be deleted yet — ${describeDeletionBlockers(codes).join("; ")}.`;
}

