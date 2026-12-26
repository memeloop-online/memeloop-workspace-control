import assert from "node:assert/strict";
import test from "node:test";
import { buildkitUpdateValue } from "./buildkitSettings.ts";

test("a stopped workspace submits only an actual BuildKit switch", () => {
  assert.equal(buildkitUpdateValue(true, true, false), false);
  assert.equal(buildkitUpdateValue(true, false, true), true);
  assert.equal(buildkitUpdateValue(true, true, true), null);
  assert.equal(buildkitUpdateValue(true, false, false), null);
});

test("a running workspace never submits a BuildKit change", () => {
  assert.equal(buildkitUpdateValue(false, false, true), null);
  assert.equal(buildkitUpdateValue(false, true, false), null);
});
