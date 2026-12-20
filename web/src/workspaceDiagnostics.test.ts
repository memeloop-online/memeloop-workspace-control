import assert from "node:assert/strict";
import test from "node:test";

import type { WorkspaceDiagnostic, WorkspaceResponse, WorkspaceRuntimeView } from "./types.ts";
import { diagnosticActionKey, diagnosticActionTarget, diagnosticFactKey, diagnosticTargetLabelKey, primaryDiagnostic, processInspectionAllowed, workspacesWithDiagnostics } from "./workspaceDiagnostics.ts";

test("the primary diagnostic is the first entry in backend order", () => {
  const diagnostics: WorkspaceDiagnostic[] = [
    { code: "memory_high", action: "inspect_processes", percent: 96 },
    { code: "home_full", action: "review_storage", percent: 91 },
  ];
  assert.deepEqual(primaryDiagnostic(diagnostics), diagnostics[0]);
  assert.equal(primaryDiagnostic([]), null);
  assert.equal(primaryDiagnostic(undefined), null);
});

test("every diagnostic code and action maps to a message key", () => {
  assert.equal(diagnosticFactKey("ssh_timeout"), "diagnosticSshTimeout");
  assert.equal(diagnosticFactKey("memory_high"), "diagnosticMemoryHigh");
  assert.equal(diagnosticFactKey("home_full"), "diagnosticHomeFull");
  assert.equal(diagnosticFactKey("temporary_full"), "diagnosticTemporaryFull");
  assert.equal(diagnosticFactKey("container_restarting"), "diagnosticContainerRestarting");
  assert.equal(diagnosticActionKey("inspect_processes"), "diagnosticActionInspectProcesses");
  assert.equal(diagnosticActionKey("review_storage"), "diagnosticActionReviewStorage");
  assert.equal(diagnosticActionKey("view_events"), "diagnosticActionViewEvents");
  assert.equal(diagnosticActionKey("retry"), "retry");
});

test("only workspaces with at least one diagnostic are flagged", () => {
  const items = [
    { workspace: { id: "a" } },
    { workspace: { id: "b" } },
    { workspace: { id: "c" } },
    { workspace: { id: "d" } },
  ] as WorkspaceResponse[];
  const runtime: Record<string, WorkspaceRuntimeView> = {
    a: { diagnostics: [{ code: "ssh_timeout", action: "retry" }] },
    b: { diagnostics: [] },
    c: {},
  } as Record<string, WorkspaceRuntimeView>;
  assert.deepEqual(workspacesWithDiagnostics(items, runtime).map((item) => item.workspace.id), ["a"]);
  assert.deepEqual(workspacesWithDiagnostics(items, {}), []);
});

test("process inspection requires backend support, connect permission, and unrestricted ssh", () => {
  assert.equal(processInspectionAllowed({ process_inspection_supported: true }, true, false), true);
  assert.equal(processInspectionAllowed({ process_inspection_supported: false }, true, false), false);
  assert.equal(processInspectionAllowed({}, true, false), false);
  assert.equal(processInspectionAllowed(undefined, true, false), false);
  assert.equal(processInspectionAllowed({ process_inspection_supported: true }, false, false), false);
  assert.equal(processInspectionAllowed({ process_inspection_supported: true }, true, true), false);
});

test("memory diagnostics fall back to resource settings when process inspection is unavailable", () => {
  const memory: WorkspaceDiagnostic = { code: "memory_high", action: "inspect_processes", percent: 96 };
  assert.equal(diagnosticActionTarget(memory, true), "inspect_processes");
  assert.equal(diagnosticActionTarget(memory, false), "resource_settings");
  assert.equal(diagnosticActionTarget({ code: "home_full", action: "review_storage", percent: 91 }, true), "resource_settings");
  assert.equal(diagnosticActionTarget({ code: "container_restarting", action: "view_events" }, true), "view_events");
  assert.equal(diagnosticActionTarget({ code: "ssh_timeout", action: "retry" }, true), "refresh");
});

test("every action target maps to a message key", () => {
  assert.equal(diagnosticTargetLabelKey("inspect_processes"), "diagnosticActionInspectProcesses");
  assert.equal(diagnosticTargetLabelKey("resource_settings"), "diagnosticActionReviewStorage");
  assert.equal(diagnosticTargetLabelKey("view_events"), "diagnosticActionViewEvents");
  assert.equal(diagnosticTargetLabelKey("refresh"), "retry");
});
