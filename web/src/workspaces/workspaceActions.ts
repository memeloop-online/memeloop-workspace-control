import type { MessageKey } from "../i18n";
import type { WorkspaceRuntimeStatus, WorkspaceState } from "../types";
import { aggregateRuntimeUsage } from "../workspaceMetrics.ts";

export type WorkspaceAction = "start" | "stop" | "restart" | "delete";

export function actionNeedsConfirmation(action: WorkspaceAction, runtime: WorkspaceRuntimeStatus | undefined): boolean {
  if (action === "start") return false;
  if (action === "stop" || action === "restart") {
    return (runtime ? aggregateRuntimeUsage(runtime).cpuMillis : null) !== 0;
  }
  return true;
}

export function workspaceCardState(
  state: WorkspaceState,
  busyAction: WorkspaceAction | null,
  storageMoveVisible: boolean,
) {
  const running = state === "ready";
  const stopped = state === "stopped";
  const transition = workspaceTransition(state, busyAction);
  const stableRunning = running && !transition;
  return {
    running,
    stopped,
    transition,
    start: !transition && (stopped || state === "failed"),
    stop: stableRunning,
    stopDuringStartup: !busyAction && (state === "provisioning" || state === "starting"),
    restart: stableRunning,
    delete: !transition && state !== "deleting" && state !== "deleted",
    edit: running || stopped || storageMoveVisible,
    adjustStorage: stableRunning,
    showRuntimeStatus: !stopped,
  };
}

function workspaceTransition(
  state: WorkspaceState,
  busyAction: WorkspaceAction | null,
): { action: WorkspaceAction; label: MessageKey } | null {
  if (busyAction) return { action: busyAction, label: actionProgressLabel(busyAction) };
  const transitions: Partial<Record<WorkspaceState, { action: WorkspaceAction; label: MessageKey }>> = {
    provisioning: { action: "start", label: "stateProvisioning" },
    starting: { action: "start", label: actionProgressLabel("start") },
    stopping: { action: "stop", label: actionProgressLabel("stop") },
    restarting: { action: "restart", label: actionProgressLabel("restart") },
    deleting: { action: "delete", label: actionProgressLabel("delete") },
  };
  return transitions[state] ?? null;
}

function actionProgressLabel(action: WorkspaceAction): MessageKey {
  const labels: Record<WorkspaceAction, MessageKey> = {
    start: "stateStarting",
    stop: "stateStopping",
    restart: "stateRestarting",
    delete: "stateDeleting",
  };
  return labels[action];
}
