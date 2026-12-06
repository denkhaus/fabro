import type { ToastInput } from "../../components/toast";
import type {
  LifecycleMutationResult,
  PreviewMutationResult,
} from "../../lib/mutations";
import {
  canArchiveRun,
  canCancel,
  canDelete,
  canUnarchive,
  cancellationSuccessMessage,
  mapError,
  type LifecycleAction,
} from "../../lib/run-actions";
import type { RunItem } from "../../data/runs";

export type RunDetailActionResult = PreviewMutationResult | LifecycleMutationResult;

export interface LifecycleToastState {
  activeArchiveToastId: string | null;
  lastProcessed: Record<LifecycleAction, RunDetailActionResult | null>;
}

interface ToastApi {
  push: (toast: ToastInput) => string;
  dismiss: (id: string) => void;
}

export function createLifecycleToastState(): LifecycleToastState {
  return {
    activeArchiveToastId: null,
    lastProcessed: {
      cancel:    null,
      approve:   null,
      deny:      null,
      archive:   null,
      unarchive: null,
    },
  };
}

export function updateLifecycleToastState(
  intent: LifecycleAction,
  result: RunDetailActionResult | undefined,
  stateRef: { current: LifecycleToastState },
  toastApi: ToastApi,
) {
  stateRef.current = handleLifecycleToastResult(
    intent,
    result,
    stateRef.current,
    toastApi,
  );
}

/** The run detail's lifecycle affordances: the state owns the doors and
 * the archived flag owns the unarchive door (work#1546 — the state is
 * the label, the archive is the overlay, never a status). */
export function lifecycleActionVisibility(
  run: Pick<RunItem, "lifecycleStatus" | "archived">,
) {
  return {
    showPrimaryCancel: canCancel(run.lifecycleStatus),
    showArchive: canArchiveRun(run),
    showUnarchive: canUnarchive(run),
    showDelete: canDelete(run.lifecycleStatus),
  };
}

function isLifecycleActionFailure(
  value: RunDetailActionResult,
): value is Extract<LifecycleMutationResult, { ok: false }> {
  return "ok" in value && value.ok === false;
}

export function handleLifecycleToastResult(
  intent: LifecycleAction,
  result: RunDetailActionResult | undefined,
  state: LifecycleToastState,
  toastApi: ToastApi,
): LifecycleToastState {
  if (!result || result.intent !== intent) return state;
  if (state.lastProcessed[intent] === result) return state;

  const nextState: LifecycleToastState = {
    ...state,
    lastProcessed: { ...state.lastProcessed, [intent]: result },
  };

  if (isLifecycleActionFailure(result)) {
    toastApi.push({ message: mapError(result.error, intent), tone: "error" });
    return nextState;
  }

  if (intent === "cancel") {
    toastApi.push({
      message: cancellationSuccessMessage(result.run),
    });
    return nextState;
  }

  if (intent === "approve") {
    toastApi.push({ message: "Run approved." });
    return nextState;
  }

  if (intent === "deny") {
    toastApi.push({ message: "Run denied." });
    return nextState;
  }

  if (state.activeArchiveToastId) {
    toastApi.dismiss(state.activeArchiveToastId);
  }

  if (intent === "archive") {
    return {
      ...nextState,
      activeArchiveToastId: toastApi.push({ message: "Run archived." }),
    };
  }

  toastApi.push({ message: "Run restored." });
  return { ...nextState, activeArchiveToastId: null };
}
