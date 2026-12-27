import assert from "node:assert/strict";
import { test } from "node:test";
import { chromium } from "playwright-core";

const baseUrl = process.env.E2E_BASE_URL ?? "http://127.0.0.1:4173";
const organizationId = "organization-fixture";
const ownUserId = "organization-admin";
const otherUserId = "other-member";

async function openTargetFixture(t, view, handle) {
  const browser = await chromium.launch({
    executablePath: process.env.CHROMIUM_BIN || chromium.executablePath(),
    args: ["--no-sandbox", "--disable-dev-shm-usage"],
  });
  t.after(() => browser.close());
  const page = await browser.newPage();
  await page.addInitScript((view) => {
    sessionStorage.setItem("mwc.api-token", "fixture-admin");
    localStorage.setItem("mwc.locale", "en");
    localStorage.setItem("mwc.organization-id", "a");
    localStorage.setItem("mwc.view", view);
  }, view);
  const organizations = ["a", "b"].map((id) => ({ id, name: `Team ${id.toUpperCase()}` }));
  const reads = {
    "/auth/oidc/status": { enabled: false, signed_in: false },
    "/me": {
      user_id: ownUserId, display_name: "Admin", system_admin: false, allowed_template_ids: null,
      memberships: organizations.map(({ id }) => ({ organization_id: id, role: "organization_admin" })),
      api_key_scopes: ["manage_organization", "manage_api_keys", "read_workspace", "change_workspace_state"],
      api_key_expires_at: null,
    },
    "/me/profile": { display_name: "Admin", avatar_url: null },
    "/me/api-keys": [],
    "/organizations": { items: organizations, next_cursor: null },
    "/node-pools": [],
    "/templates": [],
    "/webhooks": [],
    "/workspaces": {
      items: ["alpha", "beta"].map((id) => ({ workspace: {
        id, name: id, short_id: id, workspace_user: "dev", organization_id: "a",
      } })),
      next_cursor: null,
    },
    [`/injections/user/${ownUserId}`]: [],
    "/injections/organization/a": [],
  };
  await page.route("**/*", async (route) => {
    const request = route.request();
    const url = new URL(request.url());
    if (url.origin !== baseUrl) return route.abort();
    if (!url.pathname.startsWith("/api/")) return route.continue();
    const path = url.pathname.slice("/api/v1".length);
    if (request.method() === "GET" && Object.hasOwn(reads, path)) return route.fulfill({ json: reads[path] });
    return handle(route, path, request);
  });
  await page.goto(`${baseUrl}/#${view}`);
  return page;
}

test("organization switches isolate quota drafts and late responses without losing personal edits", { timeout: 90_000 }, async (t) => {
  const lateA = Promise.withResolvers();
  const writes = [];
  let visitsA = 0;
  const page = await openTargetFixture(t, "settings", async (route, path, request) => {
    if (!/^\/organizations\/[ab]\/quota$/.test(path)) return route.fulfill({ status: 501 });
    if (request.method() === "PUT") {
      writes.push([path, request.postDataJSON()]);
      return route.fulfill({ status: 204 });
    }
    if (path === "/organizations/a/quota" && ++visitsA > 1) await lateA.promise;
    return route.fulfill({ json: {
      cpu_millis: path === "/organizations/a/quota" ? 1001 : 2002, memory_mib: 4096, disk_gib: 30, gpu_count: 0,
    } });
  });
  async function switchTo(team) {
    await page.getByTestId("settings-section-organization").getByRole("combobox").click();
    await page.getByRole("option", { name: team }).click();
  }
  const quota = page.getByTestId("settings-section-quota");
  const cpu = quota.getByRole("spinbutton").first();
  const edit = quota.getByRole("button", { name: "Edit quota" });
  await quota.getByText(/1001m/).waitFor();
  const keys = page.getByTestId("settings-section-api-keys");
  await keys.getByRole("button", { name: "Create API key" }).click();
  const keyName = keys.getByRole("textbox", { name: "Key name" });
  await keyName.fill("Personal draft");
  await edit.click();
  await cpu.fill("1111");
  await switchTo("Team B");
  await quota.getByText(/2002m/).waitFor();
  assert.equal(await cpu.count(), 0);
  assert.equal(await keyName.inputValue(), "Personal draft");

  const pending = page.waitForRequest("**/organizations/a/quota");
  await switchTo("Team A");
  await pending;
  await switchTo("Team B");
  await quota.getByText(/2002m/).waitFor();
  await edit.click();
  await cpu.fill("2222");
  const response = page.waitForResponse("**/organizations/a/quota");
  lateA.resolve();
  await (await response).finished();
  await quota.getByRole("button", { name: "Save quota" }).click();
  await edit.waitFor();
  assert.deepEqual(writes, [["/organizations/b/quota", { cpu_millis: 2222, memory_mib: 4096, disk_gib: 30, gpu_count: 0 }]]);
});

const sharedCredential = {
  key: "SHARED", kind: "environment_variable", target: "EXAMPLE", version: 1, file_mode: null,
  value: null, locked: false, sensitive: false, labels: {}, template_selector: null, owner: null, group: null,
};

test("workspace searches keep the committed credential and late reads and saves preserve edits", { timeout: 90_000 }, async (t) => {
  const read = Promise.withResolvers();
  const save = Promise.withResolvers();
  const writes = [];
  const lists = [];
  const page = await openTargetFixture(t, "injections", async (route, path, request) => {
    if (request.method() !== "GET") {
      writes.push([request.method(), path, request.postDataJSON()?.value.value]);
      await save.promise;
      return route.fulfill({ json: sharedCredential });
    }
    if (path.endsWith("/SHARED/value")) {
      await read.promise;
      return route.fulfill({ json: { encoding: "utf8", value: "stored first" } });
    }
    if (path.endsWith("/SECOND/value")) return route.fulfill({ json: { encoding: "utf8", value: "stored second" } });
    lists.push(path);
    return route.fulfill({ json: [sharedCredential, { ...sharedCredential, key: "SECOND", target: "SECOND_VAR" }] });
  });
  const picker = page.getByPlaceholder("Type a workspace name to find it");
  const value = page.locator("textarea");
  const saveButton = page.getByRole("button", { name: "Save changes", exact: true });
  await page.getByRole("tab", { name: "Workspace", exact: true }).click();
  const reading = page.waitForRequest("**/alpha/SHARED/value");
  await page.getByText("SHARED", { exact: true }).click();
  await reading;
  const initialLists = [...lists];
  await value.fill("typed first");
  const received = page.waitForResponse("**/alpha/SHARED/value");
  read.resolve();
  await (await received).finished();

  await picker.fill("b");
  await page.getByText("Workspaces: alpha · alpha", { exact: true }).waitFor();
  assert.equal(await value.inputValue(), "typed first");
  await picker.press("Escape");
  assert.equal(await picker.inputValue(), "alpha · alpha");
  await picker.fill("");
  await picker.press("Escape");
  assert.equal(await picker.inputValue(), "alpha · alpha");
  await picker.fill("no match");
  await value.focus();
  assert.equal(await picker.inputValue(), "alpha · alpha");
  await picker.fill("alpha");
  await page.getByRole("option", { name: /alpha/ }).click();
  assert.equal(await value.inputValue(), "typed first");
  assert.deepEqual(lists, initialLists, "searching, cancelling and reselecting must not reload the editor");
  await value.fill("stored first");
  assert.ok(await saveButton.isDisabled(), "the late read supplies the baseline, not the edited value");
  await value.fill("typed first");

  const saving = page.waitForRequest("**/alpha/SHARED");
  await saveButton.click();
  await saving;
  await page.getByText("SECOND", { exact: true }).click();
  await page.waitForFunction(() => document.querySelector("textarea")?.value === "stored second");
  await value.fill("typed second");
  save.resolve();
  await saveButton.waitFor();
  assert.equal(await value.inputValue(), "typed second");
  assert.ok(await saveButton.isEnabled());
  assert.deepEqual(writes, [["PUT", "/injections/workspace/alpha/SHARED", "typed first"]]);
});

test("same-name workspace credentials never share drafts, late values, previews or completed saves", { timeout: 90_000 }, async (t) => {
  const alphaValue = Promise.withResolvers();
  const alphaPreview = Promise.withResolvers();
  const betaPreview = Promise.withResolvers();
  const betaSave = Promise.withResolvers();
  const writes = [];
  const page = await openTargetFixture(t, "injections", async (route, path, request) => {
    if (path === "/injections/preview") {
      const { workspace_id } = request.postDataJSON();
      await (workspace_id === "alpha" ? alphaPreview : betaPreview).promise;
      return route.fulfill({ json: [{ key: `source-${workspace_id}`, target: "EXAMPLE", source: "workspace" }] });
    }
    if (!path.startsWith("/injections/workspace/")) return route.fulfill({ status: 501 });
    if (request.method() !== "GET") {
      writes.push([request.method(), path, request.postDataJSON()?.value.value]);
      await betaSave.promise;
      return route.fulfill({ json: sharedCredential });
    }
    if (path.endsWith("/value")) {
      if (path.includes("/alpha/")) await alphaValue.promise;
      return route.fulfill({ json: { encoding: "utf8", value: path.includes("/alpha/") ? "old alpha" : "current beta" } });
    }
    return route.fulfill({ json: [sharedCredential] });
  });
  const picker = page.getByPlaceholder("Type a workspace name to find it");
  async function choose(workspace) {
    await picker.fill(workspace);
    await page.getByRole("option", { name: new RegExp(workspace) }).click();
  }
  const value = page.locator("textarea");
  const remove = page.getByRole("button", { name: "Delete credential" });
  const row = page.getByText("SHARED", { exact: true });
  for (const scope of ["User", "Organization"]) {
    await page.getByRole("tab", { name: scope, exact: true }).click();
    await value.fill(`${scope} draft`);
    await choose(scope === "User" ? "beta" : "alpha");
    assert.equal(await value.inputValue(), `${scope} draft`);
  }

  await page.getByRole("tab", { name: "Workspace", exact: true }).click();
  const reading = page.waitForRequest("**/alpha/SHARED/value");
  await row.click();
  await reading;
  await value.fill("alpha edit");
  const previewing = page.waitForRequest("**/injections/preview");
  await page.getByRole("button", { name: "View effective source" }).click();
  await previewing;
  await choose("beta");
  await row.waitFor();
  assert.equal(await remove.count(), 0);
  assert.equal(await value.inputValue(), "");
  await row.click();
  await page.waitForFunction(() => document.querySelector("textarea")?.value === "current beta");
  await value.fill("beta edit");
  const nextPreview = page.waitForRequest("**/injections/preview");
  await page.getByRole("button", { name: "View effective source" }).click();
  const preview = (await nextPreview).postDataJSON();
  assert.equal(preview.workspace_id, "beta");
  assert.equal(preview.inline_workspace_injections[0].value.value, "beta edit");
  const oldValue = page.waitForResponse("**/alpha/SHARED/value");
  const oldPreview = page.waitForResponse((r) => r.url().endsWith("/injections/preview") && r.request().postDataJSON().workspace_id === "alpha");
  alphaValue.resolve();
  alphaPreview.resolve();
  await Promise.all([oldValue, oldPreview].map(async (response) => (await response).finished()));
  const saving = page.waitForRequest("**/beta/SHARED");
  await page.getByRole("button", { name: "Save changes" }).click();
  await saving;
  assert.equal(await page.getByText("source-alpha").count(), 0);
  assert.ok(await page.getByRole("button", { name: "Resolving…" }).isDisabled());
  betaPreview.resolve();
  await page.getByText("source-beta").waitFor();
  assert.deepEqual(writes, [["PUT", "/injections/workspace/beta/SHARED", "beta edit"]]);
  await choose("alpha");
  await value.fill("fresh alpha draft");
  const saved = page.waitForResponse("**/beta/SHARED");
  betaSave.resolve();
  await (await saved).finished();
  await picker.click();
  assert.equal(await value.inputValue(), "fresh alpha draft");
  assert.equal(await remove.count(), 0);
});

test("organization administrator opens only their own credential configuration", { timeout: 90_000 }, async () => {
  const unexpected = [];
  const keyRequests = [];
  const ownKeys = [{ id: "own-key", name: "Own device", prefix: "own-prefix", scopes: ["read_workspace"], created_at: 1_700_000_000, last_used_at: null, expires_at: 2_100_000_000, allowed_template_ids: null, revoked_at: null }];
  const browser = await chromium.launch({
    executablePath: process.env.CHROMIUM_BIN || chromium.executablePath(),
    headless: true,
    args: ["--no-sandbox", "--disable-dev-shm-usage"],
  });
  try {
    const context = await browser.newContext({ permissions: ["clipboard-read", "clipboard-write"] });
    await context.addInitScript(() => {
      sessionStorage.setItem("mwc.api-token", "fixture-organization-admin-token");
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
      const method = request.method();
      const path = url.pathname;
      let body;
      if (request.headers().authorization !== "Bearer fixture-organization-admin-token") {
        unexpected.push(`unauthorized ${method} ${path}`);
        return route.fulfill({ status: 401, contentType: "application/json", body: "{}" });
      }
      if (method === "GET" && path === "/api/v1/me") body = {
        user_id: ownUserId, display_name: "Own Admin", system_admin: false,
        memberships: [{ organization_id: organizationId, role: "organization_admin" }],
        api_key_scopes: ["manage_members", "manage_api_keys", "read_workspace"],
        api_key_expires_at: 2_100_000_000, allowed_template_ids: null,
      };
      else if (method === "GET" && path === "/api/v1/me/profile") body = { display_name: "Own Admin", avatar_url: null };
      else if (method === "GET" && path === "/api/v1/organizations") body = { items: [{ id: organizationId, name: "Fixture Organization", created_at: 1_700_000_000 }], next_cursor: null };
      else if (method === "GET" && path === `/api/v1/organizations/${organizationId}/members`) body = {
        items: [
          { user: { id: ownUserId, display_name: "Own Admin", system_admin: false, disabled: false, created_at: 1_700_000_000 }, role: "organization_admin" },
          { user: { id: otherUserId, display_name: "Other Member", system_admin: false, disabled: false, created_at: 1_700_000_000 }, role: "member" },
        ], next_cursor: null,
      };
      else if (method === "GET" && path === "/api/v1/me/api-keys") {
        keyRequests.push(path);
        body = ownKeys;
      }
      else if (method === "POST" && path === "/api/v1/me/api-keys") {
        ownKeys.push({ ...ownKeys[0], id: "created-key", name: request.postDataJSON().name, prefix: "created-prefix" });
        return route.fulfill({ status: 201, contentType: "application/json", body: JSON.stringify({ ...ownKeys.at(-1), token: "fixture-created-self-token" }) });
      }
      else if (method === "GET" && path === "/api/v1/me/api-keys/created-key/token") {
        keyRequests.push(path);
        body = { token: "fixture-created-self-token" };
      }
      else if (method === "GET" && path === `/api/v1/organizations/${organizationId}/quota`) body = null;
      else if (method === "GET" && path === `/api/v1/organizations/${organizationId}/usage-summary`) body = {
        total_count: 0, state_counts: {}, requested: { cpu_millis: 0, memory_mib: 0, gpu_count: 0, disk_gib: 0 },
        temporary_requested_gib: 0, actual: { cpu_millis: null, memory_mib: null, disk_bytes: null, temporary_bytes: null },
        observed_at: null, availability: { cpu: "unknown", memory: "unknown", disk: "unknown", temporary: "unknown" },
        coverage: { total_workspaces: 0, eligible_workspaces: 0, template_label_coverage: "complete" },
      };
      else if (method === "GET" && path === "/api/v1/workspaces") body = { items: [], next_cursor: null, summary: { total_count: 0, requested: { cpu_millis: 0, memory_mib: 0, gpu_count: 0, disk_gib: 0 }, temporary_requested_gib: 0, state_counts: {} } };
      else if (method === "GET" && path === "/api/v1/templates") body = [];
      else if (method === "GET" && path === "/api/v1/node-pools") body = [];
      else if (method === "GET" && path === "/api/v1/webhooks") body = [];
      else if (method === "GET" && (path === `/api/v1/injections/organization/${organizationId}` || path === `/api/v1/injections/user/${ownUserId}`)) body = [];
      else {
        unexpected.push(`${method} ${path}`);
        return route.fulfill({ status: 501, contentType: "application/json", body: "{}" });
      }
      await route.fulfill({ contentType: "application/json", body: JSON.stringify(body) });
    });

    const page = await context.newPage();
    await page.goto(baseUrl, { waitUntil: "domcontentloaded" });
    await page.getByRole("button", { name: "Settings", exact: true }).click();
    await page.getByText("Users and roles", { exact: true }).waitFor();
    const ownRow = page.getByRole("row", { name: /Own Admin/ });
    const otherRow = page.getByRole("row", { name: /Other Member/ });
    assert.equal(await otherRow.getByRole("button", { name: "Credential configuration" }).count(), 0);
    await ownRow.getByRole("button", { name: "Credential configuration" }).click();
    const dialog = page.getByRole("dialog").filter({ hasText: "Own Admin" });
    await dialog.getByText("Own device", { exact: true }).waitFor();
    assert.ok(keyRequests.length > 0);
    await dialog.getByRole("button", { name: "Create API key" }).first().click();
    await dialog.getByRole("textbox", { name: "Key name" }).fill("Created own key");
    await dialog.getByRole("button", { name: "Create API key" }).last().click();
    await dialog.getByRole("row", { name: /Created own key/ }).waitFor();
    await dialog.getByRole("button", { name: "Close" }).click();
    await ownRow.getByRole("button", { name: "Credential configuration" }).click();
    const reopened = page.getByRole("dialog").filter({ hasText: "Own Admin" });
    const createdRow = reopened.getByRole("row", { name: /Created own key/ });
    assert.equal(await reopened.getByText("fixture-created-self-token", { exact: true }).count(), 0, "reopening must not display the secret");
    await page.evaluate(() => navigator.clipboard.writeText(""));
    const tokenRead = page.waitForResponse((response) => new URL(response.url()).pathname === "/api/v1/me/api-keys/created-key/token" && response.request().method() === "GET");
    await createdRow.getByRole("button", { name: "Copy" }).click();
    await tokenRead;
    await createdRow.getByRole("button", { name: "Copied" }).waitFor();
    assert.ok((await page.evaluate(() => navigator.clipboard.readText())) === "fixture-created-self-token", "reopened self-service copy must match token endpoint");
    assert.ok(keyRequests.includes("/api/v1/me/api-keys/created-key/token"));
    assert.deepEqual(unexpected, []);
    await context.close();
  } catch (error) {
    if (unexpected.length) throw new Error(`Unexpected mock API requests: ${unexpected.join(", ")}`, { cause: error });
    throw error;
  } finally {
    await browser.close();
  }
});
