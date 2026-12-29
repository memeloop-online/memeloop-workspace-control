import type { MessageKey } from "../i18n";
import type {
  StorageShrinkOperation,
  StorageShrinkPhase,
  StorageShrinkRequest,
  StorageShrinkVolume,
  StorageVolumeIdentity,
  WorkspaceHomeVolumeBinding,
  WorkspaceState,
} from "../types";

type OperationStatus = Pick<StorageShrinkOperation, "phase" | "reclaimable" | "sources_retained">;

const GIB_BYTES = 1024 ** 3;

export function storageShrinkPhaseActive(phase: StorageShrinkPhase): boolean {
  return phase !== "completed" && phase !== "failed" && phase !== "reclaimed";
}

export function storageShrinkInFlight(operation: Pick<StorageShrinkOperation, "phase"> | null): boolean {
  return operation !== null && storageShrinkPhaseActive(operation.phase);
}

export function storageShrinkReclaimable(operation: OperationStatus | null): boolean {
  return operation !== null
    && operation.phase === "completed"
    && operation.reclaimable
    && operation.sources_retained;
}

type PauseStatus = Pick<StorageShrinkOperation, "phase" | "error" | "request" | "paused">;

export function storageMovePaused(
  operation: PauseStatus | null,
): boolean {
  if (!operation) return false;
  // Older responses omit paused. An error can remain during active cleanup.
  return operation.paused ?? (operation.request.move_to != null
    && operation.error != null
    && storageShrinkPhaseActive(operation.phase)
    && operation.phase !== "rolling_back"
    && operation.phase !== "reclaiming");
}

export function storageRecoveryActions(
  operation: (PauseStatus & Pick<StorageShrinkOperation, "switched" | "recovery_only">) | null,
  { canManage, canShrink }: { canManage: boolean; canShrink: boolean },
) {
  if (!operation || !storageMovePaused(operation)) return null;
  const { request, switched } = operation;
  // Match StorageMaintenanceAccess::allows_retry, not permission to start a move.
  const allowed = request.upgrade_scratch_runtime ? canManage
    : request.move_to ? canManage || (switched && canShrink) : canShrink;
  if (!allowed) return null;
  const recoveryOnly = operation.recovery_only || operation.phase === "rolling_back" || !request.move_to;
  return { recoveryOnly, canRollback: !recoveryOnly && !switched };
}

// Older controllers kept this text after rollback. Only the recorded phase
// describes what is happening now; the operation has no separate error code.
export function storageMoveCutoverErrorKey(
  operation: PauseStatus & Pick<StorageShrinkOperation, "switched">,
): MessageKey | null {
  if (!operation.request.move_to
    || operation.error !== "online migration exceeded its cutover window; restoring the original volumes") return null;
  if (operation.phase === "failed") {
    return operation.switched ? "workspaceMoveCutoverFailedSwitched" : "workspaceMoveCutoverFailed";
  }
  if (operation.phase === "rolling_back" && !operation.switched && !operation.paused) return "workspaceMoveCutoverRollingBack";
  return "workspaceMoveCutoverTimeout";
}

// Queued moves can already report transfer progress before per-volume usage exists.
export function showStorageVolumeStats(
  operation: Pick<StorageShrinkOperation, "phase" | "request"> | null,
  volume: Pick<StorageShrinkVolume, "used_bytes" | "verified">,
): boolean {
  return operation?.phase !== "queued" || !operation.request.move_to
    || volume.used_bytes !== null || volume.verified;
}

export interface StorageShrinkResumeOperation {
  phase: StorageShrinkPhase;
  switched: boolean;
  resume: boolean;
  sources_retained: boolean;
  reclaimable: boolean;
  request: Pick<StorageShrinkRequest, "home_gib" | "temporary_storage_gib" | "reclaim_source">;
  home: StorageShrinkVolume;
  temporary: StorageShrinkVolume;
  original_home_gib: number;
  original_temporary_storage_gib: number;
}

export interface StorageShrinkResumeContext {
  state: WorkspaceState;
  resources: { disk_gib: number };
  storage_policy: { temporary_storage_gib: number };
  home_volume_binding?: WorkspaceHomeVolumeBinding | null;
  scratch_volume_binding?: WorkspaceHomeVolumeBinding | null;
}

function bindingMatches(
  binding: WorkspaceHomeVolumeBinding | null | undefined,
  expected: WorkspaceHomeVolumeBinding,
): boolean {
  return binding != null
    && binding.namespace === expected.namespace
    && binding.claim_name === expected.claim_name
    && binding.claim_uid === expected.claim_uid
    && binding.capacity_gib === expected.capacity_gib;
}

function volumeIdentityDistinct(source: StorageVolumeIdentity, destination: StorageVolumeIdentity): boolean {
  const populated = [source, destination].every((identity) =>
    [identity.pv_name, identity.pv_uid, identity.csi_driver, identity.csi_volume_handle, identity.storage_class_name]
      .every((value) => typeof value === "string" && value.trim() !== ""));
  return populated
    && source.csi_driver === destination.csi_driver
    && source.storage_class_name === destination.storage_class_name
    && source.pv_name !== destination.pv_name
    && source.pv_uid !== destination.pv_uid
    && source.csi_volume_handle !== destination.csi_volume_handle;
}

function volumeResumeReady(
  volume: StorageShrinkVolume,
  requestTarget: number | undefined,
  currentBinding: WorkspaceHomeVolumeBinding | null | undefined,
  currentGiB: number,
  originalGiB: number,
): boolean {
  if (volume.target_gib === null) {
    if (requestTarget !== undefined || volume.destination !== null || currentGiB !== originalGiB) return false;
    return volume.source === null
      ? currentBinding === null
      : volume.source.capacity_gib === originalGiB && bindingMatches(currentBinding, volume.source);
  }
  const { source, destination, source_volume, destination_volume } = volume;
  return requestTarget === volume.target_gib
    && volume.target_gib > 0
    && volume.target_gib < originalGiB
    && volume.verified
    && volume.used_bytes !== null
    && Number.isSafeInteger(volume.used_bytes)
    && volume.used_bytes >= 0
    && volume.used_bytes < volume.target_gib * GIB_BYTES
    && volume.used_inodes !== null
    && Number.isSafeInteger(volume.used_inodes)
    && volume.used_inodes >= 0
    && source !== null
    && destination !== null
    && source.capacity_gib === originalGiB
    && source.namespace === destination.namespace
    && source.claim_name !== destination.claim_name
    && destination.capacity_gib === volume.target_gib
    && destination.capacity_gib === currentGiB
    && source.claim_uid !== destination.claim_uid
    && source_volume !== null
    && destination_volume !== null
    && volumeIdentityDistinct(source_volume, destination_volume)
    && bindingMatches(currentBinding, destination);
}

export function storageShrinkResumable(
  operation: StorageShrinkResumeOperation | null,
  workspace: StorageShrinkResumeContext | null | undefined,
): boolean {
  if (operation === null || workspace == null) return false;
  if (workspace.state !== "ready") return false;
  if (operation.phase !== "failed" || !operation.switched || !operation.resume) return false;
  if (!operation.sources_retained || operation.reclaimable || operation.request.reclaim_source === true) return false;
  if (operation.home.target_gib === null && operation.temporary.target_gib === null) return false;
  return volumeResumeReady(
    operation.home,
    operation.request.home_gib ?? undefined,
    workspace.home_volume_binding,
    workspace.resources.disk_gib,
    operation.original_home_gib,
  ) && volumeResumeReady(
    operation.temporary,
    operation.request.temporary_storage_gib ?? undefined,
    workspace.scratch_volume_binding,
    workspace.storage_policy.temporary_storage_gib,
    operation.original_temporary_storage_gib,
  );
}

const phaseLabelKeys: Record<StorageShrinkPhase, MessageKey> = {
  queued: "shrinkPhaseQueued",
  stopping: "shrinkPhaseStopping",
  measuring: "shrinkPhaseMeasuring",
  copying: "shrinkPhaseCopying",
  verifying: "shrinkPhaseVerifying",
  switching: "shrinkPhaseSwitching",
  resuming: "shrinkPhaseResuming",
  rolling_back: "shrinkPhaseRollingBack",
  completed: "shrinkPhaseCompleted",
  failed: "shrinkPhaseFailed",
  reclaiming: "shrinkPhaseReclaiming",
  reclaimed: "shrinkPhaseReclaimed",
};

export function storageShrinkPhaseLabelKey(phase: StorageShrinkPhase): MessageKey {
  return phaseLabelKeys[phase] ?? "shrinkPhaseQueued";
}
