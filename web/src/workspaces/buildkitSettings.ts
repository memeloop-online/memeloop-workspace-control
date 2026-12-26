/**
 * BuildKit switches apply while the workspace is stopped. Returning null keeps
 * the server's current value by omitting the field from the settings update.
 */
export function buildkitUpdateValue(stopped: boolean, current: boolean, draft: boolean): boolean | null {
  return stopped && draft !== current ? draft : null;
}
