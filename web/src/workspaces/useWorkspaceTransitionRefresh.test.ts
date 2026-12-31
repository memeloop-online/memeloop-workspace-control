import assert from "node:assert/strict";
import test from "node:test";
import type { WorkspaceResponse, WorkspaceState } from "../types.ts";
import { isOwnTransition, updateWorkspaceRow } from "./useWorkspaceTransitionRefresh.ts";

function row(state: WorkspaceState, generation = 3) {
  return { workspace: { id: "w", owner_id: "me", generation, state } } as WorkspaceResponse;
}

test("only the owner's pending startup and stop transitions need fast detail reads", () => {
  for (const state of ["provisioning", "starting", "restarting", "stopping"] as const) {
    assert.equal(isOwnTransition(row(state).workspace, "me"), true);
    assert.equal(isOwnTransition(row(state).workspace, "someone-else"), false);
  }
  for (const state of ["ready", "failed", "stopped", "deleting", "deleted"] as const) {
    assert.equal(isOwnTransition(row(state).workspace, "me"), false);
  }
});

test("the detail supplies connection data without removing list-only move progress", () => {
  const starting = row("starting");
  starting.storage_move = { phase: "resuming", target_node: "node", progress: null };
  const ready = row("ready");
  ready.ssh_connection = { alias: "workspace" } as WorkspaceResponse["ssh_connection"];
  const updated = updateWorkspaceRow(starting, ready, starting);
  assert.equal(updated.workspace.state, "ready");
  assert.equal(updated.ssh_connection, ready.ssh_connection);
  assert.equal(updated.storage_move, starting.storage_move);
});

test("late startup reads cannot undo newer operations or same-generation list updates", () => {
  const initial = row("restarting");
  const failed = row("failed");
  const newer = row("starting", 4);
  assert.equal(updateWorkspaceRow(failed, row("ready"), initial), failed);
  assert.equal(updateWorkspaceRow(newer, row("ready"), initial), newer);
  assert.equal(updateWorkspaceRow(initial, row("ready", 2), initial), initial);
  assert.equal(updateWorkspaceRow(initial, newer), newer);
});
