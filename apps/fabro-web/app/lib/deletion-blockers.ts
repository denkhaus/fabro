import type { ErrorResponseEntry } from "@qltysh/fabro-api-client";

/**
 * The deletion blocker vocabulary (ADR-0057, denkhaus/work#2120): every
 * blocker the door names rides the wire as its detail — the code, its
 * SERVER-RENDERED meaning, and for `open_linked_items` the concrete
 * items behind the code. The web keeps no client-side meaning map: the
 * meanings here come off the wire, so a new server code (the
 * `open_current_work_item` drift, the map's missing 10th row) renders
 * its server text instead of "another reason blocks it". The delete
 * door refuses a blocked run with `409`, code `run_not_deletable`, and
 * lists the details in the error entry's `meta.deletion_blockers` —
 * the same details ride the batch delete's per-item `error` entries
 * and the run summary's `deletion_blockers`. The web surface never
 * dumps the raw envelope: every detail renders through its meaning,
 * so the list badge, the detail reasons, and the taught refusal all
 * speak the same vocabulary.
 */

/** One item behind the `open_linked_items` blocker (work#2120): the
 * concrete evidence the code names — the item key and the state the
 * evaluator read. */
export interface DeletionBlockerItem {
  item_key: string;
  item_state?: string | null;
}

/** One deletion blocker as the wire carries it: the code, its
 * server-rendered meaning, and — for `open_linked_items` only — the
 * concrete items behind the code. `meaning` may be empty only for a
 * legacy string entry an older server sent; the describe fallback
 * keeps such a code visible, never dropped. */
export interface DeletionBlockerDetail {
  code: string;
  meaning?: string | null;
  blocking_items?: readonly DeletionBlockerItem[] | null;
}

/** The delete door's machine-readable refusal code. */
export const RUN_NOT_DELETABLE_CODE = "run_not_deletable";

/** The blocker detail the wire shape implies for a bare code (a legacy
 * string entry): visible, meaning unknown until the server answers
 * with the detail shape. */
function legacyDetail(code: string): DeletionBlockerDetail {
  return { code, meaning: null, blocking_items: null };
}

function parseDetail(entry: unknown): DeletionBlockerDetail | null {
  if (typeof entry === "string") return legacyDetail(entry);
  if (entry == null || typeof entry !== "object") return null;
  const record = entry as Record<string, unknown>;
  const code = record.code;
  if (typeof code !== "string" || code.length === 0) return null;
  const meaning = record.meaning;
  const blockingItems = record.blocking_items;
  return {
    code,
    meaning: typeof meaning === "string" ? meaning : null,
    blocking_items: Array.isArray(blockingItems)
      ? blockingItems.filter(
          (item): item is DeletionBlockerItem =>
            item != null &&
            typeof item === "object" &&
            typeof (item as Record<string, unknown>).item_key === "string",
        )
      : null,
  };
}

/**
 * The blocker details carried by an error entry's `meta` bag, in server
 * order. The wire carries `{code, meaning, items?}` objects
 * (work#2120); a legacy string entry from an older server parses as a
 * bare code so no reason is silently dropped. Anything else the server
 * might put in `meta` is ignored.
 */
export function deletionBlockersFromMeta(
  meta: ErrorResponseEntry["meta"] | undefined,
): DeletionBlockerDetail[] {
  if (meta == null || typeof meta !== "object") return [];
  const raw = (meta as Record<string, unknown>).deletion_blockers;
  if (!Array.isArray(raw)) return [];
  return raw.map(parseDetail).filter((detail): detail is DeletionBlockerDetail => detail !== null);
}

/**
 * The blocker details behind a delete refusal, or null when the error
 * is not one. A refusal with no readable details returns an empty list
 * — the caller then speaks of the refusal without naming reasons.
 */
export function deletionRefusalBlockers(
  error: Pick<ErrorResponseEntry, "code" | "meta"> | undefined | null,
): DeletionBlockerDetail[] | null {
  if (error == null || error.code !== RUN_NOT_DELETABLE_CODE) return null;
  return deletionBlockersFromMeta(error.meta);
}

/** One server-rendered meaning as a taught clause: the sentence minus
 * its trailing period, first letter lowercased — the server's meanings
 * are display sentences ("A directly linked item is open."), and the
 * toast and badge titles compose them after an em dash or semicolon. */
function meaningClause(meaning: string): string {
  const clause = meaning.trim().replace(/\.$/, "");
  return clause.length > 0 ? clause.charAt(0).toLowerCase() + clause.slice(1) : clause;
}

/** One blocker as a taught clause: the server-rendered meaning, the
 * `open_linked_items` items named behind it; an unknown code stays
 * visible, not dropped. */
export function describeDeletionBlocker(detail: DeletionBlockerDetail): string {
  const meaning = detail.meaning?.trim();
  if (meaning != null && meaning.length > 0) {
    return detail.code === "open_linked_items" && (detail.blocking_items?.length ?? 0) > 0
      ? `${meaningClause(meaning)} (${describeDeletionBlockerItems(detail)})`
      : meaningClause(meaning);
  }
  return `another reason blocks it (${detail.code})`;
}

/** One item state as it reads in a taught clause: the display
 * vocabulary's spelling (in_progress reads "in progress"), the raw
 * state for anything the map has not met. */
const ITEM_STATE_LABEL: Record<string, string> = {
  open: "open",
  in_progress: "in progress",
  merged: "merged",
  closed: "closed",
};

/** The concrete items behind an `open_linked_items` blocker: each named
 * with its key and the state the evaluator read — the refusal's
 * evidence (work#2120), so the operator can verify the blocker without
 * the API doors. */
function describeDeletionBlockerItems(detail: DeletionBlockerDetail): string {
  return (detail.blocking_items ?? [])
    .map(
      (item) =>
        `${item.item_key} is ${ITEM_STATE_LABEL[item.item_state ?? ""] ?? item.item_state ?? "open"}`,
    )
    .join(", ");
}

export function describeDeletionBlockers(details: readonly DeletionBlockerDetail[]): string[] {
  return details.map(describeDeletionBlocker);
}

/**
 * The taught refusal for a blocked run: the reasons in plain text,
 * never a raw dump of the envelope. An empty detail list (a refusal
 * whose meta carried nothing readable) speaks of the refusal without
 * naming reasons.
 */
export function deletionRefusalMessage(details: readonly DeletionBlockerDetail[]): string {
  if (details.length === 0) return "This run can't be deleted right now.";
  return `This run can't be deleted yet — ${describeDeletionBlockers(details).join("; ")}.`;
}
