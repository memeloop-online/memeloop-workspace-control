import assert from "node:assert/strict";
import test from "node:test";
import { buildkitTarget, buildkitUpdate } from "./buildkitSettings.ts";

test("unchanged settings omit both fields, including on older workspace responses", () => {
  for (const state of ["ready", "stopped"] as const) {
    for (const buildkit of [false, true]) {
      const workspace = { state, buildkit };
      assert.equal(buildkitTarget(workspace), buildkit);
      assert.equal(buildkitTarget({ ...workspace, buildkit_on_start: null }), buildkit);
      assert.equal(buildkitUpdate(workspace, buildkit), null);
      assert.deepEqual(buildkitUpdate(workspace, !buildkit),
        state === "ready" ? { buildkit_on_start: !buildkit } : { buildkit: !buildkit });
    }
  }
});

test("the saved next-start choice initializes the draft; switching back cancels it", () => {
  for (const buildkit of [false, true]) {
    const pending = { buildkit, buildkit_on_start: !buildkit };
    const ready = { ...pending, state: "ready" } as const;
    const stopped = { ...pending, state: "stopped" } as const;
    for (const workspace of [ready, stopped]) {
      assert.equal(buildkitTarget(workspace), !buildkit);
      assert.equal(buildkitUpdate(workspace, !buildkit), null);
    }
    assert.deepEqual(buildkitUpdate(ready, buildkit), { buildkit_on_start: buildkit });
    assert.deepEqual(buildkitUpdate(stopped, buildkit), { buildkit });
  }
});

test("restricted and transitional workspaces never submit a switch", () => {
  assert.equal(buildkitUpdate({ state: "ready", buildkit: false, restricted_ssh: true }, true), null);
  assert.equal(buildkitUpdate({ state: "stopped", buildkit: true, restricted_ssh: true }, false), null);
  assert.equal(buildkitUpdate({ state: "starting", buildkit: true }, false), null);
});
