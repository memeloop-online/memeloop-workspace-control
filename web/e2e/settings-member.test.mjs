import assert from "node:assert/strict";
import { test } from "node:test";
import { chromium } from "playwright-core";

const baseUrl = process.env.E2E_BASE_URL ?? "http://127.0.0.1:4173";
const organizationId = "organization-fixture";

test("ordinary member Settings cannot reveal administrator sections or request administrator APIs", { timeout: 90_000 }, async () => {
  const unexpected = [];
  const png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
  const uploaded = `data:image/png;base64,${png}`;
  const generated = `data:image/svg+xml;base64,${Buffer.from('<svg xmlns="http://www.w3.org/2000/svg"/>').toString("base64")}`;
  const profile = { display_name: "Loaded member", avatar_url: generated };
  const patches = [];
  const browser = await chromium.launch({
    executablePath: process.env.CHROMIUM_BIN || chromium.executablePath(),
    headless: true,
    args: ["--no-sandbox", "--disable-dev-shm-usage"],
  });
  try {
    const context = await browser.newContext();
    await context.addInitScript(() => {
      sessionStorage.setItem("mwc.api-token", "fixture-member-token");
      localStorage.setItem("mwc.locale", "en");
      localStorage.setItem("mwc.organization-id", "organization-fixture");
      localStorage.setItem("mwc.view", "workspaces");
    });
    await context.route("**/*", async (route) => {
      const request = route.request();
      const url = new URL(request.url());
      if (url.origin !== baseUrl) return route.abort();
      if (!url.pathname.startsWith("/api/")) return route.continue();
      if (request.method() === "GET" && url.pathname === "/api/v1/auth/oidc/status") return route.fulfill({ json: { enabled: false, signed_in: false } });
      const path = url.pathname;
      const method = request.method();
      let body;
      if (request.headers().authorization !== "Bearer fixture-member-token") {
        unexpected.push(`unauthorized ${method} ${path}`);
        return route.fulfill({ status: 401, contentType: "application/json", body: "{}" });
      }
      if (method === "GET" && path === "/api/v1/me") body = {
        user_id: "ordinary-member", display_name: "Ordinary Member", system_admin: false,
        memberships: [{ organization_id: organizationId, role: "member" }],
        api_key_scopes: ["read_workspace"], api_key_expires_at: 2_100_000_000, allowed_template_ids: null,
      };
      else if (method === "GET" && path === "/api/v1/me/profile") body = profile;
      else if (method === "PUT" && path === "/api/v1/me/profile") {
        const patch = request.postDataJSON();
        patches.push(patch);
        Object.assign(profile, patch);
        profile.avatar_url ??= generated;
        body = profile;
      }
      else if (method === "GET" && path === "/api/v1/organizations") body = { items: [{ id: organizationId, name: "Fixture Organization", created_at: 1_700_000_000 }], next_cursor: null };
      else if (method === "GET" && path === "/api/v1/workspaces") body = { items: [], next_cursor: null, summary: { total_count: 0, requested: { cpu_millis: 0, memory_mib: 0, gpu_count: 0, disk_gib: 0 }, temporary_requested_gib: 0, state_counts: {} } };
      else if (method === "GET" && path === `/api/v1/organizations/${organizationId}/quota`) body = null;
      else if (method === "GET" && path === `/api/v1/organizations/${organizationId}/usage-summary`) body = {
        total_count: 0, state_counts: {}, requested: { cpu_millis: 0, memory_mib: 0, gpu_count: 0, disk_gib: 0 },
        temporary_requested_gib: 0, actual: { cpu_millis: null, memory_mib: null, disk_bytes: null, temporary_bytes: null },
        observed_at: null, availability: { cpu: "unknown", memory: "unknown", disk: "unknown", temporary: "unknown" },
        coverage: { total_workspaces: 0, eligible_workspaces: 0, template_label_coverage: "complete" },
      };
      else if (method === "GET" && (path === `/api/v1/injections/organization/${organizationId}` || path === "/api/v1/injections/user/ordinary-member")) body = [];
      else if (method === "GET" && path === "/api/v1/templates") body = [];
      else if (method === "GET" && path === "/api/v1/node-pools") body = [];
      else {
        unexpected.push(`${method} ${path}`);
        return route.fulfill({ status: 501, contentType: "application/json", body: "{}" });
      }
      await route.fulfill({ contentType: "application/json", body: JSON.stringify(body) });
    });

    const page = await context.newPage();
    await page.goto(baseUrl, { waitUntil: "domcontentloaded" });
    await page.getByRole("button", { name: "Settings", exact: true }).click();
    const card = page.getByTestId("settings-section-profile");
    const name = card.getByRole("textbox", { name: "Display name" });
    const save = card.getByRole("button", { name: "Save profile" });
    const remove = card.getByRole("button", { name: "Remove avatar" });
    await card.locator('input[value="Loaded member"]').waitFor();

    // Each edit races a change to the other field from a second session.
    profile.avatar_url = uploaded;
    await name.fill("Local name");
    await save.click();
    await remove.waitFor();
    assert.deepEqual(patches.shift(), { display_name: "Local name" });
    assert.equal(profile.avatar_url, uploaded);

    profile.display_name = "Remote rename";
    await remove.click();
    await save.click();
    await card.locator('input[value="Remote rename"]').waitFor();
    assert.deepEqual(patches.shift(), { avatar_url: null });

    profile.display_name = "Renamed again";
    await card.locator('input[type="file"]').setInputFiles({
      name: "avatar.png", mimeType: "image/png", buffer: Buffer.from(png, "base64"),
    });
    await remove.waitFor();
    await save.click();
    await card.locator('input[value="Renamed again"]').waitFor();
    assert.deepEqual(patches, [{ avatar_url: uploaded }]);
    // An initial read which returns after the save must not win.
    const stale = Promise.withResolvers();
    await page.route("**/api/v1/me/profile", async (route) => {
      if (route.request().method() !== "GET") return route.fallback();
      await stale.promise;
      return route.fulfill({ json: { display_name: "Old profile", avatar_url: generated } });
    });
    const read = page.waitForResponse((r) => r.url().endsWith("/me/profile") && r.request().method() === "GET");
    await Promise.all([
      page.waitForRequest((r) => r.url().endsWith("/me/profile") && r.method() === "GET"),
      page.reload({ waitUntil: "domcontentloaded" }),
    ]);
    await name.fill("Saved before read");
    await save.click();
    await card.getByText("Profile saved.", { exact: true }).waitFor();
    stale.resolve();
    await (await read).finished();
    await page.waitForFunction(() => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(() => resolve(true)))));
    assert.equal(await name.inputValue(), "Saved before read");
    const search = page.getByTestId("settings-search");
    await search.fill("usersRoles");
    assert.equal(await page.getByText("Users and roles", { exact: true }).count(), 0);
    assert.equal(await page.getByText("System", { exact: true }).count(), 0);
    assert.equal(await page.getByRole("button", { name: "Credential configuration" }).count(), 0);
    await search.fill("cpu_overcommit_ratio");
    assert.equal(await page.getByTestId("settings-section-scaling").count(), 0);
    assert.equal(await page.getByRole("spinbutton", { name: "CPU overcommit ratio" }).count(), 0);
    await search.fill("Run locations");
    assert.equal(await page.getByTestId("settings-section-run-locations").count(), 0);
    assert.equal(await page.getByText("Run locations", { exact: true }).count(), 0);
    await search.fill("node pool");
    assert.equal(await page.getByTestId("settings-section-run-locations").count(), 0);
    await search.fill("Display name");
    await page.getByRole("textbox", { name: "Display name" }).waitFor();
    assert.deepEqual(unexpected, []);
    await context.close();
  } catch (error) {
    if (unexpected.length) throw new Error(`Unexpected mock API requests: ${unexpected.join(", ")}`, { cause: error });
    throw error;
  } finally {
    await browser.close();
  }
});

test("personal API-key settings remain available without a selected organization", { timeout: 90_000 }, async () => {
  const unexpected = [];
  const browser = await chromium.launch({
    executablePath: process.env.CHROMIUM_BIN || chromium.executablePath(),
    headless: true,
    args: ["--no-sandbox", "--disable-dev-shm-usage"],
  });
  try {
    const context = await browser.newContext();
    await context.addInitScript(() => {
      sessionStorage.setItem("mwc.api-token", "fixture-no-organization-token");
      localStorage.setItem("mwc.locale", "en");
      localStorage.removeItem("mwc.organization-id");
      localStorage.setItem("mwc.view", "settings");
    });
    await context.route("**/*", async (route) => {
      const request = route.request();
      const url = new URL(request.url());
      if (url.origin !== baseUrl) return route.abort();
      if (!url.pathname.startsWith("/api/")) return route.continue();
      if (request.method() === "GET" && url.pathname === "/api/v1/auth/oidc/status") return route.fulfill({ json: { enabled: false, signed_in: false } });
      const path = url.pathname;
      let body;
      if (request.headers().authorization !== "Bearer fixture-no-organization-token") {
        unexpected.push(`unauthorized ${request.method()} ${path}`);
        return route.fulfill({ status: 401, contentType: "application/json", body: "{}" });
      }
      if (request.method() === "GET" && path === "/api/v1/me") body = {
        user_id: "unscoped-user", display_name: "Unscoped User", system_admin: false, memberships: [],
        api_key_scopes: ["manage_api_keys", "read_workspace"], api_key_expires_at: null, allowed_template_ids: null,
      };
      else if (request.method() === "GET" && path === "/api/v1/me/profile") body = { display_name: "Unscoped User", avatar_url: null };
      else if (request.method() === "GET" && path === "/api/v1/organizations") body = { items: [], next_cursor: null };
      else if (request.method() === "GET" && path === "/api/v1/me/api-keys") body = [];
      else {
        unexpected.push(`${request.method()} ${path}`);
        return route.fulfill({ status: 501, contentType: "application/json", body: "{}" });
      }
      await route.fulfill({ contentType: "application/json", body: JSON.stringify(body) });
    });

    const page = await context.newPage();
    await page.goto(`${baseUrl}/#settings`, { waitUntil: "domcontentloaded" });
    const search = page.getByTestId("settings-search");
    await search.fill("api-keys");
    await page.getByTestId("settings-section-api-keys").waitFor();
    assert.equal(await page.getByTestId("settings-section-users").count(), 0);
    assert.deepEqual(unexpected, []);
    await context.close();
  } catch (error) {
    if (unexpected.length) throw new Error(`Unexpected mock API requests: ${unexpected.join(", ")}`, { cause: error });
    throw error;
  } finally {
    await browser.close();
  }
});
