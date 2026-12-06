import assert from "node:assert/strict";
import test from "node:test";

import {
  containerNameLabelKey,
  containerStateLabelKey,
  formatDurationSeconds,
  startupStageLabelKey,
} from "./workspaceStartup.ts";

test("formats startup durations for the timeline", () => {
  assert.equal(formatDurationSeconds(null), "—");
  assert.equal(formatDurationSeconds(0.4), "<1 s");
  assert.equal(formatDurationSeconds(12), "12 s");
  assert.equal(formatDurationSeconds(83), "1 m 23 s");
  assert.equal(formatDurationSeconds(600), "10 m 0 s");
  assert.equal(formatDurationSeconds(Number.NaN), "—");
});

test("maps known stage, container, and state names to labels", () => {
  assert.equal(startupStageLabelKey("PodScheduled"), "startupStagePodScheduled");
  assert.equal(startupStageLabelKey("PodReadyToStartContainers"), "startupStagePodReadyToStartContainers");
  assert.equal(startupStageLabelKey("Initialized"), "startupStageInitialized");
  assert.equal(startupStageLabelKey("Ready"), "startupStageReady");
  assert.equal(startupStageLabelKey("CustomStage"), null);
  assert.equal(containerNameLabelKey("workspace-scratch-init"), "containerNameWorkspaceScratchInit");
  assert.equal(containerNameLabelKey("workspace-bootstrap"), "containerNameWorkspaceBootstrap");
  assert.equal(containerNameLabelKey("buildkit-bootstrap"), "containerNameBuildkitBootstrap");
  assert.equal(containerNameLabelKey("workspace"), null);
  assert.equal(containerStateLabelKey("running"), "containerStateRunning");
  assert.equal(containerStateLabelKey("Waiting"), "containerStateWaiting");
  assert.equal(containerStateLabelKey("terminated"), "containerStateTerminated");
  assert.equal(containerStateLabelKey("paused"), null);
});
