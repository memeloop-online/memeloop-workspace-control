import type { MessageKey } from "../i18n";
import type { WorkspaceDiagnostic, WorkspaceDiagnosticCode, WorkspaceResponse, WorkspaceRuntimeStatus, WorkspaceRuntimeView } from "../types";

const factKeys: Record<WorkspaceDiagnosticCode, MessageKey> = {
  ssh_timeout: "diagnosticSshTimeout",
  memory_high: "diagnosticMemoryHigh",
  home_full: "diagnosticHomeFull",
  temporary_full: "diagnosticTemporaryFull",
  home_inodes_exhausted: "diagnosticHomeInodesExhausted",
  temporary_inodes_exhausted: "diagnosticTemporaryInodesExhausted",
  container_restarting: "diagnosticContainerRestarting",
};

export function canAdjustHomeForFindings(findings: WorkspaceDiagnostic[]): boolean {
  return findings.some(f => f.code === "home_full" && f.action === "review_storage");
}

export function diagnosticFactKey(code: WorkspaceDiagnosticCode): MessageKey {
  return factKeys[code];
}

/** Process inspection needs explicit backend support, connect permission, and unrestricted SSH. */
export function processInspectionAllowed(status: Pick<WorkspaceRuntimeStatus, "process_inspection_supported"> | undefined, canConnect: boolean, restrictedSsh: boolean): boolean {
  return status?.process_inspection_supported === true && canConnect && !restrictedSsh;
}

/** While SSH is timing out, process inspection can only explain itself and offer a restart. */
export type SshTimeoutRescue = "sampling_failed" | "view_only";

/**
 * Rescue affordance for an SSH timeout: either sampling failed outright, or
 * the snapshot carries no terminatable process and stays view-only. Anything
 * else — including a healthy SSH probe — stays undisturbed.
 * `sampling_failed` must only come from the sampling request itself, never
 * from a failed termination, so a 409 there is not misreported.
 * Other concurrent findings must not mask a failed SSH probe.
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
  return workspaces.filter(({ workspace }) => {
    const status = runtime[workspace.id];
    return status?.ssh_endpoint_health === "unavailable" || !!status?.diagnostics?.length;
  });
}
