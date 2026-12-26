import type { Workspace } from "../types";

type BuildkitSettings = Pick<Workspace, "state" | "buildkit" | "buildkit_on_start" | "restricted_ssh">;

export function buildkitTarget(workspace: BuildkitSettings): boolean {
  return workspace.buildkit_on_start ?? workspace.buildkit;
}

export function buildkitUpdate(workspace: BuildkitSettings, draft: boolean) {
  // Reverting a scheduled change is an edit even if the current value matches.
  if (workspace.restricted_ssh || draft === buildkitTarget(workspace)) return null;
  if (workspace.state === "ready") return { buildkit_on_start: draft };
  if (workspace.state === "stopped") return { buildkit: draft };
  return null;
}
