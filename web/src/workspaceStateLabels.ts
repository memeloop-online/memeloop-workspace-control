import type { MessageKey } from "./i18n";
import type { WorkspaceState } from "./types";

export const workspaceStateLabelKeys = {
  provisioning: "stateProvisioning",
  ready: "stateReady",
  stopping: "stateStopping",
  stopped: "stateStopped",
  starting: "stateStarting",
  restarting: "stateRestarting",
  deleting: "stateDeleting",
  deleted: "stateDeleted",
  failed: "stateFailed",
} as const satisfies Record<WorkspaceState, MessageKey>;
