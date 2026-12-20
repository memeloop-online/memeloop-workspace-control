import type { MessageKey } from "./i18n";
import type { WorkspaceDiagnostic, WorkspaceDiagnosticAction, WorkspaceDiagnosticCode, WorkspaceResponse, WorkspaceRuntimeStatus, WorkspaceRuntimeView } from "./types";

const factKeys: Record<WorkspaceDiagnosticCode, MessageKey> = {
  ssh_timeout: "diagnosticSshTimeout",
  memory_high: "diagnosticMemoryHigh",
  home_full: "diagnosticHomeFull",
  temporary_full: "diagnosticTemporaryFull",
  container_restarting: "diagnosticContainerRestarting",
};

const actionKeys: Record<WorkspaceDiagnosticAction, MessageKey> = {
  inspect_processes: "diagnosticActionInspectProcesses",
  review_storage: "diagnosticActionReviewStorage",
  view_events: "diagnosticActionViewEvents",
  retry: "retry",
};

/** Where a diagnostic action leads in the UI. */
export type DiagnosticActionTarget = "inspect_processes" | "resource_settings" | "view_events" | "refresh";

const targetKeys: Record<DiagnosticActionTarget, MessageKey> = {
  inspect_processes: "diagnosticActionInspectProcesses",
  resource_settings: "diagnosticActionReviewStorage",
  view_events: "diagnosticActionViewEvents",
  refresh: "retry",
};

/** The backend orders diagnostics by priority; the first entry is primary. */
export function primaryDiagnostic(diagnostics: WorkspaceDiagnostic[] | undefined): WorkspaceDiagnostic | null {
  return diagnostics && diagnostics.length > 0 ? diagnostics[0] : null;
}

export function diagnosticFactKey(code: WorkspaceDiagnosticCode): MessageKey {
  return factKeys[code];
}

export function diagnosticActionKey(action: WorkspaceDiagnosticAction): MessageKey {
  return actionKeys[action];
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

/** Workspaces whose latest runtime observation reports at least one diagnostic. */
export function workspacesWithDiagnostics(workspaces: WorkspaceResponse[], runtime: Record<string, WorkspaceRuntimeView | undefined>): WorkspaceResponse[] {
  return workspaces.filter((item) => (runtime[item.workspace.id]?.diagnostics?.length ?? 0) > 0);
}
