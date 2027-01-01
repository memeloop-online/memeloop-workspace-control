import assert from "node:assert/strict";
import test from "node:test";
import type { StorageMoveProgress, WorkspaceStorageMoveStatus } from "../types.ts";
import {
  MOVE_RATE_STALE_AFTER_S,
  formatMoveElapsed,
  moveProgressSegments,
  workspaceMovePhaseLabelKey,
  workspaceMoveStatusLabelKey,
  workspaceMoveVisible,
} from "./moveProgressPresentation.ts";

const size = (bytes: number) => `${bytes} B`;

function move(
  stage: StorageMoveProgress["stage"],
  extra: Partial<StorageMoveProgress> = {},
): WorkspaceStorageMoveStatus {
  return {
    phase: "copying",
    target_node: "worker-2",
    progress: { stage, archive_bytes: 0, observed_at: 1_000_000, ...extra },
  };
}

test("delta stages map to their own badge labels", () => {
  assert.equal(workspaceMovePhaseLabelKey(move("delta_connect")), "workspaceMoveDeltaConnect");
  assert.equal(workspaceMovePhaseLabelKey(move("delta_hardlinks")), "workspaceMoveDeltaScanning");
  assert.equal(workspaceMovePhaseLabelKey(move("delta_rsync")), "workspaceMoveDeltaCopying");
  assert.equal(workspaceMovePhaseLabelKey(move("delta_sync")), "workspaceMoveDeltaFlushing");
  assert.equal(workspaceMovePhaseLabelKey(move("delta_proof")), "workspaceMoveDeltaVerifying");
  assert.equal(workspaceMovePhaseLabelKey(move("home")), "workspaceMoveCopyingHome");
  assert.equal(workspaceMovePhaseLabelKey(move("temporary")), "workspaceMoveCopyingTemporary");
  assert.equal(workspaceMovePhaseLabelKey(move("verifying")), "shrinkPhaseVerifying");
  const waiting: WorkspaceStorageMoveStatus = { phase: "copying", target_node: "worker-2", progress: null };
  assert.equal(workspaceMovePhaseLabelKey(waiting), "workspaceMoveCopying");
});

test("a queued seed transfer shows the live delta stage labels", () => {
  for (const [stage, key] of [
    ["delta_connect", "workspaceMoveDeltaConnect"],
    ["delta_hardlinks", "workspaceMoveDeltaScanning"],
    ["delta_rsync", "workspaceMoveDeltaCopying"],
    ["delta_sync", "workspaceMoveDeltaFlushing"],
    ["delta_proof", "workspaceMoveDeltaVerifying"],
  ] as const) {
    assert.equal(workspaceMovePhaseLabelKey({ ...move(stage), phase: "queued" }), key);
  }
  const seeding: WorkspaceStorageMoveStatus = { phase: "queued", target_node: "worker-2", progress: null };
  assert.equal(workspaceMovePhaseLabelKey(seeding), "workspaceMovePreparing");
});

test("only a reclaimed migration leaves the current-status display", () => {
  for (const phase of ["completed", "failed", "reclaiming"] as const) {
    assert.equal(workspaceMoveVisible({ ...move("verifying"), phase }), true);
  }
  assert.equal(workspaceMoveVisible({ ...move("verifying"), phase: "reclaimed" }), false);
});

test("migration labels retain the source or destination copy context", () => {
  for (const [phase, key] of [
    ["resuming", "workspaceMoveResuming"],
    ["rolling_back", "workspaceMoveRollingBack"],
    ["completed", "workspaceMoveCompleted"],
    ["failed", "workspaceMoveFailed"],
    ["reclaiming", "workspaceMoveReclaiming"],
  ] as const) {
    assert.equal(workspaceMovePhaseLabelKey({ ...move("verifying"), phase }), key);
  }
});

test("paused migrations and rollbacks keep their manual-recovery labels", () => {
  assert.equal(workspaceMoveStatusLabelKey({ ...move("home"), paused: true }), "workspaceMovePaused");
  assert.equal(workspaceMoveStatusLabelKey({
    ...move("home"), phase: "rolling_back", paused: true,
  }), "workspaceRollbackPaused");
  assert.equal(workspaceMoveStatusLabelKey({ ...move("home"), phase: "failed" }), "workspaceMoveFailed");
});

test("archive samples keep the compressed-total sentence only", () => {
  const segments = moveProgressSegments(
    { stage: "temporary", archive_bytes: 4096, observed_at: 1_000_000 },
    1_000_030,
    "en",
    size,
  );
  assert.deepEqual(segments, [
    { key: "workspaceMoveTransferred", values: { size: "4096 B" } },
  ]);
});

test("delta samples show transferred, fresh rate, scanned entries, and elapsed", () => {
  const segments = moveProgressSegments(
    {
      stage: "delta_rsync",
      archive_bytes: 0,
      observed_at: 1_000_000,
      transferred_bytes: 2048,
      bytes_per_second: 512,
      scanned_entries: 1_234_567,
      elapsed_ms: 61_000,
    },
    1_000_030,
    "en",
    size,
  );
  assert.deepEqual(segments, [
    { key: "workspaceMoveDeltaTransferred", values: { size: "2048 B" } },
    { key: "workspaceMoveDeltaRate", values: { rate: "512 B/s" } },
    { key: "workspaceMoveDeltaScanned", values: { count: "1,234,567" } },
    { key: "workspaceMoveDeltaElapsed", values: { duration: "1:01" } },
  ]);
});

test("a stale rate is hidden while the other segments stay", () => {
  const progress = {
    stage: "delta_rsync",
    archive_bytes: 0,
    observed_at: 1_000_000,
    transferred_bytes: 2048,
    bytes_per_second: 512,
    elapsed_ms: 2_000,
  } satisfies StorageMoveProgress;
  const fresh = moveProgressSegments(progress, 1_000_000 + MOVE_RATE_STALE_AFTER_S, "en", size);
  assert.ok(fresh.some((segment) => segment.key === "workspaceMoveDeltaRate"));
  const stale = moveProgressSegments(progress, 1_000_000 + MOVE_RATE_STALE_AFTER_S + 1, "en", size);
  assert.deepEqual(stale.map((segment) => segment.key), [
    "workspaceMoveDeltaTransferred",
    "workspaceMoveDeltaElapsed",
  ]);
});

test("delta samples without optional fields show no fabricated numbers", () => {
  const segments = moveProgressSegments(
    { stage: "delta_connect", archive_bytes: 0, observed_at: 1_000_000 },
    1_000_010,
    "en",
    size,
  );
  assert.deepEqual(segments, []);
  const scanning = moveProgressSegments(
    { stage: "delta_hardlinks", archive_bytes: 0, observed_at: 1_000_000, scanned_entries: 12, elapsed_ms: 400 },
    1_000_010,
    "en",
    size,
  );
  assert.deepEqual(scanning.map((segment) => segment.key), [
    "workspaceMoveDeltaScanned",
    "workspaceMoveDeltaElapsed",
  ]);
});

test("elapsed time formats as m:ss and h:mm:ss", () => {
  assert.equal(formatMoveElapsed(0), "0:00");
  assert.equal(formatMoveElapsed(-5), "0:00");
  assert.equal(formatMoveElapsed(400), "0:00");
  assert.equal(formatMoveElapsed(1_500), "0:02");
  assert.equal(formatMoveElapsed(59_400), "0:59");
  assert.equal(formatMoveElapsed(61_000), "1:01");
  assert.equal(formatMoveElapsed(3_661_000), "1:01:01");
  assert.equal(formatMoveElapsed(36_000_000), "10:00:00");
});
