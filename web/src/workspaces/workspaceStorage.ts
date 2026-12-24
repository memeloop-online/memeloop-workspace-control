import type { WorkspaceHomeVolumeBinding } from "../types";

/** True when the workspace Home and temporary volumes are bound to the same persistent volume claim. */
export function sharedHomeScratchClaim(workspace: {
  home_volume_binding?: WorkspaceHomeVolumeBinding | null;
  scratch_volume_binding?: WorkspaceHomeVolumeBinding | null;
}): boolean {
  const home = workspace.home_volume_binding;
  const scratch = workspace.scratch_volume_binding;
  return home != null
    && scratch != null
    && home.namespace === scratch.namespace
    && home.claim_name === scratch.claim_name
    && home.claim_uid === scratch.claim_uid;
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
