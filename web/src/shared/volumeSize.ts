// Kubernetes volume quantities use a signed 64-bit byte count.
export const MAX_VOLUME_GIB = Number((2n ** 63n - 1n) >> 30n);

export function parseGiBTarget(raw: string): number | null | undefined {
  const trimmed = raw.trim();
  if (trimmed === "") return undefined;
  if (!/^\d+$/.test(trimmed)) return null;
  const value = Number(trimmed);
  if (!Number.isSafeInteger(value) || value < 1 || value > MAX_VOLUME_GIB) return null;
  return value;
}
