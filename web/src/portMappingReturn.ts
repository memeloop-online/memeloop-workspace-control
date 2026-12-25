import { safeBootstrapUrl } from "./portMappings.ts";

/**
 * Return path for a browser that opened a port-mapping URL without a session.
 * The gateway bounces to the MWC main site with
 * `#mwc-port=<mapping id>&workspace=<workspace id>&next=<original path>`;
 * after the normal sign-in the UI mints a one-time bootstrap ticket and
 * replaces the tab with it. The entry lives only in this tab's session
 * storage and is consumed by the first attempt, so it cannot bounce the tab
 * back later or authorize twice.
 */
export interface PendingPortMapping {
  workspaceId: string;
  mappingId: string;
  /** Original relative path with query, decoded from the fragment. */
  next: string;
  /** Set once the automatic OIDC start fired so a failed round trip cannot loop. */
  oidcStarted?: boolean;
}

const PENDING_KEY = "mwc.pending-port-mapping";
// These values become path segments of an authenticated POST.
const uuid = /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/iu;

/** Parse only the gateway bounce fragment; every other hash returns null. */
export function parsePortMappingHash(hash: string): PendingPortMapping | null {
  const params = new URLSearchParams(hash.startsWith("#") ? hash.slice(1) : hash);
  const mappingId = params.get("mwc-port");
  const workspaceId = params.get("workspace");
  if (!mappingId || !workspaceId || !uuid.test(mappingId) || !uuid.test(workspaceId)) return null;
  return { workspaceId, mappingId, next: params.get("next") ?? "" };
}

export function readPendingPortMapping(): PendingPortMapping | null {
  try {
    const raw = sessionStorage.getItem(PENDING_KEY);
    if (!raw) return null;
    const value = JSON.parse(raw) as Partial<PendingPortMapping> | null;
    if (typeof value?.workspaceId !== "string" || typeof value.mappingId !== "string") return null;
    return {
      workspaceId: value.workspaceId,
      mappingId: value.mappingId,
      next: typeof value.next === "string" ? value.next : "",
      oidcStarted: value.oidcStarted === true,
    };
  } catch {
    return null;
  }
}

export function storePendingPortMapping(pending: PendingPortMapping): void {
  try {
    sessionStorage.setItem(PENDING_KEY, JSON.stringify(pending));
  } catch {
    // Storage blocked: the mapping stays reachable from the workspaces list.
  }
}

export function clearPendingPortMapping(): void {
  try {
    sessionStorage.removeItem(PENDING_KEY);
  } catch {
    // Nothing to clean up when storage is unavailable.
  }
}

/** Drop the bounce fragment from the address bar without navigating. */
export function clearPortMappingHash(): void {
  const url = new URL(window.location.href);
  url.hash = "";
  window.history.replaceState(window.history.state, "", url);
}

/** Validate the server-provided bootstrap URL and carry the original path through. */
export function bootstrapDestination(bootstrapUrl: string, next: string): string | null {
  const destination = safeBootstrapUrl(bootstrapUrl);
  if (!destination) return null;
  const url = new URL(destination);
  if (next) url.searchParams.set("next", next);
  return url.href;
}
