import type { ReactNode } from "react";
import type {
  ObservationWorkItemLink,
  Principal,
  Run,
  RunObservation,
  SandboxResources,
  SandboxState,
} from "@qltysh/fabro-api-client";
import { Link } from "react-router";

import {
  formatBytesAsMemory,
  formatCpuCores,
  formatUsdMicros,
} from "../lib/format";
import { principalDisplay } from "../lib/principal-display";
import { useRun, useRunArtifacts, useRunObservations, useRunSandboxDetails } from "../lib/queries";
import {
  SANDBOX_LIFECYCLE_DISPLAY,
  sandboxIsReady,
  sandboxLifecycleKind,
} from "../lib/run-sandbox-lifecycle";
import { SANDBOX_STATE_DISPLAY } from "../lib/sandbox-state";
import { DeletionIndicatorValue } from "./deletion-indicator";
import { Tooltip } from "./ui";
import { WorkItemLink } from "./work-item-link";

const LABEL_CLASS =
  "text-[10px] font-medium uppercase tracking-[0.08em] text-fg-muted";
const VALUE_WRAPPER_CLASS = "mt-1.5";
const VALUE_CLASS = "text-sm text-fg";
const VALUE_MONO_CLASS = "text-sm text-fg font-mono tabular-nums";
const EMPTY_VALUE_CLASS = "text-sm text-fg-muted";

function EmptyValue() {
  return <span className={EMPTY_VALUE_CLASS}>Not available</span>;
}

function Skeleton({ widthClass }: { widthClass: string }) {
  return (
    <div
      aria-hidden="true"
      className={`h-4 ${widthClass} animate-pulse rounded bg-overlay`}
    />
  );
}

function Cell({ label, children }: { label: string; children: ReactNode }) {
  return (
    <div>
      <div className={LABEL_CLASS}>{label}</div>
      <div className={VALUE_WRAPPER_CLASS}>{children}</div>
    </div>
  );
}

function CreatedByValue({ actor }: { actor: Principal }) {
  const created = principalDisplay(actor);
  return (
    <div className="flex items-center gap-2">
      {created.glyph}
      <span className={VALUE_CLASS}>{created.label}</span>
    </div>
  );
}

/**
 * A work-item association that survives the claim (denkhaus/work#2058):
 * the served summary's `current_work_item` is claim-backed and the fold
 * clears it at the release (the designed run-end-claim-blind behavior,
 * work#1774/1958) — but the run's observation links stay, and with them
 * the item key and the item's live tracker state.
 */
export interface DurableWorkItem {
  itemKey: string;
  /** The linked item's live state at read time — the same four-state
   * vocabulary every work-item link surface colors by. */
  state: string | null;
  /** True when the null state is a degradation, not a verdict. */
  stale: boolean;
}

/**
 * The durable association from the run's observation link chain: the
 * edge of the highest-seq linked record wins (within one record the
 * last link — the most recently written). Undefined observations and
 * linkless chains answer null — the fallback stays silent, never
 * invents an association.
 */
export function durableWorkItemOf(
  observations: ReadonlyArray<RunObservation> | undefined,
): DurableWorkItem | null {
  let best: { seq: number; link: ObservationWorkItemLink } | null = null;
  for (const observation of observations ?? []) {
    const links = observation.linked_work_items ?? [];
    const link = links[links.length - 1];
    if (link == null) continue;
    if (best == null || observation.seq >= best.seq) {
      best = { seq: observation.seq, link };
    }
  }
  if (best == null) return null;
  return {
    itemKey: best.link.item_key,
    state: best.link.item_state ?? null,
    stale: best.link.item_state_stale ?? false,
  };
}

export interface RunSummaryPanelViewProps {
  run:                Run | null;
  runLoading:         boolean;
  sandboxState:       SandboxState | null;
  sandboxResources:   SandboxResources | null;
  sandboxLoading:     boolean;
  artifactsCount:     number | null;
  artifactsLoading:   boolean;
  /** The durable work-item association from the run's observation link
   * chain (denkhaus/work#2058): fills the Work-item cell when the live
   * claim is gone (released at the exit, the run-end-claim-blind
   * design). Null when the chain carries no link. */
  durableWorkItem:    DurableWorkItem | null;
}

function SandboxValue({
  state,
  resources,
}: {
  state: SandboxState;
  resources: SandboxResources | null;
}) {
  const display = SANDBOX_STATE_DISPLAY[state] ?? SANDBOX_STATE_DISPLAY.unknown;
  const cpu = resources?.cpu_cores;
  const memoryMb = resources?.memory_mb;
  const valueText =
    cpu != null && memoryMb != null
      ? `${formatCpuCores(cpu)} CPU · ${formatBytesAsMemory(memoryMb * 1024 * 1024)}`
      : display.label;

  return (
    <div className="flex items-center gap-2">
      <Tooltip label={display.description}>
        <span
          aria-hidden="true"
          className={`size-2 rounded-full ${display.dot}`}
        />
      </Tooltip>
      <span className={VALUE_CLASS}>{valueText}</span>
    </div>
  );
}

function SandboxLifecycleValue({
  kind,
}: {
  kind: keyof typeof SANDBOX_LIFECYCLE_DISPLAY;
}) {
  const display = SANDBOX_LIFECYCLE_DISPLAY[kind];
  return (
    <div className="flex items-center gap-2">
      <Tooltip label={display.description}>
        <span
          aria-hidden="true"
          className={`size-2 rounded-full ${display.dot}`}
        />
      </Tooltip>
      <span className={`${VALUE_CLASS} ${display.text}`}>{display.label}</span>
    </div>
  );
}

export function RunSummaryPanelView({
  run,
  runLoading,
  sandboxState,
  sandboxResources,
  sandboxLoading,
  artifactsCount,
  artifactsLoading,
  durableWorkItem,
}: RunSummaryPanelViewProps) {
  const diff = run?.diff ?? null;
  const cost = formatUsdMicros(run?.usage.cost?.usd_micros);
  const sandboxKind = sandboxLifecycleKind(run?.sandbox);

  return (
    <div className="rounded-md border border-line bg-panel/60 px-6 py-4">
      <div className="flex flex-wrap items-baseline gap-x-14 gap-y-3">
        <Cell label="Created by">
          {runLoading ? (
            <Skeleton widthClass="w-20" />
          ) : run ? (
            <CreatedByValue actor={run.created_by} />
          ) : (
          <EmptyValue />
          )}
        </Cell>

        <Cell label="Work item">
          {runLoading ? (
            <Skeleton widthClass="w-28" />
          ) : run?.current_work_item ? (
            <WorkItemLink
              itemKey={run.current_work_item}
              state={run.current_work_item_state?.state ?? null}
              stale={run.current_work_item_state?.state_stale}
              className="font-mono text-sm hover:underline"
            />
          ) : durableWorkItem ? (
            // The durable association (denkhaus/work#2058): the live
            // claim ended, the observation link chain still names the
            // item — the key renders as the same state-colored link,
            // the muted note says why no claim rides it.
            <span className="inline-flex items-baseline gap-2">
              <WorkItemLink
                itemKey={durableWorkItem.itemKey}
                state={durableWorkItem.state}
                stale={durableWorkItem.stale}
                className="font-mono text-sm hover:underline"
              />
              {run?.claimed_seed_id != null && (
                <span
                  className="text-xs text-fg-muted"
                  title="The run's live claim ended — the association comes from the run's observation records."
                >
                  (claim ended)
                </span>
              )}
            </span>
          ) : (
            <EmptyValue />
          )}
        </Cell>

        <Cell label="Changes">
          {runLoading ? (
            <Skeleton widthClass="w-32" />
          ) : diff ? (
            <div className="flex items-baseline gap-2 text-sm">
              <span className="font-mono tabular-nums">
                <span className="text-mint">+{diff.additions.toLocaleString()}</span>{" "}
                <span className="text-coral">−{diff.deletions.toLocaleString()}</span>
              </span>
              <span className="text-fg-3">
                in {diff.files_changed.toLocaleString()} {diff.files_changed === 1 ? "file" : "files"}
              </span>
            </div>
          ) : (
          <EmptyValue />
          )}
        </Cell>

        <Cell label="Sandbox">
          {sandboxLoading ? (
            <Skeleton widthClass="w-24" />
          ) : sandboxState ? (
            <SandboxValue state={sandboxState} resources={sandboxResources} />
          ) : sandboxKind ? (
            <SandboxLifecycleValue kind={sandboxKind} />
          ) : (
          <EmptyValue />
          )}
        </Cell>

        <Cell label="Cost">
          {runLoading ? (
            <Skeleton widthClass="w-12" />
          ) : cost != null ? (
            <span className={VALUE_MONO_CLASS}>{cost}</span>
          ) : (
          <EmptyValue />
          )}
        </Cell>

        <Cell label="Artifacts">
          {artifactsLoading ? (
            <Skeleton widthClass="w-8" />
          ) : artifactsCount != null && artifactsCount > 0 ? (
            <span className={VALUE_MONO_CLASS}>{artifactsCount}</span>
          ) : (
          <EmptyValue />
          )}
        </Cell>

        {run?.retried_from && (
          <Cell label="Retried from">
            <Link
              to={`/runs/${encodeURIComponent(run.retried_from)}`}
              className="font-mono text-sm text-teal-500 hover:text-teal-300"
            >
              {run.retried_from.slice(0, 8)}
            </Link>
          </Cell>
        )}

        {/* The deletion indicator (denkhaus/work#1842) is data-conditional
            like retried_from: absent fields (the derivation was not
            evaluated — fail-open) render no cell at all, never a fake
            value. */}
        {run?.deletable != null && (
          <Cell label="Deletion">
            <DeletionIndicatorValue
              deletable={run.deletable}
              blockers={run.deletion_blockers}
            />
          </Cell>
        )}
      </div>
    </div>
  );
}

export function RunSummaryPanel({ runId }: { runId: string }) {
  const runQuery = useRun(runId);
  const sandboxQuery = useRunSandboxDetails(
    sandboxIsReady(runQuery.data?.sandbox) ? runId : undefined,
  );
  const artifactsQuery = useRunArtifacts(runId);
  // The observation link chain (denkhaus/work#2058): the durable
  // association source for the Work-item cell — one extra door read
  // beside the summary's own queries, shared SWR cache with the
  // run's observations tab.
  const observationsQuery = useRunObservations(runId);
  const sandboxReady = sandboxIsReady(runQuery.data?.sandbox);

  return (
    <RunSummaryPanelView
      run={runQuery.data ?? null}
      runLoading={runQuery.isLoading && !runQuery.data}
      sandboxState={sandboxQuery.data?.status.state ?? null}
      sandboxResources={sandboxQuery.data?.status.resources ?? null}
      sandboxLoading={sandboxReady && sandboxQuery.isLoading && !sandboxQuery.data}
      artifactsCount={artifactsQuery.data?.data.length ?? null}
      artifactsLoading={artifactsQuery.isLoading && !artifactsQuery.data}
      durableWorkItem={durableWorkItemOf(observationsQuery.data?.observations)}
    />
  );
}
