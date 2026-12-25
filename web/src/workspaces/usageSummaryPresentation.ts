import type { OrganizationUsageSummary, UsageAvailability } from "../types";

export function usagePercentage(actual: number | null, requested: number): number | null {
  if (actual === null || requested <= 0) return null;
  return Math.max(0, Math.round((actual / requested) * 10_000) / 100);
}

export function usageBarPercentage(percentage: number | null): number | null {
  return percentage === null ? null : Math.min(100, percentage);
}

export function availabilityLabel(availability: UsageAvailability): "available" | "unavailable" | "unknown" { return availability; }
export function formatCores(millis: number): string { return String(Number((millis / 1000).toFixed(3))); }
export function formatGiB(mib: number): string { return (mib / 1024).toFixed(mib % 1024 === 0 ? 0 : 1); }
export function formatBytesAsGiB(bytes: number): string { return (bytes / 1024 ** 3).toFixed(bytes % (1024 ** 3) === 0 ? 0 : 1); }

export interface PartialDiskObservation {
  workspaces: number;
  totalWorkspaces: number;
  bytes: number;
}

/**
 * Home-disk sample when the org-wide total is unavailable but some workspaces
 * were observed. Returns null for full coverage, no samples, or unknown counts,
 * where callers keep the previous behavior.
 */
export function partialDiskObservation(summary: OrganizationUsageSummary): PartialDiskObservation | null {
  if (summary.actual.disk_bytes !== null) return null;
  const { observed_disk_bytes: bytes, observed_disk_workspaces: workspaces, total_workspaces: totalWorkspaces } = summary.coverage;
  if (bytes == null || workspaces == null || workspaces <= 0 || workspaces >= totalWorkspaces) return null;
  return { workspaces, totalWorkspaces, bytes };
}
