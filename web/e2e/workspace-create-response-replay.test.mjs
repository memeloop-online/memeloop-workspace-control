import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { chromium } from "playwright-core";

const messages = JSON.parse(readFileSync(new URL("../src/locales/en.json", import.meta.url), "utf8"));

test("retry after a lost create response shows the one workspace already saved", { timeout: 60_000 }, async () => {
  const base = new URL(process.env.E2E_BASE_URL);
  const token = process.env.E2E_ADMIN_TOKEN;
  const organization = process.env.E2E_ORGANIZATION_ID;
  assert.equal(process.env.E2E_LOCAL_BACKEND, "1");
  assert.equal(base.origin, "http://127.0.0.1:18080", "use only the disposable CI backend");
  assert.ok(token && organization);

  const name = `CI lost create response ${crypto.randomUUID()}`;
  const workspacePath = "/api/v1/workspaces";
  const listing = new URL(workspacePath, base);
  listing.searchParams.set("organization_id", organization);
  listing.searchParams.set("search", name);
  const actualIds = async () => {
    const response = await fetch(listing, { headers: { Authorization: `Bearer ${token}` } });
    assert.equal(response.status, 200);
    const page = await response.json();
    assert.equal(page.next_cursor, null);
    return page.items.filter(({ workspace }) => workspace.name === name).map(({ workspace }) => workspace.id);
  };

  const browser = await chromium.launch({
    executablePath: process.env.CHROMIUM_BIN || chromium.executablePath(),
    args: ["--no-sandbox", "--disable-dev-shm-usage"],
  });
  const context = await browser.newContext();
  const { promise: listGate, resolve: releaseList } = Promise.withResolvers();
  let holdListing = false;
  let accepted;
  const keys = [];
  const sameEndpoint = (url) => url.origin === base.origin && url.pathname === workspacePath;
  try {
    await context.addInitScript((fixtureToken) => {
      sessionStorage.setItem("mwc.api-token", fixtureToken);
      localStorage.setItem("mwc.locale", "en");
      localStorage.setItem("mwc.view", "workspaces");
    }, token);
    await context.route(sameEndpoint, async (route) => {
      const request = route.request();
      if (request.method() === "GET" && holdListing) await listGate;
      if (request.method() !== "POST") return route.continue();

      keys.push(request.headers()["idempotency-key"]);
      if (keys.length > 1) return route.continue();

      // Keep the real writes, but prevent polling from revealing the saved row
      // before the retry. Only the original browser response is dropped.
      holdListing = true;
      try {
        const real = await route.fetch({ maxRetries: 0, timeout: 15_000 });
        const body = await real.json().catch(() => null);
        const code = body?.error?.code;
        accepted = {
          status: real.status(),
          id: body?.workspace?.id,
          detail: typeof code === "string" && /^[a-z0-9_]+$/.test(code) ? code : "no API error code",
        };
      } catch {
        accepted = { detail: "backend request failed" };
      } finally {
        await route.abort("failed");
      }
    });
    const page = await context.newPage();
    await page.goto(base.href, { waitUntil: "domcontentloaded" });
    await page.getByText(messages.noWorkspaces, { exact: true }).waitFor();
    await page.getByRole("button", { name: messages.newWorkspace, exact: true }).click();
    const nameInput = page.getByRole("textbox", { name: messages.name, exact: true });
    await nameInput.fill(name);
    await page.getByRole("combobox", { name: messages.template }).click();
    await page.getByRole("option", { name: "CI Replay Template", exact: true }).click();
    const submit = page.getByRole("button", { name: messages.submitCreate, exact: true });
    const matchesCreate = (request) => request.method() === "POST" && sameEndpoint(new URL(request.url()));
    const failed = page.waitForEvent("requestfailed", { predicate: matchesCreate });
    await submit.click();
    await failed;

    assert.equal(accepted?.status, 201, accepted?.detail);
    assert.ok(accepted.id, "the backend returned a saved workspace before the response was lost");
    await page.locator(".fui-ToastTitle").waitFor({ state: "visible" });
    assert.equal(await nameInput.inputValue(), name, "the failed response preserves the form");
    assert.deepEqual(await actualIds(), [accepted.id]);
    const card = page.getByRole("heading", { name, level: 2, exact: true });
    assert.equal(await card.count(), 0, "the browser has not seen the created row yet");

    const replay = page.waitForResponse((response) => matchesCreate(response.request()));
    await submit.click();
    const response = await replay;
    assert.equal(response.status(), 201);
    assert.equal((await response.json()).workspace.id, accepted.id);
    assert.equal(keys.length, 2);
    assert.ok(keys[0] && keys[0] === keys[1], "both submissions use the same idempotency key");

    // GETs are still held here: the accepted POST must put the original row in
    // the list without waiting for a later refresh.
    await card.waitFor({ state: "visible", timeout: 5000 });
    assert.equal(await card.count(), 1);
    assert.deepEqual(await actualIds(), [accepted.id]);
  } finally {
    releaseList();
    await context.unrouteAll({ behavior: "wait" });
    await browser.close();
  }
});
