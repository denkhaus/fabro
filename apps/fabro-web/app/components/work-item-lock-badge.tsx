import { LockIcon } from "./icons";

/**
 * The operator lock's indicator (denkhaus/work#2058): the lock lives in
 * the store, not the tracker (denkhaus/work#1420), and the work-item
 * doors overlay it truthfully — the web simply never rendered it, so
 * the operator read a locked item as free to claim. The badge renders
 * for a served `locked: true` only: an unlocked item, or a door that
 * omitted the field, renders nothing — never a fake verdict either
 * way.
 */

const LOCK_TOOLTIP =
  "Operator lock: not grantable by the claim pool or the grant door; the lane is untouched.";

export function WorkItemLockBadge({ locked }: { locked?: boolean | null }) {
  if (!locked) return null;
  return (
    <span
      title={LOCK_TOOLTIP}
      className="inline-flex items-center gap-1 rounded-full border border-amber/40 px-1.5 py-0.5 font-mono text-[11px] uppercase tracking-wide text-amber"
    >
      <LockIcon className="size-3" />
      locked
    </span>
  );
}
