import { parseGiBTarget } from "../shared/volumeSize.ts";
import type { StorageShrinkOperation, WorkspaceHomeVolumeBinding, WorkspaceStorageTelemetry } from "../types";

/** Match the card's capacity source without using a measurement as a resize target. */
export function storageCapacityReading(
  requestedGiB: number,
  telemetry?: Pick<WorkspaceStorageTelemetry, "coverage" | "capacity_bytes" | "configured_bytes">,
) {
  const observed = telemetry?.coverage === "exact" || telemetry?.coverage === "stale" ? telemetry.capacity_bytes : null;
  const bytes = observed ?? telemetry?.configured_bytes;
  const requestedBytes = requestedGiB * 1024 ** 3;
  // An exact reading that repeats the request adds no information. Stale readings
  // retain their provenance even when the capacity has not changed.
  if (bytes == null || (bytes === requestedBytes && telemetry?.coverage !== "stale")) return null;
  const label = observed == null ? "configuredCapacity"
    : telemetry?.coverage === "stale" ? "workspaceStorageLastCapacity" : "workspaceStorageCapacity";
  return { label, bytes } as const;
}

/** Completed volume targets duplicate the current capacity; recovery details stay visible. */
export function showStorageOperationVolumeDetails(
  operation: Pick<StorageShrinkOperation, "phase"> | null,
): boolean {
  return operation !== null && operation.phase !== "completed" && operation.phase !== "reclaimed";
}

/** Dynamic single-volume workspaces have no explicit claim bindings. */
export function sharedHomeScratchClaim(workspace: {
  storage_policy?: { temporary_storage_gib: number };
  home_volume_binding?: WorkspaceHomeVolumeBinding | null;
  scratch_volume_binding?: WorkspaceHomeVolumeBinding | null;
}): boolean {
  return workspace.storage_policy?.temporary_storage_gib === 0
    || sameStorageClaim(workspace.home_volume_binding, workspace.scratch_volume_binding);
}

export function sameStorageClaim(
  home: WorkspaceHomeVolumeBinding | null | undefined,
  scratch: WorkspaceHomeVolumeBinding | null | undefined,
): boolean {
  return home != null
    && scratch != null
    && home.namespace === scratch.namespace
    && home.claim_name === scratch.claim_name
    && home.claim_uid === scratch.claim_uid;
}

/** A move can resize in either direction. In-place growth and a stopped
 * workspace's editable scratch size are submitted as separate operations. */
export function storageResizeDraft(input: {
  home?: string;
  temporary?: string;
  originalHome: number;
  originalTemporary: number;
  sharedStorage: boolean;
  canSetTemporary: boolean;
}) {
  const { originalHome, originalTemporary, sharedStorage, canSetTemporary } = input;
  const parsedHome = parseGiBTarget(input.home ?? "");
  const parsedTemporary = sharedStorage ? undefined : parseGiBTarget(input.temporary ?? "");
  const nextHome = parsedHome ?? originalHome;
  const nextTemporary = parsedTemporary ?? originalTemporary;
  const shrinkHome = !sharedStorage && nextHome < originalHome;
  const shrinkTemporary = !canSetTemporary && nextTemporary < originalTemporary;
  return {
    nextHome, nextTemporary,
    invalidHome: parsedHome === null,
    invalidTemporary: parsedTemporary === null,
    changes: {
      ...(nextHome !== originalHome ? { home_gib: nextHome } : {}),
      ...(nextTemporary !== originalTemporary ? { temporary_storage_gib: nextTemporary } : {}),
    },
    shrink: shrinkHome || shrinkTemporary ? {
      ...(shrinkHome ? { home_gib: nextHome } : {}),
      ...(shrinkTemporary ? { temporary_storage_gib: nextTemporary } : {}),
    } : null,
  };
}

/** Combined capacity of the two volumes, or null while either draft is not a whole number. */
export function syncedStorageTotal(diskDraft: string, temporaryDraft: string): string | null {
  if (diskDraft.trim() === "" || temporaryDraft.trim() === "") return null;
  const disk = Number(diskDraft);
  const temporary = Number(temporaryDraft);
  return Number.isSafeInteger(disk) && Number.isSafeInteger(temporary) ? String(disk + temporary) : null;
}

/** Persistent disk size implied by a combined total, or null while either draft is not a whole number. */
export function syncedHomeFromTotal(totalDraft: string, temporaryDraft: string): string | null {
  if (totalDraft.trim() === "" || temporaryDraft.trim() === "") return null;
  const total = Number(totalDraft);
  const temporary = Number(temporaryDraft);
  return Number.isSafeInteger(total) && Number.isSafeInteger(temporary) ? String(total - temporary) : null;
}

export interface StorageDrafts {
  disk: string;
  temporary: string;
  total: string;
  /** Once the total is edited directly it stays authoritative until the disk is edited. */
  totalLocked: boolean;
}

export type StorageDraftField = "disk" | "temporary" | "total";

/** Applies one field edit to the storage drafts; the most recently chosen source of truth wins. */
export function storageDraftsAfterEdit(current: StorageDrafts, field: StorageDraftField, value: string): StorageDrafts {
  if (field === "total") {
    const disk = syncedHomeFromTotal(value, current.temporary);
    return { ...current, total: value, disk: disk ?? current.disk, totalLocked: true };
  }
  if (field === "temporary" && current.totalLocked) {
    const disk = syncedHomeFromTotal(current.total, value);
    return { ...current, temporary: value, disk: disk ?? current.disk };
  }
  const next: StorageDrafts = { ...current, [field]: value, totalLocked: false };
  const total = syncedStorageTotal(next.disk, next.temporary);
  return total === null ? next : { ...next, total };
}
