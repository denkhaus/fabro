import { Link } from "react-router";

import { ciConfig, columnStatusDisplay, deriveCiStatus } from "../../data/runs";
import type { RunWithStatus } from "../../data/runs";
import { formatRelativeTime } from "../../lib/format";
import { principalDisplay } from "../../lib/principal-display";
import { InlineMarkdown } from "../inline-markdown";
import { DeletionBadge } from "../deletion-indicator";
import { PullRequestChip } from "../pull-request-chip";
import { SizeChip } from "../size-chip";
import { Tooltip } from "../ui";
import { WorkItemLink, isWorkItemKey } from "../work-item-link";
import { RowActionsMenu } from "./row-actions-menu";
import { SelectionCheckbox } from "./selection-checkbox";
import type { ToggleableColumn } from "./toggleable-column";

function listLifecycleStatusLabel(
  run: Pick<RunWithStatus, "status" | "statusLabel" | "lifecycleStatusLabel">,
): string | null {
  if (run.lifecycleStatusLabel == null || run.lifecycleStatusLabel === run.statusLabel) {
    return null;
  }
  if (run.status === "initializing") return null;
  return run.lifecycleStatusLabel;
}

/** One category column's counts (the painpoints and deferred
 * columns): the triaged share before the total, the triaged count in
 * the coral tone while untriaged work remains (the attention the old
 * untriaged count carried), muted otherwise. The notes column passes
 * `totalOnly`: a note is born `none` — it cannot be triaged (work#2000)
 * — so its untriaged share is structurally zero and a triage fraction
 * would be a meaningless quantity. */
function ObservationCategoryCell({
  counts,
  noun,
  totalOnly = false,
}: {
  counts: { total: number; untriaged: number } | undefined;
  noun: string;
  totalOnly?: boolean;
}) {
  const triaged = counts ? counts.total - counts.untriaged : 0;
  if (totalOnly) {
    return (
      <td
        className="whitespace-nowrap px-3 py-2.5 text-right font-mono text-xs tabular-nums"
        title={
          counts
            ? `${counts.total} ${noun}(s) (context worth keeping, no action demand)`
            : undefined
        }
      >
        {counts ? (
          <span className="text-fg-muted">{counts.total}</span>
        ) : (
          <span className="text-fg-muted">—</span>
        )}
      </td>
    );
  }
  return (
    <td
      className="whitespace-nowrap px-3 py-2.5 text-right font-mono text-xs tabular-nums"
      title={
        counts
          ? `${triaged} of ${counts.total} ${noun}(s) triaged (linked to a work item)${counts.untriaged > 0 ? `; ${counts.untriaged} untriaged` : ""}`
          : undefined
      }
    >
      {counts ? (
        <>
          {counts.untriaged > 0 ? (
            <span className="text-coral">{triaged}</span>
          ) : (
            <span className="text-fg-3">{triaged}</span>
          )}
          <span className="text-fg-muted"> / {counts.total}</span>
        </>
      ) : (
        <span className="text-fg-muted">—</span>
      )}
    </td>
  );
}

export function RunTableRow({
  run,
  hiddenColumns,
  selected,
  onToggleSelected,
}: {
  run: RunWithStatus;
  hiddenColumns: Set<ToggleableColumn>;
  selected: boolean;
  onToggleSelected: (id: string) => void;
}) {
  const statusDisplay = columnStatusDisplay[run.status];
  const creator = principalDisplay(run.createdBy);
  const show = (col: ToggleableColumn) => !hiddenColumns.has(col);
  // The archive mark (work#1546): the Archived column carries it when
  // visible; hidden, the title chip keeps it. Keyed on the archived
  // flag, never the lifecycle label — the state is the label.
  const lifecycleLabel = run.archived
    ? show("archived")
      ? null
      : "Archived"
    : listLifecycleStatusLabel(run);

  return (
    <tr
      className={`group relative border-b border-line transition-colors last:border-b-0 ${selected ? "bg-overlay/30" : "hover:bg-overlay/40"}`}
    >
      <td className="relative z-10 w-8 whitespace-nowrap px-3 py-2.5">
        <SelectionCheckbox
          checked={selected}
          onChange={() => onToggleSelected(run.id)}
          ariaLabel={selected ? `Deselect run ${run.title}` : `Select run ${run.title}`}
        />
      </td>
      <td className="whitespace-nowrap px-3 py-2.5">
        <span className="inline-flex items-center gap-2">
          <span
            className={`size-1.5 shrink-0 rounded-full ${statusDisplay.dot}`}
            aria-hidden="true"
          />
          <span className={`font-mono text-xs ${statusDisplay.text}`}>{run.statusLabel}</span>
        </span>
      </td>
      {/* The deletable indicator (work#1950): its own column directly
          after the status column — the list's only indicator surface.
          Fail-open: absent derivation fields render an empty cell. */}
      <td className="whitespace-nowrap px-3 py-2.5">
        <DeletionBadge deletable={run.deletable} blockers={run.deletionBlockers} />
      </td>
      {show("archived") && (
        <td className="whitespace-nowrap px-3 py-2.5">
          {run.archived && (
            <span className="rounded-full border border-line px-1.5 py-0.5 font-mono text-[11px] uppercase tracking-wide text-fg-muted">
              Archived
            </span>
          )}
        </td>
      )}
      {show("created_by") && (
        <td className="relative z-10 w-8 whitespace-nowrap px-3 py-2.5">
          <Tooltip label={creator.label}>
            <span className="inline-flex shrink-0" aria-label={`Created by ${creator.label}`}>
              {creator.glyph}
            </span>
          </Tooltip>
        </td>
      )}
      {show("repo") && (
        <td className="whitespace-nowrap px-3 py-2.5 font-mono text-xs font-medium text-teal-500">
          {run.repo}
        </td>
      )}
      <td className="w-full max-w-0 px-3 py-2.5">
        <div className="flex min-w-0 items-center gap-2">
          <Link
            to={`/runs/${run.id}`}
            className="min-w-0 truncate text-sm text-fg-2 before:absolute before:inset-0 hover:text-fg"
          >
            <InlineMarkdown content={run.title} className="truncate" />
          </Link>
          {lifecycleLabel != null && (
            <span className="relative z-10 rounded-full border border-line px-1.5 py-0.5 font-mono text-[11px] uppercase tracking-wide text-fg-muted">
              {lifecycleLabel}
            </span>
          )}
          {run.comments != null && run.comments > 0 && (
            <span className="relative z-10 inline-flex shrink-0 items-center gap-1 font-mono text-xs text-fg-muted">
              <svg viewBox="0 0 16 16" fill="currentColor" className="size-3" aria-hidden="true">
                <path d="M1 2.75C1 1.784 1.784 1 2.75 1h10.5c.966 0 1.75.784 1.75 1.75v7.5A1.75 1.75 0 0 1 13.25 12H9.06l-2.573 2.573A1.458 1.458 0 0 1 4 13.543V12H2.75A1.75 1.75 0 0 1 1 10.25Zm1.75-.25a.25.25 0 0 0-.25.25v7.5c0 .138.112.25.25.25h2a.75.75 0 0 1 .75.75v2.19l2.72-2.72a.749.749 0 0 1 .53-.22h4.5a.25.25 0 0 0 .25-.25v-7.5a.25.25 0 0 0-.25-.25Z" />
              </svg>
              {run.comments}
            </span>
          )}
        </div>
      </td>
      {show("work_item") && (
        <td className="whitespace-nowrap px-3 py-2.5 font-mono text-xs">
          {run.workItem ? (
            <WorkItemLink
              itemKey={run.workItem}
              state={run.workItemState}
              stale={run.workItemStateStale}
              className="relative z-10 hover:underline"
            />
          ) : run.claimedSeedId != null && isWorkItemKey(run.claimedSeedId) ? (
            // The durable association (denkhaus/work#2058): the claim
            // released and the summary's field cleared, but the seed id
            // still names the item — the key renders linked in the
            // neutral color; no live state is this row's to paint.
            <WorkItemLink itemKey={run.claimedSeedId} className="relative z-10 hover:underline" />
          ) : (
            <span className="text-fg-muted">—</span>
          )}
        </td>
      )}
      {show("painpoints") && (
        <ObservationCategoryCell counts={run.observationCounts?.painpoints} noun="painpoint" />
      )}
      {show("notes") && (
        <ObservationCategoryCell counts={run.observationCounts?.notes} noun="note" totalOnly />
      )}
      {show("deferred") && (
        <ObservationCategoryCell counts={run.observationCounts?.deferred} noun="deferred" />
      )}
      {show("workflow") && (
        <td className="whitespace-nowrap px-3 py-2.5 font-mono text-xs text-fg-3">
          {run.workflow}
        </td>
      )}
      {show("created") && (
        <td
          className="whitespace-nowrap px-3 py-2.5 font-mono text-xs text-fg-muted"
          title={run.createdAt ?? undefined}
        >
          {run.createdAt != null ? formatRelativeTime(run.createdAt) : ""}
        </td>
      )}
      {show("updated") && (
        <td
          className="whitespace-nowrap px-3 py-2.5 text-right font-mono text-xs text-fg-muted"
          title={run.lastEventAt ?? undefined}
        >
          {run.lastEventAt != null ? formatRelativeTime(run.lastEventAt) : ""}
        </td>
      )}
      {show("elapsed") && (
        <td className="whitespace-nowrap px-3 py-2.5 text-right font-mono text-xs text-fg-muted">
          {run.elapsed}
        </td>
      )}
      {show("size") && (
        <td className="relative z-10 px-3 py-2.5 text-center whitespace-nowrap">
          {run.size != null && <SizeChip size={run.size} totalUsdMicros={run.totalUsdMicros} />}
        </td>
      )}
      {show("changes") && (
        <td className="whitespace-nowrap px-3 py-2.5 text-right font-mono text-xs tabular-nums">
          {run.additions != null && (
            <span className="text-mint">+{run.additions.toLocaleString()}</span>
          )}
          {run.additions != null && run.deletions != null && " "}
          {run.deletions != null && (
            <span className="text-coral">-{run.deletions.toLocaleString()}</span>
          )}
        </td>
      )}
      {show("pr") && (
        <td className="whitespace-nowrap px-3 py-2.5 text-right">
          {run.pullRequestUrl && run.number != null && (
            <span className="relative z-10 inline-flex items-center justify-end gap-1.5">
              <PullRequestChip
                number={run.number}
                url={run.pullRequestUrl}
                state={run.pullRequestState}
              >
                {run.checks != null && (
                  <span
                    className={`size-1.5 rounded-full ${ciConfig[deriveCiStatus(run.checks)].dot}`}
                  />
                )}
              </PullRequestChip>
            </span>
          )}
        </td>
      )}
      <td className="relative z-10 w-10 whitespace-nowrap px-3 py-2.5 text-right">
        <RowActionsMenu run={run} />
      </td>
    </tr>
  );
}
