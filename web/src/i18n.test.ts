import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";

const localeNames = ["zh-CN", "en", "ru"] as const;

function loadLocale(name: (typeof localeNames)[number]): Record<string, string> {
  return JSON.parse(readFileSync(new URL(`./locales/${name}.json`, import.meta.url), "utf8")) as Record<string, string>;
}

test("all supported locales expose the same message keys", () => {
  const keySets = localeNames.map((name) => [name, Object.keys(loadLocale(name)).sort()] as const);
  const [, firstKeys] = keySets[0]!;
  for (const [name, keys] of keySets.slice(1)) {
    assert.deepEqual(keys, firstKeys, `${name} locale keys differ from zh-CN`);
  }
});

test("locale messages are strings", () => {
  for (const name of localeNames) {
    for (const [key, value] of Object.entries(loadLocale(name))) {
      assert.equal(typeof value, "string", `${name}.${key} must be a string`);
    }
  }
});

test("storage separates measured capacity, requested size and configured fallback", () => {
  const zh = loadLocale("zh-CN");
  assert.equal(zh.workspaceStorage, "存储");
  assert.equal(zh.workspaceStorageCapacity, "实际总容量");
  assert.equal(zh.workspaceStorageCurrent, "已申请 {{size}} GiB");
  for (const locale of localeNames) {
    const messages = loadLocale(locale);
    assert.match(messages.workspaceStorageCurrent, /\{\{size\}\}/);
    assert.equal(new Set([messages.workspaceStorageCapacity, messages.workspaceStorageLastCapacity,
      messages.usageRequested, messages.configuredCapacity]).size, 4);
    assert.notEqual(messages.apiKeyNoTemplates, messages.noTemplates);
  }
});
