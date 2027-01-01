import assert from "node:assert/strict";
import { mkdir, readFile } from "node:fs/promises";
import { test } from "node:test";
import { chromium } from "playwright-core";

const baseUrl = process.env.E2E_BASE_URL ?? "http://127.0.0.1:4173";
const organizationId = "editing-organization";
const messages = JSON.parse(await readFile(new URL("../src/locales/en.json", import.meta.url), "utf8"));
const resources = { cpu_millis: 2000, memory_mib: 4096, gpu_count: 0, disk_gib: 20 };
function item(id, state) {
  return { workspace: {
    id, short_id: id, name: id, state, resources: { ...resources },
    organization_id: organizationId, owner_id: "fixture-user", template_id: "fixture-template",
    node_pool: "default", node_name: null, image: "example.invalid/dev:latest", access_mode: "internal",
    pod_requests: { cpu_millis: 100, memory_mib: 128 }, workspace_user: "user", workspace_home: "/home/user",
    buildkit: false, storage_policy: { temporary_storage_gib: 10, use_longhorn: false }, cluster_access: false,
    egress_policy: "internet_only", runtime_class_name: null,
    placement: { allowed_node_pools: ["default"], default_node_pool: "default" },
    generation: 1, created_at: 1_700_000_000, updated_at: 1_700_000_000,
  }, namespace: "fixture", ssh_connection: null, ssh_host: null, ssh_port: null, ssh_command: null,
  ssh_config: null, web_shell_url: null, injection_sources: [], workspace_host_key: null, jump_host_key: null };
}

test("workspace settings and mapping editing retain drafts, stable addresses and current generations", { timeout: 120_000 }, async () => {
  const browser = await chromium.launch({ executablePath: process.env.CHROMIUM_BIN || chromium.executablePath(), headless: true, args: ["--no-sandbox", "--disable-dev-shm-usage"] });
  const dynamic = item("dynamic-volume", "stopped");
  dynamic.workspace.storage_policy.temporary_storage_gib = 0;
  const runningSingle = item("running-single", "ready");
  runningSingle.workspace.short_id = "80c4b3b5ba35c77e";
  runningSingle.workspace.storage_policy.temporary_storage_gib = 0;
  const runningSingleRuntime = {
    pods: [], metrics: [], metrics_available: false, ssh_endpoint_health: "available",
    diagnostics: [{ code: "home_full", action: "review_storage", percent: 91 }],
    persistent_storage: { used_bytes: 19 * 1024 ** 3, capacity_bytes: 20 * 1024 ** 3, configured_bytes: 20 * 1024 ** 3, coverage: "exact" },
  };
  const shared = item("shared-volume", "stopped");
  const sharedCsi = item("shared-csi-volume", "stopped");
  for (const { workspace } of [shared, sharedCsi]) {
    const claim = { namespace: "fixture", claim_name: workspace.id, claim_uid: `uid-${workspace.id}`, capacity_gib: 30 };
    workspace.resources.disk_gib = claim.capacity_gib;
    workspace.storage_policy.temporary_storage_gib = claim.capacity_gib;
    workspace.home_volume_binding = claim;
    workspace.scratch_volume_binding = claim;
  }
  // The project claim grew after cutover. The shared CSI claim has no such move.
  const destination = { ...shared.workspace.home_volume_binding, capacity_gib: 28 };
  const movedVolume = { source: { ...destination, claim_name: "previous", claim_uid: "old" }, destination, destination_volume: null, target_gib: 28, used_bytes: null, verified: true };
  const workspaces = [item("ready-workspace", "ready"), item("stopped-workspace", "stopped"), dynamic, shared, runningSingle, sharedCsi];
  const moving = {
    id: "real-copy-during-queued-phase",
    workspace_id: "ready-workspace",
    phase: "queued",
    request: { move_to: { node_name: "test-worker", node_pool: "replacement" } },
    move_progress: { stage: "temporary", archive_bytes: 3 * 1024 ** 3, observed_at: 1_700_000_060 },
    home: { target_gib: 18, used_bytes: null, verified: false },
    temporary: { target_gib: 10, used_bytes: null, verified: false },
  };
  const currentPlacement = { allowed_node_pools: ["replacement"], default_node_pool: "replacement" };
  workspaces[0].workspace.placement = { allowed_node_pools: ["default", "replacement"], default_node_pool: "default" };
  workspaces[0].workspace.automatic_excluded_hosts = ["test-worker"];
  const mappings = [{ id: "mapping-one", internal_port: 3000, display_name: "Application", subdomain: "mapping-one", status: "stopped", managed: false, purpose: "user", https_url: "https://p-mapping-one.example.test" }];
  const writes = [];
  const detailReads = [];
  const unexpected = [];
  const errors = [];
  let failNextSettings = true;
  let storageOperation = null;
  let sshHealth = "available";
  let systemAdmin = true;
  let temporaryRequestedGiB = 20;
  let growth = null;
  let finishGrowth = false;
  try {
    const context = await browser.newContext({ permissions: ["clipboard-read", "clipboard-write"] });
    await context.addInitScript(({ organizationId }) => {
      sessionStorage.setItem("mwc.api-token", "editing-fixture-token");
      localStorage.setItem("mwc.locale", "en");
      localStorage.setItem("mwc.organization-id", organizationId);
      localStorage.setItem("mwc.view", "workspaces");
    }, { organizationId });
    await context.route("**/*", async (route) => {
      const request = route.request();
      const url = new URL(request.url());
      if (url.origin !== new URL(baseUrl).origin) { unexpected.push("external request"); return route.abort(); }
      if (!url.pathname.startsWith("/api/")) return route.continue();
      if (request.method() === "GET" && url.pathname === "/api/v1/auth/oidc/status") return route.fulfill({ json: { enabled: false, signed_in: false } });
      const path = url.pathname;
      let body;
      let status = 200;
      if (request.method() === "GET") {
        if (path === "/api/v1/me") body = { user_id: "fixture-user", display_name: "Fixture", system_admin: systemAdmin, memberships: [{ organization_id: organizationId, role: "organization_admin" }], api_key_scopes: ["read_workspace", "create_workspace", "connect_workspace", "change_workspace_state", ...(systemAdmin ? ["manage_system"] : [])], api_key_expires_at: 2_100_000_000, allowed_template_ids: null };
        else if (path === "/api/v1/me/profile") body = { display_name: "Fixture", avatar_url: null };
        else if (path === "/api/v1/organizations") body = { items: [{ id: organizationId, name: "Editing", created_at: 1_700_000_000 }], next_cursor: null };
        else if (path === "/api/v1/workspaces") body = { items: workspaces, next_cursor: null };
        else if (/^\/api\/v1\/workspaces\/[^/]+$/.test(path)) {
          const id = path.split("/").at(-1);
          detailReads.push(id);
          body = workspaces.find(({ workspace }) => workspace.id === id);
        }
        else if (/^\/api\/v1\/workspaces\/[^/]+\/storage-shrink$/.test(path)) {
          if (path.includes("/ready-workspace/") && storageOperation) body = storageOperation;
          else if (path.includes("/dynamic-volume/") || path.includes("/running-single/") || path.includes("/shared-csi-volume/")) body = null;
          else if (path.includes("/shared-volume/")) body = {
            phase: "completed", switched: true, request: moving.request, home: movedVolume, temporary: movedVolume,
          };
          else {
            status = 503;
            body = { error: { code: "service_unavailable", message: "optional migration details unavailable" } };
          }
        }
        else if (path === "/api/v1/workspaces/running-single/runtime") body = runningSingleRuntime;
        else if (path === "/api/v1/workspaces/running-single/storage-growth") body = null;
        else if (path === "/api/v1/workspaces/ready-workspace/storage-growth") {
          if (growth && finishGrowth) {
            workspaces[0].workspace.resources.disk_gib = growth.requested_gib;
            growth.status = "completed";
          }
          body = growth;
        }
        else if (path === "/api/v1/workspace-runtimes") body = [
          {
            workspace_id: "ready-workspace",
            runtime: { pods: [], metrics: [], metrics_available: false, ssh_endpoint_health: sshHealth, node_name: "source-worker" },
          },
          { workspace_id: "running-single", runtime: runningSingleRuntime },
        ];
        else if (path === `/api/v1/organizations/${organizationId}/quota`) body = null;
        else if (path === `/api/v1/organizations/${organizationId}/usage-summary`) body = { total_count: 6, state_counts: { ready: 2, stopped: 4 }, requested: resources, temporary_requested_gib: temporaryRequestedGiB, actual: { cpu_millis: null, memory_mib: null, disk_bytes: null, temporary_bytes: null }, observed_at: null, availability: { cpu: "unknown", memory: "unknown", disk: "unknown", temporary: "unknown" }, coverage: { total_workspaces: 6, eligible_workspaces: 2, template_label_coverage: "complete" } };
        else if (path === "/api/v1/templates") body = [{ ...item("fixture-template", "stopped").workspace, name: "Fixture", enabled: true, placement: currentPlacement }];
        else if (path === "/api/v1/node-pools") body = [
          { name: "default", display_name: "Default", selectable: true, nodes: [] },
          { name: "replacement", display_name: "Replacement", selectable: false, nodes: [{ name: "test-worker", manual_only: true }] },
        ];
        else if (path.endsWith("/port-mappings")) body = mappings;
        else if (path.startsWith("/api/v1/injections/") || path === "/api/v1/me/api-keys") body = [];
      } else if (request.method() === "POST") {
        const input = request.postDataJSON();
        writes.push({ path, input });
        assert.ok(request.headers()["idempotency-key"]);
        if (path === "/api/v1/workspaces/running-single/storage-growth") {
          assert.equal(input.volume, "home");
          assert.equal(input.capacity_gib, 21);
          status = 422;
          body = { error: { code: "workspace_storage_growth_unavailable", message: "unsupported class" } };
        } else if (path === "/api/v1/workspaces/ready-workspace/storage-shrink") {
          assert.equal(systemAdmin, false, "the migration is submitted as an organization administrator");
          storageOperation = moving;
          workspaces[0].storage_move = { phase: "queued", target_node: "test-worker", progress: moving.move_progress };
          status = 202;
          body = moving;
        } else if (path === "/api/v1/workspaces/ready-workspace/storage-shrink/recover") {
          assert.deepEqual(input, { operation_id: "paused-shrink", rollback: false });
          status = 202;
          body = storageOperation = { ...storageOperation, paused: false, recovery_only: false };
        } else if (path === "/api/v1/workspaces/ready-workspace/storage-growth") {
          assert.equal(input.expected_generation, workspaces[0].workspace.generation);
          if (input.volume === "home") {
            const previousGiB = workspaces[0].workspace.resources.disk_gib;
            assert.equal(input.capacity_gib, previousGiB === 20 ? 24 : 25);
            if (input.capacity_gib === 25) assert.equal(systemAdmin, false, "an organization administrator can expand Home directly");
            growth = { id: `fixture-growth-${input.capacity_gib}`, volume: input.volume, previous_gib: previousGiB, requested_gib: input.capacity_gib, status: "pending", rejection: null };
            status = 202;
            body = growth;
          } else {
            assert.equal(input.volume, "temporary_storage");
            status = 422;
            body = { error: { code: "workspace_storage_growth_unavailable", message: "unsupported class" } };
          }
        } else if (path.endsWith("/port-mappings")) {
          const label = input.subdomain ?? "1a2b3c4d";
          body = { id: "mapping-created", internal_port: input.internal_port, display_name: input.display_name ?? null, subdomain: label, status: "ready", managed: false, purpose: "user", https_url: `https://p-${label}.example.test` };
          mappings.push(body);
        }
      } else if (request.method() === "PUT") {
        const input = request.postDataJSON();
        writes.push({ path, input });
        assert.ok(request.headers()["idempotency-key"]);
        const match = /^\/api\/v1\/workspaces\/([^/]+)\/(settings|temporary-storage|placement)$/.exec(path);
        if (match) {
          const target = workspaces.find(({ workspace }) => workspace.id === match[1]);
          if (match[2] === "settings" && failNextSettings) {
            failNextSettings = false;
            assert.equal(input.expected_generation, 1);
            target.workspace.generation += 1; // Another client wrote before the next list refresh.
            status = 409; body = { error: { code: "workspace_settings_update_conflict", message: "stale workspace" } };
          } else {
            assert.equal(input.expected_generation, target.workspace.generation);
            if (match[2] === "settings") {
              target.workspace.name = input.name;
              Object.assign(target.workspace.resources, { cpu_millis: input.cpu_millis, memory_mib: input.memory_mib, gpu_count: input.gpu_count });
              if ("buildkit_on_start" in input) {
                assert.equal(target.workspace.state, "ready");
                assert.equal("buildkit" in input, false);
                target.workspace.buildkit_on_start = input.buildkit_on_start === target.workspace.buildkit ? null : input.buildkit_on_start;
              } else if ("buildkit" in input) {
                assert.equal(target.workspace.state, "stopped");
                target.workspace.buildkit = input.buildkit;
                target.workspace.buildkit_on_start = null;
              }
            } else if (match[2] === "placement") {
              assert.equal(target.workspace.state, "stopped");
              target.workspace.node_pool = input.node_pool ?? currentPlacement.default_node_pool;
              assert.ok(currentPlacement.allowed_node_pools.includes(target.workspace.node_pool));
              target.workspace.node_name = input.node_name ?? null;
              target.workspace.placement = currentPlacement;
            } else target.workspace.storage_policy.temporary_storage_gib = input.temporary_storage_gib;
            target.workspace.generation += 1;
            body = target;
          }
        } else if (path.endsWith("/port-mappings/mapping-one")) {
          if (input.subdomain === "taken-label") {
            status = 409; body = { error: { code: "subdomain_conflict", message: "label already taken" } };
          } else {
            const label = input.subdomain ?? mappings[0].subdomain;
            Object.assign(mappings[0], input, { subdomain: label, https_url: `https://p-${label}.example.test` });
            body = mappings[0];
          }
        }
      }
      if (body === undefined) { unexpected.push(`${request.method()} ${path}`); status = 501; }
      await route.fulfill({ status, contentType: "application/json", body: JSON.stringify(body ?? null) });
    });
    const page = await context.newPage();
    page.on("pageerror", (error) => errors.push(error.message));
    await page.goto(baseUrl, { waitUntil: "domcontentloaded" });
    const stats = page.getByRole("region", { name: messages.actualUsage, exact: true });
    await stats.getByText(messages.persistentDisk, { exact: true }).waitFor();
    await stats.getByText(messages.temporaryStorage, { exact: true }).waitFor();
    const stoppedSummary = page.getByRole("article", { name: "stopped-workspace", exact: true });
    await stoppedSummary.getByText("2000m", { exact: true }).waitFor();
    await stoppedSummary.getByText("4 GiB", { exact: true }).waitFor();
    for (const resource of ["CPU", messages.memory]) {
      assert.equal(await stoppedSummary.getByRole("progressbar", {
        name: `${resource} ${messages.usageOfLimit}`, exact: true,
      }).count(), 0);
      await stoppedSummary.getByText(resource, { exact: true }).hover();
      assert.equal(await page.getByRole("tooltip").filter({ hasText: messages.metricsUnavailable }).count(), 0);
    }
    await stoppedSummary.getByText(messages.persistentDisk, { exact: true }).waitFor();
    await stoppedSummary.getByText(/20 GiB/).waitFor();
    await stoppedSummary.getByText(messages.temporaryStorageReleased, { exact: true }).waitFor();
    for (const { workspace } of [dynamic, shared, sharedCsi]) {
      const card = page.getByRole("article", { name: workspace.name, exact: true });
      const size = String(workspace.resources.disk_gib);
      await card.getByText(messages.workspaceStorage, { exact: true }).waitFor();
      await card.getByText(`${size} GiB`, { exact: true }).waitFor();
      assert.equal(await card.getByText("0 GiB", { exact: true }).count(), 0);
      assert.equal(await card.getByText(messages.temporaryStorage, { exact: true }).count(), 0);
      await card.getByRole("button", { name: messages.editParameters, exact: true }).click();
      const settings = page.getByRole("dialog");
      const requested = settings.getByText(messages.workspaceStorageCurrent.replace("{{size}}", size), { exact: true });
      assert.equal(await settings.getByLabel(messages.workspaceStorageGiB, { exact: true }).inputValue(), size);
      assert.equal(await requested.count(), 0);
      assert.equal(await settings.getByLabel(messages.workspaceTemporaryStorageGiB, { exact: true }).count(), 0);
      if (workspace === shared.workspace) {
        await settings.getByText(messages.workspaceMoveCompleted, { exact: true }).waitFor();
        assert.equal(await settings.getByText(`${messages.workspaceStorage} · 28 GiB`, { exact: true }).count(), 0);
        assert.equal(await settings.getByText(`${messages.temporaryStorage} · 28 GiB`, { exact: true }).count(), 0);
      }
      const disk = settings.getByLabel(messages.workspaceStorageGiB, { exact: true });
      await disk.fill(String(workspace.resources.disk_gib - 1));
      await requested.waitFor();
      await settings.getByText(messages.workspaceStorageShrinkUnavailable, { exact: true }).waitFor();
      assert.equal(await settings.getByRole("button", { name: messages.shrinkStorageSubmit, exact: true }).count(), 0);
      assert.equal(await settings.getByRole("checkbox", { name: messages.shrinkStorageAutoReclaim, exact: true }).count(), 0);
      await disk.fill(size);
      await requested.waitFor({ state: "hidden" });
      await settings.getByRole("button", { name: new RegExp(`^${messages.workspaceRunLocation}:`) }).click();
      await page.getByRole("searchbox", { name: messages.workspaceRunLocationSearch }).fill("test-worker");
      await page.getByRole("treeitem", { name: messages.workspaceRunLocationManualNode.replace("{{name}}", "test-worker"), exact: true }).click();
      await settings.getByText(messages.workspaceLocationWithoutMove, { exact: true }).waitFor();
      assert.equal(await settings.getByRole("button", { name: messages.saveLocation, exact: true }).isEnabled(), true);
      assert.equal(await settings.getByRole("button", { name: messages.workspaceMoveSubmit.replace("{{node}}", "test-worker"), exact: true }).count(), 0);
      await settings.getByRole("button", { name: messages.cancel, exact: true }).last().click();
    }
    const runningSingleCard = page.getByRole("article", { name: "running-single", exact: true });
    const shortId = runningSingleCard.getByText(runningSingle.workspace.short_id, { exact: true });
    await shortId.waitFor({ state: "hidden" });
    const details = runningSingleCard.getByText(messages.workspaceEnvironmentDetails, { exact: true });
    await details.click();
    await shortId.waitFor();
    await details.click();
    await shortId.waitFor({ state: "hidden" });
    await runningSingleCard.getByText(messages.diagnosticHomeFull.replace("{{percent}}", "91"), { exact: true }).waitFor();
    await runningSingleCard.getByRole("group", { name: "running-single", exact: true })
      .getByRole("button", { name: messages.diagnostics, exact: true }).click();
    await runningSingleCard.getByText(messages.cleanupTitle, { exact: true }).waitFor();
    await runningSingleCard.getByRole("button", { name: messages.diagnosticAdjustStorage, exact: true }).click();
    const directStorage = page.getByRole("dialog");
    await directStorage.getByRole("heading", { name: messages.workspaceStorageTitle.replace("{{name}}", "running-single"), exact: true }).waitFor();
    const directCapacity = directStorage.getByLabel(messages.workspaceStorageGiB, { exact: true });
    assert.equal(await directCapacity.inputValue(), "20");
    assert.equal(await directStorage.getByText(messages.workspaceStorageCurrent.replace("{{size}}", "20"), { exact: true }).count(), 0);
    for (const label of [messages.workspaceName, messages.workspaceCpuMillis, messages.workspaceMemoryMiB, messages.workspaceGpuCount]) {
      assert.equal(await directStorage.getByLabel(label, { exact: true }).count(), 0);
    }
    assert.equal(await directStorage.getByRole("checkbox", { name: messages.imageBuildService, exact: true }).count(), 0);
    assert.equal(await directStorage.getByRole("button", { name: messages.saveSettings, exact: true }).count(), 0);
    await directCapacity.fill("21");
    await directStorage.getByText(messages.workspaceStorageCurrent.replace("{{size}}", "20"), { exact: true }).waitFor();
    await directStorage.getByRole("button", { name: messages.storageGrowthAction, exact: true }).click();
    await directStorage.getByText(messages.storageGrowthUnavailable, { exact: true }).waitFor();
    assert.equal(await directCapacity.inputValue(), "21");
    await directStorage.getByRole("button", { name: messages.cancel, exact: true }).click();
    await directStorage.waitFor({ state: "hidden" });
    await runningSingleCard.getByRole("button", { name: messages.editParameters, exact: true }).click();
    const singleDialog = page.getByRole("dialog");
    const capacity = singleDialog.getByLabel(messages.workspaceStorageGiB, { exact: true });
    assert.equal(await singleDialog.getByText(messages.workspaceStorageCurrent.replace("{{size}}", "20"), { exact: true }).count(), 0);
    await capacity.fill("19");
    await singleDialog.getByText(messages.workspaceStorageCurrent.replace("{{size}}", "20"), { exact: true }).waitFor();
    await singleDialog.getByText(messages.workspaceStorageShrinkUnavailable, { exact: true }).waitFor();
    assert.equal(await singleDialog.getByRole("button", { name: messages.shrinkStorageSubmit, exact: true }).count(), 0);
    assert.equal(await singleDialog.getByRole("button", { name: new RegExp(`^${messages.workspaceRunLocation}:`) }).count(), 0);
    await capacity.fill("21");
    assert.equal(await singleDialog.getByRole("button", { name: messages.storageGrowthAction, exact: true }).isEnabled(), true);
    await singleDialog.getByRole("button", { name: messages.cancel, exact: true }).last().click();
    const readyActions = page.getByRole("group", { name: "ready-workspace", exact: true });
    await readyActions.getByRole("button", { name: messages.editParameters, exact: true }).click();
    let dialog = page.getByRole("dialog");
    await dialog.getByText(messages.workspaceStorageOperationUnavailable, { exact: false }).waitFor();
    assert.equal(await dialog.getByLabel(messages.workspaceCpuMillis, { exact: true }).isDisabled(), true);
    const buildkit = dialog.getByRole("checkbox", { name: messages.imageBuildService, exact: true });
    const scheduled = dialog.getByText(messages.workspaceBuildkitScheduled.replace("{{value}}", messages.enabled));
    const nextStart = dialog.getByText(messages.workspaceBuildkitNextStart, { exact: true });
    const saveSettings = dialog.getByRole("button", { name: messages.saveSettings, exact: true });
    assert.equal(await nextStart.count(), 0);
    await buildkit.check();
    await nextStart.waitFor();
    await buildkit.uncheck();
    await nextStart.waitFor({ state: "hidden" });
    await buildkit.check();
    await nextStart.waitFor();
    await dialog.getByLabel(messages.workspaceName, { exact: true }).fill("支付工作区");
    await saveSettings.click();
    await dialog.getByText(messages.workspaceSettingsDraftStale, { exact: true }).waitFor();
    assert.equal(await buildkit.isChecked(), true);
    assert.equal(await scheduled.count(), 0, "a rejected draft is not a confirmed schedule");
    assert.equal(await dialog.getByLabel(messages.workspaceName, { exact: true }).inputValue(), "支付工作区");
    assert.equal(await dialog.getByRole("button", { name: messages.saveSettings, exact: true }).isDisabled(), true);
    assert.deepEqual(detailReads, []);
    await dialog.getByRole("button", { name: messages.workspaceSettingsReload, exact: true }).click();
    await dialog.getByText(messages.workspaceSettingsDraftStale, { exact: true }).waitFor({ state: "hidden" });
    assert.deepEqual(detailReads, ["ready-workspace"]);
    assert.equal(await dialog.getByLabel(messages.workspaceName, { exact: true }).inputValue(), "ready-workspace");
    assert.equal(await buildkit.isChecked(), false);
    assert.equal(await nextStart.count(), 0);
    await buildkit.check();
    await nextStart.waitFor();
    await saveSettings.click();
    await scheduled.waitFor();
    await nextStart.waitFor();
    await dialog.getByText(messages.workspaceBuildkitCurrent.replace("{{value}}", messages.disabled)).waitFor();
    assert.equal(writes.at(-1).input.buildkit_on_start, true);
    assert.equal(await saveSettings.isDisabled(), true);
    await dialog.getByLabel(messages.workspaceName, { exact: true }).fill("支付工作区");
    await Promise.all([page.waitForResponse((response) => response.url().endsWith("/settings") && response.status() === 200), saveSettings.click()]);
    await dialog.getByRole("heading", { name: messages.workspaceSettingsTitle.replace("{{name}}", "支付工作区") }).waitFor();
    assert.equal("buildkit_on_start" in writes.at(-1).input, false);
    assert.equal(await buildkit.isChecked(), true);
    await buildkit.uncheck();
    await nextStart.waitFor({ state: "hidden" });
    await saveSettings.click();
    await scheduled.waitFor({ state: "hidden" });
    assert.equal(writes.at(-1).input.buildkit_on_start, false);
    assert.equal(workspaces[0].workspace.buildkit, false);
    const homeStorage = dialog.getByLabel(messages.workspaceHomeStorageGiB, { exact: true });
    const temporaryStorage = dialog.getByLabel(messages.workspaceTemporaryStorageGiB, { exact: true });
    await homeStorage.fill("24");
    await dialog.getByRole("button", { name: messages.workspaceGrowHome, exact: true }).click();
    await dialog.getByText(messages.storageGrowthPending.replace("{{disk}}", messages.homeStorage).replace("{{requested}}", "24"), { exact: true }).waitFor();
    assert.equal(workspaces[0].workspace.resources.disk_gib, 20);
    assert.equal(await homeStorage.isDisabled(), true);
    finishGrowth = true;
    await dialog.getByText(messages.storageGrowthCompleted.replace("{{disk}}", messages.homeStorage).replace("{{requested}}", "24"), { exact: true }).waitFor();
    assert.equal(workspaces[0].workspace.storage_policy.temporary_storage_gib, 10);
    assert.equal(workspaces[0].workspace.state, "ready");
    await temporaryStorage.fill("12");
    await dialog.getByRole("button", { name: messages.workspaceGrowTemporary, exact: true }).click();
    await dialog.getByText(messages.storageGrowthUnavailable, { exact: true }).waitFor();
    assert.equal(await temporaryStorage.inputValue(), "12");
    await dialog.getByRole("button", { name: messages.cancel, exact: true }).last().click();

    await page.getByRole("group", { name: "stopped-workspace", exact: true }).getByRole("button", { name: messages.editParameters, exact: true }).click();
    dialog = page.getByRole("dialog");
    const stopped = workspaces[1].workspace;
    await dialog.getByLabel(messages.workspaceName, { exact: true }).fill("unsaved rename");
    await dialog.getByLabel(messages.workspaceTemporaryStorageGiB, { exact: true }).fill("12");
    const writesBeforeRefresh = writes.length;
    stopped.resources.cpu_millis = 3000;
    stopped.buildkit_on_start = true;
    stopped.generation += 1;
    await dialog.getByText(messages.workspaceSettingsDraftStale, { exact: true }).waitFor({ timeout: 20_000 });
    assert.equal(await dialog.getByLabel(messages.workspaceCpuMillis, { exact: true }).inputValue(), "2000");
    assert.equal(await dialog.getByLabel(messages.workspaceName, { exact: true }).inputValue(), "unsaved rename");
    assert.equal(await dialog.getByRole("button", { name: messages.saveSettings, exact: true }).isDisabled(), true);
    await dialog.getByRole("button", { name: messages.saveTemporaryStorage, exact: true }).waitFor();
    assert.equal(await dialog.getByRole("button", { name: messages.saveTemporaryStorage, exact: true }).isDisabled(), true);
    assert.equal(writes.length, writesBeforeRefresh);
    await dialog.getByRole("button", { name: messages.workspaceSettingsReload, exact: true }).click();
    await dialog.getByText(messages.workspaceSettingsDraftStale, { exact: true }).waitFor({ state: "hidden" });
    assert.equal(await dialog.getByLabel(messages.workspaceCpuMillis, { exact: true }).inputValue(), "3000");
    assert.equal(await dialog.getByLabel(messages.workspaceTemporaryStorageGiB, { exact: true }).inputValue(), "10");
    assert.equal(await buildkit.isChecked(), true);
    assert.equal(await nextStart.count(), 0);
    await buildkit.uncheck();
    await dialog.getByLabel(messages.workspaceMemoryMiB, { exact: true }).fill("6144");
    await dialog.getByLabel(messages.workspaceTemporaryStorageGiB, { exact: true }).fill("12");
    await Promise.all([page.waitForResponse((response) => response.url().endsWith("/settings") && response.status() === 200), dialog.getByRole("button", { name: messages.saveSettings, exact: true }).click()]);
    await scheduled.waitFor({ state: "hidden" });
    assert.equal(writes.at(-1).input.buildkit, false, "the current value cancels pending BuildKit when stopped");
    assert.equal(await dialog.getByLabel(messages.workspaceTemporaryStorageGiB, { exact: true }).inputValue(), "12");
    await dialog.getByLabel(messages.workspaceName, { exact: true }).fill("another unsaved rename");
    await dialog.getByRole("button", { name: messages.saveTemporaryStorage, exact: true }).click();
    await dialog.getByText(messages.settingsStorageSaved, { exact: true }).waitFor();
    assert.equal(workspaces[1].workspace.state, "stopped");
    assert.equal(workspaces[1].workspace.resources.cpu_millis, 3000);
    assert.equal(workspaces[1].workspace.resources.memory_mib, 6144);
    assert.equal(workspaces[1].workspace.name, "stopped-workspace");
    assert.equal(await dialog.getByLabel(messages.workspaceName, { exact: true }).inputValue(), "another unsaved rename");
    await dialog.getByRole("button", { name: messages.cancel, exact: true }).last().click();

    const stoppedCard = page.getByRole("group", { name: "stopped-workspace", exact: true });
    await stoppedCard.getByRole("button", { name: messages.editParameters, exact: true }).click();
    const location = dialog.getByRole("button", { name: new RegExp(`^${messages.workspaceRunLocation}:`) });
    const saveLocation = dialog.getByRole("button", { name: messages.saveLocation, exact: true });
    assert.equal(await location.innerText(), "Default", "the current location stays visible even after the template changes");
    await location.click();
    await page.getByRole("treeitem", { name: messages.workspaceRunLocationTemplateDefault, exact: true }).click();
    assert.equal(await saveLocation.isEnabled(), true, "Automatic now resolves to a different pool");
    await Promise.all([
      page.waitForResponse((response) => response.url().endsWith("/placement") && response.status() === 200),
      saveLocation.click(),
    ]);
    await saveLocation.waitFor({ state: "hidden" });
    assert.deepEqual(writes.filter(({ path }) => path.endsWith("/placement")).map(({ input }) => input), [{ expected_generation: 4 }]);
    assert.equal(stopped.node_pool, "replacement");
    assert.equal(stopped.node_name, null);
    assert.equal(await location.innerText(), messages.workspaceRunLocationTemplateDefault);
    await dialog.getByRole("button", { name: messages.cancel, exact: true }).last().click();

    await stoppedCard.getByRole("button", { name: messages.portMappings, exact: true }).click();
    dialog = page.getByRole("dialog");
    await dialog.getByText("stopped-workspace", { exact: true }).waitFor();
    assert.equal(await dialog.getByLabel(messages.internalPort, { exact: true }).count(), 0);
    assert.equal(await dialog.getByRole("button", { name: messages.addMapping, exact: true }).count(), 0);
    const copyAgent = dialog.getByRole("button", { name: messages.portMappingCopyForAgent, exact: true });
    assert.equal(await copyAgent.isVisible(), false);
    await dialog.getByText(messages.portMappingAgentHintTitle, { exact: true }).click();
    const beforeCopy = writes.length;
    await copyAgent.click();
    await dialog.getByRole("button", { name: messages.copied, exact: true }).waitFor();
    const instructions = await page.evaluate(() => navigator.clipboard.readText());
    assert.equal(instructions, await dialog.locator("details pre code").textContent());
    for (const part of ["cat /var/run/mwc-ports/guide.md", 'cat "$MWC_PORT_MAPPINGS_FILE"', "internal_port", "https_url", messages.portMappings]) {
      assert.ok(instructions.includes(part), `Agent handoff includes ${part}`);
    }
    assert.ok(!instructions.includes(new URL(baseUrl).origin));
    assert.doesNotMatch(instructions, /editing-fixture-token|ready-workspace|stopped-workspace|ticket=|\/api\/|Authorization|Idempotency-Key|Bearer/i);
    assert.equal(writes.length, beforeCopy, "copying instructions never publishes a port");
    await dialog.getByRole("button", { name: messages.edit, exact: true }).click();
    const name = dialog.getByLabel(messages.displayNameOptional, { exact: true });
    const subdomain = dialog.getByLabel(messages.portMappingSubdomainOptional, { exact: true });
    assert.equal(await subdomain.inputValue(), "mapping-one");
    const longDisplayName = "Preview名称🦀".repeat(12);
    await name.fill(`  ${longDisplayName}  `);
    await dialog.getByRole("button", { name: messages.saveMapping, exact: true }).click();
    await dialog.getByText(longDisplayName, { exact: true }).waitFor();
    await dialog.getByRole("button", { name: messages.edit, exact: true }).click();
    await dialog.getByLabel(messages.internalPort, { exact: true }).fill("4000");
    await name.fill("");
    await subdomain.fill("");
    await dialog.getByRole("button", { name: messages.saveMapping, exact: true }).click();
    await dialog.getByText("4000", { exact: true }).waitFor();
    assert.equal(mappings[0].id, "mapping-one");
    assert.equal(mappings[0].https_url, "https://p-mapping-one.example.test");
    assert.equal(mappings[0].display_name, null);
    const mappingWrites = writes.filter(({ path }) => path.endsWith("/port-mappings/mapping-one"));
    assert.equal(mappingWrites[0].input.display_name, longDisplayName);
    assert.equal(mappingWrites[0].input.subdomain, "mapping-one");
    assert.equal("subdomain" in mappingWrites[mappingWrites.length - 1].input, false);
    assert.equal(mappings[0].subdomain, "mapping-one");
    assert.equal(await dialog.getByRole("button", { name: messages.open, exact: true }).isDisabled(), true);

    await dialog.getByRole("button", { name: messages.edit, exact: true }).click();
    await subdomain.fill("taken-label");
    await dialog.getByRole("button", { name: messages.saveMapping, exact: true }).click();
    await dialog.getByText(messages.portMappingSubdomainConflict, { exact: true }).waitFor();
    assert.equal(await subdomain.inputValue(), "taken-label");
    await subdomain.fill("  Neat-Label  ");
    await Promise.all([page.waitForResponse((response) => response.url().endsWith("/port-mappings/mapping-one") && response.status() === 200), dialog.getByRole("button", { name: messages.saveMapping, exact: true }).click()]);
    await dialog.getByText("https://p-neat-label.example.test", { exact: true }).waitFor();
    const labelWrites = writes.filter(({ path }) => path.endsWith("/port-mappings/mapping-one"));
    assert.equal(labelWrites[labelWrites.length - 1].input.subdomain, "neat-label");
    assert.equal(mappings[0].https_url, "https://p-neat-label.example.test");
    assert.equal(await dialog.getByRole("button", { name: messages.open, exact: true }).isDisabled(), true);
    if (process.env.RUNNER_TEMP) {
      const screenshotDir = `${process.env.RUNNER_TEMP}/mwc-settings-screenshots`;
      await mkdir(screenshotDir, { recursive: true });
      await dialog.screenshot({ path: `${screenshotDir}/port-mapping-domains.png` });
    }

    await dialog.getByRole("button", { name: messages.edit, exact: true }).click();
    await subdomain.fill("bad_label");
    await dialog.getByText(messages.portMappingSubdomainInvalid, { exact: true }).waitFor();
    assert.equal(await dialog.getByRole("button", { name: messages.saveMapping, exact: true }).isDisabled(), true);
    const beforeInvalidWrites = writes.length;
    await subdomain.press("Enter");
    assert.equal(writes.length, beforeInvalidWrites);
    await dialog.getByRole("button", { name: messages.close, exact: true }).click();

    await page.getByRole("group", { name: "支付工作区", exact: true }).getByRole("button", { name: messages.portMappings, exact: true }).click();
    dialog = page.getByRole("dialog");
    await dialog.getByText("支付工作区", { exact: true }).waitFor();
    assert.equal(await dialog.getByLabel(messages.internalPort, { exact: true }).count(), 0);
    const add = dialog.getByRole("button", { name: messages.addMapping, exact: true });
    await add.click();
    await dialog.getByLabel(messages.internalPort, { exact: true }).fill("3999");
    const beforeCancel = writes.length;
    await dialog.getByRole("button", { name: messages.cancel, exact: true }).click();
    assert.equal(writes.length, beforeCancel);
    assert.equal(await dialog.getByLabel(messages.internalPort, { exact: true }).count(), 0);
    await add.click();
    assert.equal(await dialog.getByLabel(messages.internalPort, { exact: true }).inputValue(), "");
    await dialog.getByLabel(messages.internalPort, { exact: true }).fill("5000");
    await Promise.all([page.waitForResponse((response) => response.url().endsWith("/port-mappings") && response.request().method() === "POST" && response.status() === 200), dialog.getByRole("button", { name: messages.addMapping, exact: true }).click()]);
    await dialog.getByText("https://p-1a2b3c4d.example.test", { exact: true }).waitFor();
    assert.equal(await dialog.getByLabel(messages.internalPort, { exact: true }).count(), 0);
    const createWrite = writes[writes.length - 1];
    assert.equal(createWrite.input.internal_port, 5000);
    assert.equal("subdomain" in createWrite.input, false);
    assert.equal("display_name" in createWrite.input, false);
    await dialog.getByRole("button", { name: messages.close, exact: true }).click();
    // Refetch the principal at the same entry point with an organization administrator identity.
    systemAdmin = false;
    temporaryRequestedGiB = 0;
    const [actorResponse] = await Promise.all([
      page.waitForResponse((response) => new URL(response.url()).pathname === "/api/v1/me" && response.ok()),
      page.reload({ waitUntil: "domcontentloaded" }),
    ]);
    const actor = await actorResponse.json();
    assert.equal(actor.system_admin, false);
    assert.deepEqual(actor.memberships, [{ organization_id: organizationId, role: "organization_admin" }]);
    assert.ok(actor.api_key_scopes.includes("change_workspace_state"));
    assert.ok(!actor.api_key_scopes.includes("manage_system"));
    const renamedCard = page.getByRole("group", { name: "支付工作区", exact: true });
    await renamedCard.waitFor();
    await stats.getByText("6", { exact: true }).waitFor();
    await stats.getByText(messages.workspaceStorage, { exact: true }).waitFor();
    assert.equal(await stats.getByText(messages.persistentDisk, { exact: true }).count(), 0);
    assert.equal(await stats.getByText(messages.temporaryStorage, { exact: true }).count(), 0);

    await page.getByRole("group", { name: "dynamic-volume", exact: true }).getByRole("button", { name: messages.editParameters, exact: true }).click();
    const dynamicRequested = dialog.getByText(messages.workspaceStorageCurrent.replace("{{size}}", String(dynamic.workspace.resources.disk_gib)), { exact: true });
    assert.equal(await dynamicRequested.count(), 0);
    const dynamicCapacity = dialog.getByLabel(messages.workspaceStorageGiB, { exact: true });
    assert.equal(await dynamicCapacity.inputValue(), String(dynamic.workspace.resources.disk_gib));
    await dynamicCapacity.fill("21");
    await dynamicRequested.waitFor();
    await dialog.getByText(messages.workspaceGrowthNeedsRunning, { exact: true }).waitFor();
    assert.equal(await dialog.getByRole("button", { name: new RegExp(`^${messages.workspaceRunLocation}:`) }).count(), 0);
    await dialog.getByRole("button", { name: messages.cancel, exact: true }).last().click();

    await renamedCard.getByRole("button", { name: messages.editParameters, exact: true }).click();
    await dialog.getByLabel(messages.workspaceName, { exact: true }).fill("unsaved migration rename");
    await temporaryStorage.fill("15");
    await dialog.getByText(messages.temporaryGrowthAdmin, { exact: true }).waitFor();
    await temporaryStorage.fill("10");
    await homeStorage.fill("18");
    assert.equal(await dialog.getByRole("button", { name: messages.shrinkStorageSubmit, exact: true }).isEnabled(), true);
    await homeStorage.fill("25");
    finishGrowth = false;
    await dialog.getByRole("button", { name: messages.workspaceGrowHome, exact: true }).click();
    await dialog.getByText(messages.storageGrowthPending.replace("{{disk}}", messages.homeStorage).replace("{{requested}}", "25"), { exact: true }).waitFor();
    finishGrowth = true;
    await dialog.getByText(messages.storageGrowthCompleted.replace("{{disk}}", messages.homeStorage).replace("{{requested}}", "25"), { exact: true }).waitFor();
    assert.equal(workspaces[0].workspace.resources.disk_gib, 25);
    const expectedGeneration = workspaces[0].workspace.generation;
    const beforeMove = writes.length;
    const moveLocation = dialog.getByRole("button", { name: new RegExp(`^${messages.workspaceRunLocation}:`) });
    await moveLocation.click();
    const nodeSearch = page.getByRole("searchbox", { name: messages.workspaceRunLocationSearch });
    await nodeSearch.waitFor();
    assert.equal(await page.getByRole("treeitem", { name: messages.workspaceRunLocationTemplateDefault, exact: true }).count(), 0);
    await nodeSearch.fill("test-worker");
    await page.getByRole("treeitem", { name: messages.workspaceRunLocationManualNode.replace("{{name}}", "test-worker"), exact: true }).click();
    await homeStorage.fill("18");
    await Promise.all([
      page.waitForResponse((response) => response.url().endsWith("/storage-shrink") && response.request().method() === "POST" && response.status() === 202),
      dialog.getByRole("button", { name: messages.workspaceMoveSubmit.replace("{{node}}", "test-worker"), exact: true }).click(),
    ]);
    await dialog.getByText(messages.workspaceMoveCopyingTemporary, { exact: true }).waitFor();
    await dialog.getByText(`${messages.homeStorage} · 18 GiB`, { exact: true }).waitFor();
    await dialog.getByText(`${messages.temporaryStorage} · 10 GiB`, { exact: true }).waitFor();
    await dialog.getByText(messages.workspaceMoveTransferred.replace("{{size}}", "3.0 GiB"), { exact: false }).waitFor();
    await dialog.getByText(messages.workspaceMoveToNode.replace("{{node}}", "test-worker"), { exact: true }).waitFor();
    await dialog.getByText(messages.workspaceMoveAvailable, { exact: true }).waitFor();
    assert.equal(await page.getByRole("dialog").count(), 1);
    assert.equal(await dialog.getByLabel(messages.workspaceName, { exact: true }).inputValue(), "unsaved migration rename");
    const moveWrites = writes.slice(beforeMove);
    assert.equal(moveWrites.length, 1);
    assert.equal(moveWrites[0].path, "/api/v1/workspaces/ready-workspace/storage-shrink");
    assert.deepEqual(moveWrites[0].input, {
      home_gib: 18,
      expected_generation: expectedGeneration,
      move_to: { node_pool: "replacement", node_name: "test-worker" },
    });
    // Even when the operation becomes eligible for source cleanup, it remains an admin action.
    Object.assign(moving, { phase: "completed", switched: true, sources_retained: true, reclaimable: true });
    workspaces[0].storage_move.phase = "completed";
    workspaces[0].workspace.resources.disk_gib = 18;
    workspaces[0].workspace.node_pool = "replacement";
    workspaces[0].workspace.node_name = "test-worker";
    await dialog.getByText(messages.workspaceMoveCompleted, { exact: true }).waitFor();
    assert.equal(await dialog.getByText(messages.workspaceStorageSourcesRetained, { exact: true }).count(), 0);
    assert.equal(await dialog.getByText(`${messages.homeStorage} · 18 GiB`, { exact: true }).count(), 0);
    assert.equal(await dialog.getByText(`${messages.temporaryStorage} · 10 GiB`, { exact: true }).count(), 0);
    assert.equal(await dialog.getByRole("button", { name: messages.shrinkStorageReclaim, exact: true }).count(), 0);
    await dialog.getByRole("button", { name: messages.cancel, exact: true }).last().click();

    Object.assign(moving, { phase: "reclaimed", sources_retained: false, reclaimable: false });
    storageOperation = moving;
    await renamedCard.getByRole("button", { name: messages.editParameters, exact: true }).click();
    await homeStorage.waitFor();
    await dialog.getByText(messages.workspaceMoveCompleted, { exact: true }).waitFor({ state: "hidden" });
    for (const message of [
      messages.workspaceMoveCompleted,
      messages.shrinkPhaseReclaimed,
      messages.workspaceMoveToNode.replace("{{node}}", "test-worker"),
      messages.workspaceStorageSourcesRetained,
      `${messages.homeStorage} · 18 GiB`,
      `${messages.temporaryStorage} · 10 GiB`,
    ]) {
      assert.equal(await dialog.getByText(message, { exact: true }).count(), 0);
    }
    await dialog.getByRole("button", { name: messages.cancel, exact: true }).last().click();

    // An organization admin can resume a paused in-place rollback without system access.
    workspaces[0].storage_move = null;
    storageOperation = {
      id: "paused-shrink", workspace_id: "ready-workspace", phase: "rolling_back",
      request: { home_gib: 16, expected_generation: expectedGeneration }, switched: false,
      paused: true, recovery_only: true, error: "cleanup interrupted",
      home: { target_gib: 16, used_bytes: null, verified: false }, temporary: { target_gib: null },
    };
    await renamedCard.getByRole("button", { name: messages.editParameters, exact: true }).click();
    await dialog.getByText(messages.workspaceStorageRecoveryPaused, { exact: true }).waitFor();
    assert.equal(await dialog.getByText(messages.shrinkPhaseRollingBack, { exact: true }).count(), 0);
    for (const name of [messages.workspaceMoveRollback, messages.workspaceMoveContinue]) {
      assert.equal(await dialog.getByRole("button", { name, exact: true }).count(), 0);
    }
    await dialog.getByRole("button", { name: messages.workspaceStorageContinueRecovery, exact: true }).click();
    await dialog.getByText(messages.shrinkPhaseRollingBack, { exact: true }).waitFor();
    await dialog.getByRole("button", { name: messages.cancel, exact: true }).last().click();

    // A migration outcome is independent of SSH reachability, including after reopening settings.
    const failedMove = {
      ...moving, id: "next-move", phase: "failed", switched: false, sources_retained: true, reclaimable: false,
      request: { move_to: { node_name: "next-worker", node_pool: "replacement" } },
      error: "transfer interrupted",
    };
    const openMove = async (operation) => {
      storageOperation = operation;
      await renamedCard.getByRole("button", { name: messages.editParameters, exact: true }).click();
      await dialog.getByText(operation.error, { exact: true }).waitFor();
    };
    const closeMove = () => dialog.getByRole("button", { name: messages.cancel, exact: true }).last().click();
    const outcome = dialog.getByText(`${messages.workspaceMoveNotSwitched} ${messages.workspaceStorageSourcesRetained}`, { exact: true });
    await openMove(failedMove);
    await outcome.waitFor();
    await dialog.getByText(messages.workspaceMoveSourceAvailable, { exact: true }).waitFor();
    await closeMove();

    sshHealth = "unknown";
    await Promise.all([
      page.waitForResponse((response) => new URL(response.url()).pathname === "/api/v1/workspace-runtimes" && response.ok()),
      page.reload({ waitUntil: "domcontentloaded" }),
    ]);
    await openMove(failedMove);
    await outcome.waitFor();
    for (const message of [messages.workspaceMoveAvailable, messages.workspaceMoveSourceAvailable]) {
      assert.equal(await dialog.getByText(message, { exact: true }).count(), 0);
    }
    await closeMove();
    await openMove({ ...failedMove, phase: "queued", paused: true, sources_retained: false });
    await dialog.getByText(messages.workspaceMovePaused, { exact: true }).waitFor();
    await dialog.getByText(messages.workspaceMoveNotSwitched, { exact: true }).waitFor();
    await closeMove();
    await openMove({ ...failedMove, switched: true });
    assert.equal(await dialog.getByText(messages.workspaceMoveNotSwitched).count(), 0);
    await closeMove();

    assert.deepEqual(unexpected, []);
    assert.deepEqual(errors, []);
    const stoppedSettingsWrites = writes.filter(({ path }) => /^\/api\/v1\/workspaces\/stopped-workspace\/(settings|temporary-storage)$/.test(path));
    assert.deepEqual(stoppedSettingsWrites.map(({ input }) => input.expected_generation), [2, 3]);
    await checkFilteredRefresh(page);
    await checkCreatePagination(page);
    assert.deepEqual(errors, []);
    assert.deepEqual(unexpected, []);
    await context.close();
  } finally { await browser.close(); }
});

async function checkFilteredRefresh(page) {
  const slowRead = Promise.withResolvers();
  const slowStart = Promise.withResolvers();
  const queries = [];
  await page.route("**/api/v1/workspaces?*", async (route) => {
    const params = new URL(route.request().url()).searchParams;
    queries.push(Object.fromEntries(params));
    const name = params.get("search");
    if (name === "slow") await slowRead.promise;
    return route.fulfill({ json: { items: [item(name || "unfiltered", "stopped")], next_cursor: null } });
  });
  await page.route("**/actions/start", async (route) => {
    if (route.request().url().includes("/before/")) await slowStart.promise;
    return route.fulfill({ json: item("started", "starting") });
  });
  const search = page.getByRole("searchbox", { name: messages.searchWorkspaces });
  const card = (name) => page.getByRole("article", { name, exact: true });
  const start = (name) => card(name).getByRole("button", { name: messages.start, exact: true }).click();
  const slow = page.waitForResponse(/search=slow\b/);
  await Promise.all([page.waitForRequest(/search=slow\b/), search.fill("slow")]);
  await search.fill("before");
  await card("before").waitFor();
  slowRead.resolve();
  await (await slow).finished();
  await Promise.all([page.waitForRequest("**/before/actions/start"), start("before")]);
  await search.fill("after");
  await card("after").waitFor();
  const current = queries.at(-1);
  const count = queries.length;
  const completed = page.waitForResponse("**/before/actions/start");
  slowStart.resolve();
  await (await completed).finished();
  await Promise.all([page.waitForResponse(/search=after\b/), start("after")]);
  assert.ok(queries.length > count);
  for (const query of queries.slice(count)) assert.deepEqual(query, current);
  await card("after").waitFor();
}

async function checkCreatePagination(page) {
  let second = Promise.withResolvers();
  let post;
  let firstReads = 0;
  let failFirst = false;
  await page.route("**/row-3/actions/start", (route) => route.fulfill({ json: item("row-3", "starting") }));
  await page.route((url) => url.pathname === "/api/v1/workspaces", async (route) => {
    const request = route.request();
    if (request.method() === "POST") {
      await post.promise;
      return route.fulfill({ status: 201, json: item(request.postDataJSON().name, "starting") });
    }
    const number = Number(new URL(request.url()).searchParams.get("cursor") ?? 1);
    if (number === 1) firstReads++;
    if (number === 2) await second.promise;
    if (number === 1 && failFirst) {
      return route.fulfill({ status: 500, json: { error: { code: "list_failed", message: "List failed" } } });
    }
    return route.fulfill({ json: { items: [item(`row-${number}`, "stopped")], next_cursor: String(number + 1) } });
  });
  await page.reload({ waitUntil: "domcontentloaded" });
  const button = (name) => page.getByRole("button", { name, exact: true });
  const row = (number) => page.getByRole("article", { name: `row-${number}`, exact: true });
  const name = page.getByRole("textbox", { name: messages.name, exact: true });
  async function submit(number, navigateFirst = false) {
    await row(number).waitFor();
    await button(messages.newWorkspace).click();
    await name.fill(`created-${number}`);
    await page.getByRole("combobox", { name: messages.template }).click();
    await page.getByRole("option", { name: "Fixture", exact: true }).click();
    post = Promise.withResolvers();
    if (navigateFirst) {
      await Promise.all([page.waitForRequest(/cursor=2\b/), button(messages.nextPage).click()]);
    }
    await Promise.all([page.waitForRequest("**/api/v1/workspaces"), button(messages.submitCreate).click()]);
  }
  async function finishCreate() {
    post.resolve();
    await name.waitFor({ state: "hidden" });
  }
  async function checkPage(number) {
    await row(number).waitFor();
    await page.getByText(`${messages.workspacePageStatus} ${number}`, { exact: true }).waitFor();
  }

  // POST finishes while Next is pending, then after the next navigation has committed.
  await submit(1);
  await Promise.all([page.waitForRequest(/cursor=2\b/), button(messages.nextPage).click()]);
  await finishCreate();
  second.resolve();
  await checkPage(2);
  await button(messages.previousPage).click();
  await checkPage(1);
  second = Promise.withResolvers();
  await submit(1, true);
  await finishCreate();
  second.resolve();
  await checkPage(2);
  await submit(2);
  await button(messages.nextPage).click();
  await checkPage(3);
  const before = firstReads;
  await finishCreate();
  await checkPage(3);

  // A failed reset must preserve the visible page, refresh cursor and back history.
  await submit(3);
  assert.equal(firstReads, before, "a late POST must not request page one after navigation");
  failFirst = true;
  await finishCreate();
  await page.locator(".fui-ToastTitle").waitFor();
  await checkPage(3);
  await Promise.all([page.waitForResponse(/cursor=3\b/), row(3).getByRole("button", { name: messages.start, exact: true }).click()]);
  await button(messages.previousPage).click();
  await checkPage(2);
}
