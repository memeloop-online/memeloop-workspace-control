import type { MessageKey } from "./i18n";
import type { WorkspaceDiagnostic, WorkspaceDiagnosticCode, WorkspaceResponse, WorkspaceRuntimeStatus, WorkspaceRuntimeView } from "./types";

const factKeys: Record<WorkspaceDiagnosticCode, MessageKey> = {
  ssh_timeout: "diagnosticSshTimeout",
  memory_high: "diagnosticMemoryHigh",
  home_full: "diagnosticHomeFull",
  temporary_full: "diagnosticTemporaryFull",
  home_inodes_exhausted: "diagnosticHomeInodesExhausted",
  temporary_inodes_exhausted: "diagnosticTemporaryInodesExhausted",
  container_restarting: "diagnosticContainerRestarting",
};

/** Where a diagnostic action leads in the UI. */
export type DiagnosticActionTarget = "inspect_processes" | "resource_settings" | "view_events" | "refresh";

const targetKeys: Record<DiagnosticActionTarget, MessageKey> = {
  inspect_processes: "diagnosticActionInspectProcesses",
  resource_settings: "diagnosticActionReviewStorage",
  view_events: "diagnosticActionViewEvents",
  refresh: "retryRuntime",
};

/** The backend orders diagnostics by priority; the first entry is primary. */
export function primaryDiagnostic(diagnostics: WorkspaceDiagnostic[] | undefined): WorkspaceDiagnostic | null {
  return diagnostics && diagnostics.length > 0 ? diagnostics[0] : null;
}

export function diagnosticFactKey(code: WorkspaceDiagnosticCode): MessageKey {
  return factKeys[code];
}

/** Process inspection needs explicit backend support, connect permission, and unrestricted SSH. */
export function processInspectionAllowed(status: Pick<WorkspaceRuntimeStatus, "process_inspection_supported"> | undefined, canConnect: boolean, restrictedSsh: boolean): boolean {
  return status?.process_inspection_supported === true && canConnect && !restrictedSsh;
}

/** Resolves a diagnostic action to a UI target; process inspection falls back to resource settings when unavailable. */
export function diagnosticActionTarget(diagnostic: WorkspaceDiagnostic, inspectAllowed: boolean): DiagnosticActionTarget {
  switch (diagnostic.action) {
    case "inspect_processes": return inspectAllowed ? "inspect_processes" : "resource_settings";
    case "review_storage": return "resource_settings";
    case "view_events": return "view_events";
    case "retry": return "refresh";
  }
}

export function diagnosticTargetLabelKey(target: DiagnosticActionTarget): MessageKey {
  return targetKeys[target];
}

/** While SSH is timing out, process inspection can only explain itself and offer a restart. */
export type SshTimeoutRescue = "sampling_failed" | "view_only";

/**
 * Rescue affordance for an SSH timeout: either sampling failed outright, or
 * the snapshot carries no terminatable process and stays view-only. Anything
 * else — including a healthy SSH probe — stays undisturbed.
 * `sampling_failed` must only come from the sampling request itself, never
 * from a failed termination, so a 409 there is not misreported.
 * Unlike the banner, this does not require an empty diagnostics list:
 * production always carries the array, so gating on it would make the
 * rescue unreachable whenever any diagnostic coexists.
 */
export function sshTimeoutRescue(
  runtime: Pick<WorkspaceRuntimeView, "diagnostics" | "ssh_endpoint_health"> | undefined,
  state: { samplingFailed: boolean; rows: number; terminatable: boolean },
): SshTimeoutRescue | null {
  if (runtime?.ssh_endpoint_health !== "unavailable") return null;
  if (state.samplingFailed) return "sampling_failed";
  if (state.rows > 0 && !state.terminatable) return "view_only";
  return null;
}

/** Workspaces whose latest runtime observation reports at least one diagnostic. */
export function workspacesWithDiagnostics(workspaces: WorkspaceResponse[], runtime: Record<string, WorkspaceRuntimeView | undefined>): WorkspaceResponse[] {
  return workspaces.filter((item) => (runtime[item.workspace.id]?.diagnostics?.length ?? 0) > 0);
}
