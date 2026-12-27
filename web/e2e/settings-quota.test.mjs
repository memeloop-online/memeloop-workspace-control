import assert from "node:assert/strict";
import { test } from "node:test";
import { chromium } from "playwright-core";

const baseUrl = process.env.E2E_BASE_URL ?? "http://127.0.0.1:4173";
const orgQuota = "/organizations/team/quota";
const resources = { cpu_millis: 2001, memory_mib: 6111, gpu_count: 2, disk_gib: 53 };

async function openSettings(t, reads) {
  const browser = await chromium.launch({
    executablePath: process.env.CHROMIUM_BIN || chromium.executablePath(),
    args: ["--no-sandbox", "--disable-dev-shm-usage"],
  });
  t.after(() => browser.close());
  const page = await browser.newPage();
  await page.addInitScript(() => {
    sessionStorage.setItem("mwc.api-token", "quota-fixture");
    localStorage.setItem("mwc.locale", "en");
    localStorage.setItem("mwc.organization-id", "team");
    localStorage.setItem("mwc.view", "settings");
  });
  const writes = [];
  const data = {
    "/auth/oidc/status": { enabled: false, signed_in: false },
    "/me": {
      user_id: "admin", display_name: "Admin", system_admin: true, memberships: [],
      api_key_scopes: ["manage_system", "manage_members", "manage_organization", "read_workspace"],
      api_key_expires_at: null, allowed_template_ids: null,
    },
    "/me/profile": { display_name: "Admin", avatar_url: null },
    "/organizations": { items: [{ id: "team", name: "Team" }], next_cursor: null },
    "/admin/users": { items: ["Alice", "Bob"].map((display_name) => ({
      id: `id-${display_name}`, display_name, membership_role: "member", system_admin: false, disabled: false,
    })), next_cursor: null },
    "/admin/images": [], "/admin/node-pools": [], "/node-pools": [],
    "/admin/scaling": { database_mode: "sqlite", configured_replicas: 1, schema_version: 1,
      job_worker_concurrency: 1, cpu_overcommit_ratio: 1, jobs: { pending: 0, running: 0 } },
    "/templates": [], "/webhooks": [], "/workspaces": { items: [], next_cursor: null },
    [orgQuota]: resources,
    ...reads,
  };
  await page.route("**/*", async (route) => {
    const request = route.request();
    const url = new URL(request.url());
    if (url.origin !== baseUrl) return route.abort();
    if (!url.pathname.startsWith("/api/")) return route.continue();
    const path = url.pathname.slice("/api/v1".length);
    if (request.method() === "PUT") {
      writes.push([path, request.postDataJSON()]);
      return route.fulfill({ status: 204 });
    }
    const read = data[path];
    if (typeof read === "function") return read(route);
    if (read === undefined) return route.fulfill({ status: 501 });
    return route.fulfill({ json: read });
  });
  await page.goto(`${baseUrl}/#settings`);
  return { page, quota: page.getByTestId("settings-section-quota"), writes };
}

test("organization selection and creation follow every server cursor", async (t) => {
  const teams = Array.from({ length: 201 }, (_, i) => ({
    id: i === 0 ? "team" : `team-${i + 1}`, name: `Team ${i + 1}`,
  }));
  const { page } = await openSettings(t, {
    "/organizations/team-51/quota": resources,
    "/organizations/team-201/quota": resources,
    "/organizations/new/quota": resources,
    "/organizations": (route) => {
      const request = route.request();
      if (request.method() === "POST") {
        const created = { id: "new", name: request.postDataJSON().name };
        teams.push(created);
        return route.fulfill({ json: created });
      }
      const cursor = new URL(request.url()).searchParams.get("cursor");
      const offset = cursor === null ? 0 : Number(cursor.split(":")[1]);
      const items = teams.slice(offset, offset + 50);
      const next = offset + items.length;
      return route.fulfill({ json: { items, next_cursor: next < teams.length ? `after:${next}` : null } });
    },
  });
  const picker = page.getByTestId("settings-section-organization").getByRole("combobox");
  const management = page.getByTestId("settings-section-organization-management");
  for (const name of ["Team 51", "Team 201"]) {
    await picker.click();
    await page.getByRole("option", { name, exact: true }).click();
    await management.getByText(name, { exact: true }).waitFor();
  }
  await management.getByLabel("New organization name").fill("New team");
  await management.getByRole("button", { name: "Create organization" }).click();
  await management.getByText("New team", { exact: true }).waitFor();
  await picker.click();
  await page.getByRole("option", { name: "New team", selected: true }).waitFor();
});

test("a failed webhook read leaves quota editable and a settings refresh preserves the draft", async (t) => {
  let refreshed = false;
  const hook = "https://example.com/refreshed";
  const { page, quota, writes } = await openSettings(t, {
    "/webhooks": (route) => refreshed
      ? route.fulfill({ json: [{ url: hook, event_prefix: "workspace.", enabled: true }] })
      : route.fulfill({ status: 503, json: { error: { message: "Webhook service unavailable" } } }),
  });
  const edit = quota.getByRole("button", { name: "Edit quota" });
  const cpu = quota.getByRole("spinbutton").first();
  await page.getByText("Webhook service unavailable").first().waitFor();
  await quota.getByText(/2001m/).waitFor();
  await edit.click();
  await cpu.fill("1234");
  await quota.getByRole("button", { name: "Cancel" }).click();
  await edit.click();
  assert.equal(await cpu.inputValue(), "2001");
  await cpu.fill("3003");
  refreshed = true;
  await page.getByRole("button", { name: "Organization", exact: true }).click();
  await page.getByTestId("settings-section-webhooks").getByText(hook).waitFor();
  assert.equal(await cpu.inputValue(), "3003");
  await quota.getByRole("button", { name: "Save quota" }).click();
  await edit.waitFor();
  assert.deepEqual(writes, [[orgQuota, { ...resources, cpu_millis: 3003 }]]);
});

test("only a confirmed unset quota offers the defaults after retry", async (t) => {
  let retry = false;
  const { quota, writes } = await openSettings(t, {
    [orgQuota]: (route) => retry
      ? route.fulfill({ contentType: "application/json", body: "null" })
      : route.fulfill({ status: 503 }),
  });
  const edit = quota.getByRole("button", { name: "Edit quota" });
  const reload = quota.getByRole("button", { name: "Retry" });
  await reload.waitFor();
  assert.equal(await edit.count(), 0);
  retry = true;
  await reload.click();
  await quota.getByText("Not enabled").waitFor();
  await edit.click();
  assert.equal(await quota.getByRole("spinbutton").first().inputValue(), "4000");
  assert.deepEqual(writes, []);
});

test("a late user quota cannot replace the selected user or their edits", async (t) => {
  const late = Promise.withResolvers();
  const alice = "/admin/users/id-Alice/quota";
  const bob = "/admin/users/id-Bob/quota";
  const { page, writes } = await openSettings(t, {
    [alice]: async (route) => {
      await late.promise;
      await route.fulfill({ json: { ...resources, cpu_millis: 1001 } });
    },
    [bob]: resources,
  });
  const edit = (name) => page.getByTestId("settings-section-users").getByRole("row", { name })
    .getByRole("button", { name: "Edit user quota" });
  const pending = page.waitForRequest(`**${alice}`);
  await edit("Alice").click();
  await pending;
  await edit("Bob").click();
  const dialog = page.getByRole("dialog", { name: /Edit user quota.*Bob/ });
  const cpu = dialog.getByRole("spinbutton").first();
  assert.equal(await cpu.inputValue(), "2001");
  await cpu.fill("2222");
  const response = page.waitForResponse(`**${alice}`);
  late.resolve();
  await (await response).finished();
  await dialog.getByText("id-Bob", { exact: true }).waitFor();
  assert.equal(await cpu.inputValue(), "2222");
  await dialog.getByRole("button", { name: "Save quota" }).click();
  await dialog.waitFor({ state: "hidden" });
  assert.deepEqual(writes, [[bob, { ...resources, cpu_millis: 2222 }]]);
});
