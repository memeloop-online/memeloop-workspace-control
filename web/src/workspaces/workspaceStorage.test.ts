import assert from "node:assert/strict";
import test from "node:test";
import { sharedHomeScratchClaim, showStorageOperationVolumeDetails, storageCapacityReading, storageDraftsAfterEdit, storageResizeDraft, syncedHomeFromTotal, syncedStorageTotal, type StorageDrafts } from "./workspaceStorage.ts";

const binding = { namespace: "workspaces", claim_name: "claim-a", claim_uid: "uid-a", capacity_gib: 30 };

const separate = { originalHome: 40, originalTemporary: 20, sharedStorage: false, canSetTemporary: false };

test("a move includes every changed size but in-place shrink excludes growth", () => {
  const draft = storageResizeDraft({ ...separate, home: "37", temporary: "2001" });
  assert.deepEqual(draft.changes, { home_gib: 37, temporary_storage_gib: 2001 });
  assert.deepEqual(draft.shrink, { home_gib: 37 });
  const reverse = storageResizeDraft({ ...separate, home: "42", temporary: "11" });
  assert.deepEqual(reverse.shrink, { temporary_storage_gib: 11 });
});

test("a directly editable temporary volume is saved separately from shrink", () => {
  const sizes = { ...separate, home: "30", temporary: "9" };
  const stopped = storageResizeDraft({ ...sizes, canSetTemporary: true });
  assert.deepEqual(stopped.changes, { home_gib: 30, temporary_storage_gib: 9 });
  assert.deepEqual(stopped.shrink, { home_gib: 30 });
  assert.deepEqual(storageResizeDraft(sizes).shrink, stopped.changes);
  assert.equal(storageResizeDraft({ ...separate, temporary: "9", canSetTemporary: true }).shrink, null);
});

test("a shared volume ignores hidden temporary edits and never offers shrink", () => {
  const shared = { ...separate, sharedStorage: true, temporary: "invalid" };
  const smaller = storageResizeDraft({ ...shared, home: "39" });
  assert.equal(smaller.invalidTemporary, false);
  assert.equal(smaller.nextHome, 39);
  assert.equal(smaller.shrink, null);
  assert.deepEqual(storageResizeDraft({ ...shared, home: "51", temporary: "9" }).changes, { home_gib: 51 });
});

test("blank and unchanged sizes are omitted; a malformed draft stays distinguishable", () => {
  const blank = storageResizeDraft({ ...separate, home: "", temporary: "20" });
  assert.equal(blank.invalidHome, false);
  assert.equal(blank.nextHome, 40);
  assert.deepEqual(blank.changes, {});
  assert.equal(blank.shrink, null);
  const invalid = storageResizeDraft({ ...separate, home: "1.5", temporary: "0" });
  assert.equal(invalid.invalidHome, true);
  assert.equal(invalid.invalidTemporary, true);
  assert.deepEqual(invalid.changes, {});
});

test("capacity readings distinguish the card's measured size from the requested size", () => {
  const volume = { configured_bytes: 42 * 1024 ** 3, capacity_bytes: 49_376_395_264 };
  assert.deepEqual(storageCapacityReading(42, { ...volume, coverage: "exact" }),
    { label: "workspaceStorageCapacity", bytes: volume.capacity_bytes });
  assert.deepEqual(storageCapacityReading(42, { ...volume, coverage: "stale" }),
    { label: "workspaceStorageLastCapacity", bytes: volume.capacity_bytes });
  assert.equal(storageCapacityReading(42, { ...volume, capacity_bytes: volume.configured_bytes, coverage: "exact" }), null);
  assert.deepEqual(storageCapacityReading(42, { ...volume, capacity_bytes: volume.configured_bytes, coverage: "stale" }),
    { label: "workspaceStorageLastCapacity", bytes: volume.configured_bytes });
});

test("without a usable observation the card's configured size is not presented as measured", () => {
  const volume = { configured_bytes: 42 * 1024 ** 3, capacity_bytes: 46 * 1024 ** 3 };
  assert.equal(storageCapacityReading(42), null);
  assert.equal(storageCapacityReading(42, { ...volume, coverage: "unavailable" }), null);
  assert.equal(storageCapacityReading(42, { ...volume, coverage: "exact", capacity_bytes: null }), null);
  assert.deepEqual(storageCapacityReading(40, { ...volume, coverage: "disabled" }),
    { label: "configuredCapacity", bytes: volume.configured_bytes });
});

test("only active or recoverable storage operations show volume details", () => {
  assert.equal(showStorageOperationVolumeDetails(null), false);
  assert.equal(showStorageOperationVolumeDetails({ phase: "completed" }), false);
  assert.equal(showStorageOperationVolumeDetails({ phase: "reclaimed" }), false);
  assert.equal(showStorageOperationVolumeDetails({ phase: "copying" }), true);
  assert.equal(showStorageOperationVolumeDetails({ phase: "failed" }), true);
  assert.equal(showStorageOperationVolumeDetails({ phase: "rolling_back" }), true);
  assert.equal(showStorageOperationVolumeDetails({ phase: "reclaiming" }), true);
});

test("dynamic volumes use the storage policy before any claims are bound", () => {
  const unbound = { home_volume_binding: null, scratch_volume_binding: null };
  assert.equal(sharedHomeScratchClaim({ ...unbound, storage_policy: { temporary_storage_gib: 0 } }), true);
  assert.equal(sharedHomeScratchClaim({ ...unbound, storage_policy: { temporary_storage_gib: 10 } }), false);
});

test("home and scratch bound to the same claim count as shared storage", () => {
  assert.equal(sharedHomeScratchClaim({ home_volume_binding: binding, scratch_volume_binding: binding }), true);
  assert.equal(sharedHomeScratchClaim({ home_volume_binding: binding, scratch_volume_binding: { ...binding } }), true);
});

test("distinct, partial, or missing bindings are not shared storage", () => {
  const otherUid = { ...binding, claim_uid: "uid-b" };
  const otherName = { ...binding, claim_name: "claim-b" };
  const otherNamespace = { ...binding, namespace: "other" };
  assert.equal(sharedHomeScratchClaim({ home_volume_binding: binding, scratch_volume_binding: otherUid }), false);
  assert.equal(sharedHomeScratchClaim({ home_volume_binding: binding, scratch_volume_binding: otherName }), false);
  assert.equal(sharedHomeScratchClaim({ home_volume_binding: otherNamespace, scratch_volume_binding: binding }), false);
  assert.equal(sharedHomeScratchClaim({ home_volume_binding: binding, scratch_volume_binding: null }), false);
  assert.equal(sharedHomeScratchClaim({ home_volume_binding: null, scratch_volume_binding: binding }), false);
  assert.equal(sharedHomeScratchClaim({ home_volume_binding: undefined, scratch_volume_binding: undefined }), false);
});

test("the storage total is the sum of both volume drafts", () => {
  assert.equal(syncedStorageTotal("20", "10"), "30");
  assert.equal(syncedStorageTotal("2001", "1"), "2002");
  assert.equal(syncedStorageTotal(" 20 ", "10"), "30");
  assert.equal(syncedStorageTotal("", "10"), null);
  assert.equal(syncedStorageTotal("20", ""), null);
  assert.equal(syncedStorageTotal("abc", "10"), null);
  assert.equal(syncedStorageTotal("20.5", "10"), null);
});

test("the persistent disk is the total minus the temporary volume", () => {
  assert.equal(syncedHomeFromTotal("30", "10"), "20");
  assert.equal(syncedHomeFromTotal("12", "10"), "2");
  assert.equal(syncedHomeFromTotal("30", "30"), "0");
  assert.equal(syncedHomeFromTotal("", "10"), null);
  assert.equal(syncedHomeFromTotal("30", ""), null);
  assert.equal(syncedHomeFromTotal("abc", "10"), null);
  assert.equal(syncedHomeFromTotal("30", "1.5"), null);
});

const templateDrafts: StorageDrafts = { disk: "20", temporary: "10", total: "30", totalLocked: false };

test("volume edits update the combined total", () => {
  assert.deepEqual(storageDraftsAfterEdit(templateDrafts, "temporary", "12"), { ...templateDrafts, temporary: "12", total: "32" });
  assert.deepEqual(storageDraftsAfterEdit(templateDrafts, "disk", "27"), { ...templateDrafts, disk: "27", total: "37" });
});

test("an edited total stays authoritative while the temporary draft is incomplete", () => {
  const locked = storageDraftsAfterEdit(templateDrafts, "total", "50");
  assert.deepEqual(locked, { disk: "40", temporary: "10", total: "50", totalLocked: true });
  const cleared = storageDraftsAfterEdit(locked, "temporary", "");
  assert.deepEqual(cleared, { disk: "40", temporary: "", total: "50", totalLocked: true });
  const refilled = storageDraftsAfterEdit(cleared, "temporary", "10");
  assert.deepEqual(refilled, { disk: "40", temporary: "10", total: "50", totalLocked: true }, "the total the user typed is not clobbered");
});

test("editing the disk releases the total lock", () => {
  const locked = storageDraftsAfterEdit(templateDrafts, "total", "50");
  assert.deepEqual(storageDraftsAfterEdit(locked, "disk", "25"), { disk: "25", temporary: "10", total: "35", totalLocked: false });
});

test("cross edits keep one source of truth through the whole sequence", () => {
  let drafts = storageDraftsAfterEdit(templateDrafts, "temporary", "");
  assert.deepEqual(drafts, { disk: "20", temporary: "", total: "30", totalLocked: false });
  drafts = storageDraftsAfterEdit(drafts, "total", "50");
  assert.deepEqual(drafts, { disk: "20", temporary: "", total: "50", totalLocked: true });
  drafts = storageDraftsAfterEdit(drafts, "temporary", "12");
  assert.deepEqual(drafts, { disk: "38", temporary: "12", total: "50", totalLocked: true });
  drafts = storageDraftsAfterEdit(drafts, "disk", "25");
  assert.deepEqual(drafts, { disk: "25", temporary: "12", total: "37", totalLocked: false });
  drafts = storageDraftsAfterEdit(drafts, "temporary", "15");
  assert.deepEqual(drafts, { disk: "25", temporary: "15", total: "40", totalLocked: false });
});

test("an unparseable total is kept as typed without touching the disk", () => {
  const locked = storageDraftsAfterEdit(templateDrafts, "total", "abc");
  assert.deepEqual(locked, { ...templateDrafts, total: "abc", totalLocked: true });
  const blank = storageDraftsAfterEdit(templateDrafts, "total", "");
  assert.deepEqual(blank, { ...templateDrafts, total: "", totalLocked: true });
});
