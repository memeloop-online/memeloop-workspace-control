import assert from "node:assert/strict";
import test from "node:test";
import type { WorkspaceRuntimeStatus, WorkspaceState } from "../types.ts";
import { actionNeedsConfirmation, workspaceCardState } from "./workspaceActions.ts";

test("ready workspaces expose stable actions and suspend them during a busy action", () => {
  const ready = workspaceCardState("ready", null, false);
  assert.equal(ready.transition, null);
  assert.equal(ready.start, false);
  assert.equal(ready.stop, true);
  assert.equal(ready.restart, true);
  assert.equal(ready.delete, true);
  assert.equal(ready.edit, true);
  assert.equal(ready.adjustStorage, true);
  assert.equal(ready.showRuntimeStatus, true);

  const busy = workspaceCardState("ready", "stop", false);
  assert.deepEqual(busy.transition, { action: "stop", label: "stateStopping" });
  assert.equal(busy.stop, false);
  assert.equal(busy.restart, false);
  assert.equal(busy.delete, false);
  assert.equal(busy.adjustStorage, false);
  assert.equal(busy.edit, true);
});

test("stopped and failed workspaces retain their distinct action sets", () => {
  const stopped = workspaceCardState("stopped", null, false);
  assert.equal(stopped.start, true);
  assert.equal(stopped.stop, false);
  assert.equal(stopped.restart, false);
  assert.equal(stopped.delete, true);
  assert.equal(stopped.edit, true);
  assert.equal(stopped.adjustStorage, false);
  assert.equal(stopped.showRuntimeStatus, false);

  const failed = workspaceCardState("failed", null, false);
  assert.equal(failed.start, true);
  assert.equal(failed.stop, false);
  assert.equal(failed.edit, false);
  assert.equal(failed.delete, true);
  assert.equal(failed.showRuntimeStatus, true);
});

test("startup keeps its explicit stop action while other transitions stay busy", () => {
  for (const state of ["provisioning", "starting"] as const) {
    const card = workspaceCardState(state, null, false);
    assert.equal(card.transition?.action, "start");
    assert.equal(card.stopDuringStartup, true);
    assert.equal(card.stop, false);
    assert.equal(card.delete, false);
    assert.equal(card.edit, false);
  }
  for (const state of ["stopping", "restarting", "deleting"] as const) {
    const card = workspaceCardState(state, null, false);
    assert.notEqual(card.transition, null);
    assert.equal(card.stopDuringStartup, false);
    assert.equal(card.delete, false);
  }
  assert.equal(workspaceCardState("starting", "stop", false).stopDuringStartup, false);
});

test("deleted workspaces cannot be deleted again and a visible move keeps editing available", () => {
  assert.equal(workspaceCardState("deleted", null, false).delete, false);
  for (const state of ["failed", "stopping"] as WorkspaceState[]) {
    assert.equal(workspaceCardState(state, null, true).edit, true);
  }
});

test("stop and restart skip confirmation only for an observed idle workspace", () => {
  const runtime = (cpu: string) => ({
    metrics: [{ container: "workspace", cpu, memory: "0Mi" }],
  }) as WorkspaceRuntimeStatus;
  assert.equal(actionNeedsConfirmation("start", undefined), false);
  assert.equal(actionNeedsConfirmation("delete", runtime("0m")), true);
  for (const action of ["stop", "restart"] as const) {
    assert.equal(actionNeedsConfirmation(action, undefined), true);
    assert.equal(actionNeedsConfirmation(action, runtime("250m")), true);
    assert.equal(actionNeedsConfirmation(action, runtime("0m")), false);
  }
});
