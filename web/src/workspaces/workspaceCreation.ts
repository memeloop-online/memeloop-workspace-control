import type { Resources, WorkspaceTemplate } from "../types";

type ResourceDraft = Record<keyof Resources, string>;
type ResourceTemplate = Pick<WorkspaceTemplate, "pod_requests" | "resources">;

export function workspaceResourceOverride(
  draft: ResourceDraft | null,
  template: ResourceTemplate | undefined,
): { resources: Resources | null; invalid: boolean } {
  if (!draft || !template) return { resources: null, invalid: false };
  const resources = {
    cpu_millis: Number(draft.cpu_millis),
    memory_mib: Number(draft.memory_mib),
    disk_gib: Number(draft.disk_gib),
    gpu_count: Number(draft.gpu_count),
  };
  const invalid = Object.values(draft).some((value) => value.trim() === "")
    || !Object.values(resources).every(Number.isSafeInteger)
    || resources.cpu_millis < template.pod_requests.cpu_millis
    || resources.memory_mib < template.pod_requests.memory_mib
    || resources.disk_gib < 1
    || resources.gpu_count < 0;
  if (invalid) return { resources: null, invalid: true };
  return { resources: sameResources(resources, template.resources) ? null : resources, invalid: false };
}

function sameResources(left: Resources, right: Resources): boolean {
  return left.cpu_millis === right.cpu_millis
    && left.memory_mib === right.memory_mib
    && left.disk_gib === right.disk_gib
    && left.gpu_count === right.gpu_count;
}
