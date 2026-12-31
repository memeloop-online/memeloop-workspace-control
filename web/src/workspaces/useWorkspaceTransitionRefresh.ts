import { useEffect, useEffectEvent, useRef } from "react";
import type { ApiClient } from "../api";
import type { Workspace, WorkspaceResponse } from "../types";

export function isOwnTransition(workspace: Workspace, userId: string): boolean {
  return workspace.owner_id === userId && (
    workspace.state === "provisioning" || workspace.state === "starting" ||
    workspace.state === "restarting" || workspace.state === "stopping"
  );
}

// A newer list, action or settings response supersedes a pending detail read,
// even if it replaced the row without changing its workspace generation.
export function updateWorkspaceRow(item: WorkspaceResponse, updated: WorkspaceResponse, previous?: WorkspaceResponse) {
  if (previous && item !== previous) return item;
  if (updated.workspace.id !== item.workspace.id || updated.workspace.generation < item.workspace.generation) return item;
  // Only the list endpoint includes storage move progress.
  return previous ? { ...updated, storage_move: item.storage_move } : updated;
}

export function useWorkspaceTransitionRefresh(
  api: ApiClient,
  userId: string,
  visibleItems: WorkspaceResponse[],
  onChange: (updated: WorkspaceResponse, previous: WorkspaceResponse) => void,
) {
  const pending = visibleItems.filter(({ workspace }) => isOwnTransition(workspace, userId));
  const tracking = pending.length > 0;
  const reading = useRef(new Set<string>());

  // Use the current rows on every tick without restarting the timer on renders.
  const currentRows = useEffectEvent(() => pending);
  const publish = useEffectEvent(onChange);
  useEffect(() => {
    if (!tracking) return;
    let active = true;
    const refresh = async (item: WorkspaceResponse) => {
      const { id } = item.workspace;
      if (reading.current.has(id)) return;
      reading.current.add(id);
      try {
        const updated = await api.workspaceDetail(id);
        if (active && updated.workspace.state !== item.workspace.state && currentRows().includes(item)) {
          publish(updated, item);
        }
      } catch {
        // A transient read failure leaves the last snapshot and normal page refresh intact.
      } finally {
        reading.current.delete(id);
      }
    };
    const timer = window.setInterval(() => {
      if (document.visibilityState === "visible") currentRows().forEach((item) => void refresh(item));
    }, 1_000);
    return () => { active = false; window.clearInterval(timer); };
  }, [api, userId, tracking]);
}
