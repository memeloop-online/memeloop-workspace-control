import assert from "node:assert/strict";
import test from "node:test";
import type { Resources } from "../types.ts";
import { workspaceResourceOverride } from "./workspaceCreation.ts";

const baseline: Resources = { cpu_millis: 1000, memory_mib: 2048, disk_gib: 20, gpu_count: 0 };
const template = {
  pod_requests: { cpu_millis: 500, memory_mib: 1024 },
  resources: baseline,
};

function draft(overrides: Partial<Record<keyof Resources, string>> = {}) {
  return {
    cpu_millis: String(baseline.cpu_millis),
    memory_mib: String(baseline.memory_mib),
    disk_gib: String(baseline.disk_gib),
    gpu_count: String(baseline.gpu_count),
    ...overrides,
  };
}

test("an absent draft, missing template, or unchanged values send no override", () => {
  assert.deepEqual(workspaceResourceOverride(null, template), { resources: null, invalid: false });
  assert.deepEqual(workspaceResourceOverride(draft(), undefined), { resources: null, invalid: false });
  assert.deepEqual(workspaceResourceOverride(draft(), template), { resources: null, invalid: false });
});

test("valid overrides accept backend-supported integers instead of shortcut steps", () => {
  const resources = { cpu_millis: 2001, memory_mib: 4097, disk_gib: 21, gpu_count: 2 };
  assert.deepEqual(workspaceResourceOverride(draft({
    cpu_millis: "2001",
    memory_mib: "4097",
    disk_gib: "21",
    gpu_count: "2",
  }), template), { resources, invalid: false });
});

test("blank, fractional, non-numeric, and unsafe values are invalid", () => {
  for (const value of ["", "  ", "1.5", "not-a-number", String(Number.MAX_SAFE_INTEGER + 1)]) {
    assert.deepEqual(workspaceResourceOverride(draft({ cpu_millis: value }), template), { resources: null, invalid: true });
  }
});

test("only the existing request and non-negative resource boundaries are enforced", () => {
  for (const overrides of [
    { cpu_millis: "499" },
    { memory_mib: "1023" },
    { disk_gib: "0" },
    { gpu_count: "-1" },
  ]) {
    assert.equal(workspaceResourceOverride(draft(overrides), template).invalid, true);
  }
  assert.equal(workspaceResourceOverride(draft({
    cpu_millis: "500",
    memory_mib: "1024",
    disk_gib: "1",
    gpu_count: "0",
  }), template).invalid, false);
});
