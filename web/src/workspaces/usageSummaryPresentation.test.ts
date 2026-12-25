import assert from "node:assert/strict";
import test from "node:test";
import type { OrganizationUsageSummary } from "../types.ts";
import { formatBytesAsGiB, formatCores, partialDiskObservation, usageBarPercentage, usagePercentage } from "./usageSummaryPresentation.ts";

test("small nonzero CPU usage is not displayed as idle", () => {
  assert.equal(formatCores(22), "0.022");
  assert.equal(formatCores(1), "0.001");
  assert.equal(formatCores(1_025), "1.025");
  assert.equal(formatCores(6_000), "6");
  assert.equal(formatCores(0), "0");
});

test("actual usage percentage compares runtime observation with requested capacity", () => {
  assert.equal(usagePercentage(1_500, 1_000), 150);
  assert.equal(usageBarPercentage(usagePercentage(1_500, 1_000)), 100);
  assert.equal(usagePercentage(250, 1_000), 25);
  assert.equal(usagePercentage(22, 27_000), 0.08);
  assert.equal(usagePercentage(null, 1_000), null);
  assert.equal(usagePercentage(0, 0), null);
});

test("disk observations are displayed from bytes without treating null as zero", () => {
  assert.equal(formatBytesAsGiB(3 * 1024 ** 3), "3");
  assert.equal(formatBytesAsGiB(1536 * 1024 ** 2), "1.5");
});

function usageSummary(coverage: Partial<OrganizationUsageSummary["coverage"]>, diskBytes: number | null = null): OrganizationUsageSummary {
  return {
    total_count: 17,
    state_counts: {},
    requested: { cpu_millis: 0, memory_mib: 0, disk_gib: 0, gpu_count: 0 },
    temporary_requested_gib: 0,
    actual: { cpu_millis: null, memory_mib: null, disk_bytes: diskBytes, temporary_bytes: null },
    observed_at: null,
    availability: { cpu: "unknown", memory: "unknown", disk: "unknown", temporary: "unknown" },
    coverage: { total_workspaces: 17, eligible_workspaces: 17, template_label_coverage: "complete", ...coverage },
  };
}

test("partial disk coverage surfaces observed samples only when the org total is unknown", () => {
  const bytes = Math.round(291.7 * 1024 ** 3);
  assert.deepEqual(
    partialDiskObservation(usageSummary({ observed_disk_bytes: bytes, observed_disk_workspaces: 16 })),
    { workspaces: 16, totalWorkspaces: 17, bytes },
  );
  // Full coverage keeps the previous behavior based on the org-wide total.
  assert.equal(partialDiskObservation(usageSummary({ observed_disk_bytes: bytes, observed_disk_workspaces: 17 }, bytes)), null);
  // No usable measurement or no samples keeps the unavailable/unknown display.
  assert.equal(partialDiskObservation(usageSummary({ observed_disk_bytes: null, observed_disk_workspaces: 16 })), null);
  assert.equal(partialDiskObservation(usageSummary({ observed_disk_bytes: 0, observed_disk_workspaces: 0 })), null);
  // An unknown sample count cannot be labeled as n/N, so it falls back too.
  assert.equal(partialDiskObservation(usageSummary({ observed_disk_bytes: bytes, observed_disk_workspaces: null })), null);
});
