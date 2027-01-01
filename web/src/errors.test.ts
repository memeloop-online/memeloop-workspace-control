import assert from "node:assert/strict";
import test from "node:test";
import { messageFromError } from "./errors.ts";

test("Error instances keep the backend or client message", () => {
  assert.equal(messageFromError(new Error("quota exceeded"), "Request failed"), "quota exceeded");
  assert.equal(messageFromError(new TypeError("invalid value"), "Request failed"), "invalid value");
});

test("non-Error rejections use the caller's localized fallback", () => {
  for (const reason of [undefined, null, "failed", 403, { message: "not an Error" }]) {
    assert.equal(messageFromError(reason, "Request failed"), "Request failed");
  }
});
