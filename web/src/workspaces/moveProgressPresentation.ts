import type { MessageKey } from "../i18n";
import type { StorageMoveProgress, StorageShrinkPhase, WorkspaceStorageMoveStatus } from "../types";
// Explicit extension: the unit tests load this module through node directly.
import { storageShrinkPhaseLabelKey } from "./storageShrink.ts";

/** The controller samples helper logs every 30 s and helpers report every 10 s.
 *  An older rate belongs to a finished or stalled transfer and is hidden. */
export const MOVE_RATE_STALE_AFTER_S = 90;

export function isDeltaMoveStage(stage: StorageMoveProgress["stage"]): boolean {
  return stage.startsWith("delta_");
}

/** Reclamation is the end of the migration's current-status presentation. */
export function workspaceMoveVisible(move: Pick<WorkspaceStorageMoveStatus, "phase">): boolean {
  return move.phase !== "reclaimed";
}

export function workspaceMovePhaseLabelKey(move: WorkspaceStorageMoveStatus): MessageKey {
  if (move.phase === "queued" || move.phase === "copying") {
    switch (move.progress?.stage) {
      case "home": return "workspaceMoveCopyingHome";
      case "temporary": return "workspaceMoveCopyingTemporary";
      case "verifying": return "shrinkPhaseVerifying";
      case "delta_connect": return "workspaceMoveDeltaConnect";
      case "delta_hardlinks": return "workspaceMoveDeltaScanning";
      case "delta_rsync": return "workspaceMoveDeltaCopying";
      case "delta_sync": return "workspaceMoveDeltaFlushing";
      case "delta_proof": return "workspaceMoveDeltaVerifying";
    }
  }
  const labels: Partial<Record<StorageShrinkPhase, MessageKey>> = {
    queued: "workspaceMovePreparing",
    copying: "workspaceMoveCopying",
    switching: "workspaceMoveSwitching",
    resuming: "workspaceMoveResuming",
    rolling_back: "workspaceMoveRollingBack",
    completed: "workspaceMoveCompleted",
    failed: "workspaceMoveFailed",
    reclaiming: "workspaceMoveReclaiming",
  };
  return labels[move.phase] ?? storageShrinkPhaseLabelKey(move.phase);
}

export function workspaceMoveStatusLabelKey(move: WorkspaceStorageMoveStatus): MessageKey {
  if (move.paused) return move.phase === "rolling_back" ? "workspaceRollbackPaused" : "workspaceMovePaused";
  return workspaceMovePhaseLabelKey(move);
}

/** Clock-style elapsed time: m:ss under an hour, then h:mm:ss. */
export function formatMoveElapsed(ms: number): string {
  const total = Math.max(0, Math.round(ms / 1000));
  const seconds = String(total % 60).padStart(2, "0");
  const minutes = Math.floor(total / 60) % 60;
  const hours = Math.floor(total / 3600);
  return hours > 0 ? `${hours}:${String(minutes).padStart(2, "0")}:${seconds}` : `${minutes}:${seconds}`;
}

export interface MoveProgressSegment {
  key: MessageKey;
  values: Record<string, string | number>;
}

/** Caption segments for one progress sample. Samples written before delta
 *  progress existed carry only archive_bytes and keep the old sentence. */
export function moveProgressSegments(
  progress: StorageMoveProgress,
  nowSeconds: number,
  locale: string,
  formatSize: (bytes: number) => string,
): MoveProgressSegment[] {
  const segments: MoveProgressSegment[] = [];
  if (progress.transferred_bytes != null) {
    segments.push({
      key: "workspaceMoveDeltaTransferred",
      values: { size: formatSize(progress.transferred_bytes) },
    });
  } else if (!isDeltaMoveStage(progress.stage)) {
    segments.push({
      key: "workspaceMoveTransferred",
      values: { size: formatSize(progress.archive_bytes) },
    });
  }
  const rateStale = nowSeconds - progress.observed_at > MOVE_RATE_STALE_AFTER_S;
  if (progress.bytes_per_second != null && !rateStale) {
    segments.push({
      key: "workspaceMoveDeltaRate",
      values: { rate: `${formatSize(progress.bytes_per_second)}/s` },
    });
  }
  if (progress.scanned_entries != null) {
    segments.push({
      key: "workspaceMoveDeltaScanned",
      values: { count: progress.scanned_entries.toLocaleString(locale) },
    });
  }
  if (progress.elapsed_ms != null) {
    segments.push({
      key: "workspaceMoveDeltaElapsed",
      values: { duration: formatMoveElapsed(progress.elapsed_ms) },
    });
  }
  return segments;
}
