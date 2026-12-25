import assert from "node:assert/strict";
import test from "node:test";
import {
  bootstrapDestination,
  clearPendingPortMapping,
  parsePortMappingHash,
  readPendingPortMapping,
  storePendingPortMapping,
} from "./portMappingReturn.ts";

test("parses only the gateway bounce fragment", () => {
  const fragment = "#mwc-port=5f2c9d1e-0000-4000-8000-0000000000aa&workspace=1b7d4f00-1111-4000-8000-0000000000bb&next=%2Fapp%2F%3Fq%3D1%26r%3D2";
  assert.deepEqual(parsePortMappingHash(fragment), {
    workspaceId: "1b7d4f00-1111-4000-8000-0000000000bb",
    mappingId: "5f2c9d1e-0000-4000-8000-0000000000aa",
    next: "/app/?q=1&r=2",
  });
  assert.equal(parsePortMappingHash(fragment.replace("5f2c9d1e", "../other?")), null);
  assert.equal(parsePortMappingHash(fragment.replace("1b7d4f00", "x%2Fy")), null);
  assert.equal(parsePortMappingHash("#workspaces"), null);
  assert.equal(parsePortMappingHash(""), null);
  assert.equal(parsePortMappingHash("#mwc-port=only-mapping"), null);
  assert.equal(parsePortMappingHash("#workspace=only-workspace&next=%2F"), null);
});

test("carries the original path only onto safe HTTPS destinations", () => {
  assert.equal(
    bootstrapDestination("https://p-x.example.test/launch?ticket=1", "/app/?q=1&r=2"),
    "https://p-x.example.test/launch?ticket=1&next=%2Fapp%2F%3Fq%3D1%26r%3D2",
  );
  assert.equal(bootstrapDestination("https://p-x.example.test/launch", ""), "https://p-x.example.test/launch");
  assert.equal(bootstrapDestination("http://p-x.example.test/launch", "/app"), null);
  assert.equal(bootstrapDestination("https://token@p-x.example.test/launch", "/app"), null);
  assert.equal(bootstrapDestination("javascript:alert(1)", "/app"), null);
});

test("persists the pending mapping only in this tab's session storage", () => {
  const store = new Map<string, string>();
  const original = globalThis.sessionStorage;
  Object.defineProperty(globalThis, "sessionStorage", {
    configurable: true,
    value: {
      getItem: (key: string) => store.get(key) ?? null,
      setItem: (key: string, value: string) => void store.set(key, value),
      removeItem: (key: string) => void store.delete(key),
    },
  });
  try {
    assert.equal(readPendingPortMapping(), null);
    storePendingPortMapping({ workspaceId: "w", mappingId: "m", next: "/x" });
    assert.deepEqual(readPendingPortMapping(), { workspaceId: "w", mappingId: "m", next: "/x", oidcStarted: false });
    storePendingPortMapping({ workspaceId: "w", mappingId: "m", next: "/x", oidcStarted: true });
    assert.equal(readPendingPortMapping()?.oidcStarted, true);
    clearPendingPortMapping();
    assert.equal(readPendingPortMapping(), null);
    store.set("mwc.pending-port-mapping", "not-json");
    assert.equal(readPendingPortMapping(), null);
    store.set("mwc.pending-port-mapping", JSON.stringify({ workspaceId: 1 }));
    assert.equal(readPendingPortMapping(), null);
  } finally {
    Object.defineProperty(globalThis, "sessionStorage", { configurable: true, value: original });
  }
});
