import assert from "node:assert/strict";
import { mkdir, readFile } from "node:fs/promises";
import { test } from "node:test";
import { chromium } from "playwright-core";

const baseUrl = process.env.E2E_BASE_URL ?? "http://127.0.0.1:4173";
const organizationId = "scheduling-organization";
const resources = { cpu_millis: 2000, memory_mib: 4096, gpu_count: 0, disk_gib: 24 };
const names = ["Capacity blocked workspace", "Historical scheduling event workspace", "Malformed cause workspace", "Native event diagnostics workspace"];
const observedAt = "2026-10-18T12:14:00Z";
const nativeEvents = [
  { id: "native-container-eviction", category: "evicted", count: 1, observed_at: observedAt, last_observed_at: observedAt,
    details: { event_uid: "10000000-0000-4000-8000-000000000001", pod_uid: "20000000-0000-4000-8000-000000000001",
      reason: "Evicted", container: "workspace", scheduling_blockers: [],
      diagnostic: { kind: "container_local_ephemeral_limit", container: "workspace", limit_bytes: 2 * 1024 ** 3 } } },
  // Same category and observation time, but a different native event and cause.
  { id: "native-node-eviction", category: "evicted", count: 3, observed_at: observedAt, last_observed_at: observedAt,
    details: { event_uid: "10000000-0000-4000-8000-000000000002", pod_uid: "20000000-0000-4000-8000-000000000002",
      reason: "Evicted", container: null, scheduling_blockers: [],
      diagnostic: { kind: "node_resource_pressure", resource: "ephemeral_storage" } } },
  { id: "native-pod-limit", category: "ephemeral_storage", count: 1, observed_at: observedAt, last_observed_at: observedAt,
    details: { event_uid: "10000000-0000-4000-8000-000000000003", pod_uid: "20000000-0000-4000-8000-000000000003",
      reason: "Evicted", container: null, scheduling_blockers: [],
      diagnostic: { kind: "pod_local_ephemeral_limit", limit_bytes: 6 * 1024 ** 3 } } },
  { id: "native-memory-pressure", category: "memory_pressure", count: 1, observed_at: observedAt, last_observed_at: observedAt,
    details: { event_uid: "10000000-0000-4000-8000-000000000004", pod_uid: "20000000-0000-4000-8000-000000000004",
      reason: "Evicted", container: null, scheduling_blockers: [],
      diagnostic: { kind: "node_resource_pressure", resource: "memory" } } },
  { id: "native-pid-pressure", category: "pid_pressure", count: 1, observed_at: observedAt, last_observed_at: observedAt,
    details: { event_uid: "10000000-0000-4000-8000-000000000005", pod_uid: "20000000-0000-4000-8000-000000000005",
      reason: "Evicted", container: null, scheduling_blockers: [],
      diagnostic: { kind: "node_resource_pressure", resource: "pids" } } },
  { id: "historical-other", category: "other", count: 6, observed_at: observedAt, last_observed_at: null,
    details: { event_uid: null, pod_uid: null, reason: null, container: null, scheduling_blockers: [], diagnostic: null } },
];
const nativeSshConnection = {
  display_name: names[3], alias: "mwc-native-fixture", hostname: "fixture.example.invalid", port: 2222,
  user: "fixture", command: "ssh mwc-native-fixture", config: "Host mwc-native-fixture",
  host_key_alias: "mwc-native-fixture", known_hosts_entry: null,
  app: { display_name: names[3], hostname: "mwc-native-fixture", ssh_port: null, port_strategy: "ssh_config" },
};
const workspaces = names.map((name, index) => ({
  workspace: {
    id: `scheduling-${index}`, short_id: `scheduling-${index}`, name, state: index === 3 ? "ready" : "starting", resources,
    organization_id: organizationId, owner_id: "fixture-user", template_id: "fixture-template",
    node_pool: "default", image: "example.invalid/fixture:latest", access_mode: "internal",
    pod_requests: { cpu_millis: 2000, memory_mib: 4096 }, workspace_user: "fixture", workspace_home: "/home/fixture",
    buildkit: false, storage_policy: { temporary_storage_gib: 8 }, cluster_access: false, restricted_ssh: index === 3,
    egress_policy: "internet_only", runtime_class_name: null,
    placement: { allowed_node_pools: ["default"], default_node_pool: "default" },
    generation: 1, created_at: 1_700_000_000, updated_at: 1_700_000_000,
  },
  namespace: "fixture", ssh_connection: index === 3 ? nativeSshConnection : null, ssh_host: null, ssh_port: null, ssh_command: null,
  ssh_config: null, web_shell_url: null, injection_sources: [], workspace_host_key: null, jump_host_key: null,
}));
const runtimes = workspaces.map(({ workspace }, index) => ({
  workspace_id: workspace.id,
  runtime: {
    allocated: resources, persistent_storage: { configured_bytes: 24 * 1024 ** 3, used_bytes: null, capacity_bytes: null, available_bytes: null, observed_at: null, used_percent: null, coverage: "unavailable", backing: "persistent_volume", pressure: "unknown" },
    temporary_storage: { configured_bytes: 8 * 1024 ** 3, used_bytes: null, capacity_bytes: null, available_bytes: null, observed_at: null, used_percent: null, coverage: "unavailable", backing: "ephemeral_volume", pressure: "unknown" },
    metrics_available: false, ssh_endpoint_health: index === 3 ? "unavailable" : "unknown", node_name: null,
    pods: index === 3 ? [{ name: "fixture-running-pod", phase: "Running", ready: true, restarts: 0 }] : [], metrics: [],
    events: index === 3 ? nativeEvents : [{ id: `scheduling-event-${index}`, category: "scheduling", count: 1,
      observed_at: observedAt, last_observed_at: observedAt,
      details: { event_uid: index === 1 ? null : `scheduling-native-event-${index}`, pod_uid: null,
        reason: index === 1 ? null : "FailedScheduling", container: null, diagnostic: null,
        scheduling_blockers: index === 0 ? ["cpu_capacity", "gpu_capacity", "storage_capacity", "cpu_capacity", "node_affinity"]
          : index === 2 ? ["__proto__", "unknown_cause", null, {}] : [] },
    }],
  },
}));
const summary = { total_count: workspaces.length, requested: resources, temporary_requested_gib: 32, state_counts: { starting: 3, ready: 1 } };
function fixture(path, nativeSshHealth = "unavailable") {
  const health = {
    ssh_endpoint_health: nativeSshHealth,
    diagnostics: nativeSshHealth === "unavailable" ? [{ code: "ssh_timeout", action: "retry" }] : [],
  };
  if (path === "/api/v1/me") return {
    user_id: "fixture-user", display_name: "Scheduling fixture", system_admin: false,
    memberships: [{ organization_id: organizationId, role: "member" }], api_key_scopes: ["read_workspace", "connect_workspace"],
    api_key_expires_at: 2_100_000_000, allowed_template_ids: null,
  };
  if (path === "/api/v1/me/profile") return { display_name: "Scheduling fixture", avatar_url: null };
  if (path === "/api/v1/organizations") return { items: [{ id: organizationId, name: "Scheduling fixture", created_at: 1_700_000_000 }], next_cursor: null };
  if (path === "/api/v1/workspaces") return { items: workspaces, next_cursor: null, summary };
  const detail = workspaces.find(({ workspace }) => path === `/api/v1/workspaces/${workspace.id}`);
  if (detail) return detail;
  if (path === "/api/v1/workspace-runtimes") return runtimes.map(({ workspace_id, runtime: { events, ...status } }) => ({
    workspace_id, runtime: workspace_id === "scheduling-3" ? { ...status, ...health } : status,
  }));
  const runtime = /^\/api\/v1\/workspaces\/scheduling-(\d)\/runtime$/.exec(path);
  if (runtime) return runtime[1] === "3"
    ? { ...runtimes[3].runtime, ...health }
    : runtimes[Number(runtime[1])].runtime;
  if (path === `/api/v1/organizations/${organizationId}/quota`) return null;
  if (path === `/api/v1/organizations/${organizationId}/usage-summary`) return {
    ...summary, actual: { cpu_millis: null, memory_mib: null, disk_bytes: null, temporary_bytes: null }, observed_at: null,
    availability: { cpu: "unknown", memory: "unknown", disk: "unknown", temporary: "unknown" },
    coverage: { total_workspaces: workspaces.length, eligible_workspaces: workspaces.length, template_label_coverage: "complete" },
  };
  if (path === "/api/v1/templates") return [{ id: "fixture-template", name: "Fixture template", enabled: true }];
  if (path === "/api/v1/node-pools") return [{ name: "default", display_name: "Fixture pool", selectable: true, nodes: [] }];
  if (path === "/api/v1/me/api-keys" || path.startsWith("/api/v1/injections/") || path === "/api/v1/webhooks") return [];
  return undefined;
}

async function checkDiagnosticHandoff(page, summary, messages, setHealth) {
  await page.evaluate(() => {
    window.copies = [];
    let denied = true;
    Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText: async text => {
      if (denied) {
        denied = false;
        throw new DOMException("Denied", "NotAllowedError");
      }
      window.copies.push(text);
    } } });
  });
  const copies = () => page.evaluate(() => window.copies);
  const button = name => summary.getByRole("button", { name, exact: true });
  await summary.getByText(messages.cleanupTitle, { exact: true }).click();
  const copyRequest = button(messages.portMappingCopyForAgent);
  await copyRequest.click();
  await summary.getByText(messages.cleanupManualCopy).waitFor();
  const manual = await summary.locator("pre").filter({ hasText: messages.cleanupPrompt }).evaluate(element => {
    const selection = window.getSelection();
    selection.selectAllChildren(element);
    return selection.toString();
  });
  assert.deepEqual(await copies(), []);
  await copyRequest.click();
  const [request] = await copies();
  assert.equal(manual, request);
  assert.match(request, /ssh_timeout/);
  assert.match(request, /df -h/);
  assert.doesNotMatch(request, /fixture|termination_token|FailedScheduling/);
  const { workspace_id, proposal_id } = JSON.parse(request.split("\n").at(-1));
  assert.equal(workspace_id, "scheduling-3");
  assert.ok(proposal_id);
  const input = summary.getByRole("textbox", { name: messages.cleanupPaste });
  const items = ["cache A", "cache B"].map(target => ({
    target, reason: "unused", estimated_bytes: 2048, recovery: "rebuild", command: "never forward",
  }));
  const proposal = { workspace_id, proposal_id, items };
  await input.fill("{");
  await summary.getByText(messages.cleanupInvalid).waitFor();
  for (const mismatch of [{ workspace_id: "another" }, { proposal_id: "another" }]) {
    await input.fill(JSON.stringify({ ...proposal, ...mismatch }));
    await summary.getByText(messages.cleanupMismatch).waitFor();
  }
  await input.fill(["```json", JSON.stringify(proposal), "```"].join("\n"));
  const choice = summary.getByRole("checkbox", { name: "2. cache B", exact: true });
  assert.equal(await choice.isChecked(), false);
  await choice.click();
  assert.equal(await button(messages.cleanupCopy).count(), 0);
  await button(messages.cleanupConfirm.replace("{{count}}", "1")).click();
  assert.equal((await copies()).length, 1);
  await button(messages.cleanupCopy).click();
  const [, approval] = await copies();
  assert.deepEqual(JSON.parse(approval.split("\n").at(-1)), {
    workspace_id, proposal_id, approved: [{ item: 2, target: "cache B" }],
  });
  await input.fill(JSON.stringify({ ...proposal, items: [...items].reverse() }));
  const reordered = summary.getByRole("checkbox", { name: "1. cache B", exact: true });
  assert.equal(await reordered.isChecked(), false);
  assert.equal(await button(messages.cleanupCopy).count(), 0);
  await reordered.click();
  await button(messages.cleanupConfirm.replace("{{count}}", "1")).click();
  setHealth("available");
  await button(messages.retryRuntime).click();
  await summary.getByText(messages.sshProbeAvailable, { exact: true }).waitFor();
  await copyRequest.click();
  assert.equal((await copies()).at(-1), request);
  assert.equal(await reordered.isChecked(), true);
  assert.equal(await button(messages.cleanupCopy).count(), 1);
  await button(messages.cleanupRegenerate).click();
  assert.equal(await input.inputValue(), "");
  assert.equal(await button(messages.cleanupCopy).count(), 0);
  await copyRequest.click();
  const regenerated = (await copies()).at(-1).split("\n");
  assert.equal(JSON.parse(regenerated[1]).ssh, "available");
  const nextId = JSON.parse(regenerated.at(-1)).proposal_id;
  assert.ok(nextId && nextId !== proposal_id);
  await input.fill(JSON.stringify(proposal));
  await summary.getByText(messages.cleanupMismatch).waitFor();
  await input.fill(JSON.stringify({ ...proposal, proposal_id: nextId }));
  assert.equal(await choice.isChecked(), false);
  assert.equal(await button(messages.cleanupCopy).count(), 0);
  setHealth("unavailable");
  await button(messages.diagnostics).click();
  await button(messages.diagnostics).click();
  await summary.getByText(messages.cleanupTitle, { exact: true }).click();
  assert.equal(await input.inputValue(), "");
  await input.fill(JSON.stringify({ ...proposal, proposal_id: nextId }));
  await summary.getByText(messages.cleanupMismatch).waitFor();
  await page.evaluate(() => { delete navigator.clipboard; });
}

test("workspace event log preserves native identity and distinguishes local limits from node pressure in each language", { timeout: 90_000 }, async () => {
  const browser = await chromium.launch({ executablePath: process.env.CHROMIUM_BIN || chromium.executablePath(), headless: true, args: ["--no-sandbox", "--disable-dev-shm-usage"] });
  try {
    for (const locale of ["en", "zh-CN", "ru"]) {
      const messages = JSON.parse(await readFile(new URL(`../src/locales/${locale}.json`, import.meta.url), "utf8"));
      const context = await browser.newContext();
      const unexpected = [];
      const errors = [];
      const firstHistory = Promise.withResolvers();
      let firstHistoryRequests = 0;
      const releaseDetail = Promise.withResolvers();
      let listRequests = 0;
      let nativeSshHealth = "unavailable";
      await context.addInitScript(({ locale, organizationId }) => {
        sessionStorage.setItem("mwc.api-token", "scheduling-fixture-token");
        localStorage.setItem("mwc.locale", locale);
        localStorage.setItem("mwc.organization-id", organizationId);
        localStorage.setItem("mwc.view", "workspaces");
      }, { locale, organizationId });
      await context.route("**/*", async (route) => {
        const request = route.request();
        const url = new URL(request.url());
        if (url.origin !== new URL(baseUrl).origin) { unexpected.push("external request"); return route.abort(); }
        if (!url.pathname.startsWith("/api/")) return route.continue();
        if (request.method() === "GET" && url.pathname === "/api/v1/auth/oidc/status") return route.fulfill({ json: { enabled: false, signed_in: false } });
        if (request.method() === "GET" && url.pathname === "/api/v1/workspaces") listRequests++;
        if (locale === "en" && request.method() === "GET" && url.pathname === "/api/v1/workspaces/scheduling-1") {
          await releaseDetail.promise;
          return route.fulfill({ json: {
            ...workspaces[1], workspace: { ...workspaces[1].workspace, state: "ready" },
            ssh_connection: { ...nativeSshConnection, display_name: names[1] },
          } });
        }
        const body = request.method() === "GET" ? fixture(url.pathname, nativeSshHealth) : undefined;
        if (body === undefined) unexpected.push(`${request.method()} ${url.pathname}`);
        if (url.pathname === "/api/v1/workspaces/scheduling-0/runtime") {
          firstHistoryRequests++;
          await firstHistory.promise;
        }
        await route.fulfill({ status: body === undefined ? 501 : 200, contentType: "application/json", body: JSON.stringify(body ?? null) });
      });
      const page = await context.newPage();
      page.on("pageerror", (error) => errors.push(error.message));
      await page.goto(baseUrl, { waitUntil: "domcontentloaded" });
      if (locale === "en") {
        // The list stays at starting. Only the single-workspace GET can unlock SSH.
        const card = page.getByRole("group", { name: names[1], exact: true });
        const connect = card.getByRole("button", { name: messages.openSshConnection, exact: true });
        let initialLists;
        try {
          await card.getByText(messages.stateStarting, { exact: true }).waitFor();
          assert.equal(await connect.count(), 0);
          initialLists = listRequests;
        } finally {
          releaseDetail.resolve();
        }
        await connect.waitFor({ timeout: 5_000 });
        assert.equal(listRequests, initialLists, "startup detail must not refetch the workspace list");
      }
      for (const [index, name] of names.slice(0, 3).entries()) {
        const card = page.getByRole("group", { name, exact: true });
        const eventButton = card.getByRole("button", { name: messages.eventLog, exact: true });
        await eventButton.click();
        const eventLog = page.locator(`#workspace-scheduling-${index}-event-log`);
        if (index === 0) {
          try {
            await eventLog.getByText(messages.loading, { exact: true }).waitFor();
            assert.equal(await eventLog.getByText(messages.noEvents, { exact: true }).count(), 0);
            await eventButton.click();
            await eventLog.waitFor({ state: "hidden" });
            await eventButton.click();
            await eventLog.getByText(messages.loading, { exact: true }).waitFor();
          } finally {
            firstHistory.resolve();
          }
          for (const key of [
            "eventSchedulingBlockerCpuCapacity", "eventSchedulingBlockerGpuCapacity", "eventSchedulingBlockerGpuCapacityDescription",
            "eventSchedulingBlockerStorageCapacity", "eventSchedulingBlockerNodeAffinity",
          ]) {
            await eventLog.getByText(messages[key], { exact: true }).waitFor();
            assert.equal(await eventLog.getByText(messages[key], { exact: true }).count(), 1);
          }
          assert.equal(await eventLog.getByText(messages.loading, { exact: true }).count(), 0);
          assert.equal(firstHistoryRequests, 1);
          assert.equal(await eventLog.getByText(messages.eventCategoryScheduling, { exact: true }).count(), 0);
        } else {
          await eventLog.getByText(messages.eventCategoryScheduling, { exact: true }).waitFor();
          assert.equal(await eventLog.getByText(messages.eventSchedulingBlockerCpuCapacity, { exact: true }).count(), 0);
        }
        assert.doesNotMatch(await eventLog.innerText(), /__proto__|unknown_cause|\[object Object\]/);
      }
      const nativeCard = page.getByRole("group", { name: names[3], exact: true });
      const nativeSummary = page.getByRole("article", { name: names[3], exact: true });
      await nativeSummary.getByText(messages.diagnosticSshTimeout, { exact: true }).waitFor();
      await nativeSummary.getByText(messages.stateReady, { exact: true }).waitFor();
      await page.getByRole("button", { name: messages.workspaceAnomaliesOnly, exact: true }).click();
      await page.getByRole("article", { name: names[0], exact: true }).waitFor({ state: "hidden" });
      await nativeSummary.getByRole("button", { name: messages.diagnostics, exact: true }).click();
      assert.equal(await nativeSummary.getByText(messages.diagnosticActionInspectProcesses).count(), 0);
      await page.getByRole("button", { name: messages.workspaceAnomaliesShowAll, exact: true }).click();
      await checkDiagnosticHandoff(page, nativeSummary, messages, health => { nativeSshHealth = health; });
      await nativeSummary.getByRole("button", { name: messages.diagnostics, exact: true }).click();
      await nativeCard.getByRole("button", { name: messages.openSshConnection, exact: true }).click();
      const sshDialog = page.getByRole("dialog", { name: messages.sshConnectionTitle, exact: true });
      await sshDialog.getByText(nativeSshConnection.config, { exact: true }).waitFor();
      await sshDialog.getByRole("button", { name: messages.close, exact: true }).click();
      await nativeCard.getByRole("button", { name: messages.runtimeStatus, exact: true }).click();
      await page.locator("#workspace-scheduling-3-runtime-status").getByText(messages.ready, { exact: true }).waitFor();
      nativeSshHealth = "available";
      await nativeCard.getByRole("button", { name: messages.eventLog, exact: true }).click();
      await nativeSummary.getByText(messages.stateReady, { exact: true }).waitFor();
      await nativeSummary.getByText(messages.diagnosticSshTimeout, { exact: true }).waitFor({ state: "hidden" });
      const nativeLog = page.locator("#workspace-scheduling-3-event-log");
      const rows = nativeLog.getByRole("article");
      await rows.nth(nativeEvents.length - 1).waitFor();
      assert.equal(await rows.count(), nativeEvents.length);
      // Native UIDs remain in closed details, so they identify the exact article
      // without relying on translated summary copy or category/time row keys.
      const nativeRows = nativeEvents.slice(0, -1).map((event) => rows.filter({
        has: page.getByText(event.details.event_uid, { exact: true }),
      }));
      for (const row of nativeRows) assert.equal(await row.count(), 1);
      const [containerRow, nodeRow, podRow, memoryRow, pidRow] = nativeRows;
      assert.match(await containerRow.innerText(), /\bworkspace\b/);
      assert.match(await containerRow.innerText(), /\b2\.0\s*GiB\b/);
      const nativeReason = containerRow.locator("span > span").filter({ hasText: /^Evicted$/ });
      assert.equal(await nativeReason.count(), 1);
      await nativeReason.waitFor();
      assert.equal(await containerRow.getByText(messages.eventDiagnosticNodeEphemeralPressure, { exact: true }).count(), 0);
      await nodeRow.getByText(messages.eventDiagnosticNodeEphemeralPressure, { exact: true }).waitFor();
      assert.doesNotMatch(await nodeRow.innerText(), /\b2\.0\s*GiB\b/);
      assert.match(await podRow.innerText(), /\b6\.0\s*GiB\b/);
      assert.equal(await podRow.getByText(messages.eventDiagnosticNodeEphemeralPressure, { exact: true }).count(), 0);
      await memoryRow.getByText(messages.eventDiagnosticNodeMemoryPressure, { exact: true }).waitFor();
      await pidRow.getByText(messages.eventDiagnosticNodePidPressure, { exact: true }).waitFor();
      for (const [index, row] of nativeRows.entries()) {
        const event = nativeEvents[index];
        assert.equal(await row.getByText(event.details.event_uid, { exact: true }).isVisible(), false);
        await row.locator("details > summary").click();
        await row.getByText(event.details.event_uid, { exact: true }).waitFor();
        await row.getByText(event.details.pod_uid, { exact: true }).waitFor();
      }
      const historicalRow = rows.filter({ has: page.getByText(messages.eventCategoryOther, { exact: true }) });
      assert.equal(await historicalRow.count(), 1);
      assert.equal(await historicalRow.locator("details").count(), 0);
      assert.equal(await historicalRow.getByText("workspace", { exact: true }).count(), 0);
      assert.doesNotMatch(await historicalRow.innerText(), /Evicted|\b\d+\s*GiB\b|[0-9a-f]{8}-[0-9a-f-]{27,}/i);
      assert.deepEqual(unexpected, [], `${locale}: unexpected requests`);
      assert.deepEqual(errors, [], `${locale}: browser errors`);
      if (process.env.RUNNER_TEMP) {
        const screenshotDir = `${process.env.RUNNER_TEMP}/mwc-settings-screenshots`;
        await mkdir(screenshotDir, { recursive: true });
        await page.screenshot({ path: `${screenshotDir}/events-${locale}.png`, fullPage: true });
      }
      await context.close();
    }
  } finally { await browser.close(); }
});

test("process diagnostics samples a supported ready workspace and recovers from repeated collection failures", { timeout: 90_000 }, async () => {
  const messages = JSON.parse(await readFile(new URL("../src/locales/en.json", import.meta.url), "utf8"));
  const processId = "scheduling-process";
  const processName = "Process diagnostics workspace";
  const processWorkspace = {
    ...workspaces[3],
    workspace: { ...workspaces[3].workspace, id: processId, short_id: processId, name: processName, restricted_ssh: false },
    ssh_connection: null,
  };
  const member = fixture("/api/v1/me");
  member.api_key_scopes.push("change_workspace_state");
  const processRuntime = {
    ...runtimes[3].runtime,
    process_inspection_supported: true,
    ssh_endpoint_health: "available",
    diagnostics: [],
  };
  delete processRuntime.events;
  const processSummary = { total_count: 1, requested: resources, temporary_requested_gib: 8, state_counts: { ready: 1 } };
  const processRuntimePath = `/api/v1/workspaces/${processId}/runtime`;
  const terminatePath = `/api/v1/workspaces/${processId}/processes/terminate`;
  const staleToken = "fixture-termination-token-stale-4242";
  const freshToken = "fixture-termination-token-fresh-4242";
  const processRows = [
    { pid: 4242, name: "codex", rss_bytes: 512 * 1024 ** 2, termination_token: staleToken },
    { pid: 77, name: "node", rss_bytes: 64 * 1024 ** 2 },
  ];
  const freshProcessRows = processRows.map((row) => row.pid === 4242 ? { ...row, termination_token: freshToken } : row);
  const postTerminationRows = processRows.slice(1);
  const browser = await chromium.launch({ executablePath: process.env.CHROMIUM_BIN || chromium.executablePath(), headless: true, args: ["--no-sandbox", "--disable-dev-shm-usage"] });
  try {
    const context = await browser.newContext();
    const unexpected = [];
    const errors = [];
    let processRequests = 0;
    let readOnlyReason;
    const terminationPosts = [];
    await context.addInitScript(({ organizationId }) => {
      sessionStorage.setItem("mwc.api-token", "scheduling-fixture-token");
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
      if (request.method() === "GET" && url.pathname === "/api/v1/me") return route.fulfill({ json: member });
      if (request.method() === "GET" && url.pathname === "/api/v1/workspaces") {
        return route.fulfill({ json: { items: [processWorkspace], next_cursor: null, summary: processSummary } });
      }
      if (request.method() === "GET" && url.pathname === "/api/v1/workspace-runtimes") {
        return route.fulfill({ json: [{ workspace_id: processId, runtime: processRuntime }] });
      }
      if (request.method() === "GET" && url.pathname === processRuntimePath) {
        if (url.searchParams.get("processes") !== "true") return route.fulfill({ json: processRuntime });
        processRequests += 1;
        if (processRequests === 1 || processRequests === 3) {
          return route.fulfill({ status: 500, contentType: "application/json", body: JSON.stringify({ error: "collector unavailable" }) });
        }
        const rows = processRequests === 5 ? freshProcessRows : processRequests >= 6 ? postTerminationRows : processRows;
        const io_pressure = processRequests === 2 ? {
          some: { avg10: 17.25, avg60: 8, avg300: 2.5 },
          full: { avg10: 9.5, avg60: 1, avg300: 0 },
        } : undefined;
        return route.fulfill({ json: { ...processRuntime, top_processes: rows, io_pressure, process_termination_unavailable_reason: readOnlyReason } });
      }
      if (request.method() === "POST" && url.pathname === terminatePath) {
        const payload = request.postDataJSON();
        terminationPosts.push(payload);
        if (payload.termination_token === staleToken) {
          return route.fulfill({ status: 409, json: { error: {
            code: "process_snapshot_stale",
            message: "the process selection is no longer valid; refresh the process list",
          } } });
        }
        if (payload.termination_token === freshToken) return route.fulfill({ status: 204 });
        unexpected.push(`POST ${url.pathname} with unexpected termination token`);
        return route.fulfill({ status: 409, json: { error: { code: "process_snapshot_stale", message: "invalid fixture token" } } });
      }
      const body = request.method() === "GET" ? fixture(url.pathname) : undefined;
      if (body === undefined) unexpected.push(`${request.method()} ${url.pathname}`);
      await route.fulfill({ status: body === undefined ? 501 : 200, contentType: "application/json", body: JSON.stringify(body ?? null) });
    });
    const page = await context.newPage();
    page.on("pageerror", (error) => errors.push(error.message));
    await page.goto(baseUrl, { waitUntil: "domcontentloaded" });
    const summary = page.getByRole("article", { name: processName, exact: true });
    await summary.getByText(messages.stateReady, { exact: true }).waitFor();
    await summary.getByRole("button", { name: messages.diagnostics, exact: true }).click();
    const inspect = summary.getByRole("button", { name: messages.diagnosticActionInspectProcesses, exact: true });
    await inspect.waitFor();
    const retry = summary.getByRole("button", { name: messages.retryProcessSampling, exact: true });
    const pressure = summary.getByText(messages.ioWaitTitle, { exact: true });
    assert.equal(processRequests, 0);
    assert.equal(await pressure.count(), 0);
    assert.equal(await retry.isVisible(), false, "retry is hidden before a sampling failure");
    const isProcessRequest = (request) => {
      const url = new URL(request.url());
      return url.pathname === processRuntimePath && url.searchParams.get("processes") === "true";
    };
    const nextProcessSample = () => page.waitForResponse((response) => isProcessRequest(response.request()));
    const firstSample = nextProcessSample();
    await inspect.click();
    assert.equal((await firstSample).status(), 500);
    await summary.getByText(messages.topProcessesUnavailable, { exact: true }).waitFor();
    await retry.waitFor({ state: "visible" });
    assert.equal(await summary.getByRole("table").count(), 0);
    const retrySample = nextProcessSample();
    await retry.click();
    assert.equal((await retrySample).status(), 200);
    const table = summary.getByRole("table");
    await table.waitFor();
    const caption = table.locator("caption");
    const sampledCaption = await caption.innerText();
    const sampledRows = await table.locator("tbody").innerText();
    await pressure.waitFor();
    await summary.getByText(messages.ioWaitSome.replace("{{values}}", "17.25% / 8% / 2.5%"), { exact: true }).waitFor();
    await summary.getByText(messages.ioWaitFull.replace("{{values}}", "9.5% / 1% / 0%"), { exact: true }).waitFor();
    assert.match(sampledCaption, /\d{1,2}:\d{2}/, "successful sample shows its sampling time");
    assert.equal(await table.locator("tbody tr").count(), processRows.length);
    const tableText = await table.innerText();
    assert.match(tableText, /\b4242\b/);
    assert.match(tableText, /\bcodex\b/);
    assert.match(tableText, /\b512 MiB\b/);
    assert.match(tableText, /\b77\b/);
    assert.match(tableText, /\bnode\b/);
    assert.match(tableText, /\b64 MiB\b/);
    assert.equal(await summary.getByText(messages.topProcessesUnavailable, { exact: true }).count(), 0);
    assert.equal((await page.content()).includes(staleToken), false, "a one-time termination token is never rendered");
    assert.equal(processRequests, 2);
    assert.equal(await retry.isVisible(), false, "retry is hidden after a successful sample");
    const secondFailureSample = nextProcessSample();
    await inspect.click();
    assert.equal((await secondFailureSample).status(), 500);
    await summary.getByText(messages.topProcessesUnavailable, { exact: true }).waitFor();
    await retry.waitFor({ state: "visible" });
    assert.equal(await table.isVisible(), true, "old successful table remains visible after a later failure");
    assert.equal(await caption.innerText(), sampledCaption, "old sampling time remains visible after a later failure");
    assert.equal(await table.locator("tbody").innerText(), sampledRows, "old process rows remain visible after a later failure");
    assert.equal(processRequests, 3);
    const recoveredSample = nextProcessSample();
    await retry.click();
    assert.equal((await recoveredSample).status(), 200);
    await retry.waitFor({ state: "hidden" });
    await summary.getByText(messages.topProcessesUnavailable, { exact: true }).waitFor({ state: "hidden" });
    await inspect.click({ trial: true });
    await table.waitFor();
    assert.equal(await table.locator("tbody").innerText(), sampledRows);
    assert.equal(await retry.isVisible(), false, "retry is hidden after recovery");
    assert.equal(processRequests, 4);
    assert.equal(await pressure.count(), 0, "a new sample without PSI clears old percentages");
    const firstProcessRow = table.locator("tbody tr").nth(0);
    const secondProcessRow = table.locator("tbody tr").nth(1);
    const terminate = firstProcessRow.getByRole("button", { name: messages.terminateProcess, exact: true });
    await terminate.waitFor();
    assert.equal(await secondProcessRow.getByRole("button", { name: messages.terminateProcess, exact: true }).count(), 0, "only a process with a termination ticket offers termination");
    await terminate.click();
    const confirmation = messages.terminateProcessConfirm
      .replace("{{name}}", processRows[0].name)
      .replace("{{pid}}", String(processRows[0].pid));
    assert.ok(confirmation.includes(processRows[0].name) && confirmation.includes(String(processRows[0].pid)));
    await firstProcessRow.getByText(confirmation, { exact: true }).waitFor();
    const confirm = firstProcessRow.getByRole("button", { name: messages.terminateProcessConfirmButton, exact: true });
    const cancel = firstProcessRow.getByRole("button", { name: messages.cancel, exact: true });
    await confirm.waitFor();
    await cancel.waitFor();
    await cancel.click();
    await confirm.waitFor({ state: "hidden" });
    assert.equal(terminationPosts.length, 0, "cancelling termination sends no request");
    await terminate.click();
    await confirm.waitFor();
    const terminationResponse = page.waitForResponse((response) => {
      const request = response.request();
      return request.method() === "POST" && new URL(request.url()).pathname === terminatePath;
    });
    await confirm.click();
    const posted = await terminationResponse;
    assert.equal(posted.status(), 409);
    assert.deepEqual(posted.request().postDataJSON(), { termination_token: staleToken });
    await summary.getByText(messages.terminateProcessFailed, { exact: true }).waitFor();
    assert.equal(processRequests, 4, "a stale ticket is rejected without consuming a new sample request");
    assert.equal(terminationPosts.length, 1, "termination is sent exactly once");
    assert.equal(await summary.getByRole("button", { name: messages.terminateProcess, exact: true }).count(), 0, "the stale ticket is discarded after the operation");
    assert.equal((await page.content()).includes(staleToken), false, "the stale ticket stays out of the DOM");
    await retry.waitFor({ state: "visible" });
    const freshSample = nextProcessSample();
    await retry.click();
    assert.equal((await freshSample).status(), 200);
    await summary.getByText(messages.terminateProcessFailed, { exact: true }).waitFor({ state: "hidden" });
    assert.equal(processRequests, 5);
    const freshTerminate = firstProcessRow.getByRole("button", { name: messages.terminateProcess, exact: true });
    await freshTerminate.waitFor();
    assert.equal(await secondProcessRow.getByRole("button", { name: messages.terminateProcess, exact: true }).count(), 0);
    await freshTerminate.click();
    await firstProcessRow.getByText(confirmation, { exact: true }).waitFor();
    const successResponse = page.waitForResponse((response) => {
      const request = response.request();
      return request.method() === "POST" && new URL(request.url()).pathname === terminatePath;
    });
    const resample = nextProcessSample();
    await confirm.click();
    const succeeded = await successResponse;
    assert.equal(succeeded.status(), 204);
    assert.deepEqual(succeeded.request().postDataJSON(), { termination_token: freshToken });
    assert.equal((await resample).status(), 200);
    await summary.getByText(messages.terminateProcessSent, { exact: true }).waitFor();
    assert.equal(processRequests, 6);
    assert.deepEqual(terminationPosts, [{ termination_token: staleToken }, { termination_token: freshToken }], "only the user-confirmed stale and fresh tickets are posted");
    assert.equal(await summary.getByRole("button", { name: messages.terminateProcess, exact: true }).count(), 0, "the consumed ticket is discarded after resampling");
    assert.equal((await page.content()).includes(staleToken) || (await page.content()).includes(freshToken), false, "termination tickets stay out of the DOM");
    const panel = summary.getByRole("region", { name: messages.diagnostics, exact: true });
    const denied = panel.getByText(messages.diagnosticProcessSignalDenied, { exact: true });
    const restart = panel.getByRole("button", { name: messages.restart, exact: true });
    assert.equal(await denied.count(), 0, "no candidate does not establish a denied signal");
    assert.equal(await restart.count(), 0);
    readOnlyReason = "signal_denied";
    await inspect.click();
    await denied.waitFor();
    assert.equal(await table.getByRole("button").count(), 0);
    await restart.click();
    const dialog = page.getByRole("alertdialog");
    await dialog.getByText(messages.restartWorkspaceConfirm, { exact: true }).waitFor();
    await dialog.getByText(messages.cancel, { exact: true }).click();
    await dialog.waitFor({ state: "hidden" });
    readOnlyReason = "fallback_sample";
    await inspect.click();
    await panel.getByText(messages.diagnosticProcessFallback, { exact: true }).waitFor();
    assert.equal(await denied.count(), 0);
    assert.equal(await restart.count(), 0, "a fallback alone does not suggest restarting a healthy workspace");
    assert.deepEqual(unexpected, [], "process inspection: unexpected requests");
    assert.deepEqual(errors, [], "process inspection: browser errors");
    await context.close();
  } finally { await browser.close(); }
});

test("workspace creation offers automatic, pool and node placement without waiting for the node catalog", { timeout: 120_000 }, async () => {
  const messages = JSON.parse(await readFile(new URL("../src/locales/en.json", import.meta.url), "utf8"));
  const locationTrigger = (page) => page.getByRole("button", { name: new RegExp(`^${messages.workspaceRunLocation}:`) });
  const creationResources = { ...resources, disk_gib: 20 };
  const pools = [
    { name: "placement-westlake", display_name: "West Lake", selectable: true,
      nodes: [{ name: "westlake-a", manual_only: false }, { name: "westlake-b", manual_only: true }] },
    { name: "placement-haixia", display_name: "Strait", selectable: true, nodes: [] },
    { name: "placement-unrelated", display_name: "Unrelated location", selectable: true,
      nodes: [{ name: "unrelated-node", manual_only: false }] },
  ];
  const templates = [
    { id: "rust-template", name: "Rust Dev", temporaryStorage: 10, useLonghorn: true },
    { id: "other-template", name: "Other development", temporaryStorage: 4 },
    { id: "westlake-template", name: "West Lake only", temporaryStorage: 6, allowed: [pools[0].name] },
  ].map(({ id, name, temporaryStorage, allowed, useLonghorn }) => ({
    id, name, organization_id: organizationId, enabled: true, yaml: "",
    image: "example.invalid/rust-dev:1", access_mode: "internal", resources: creationResources,
    pod_requests: { cpu_millis: 500, memory_mib: 512 }, cpu_overcommit_ratio: 10,
    workspace_user: "user", workspace_home: "/home/user", buildkit: true,
    storage_policy: { temporary_storage_gib: temporaryStorage, use_longhorn: useLonghorn ?? false }, cluster_access: false,
    egress_policy: "internet_only", runtime_class_name: null, desktop: null,
    placement: { allowed_node_pools: allowed ?? [pools[0].name, pools[1].name], default_node_pool: pools[0].name },
  }));
  const browser = await chromium.launch({ executablePath: process.env.CHROMIUM_BIN || chromium.executablePath(), headless: true, args: ["--no-sandbox", "--disable-dev-shm-usage"] });
  try {
    const openCreationPage = async ({ availablePools, nodePoolFailures = 0, referenceCatalog, useClock = false }) => {
      const context = await browser.newContext();
      const unexpected = [];
      const errors = [];
      const submissions = [];
      let nodePoolRequests = 0;
      await context.addInitScript(({ organizationId }) => {
        sessionStorage.setItem("mwc.api-token", "scheduling-fixture-token");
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
        if (request.method() === "POST" && url.pathname === "/api/v1/workspaces") {
          submissions.push(request.postDataJSON());
          return route.fulfill({ status: 201, contentType: "application/json", body: JSON.stringify(workspaces[0]) });
        }
        let response = request.method() === "GET" ? fixture(url.pathname) : undefined;
        if (request.method() === "GET") {
          if (url.pathname === "/api/v1/me") response = { ...response, api_key_scopes: ["read_workspace", "create_workspace"] };
          if (url.pathname === "/api/v1/templates") response = templates;
          if (referenceCatalog && url.pathname === `/api/v1/injections/organization/${organizationId}`) {
            await referenceCatalog.ready;
            response = referenceCatalog.organization;
          }
          if (referenceCatalog && url.pathname === "/api/v1/injections/user/fixture-user") {
            await referenceCatalog.ready;
            response = referenceCatalog.user;
          }
          if (url.pathname === "/api/v1/node-pools") {
            nodePoolRequests += 1;
            if (nodePoolRequests <= nodePoolFailures) {
              return route.fulfill({ status: 500, contentType: "application/json", body: "{}" });
            }
            response = availablePools;
          }
        }
        if (response === undefined) unexpected.push(`${request.method()} ${url.pathname}`);
        await route.fulfill({ status: response === undefined ? 501 : 200, contentType: "application/json", body: JSON.stringify(response ?? null) });
      });
      const page = await context.newPage();
      if (useClock) await page.clock.install();
      page.on("pageerror", (error) => errors.push(error.message));
      await page.goto(baseUrl, { waitUntil: "domcontentloaded" });
      await page.getByRole("button", { name: messages.newWorkspace, exact: true }).click();
      const chooseTemplate = async (name) => {
        await page.getByRole("combobox", { name: messages.template }).click();
        await page.getByRole("option", { name, exact: true }).click();
      };
      return { context, page, unexpected, errors, submissions, chooseTemplate };
    };

    // Multiple allowed locations: a real choice with an explicit template default.
    {
      const { context, page, unexpected, errors, submissions, chooseTemplate } = await openCreationPage({ availablePools: pools });
      await chooseTemplate(templates[0].name);
      const storageTotal = page.getByRole("spinbutton", { name: messages.workspaceStorageTotalGiB, exact: true });
      await storageTotal.waitFor();
      assert.equal(await storageTotal.inputValue(), "30", "the total capacity starts from the template's disk plus temporary volume");
      assert.equal(await page.getByRole("spinbutton", { name: messages.workspaceTemporaryStorageGiB, exact: true }).count(), 0, "creation no longer asks for a separate temporary volume");
      const longhorn = page.getByRole("checkbox", { name: messages.workspaceUseLonghorn, exact: true });
      await longhorn.waitFor();
      assert.equal(await longhorn.isChecked(), false, "the Longhorn choice starts off even when the template policy enables it");
      assert.equal(await page.getByRole("spinbutton", { name: messages.cpuLimitMillis, exact: true }).inputValue(), String(creationResources.cpu_millis));
      assert.equal(await page.getByRole("spinbutton", { name: messages.memoryLimitMib, exact: true }).inputValue(), String(creationResources.memory_mib));
      assert.equal(await page.getByRole("spinbutton", { name: messages.gpuCount, exact: true }).inputValue(), "0");
      const location = locationTrigger(page);
      await location.waitFor();
      if (process.env.RUNNER_TEMP) {
        const screenshotDir = `${process.env.RUNNER_TEMP}/mwc-settings-screenshots`;
        await mkdir(screenshotDir, { recursive: true });
        await page.screenshot({ path: `${screenshotDir}/workspace-longhorn-option.png`, fullPage: true });
      }
      assert.equal(await location.innerText(), messages.workspaceRunLocationTemplateDefault);
      await location.click();
      assert.equal(await page.getByRole("treeitem", { name: pools[2].display_name, exact: true }).count(), 0);
      await page.getByRole("treeitem", { name: pools[0].display_name, exact: true }).getByText(pools[0].display_name, { exact: true }).click();
      assert.equal(await location.innerText(), pools[0].display_name, "a branch can be selected as an entire pool");
      await storageTotal.fill("39");
      await chooseTemplate(templates[1].name);
      assert.equal(await storageTotal.inputValue(), "24");
      assert.equal(await location.innerText(), messages.workspaceRunLocationTemplateDefault, "switching the template resets the location choice");
      await chooseTemplate(templates[0].name);
      assert.equal(await storageTotal.inputValue(), "30");
      await page.getByRole("textbox", { name: messages.name, exact: true }).fill("Payment development");
      await storageTotal.fill("32");
      const firstPost = page.waitForRequest((request) => request.method() === "POST" && new URL(request.url()).pathname === "/api/v1/workspaces");
      await page.getByRole("button", { name: messages.submitCreate, exact: true }).click();
      const defaultPayload = (await firstPost).postDataJSON();
      assert.equal(defaultPayload.temporary_storage_gib, 0, "creation never provisions a separate temporary volume");
      assert.equal(Object.hasOwn(defaultPayload, "node_pool"), false, "Automatic lets the server resolve the template default");
      assert.equal(Object.hasOwn(defaultPayload, "node_name"), false);
      assert.deepEqual(defaultPayload.resources, { ...creationResources, disk_gib: 32 }, "the whole total becomes the persistent disk");
      assert.equal(defaultPayload.template_id, templates[0].id);
      assert.equal(defaultPayload.use_longhorn, false, "an untouched checkbox keeps the local Home default");
      assert.equal(defaultPayload.organization_injection_refs, null);
      assert.equal(defaultPayload.user_injection_refs, null);
      await storageTotal.waitFor({ state: "hidden" });
      await page.getByRole("button", { name: messages.newWorkspace, exact: true }).click();
      await chooseTemplate(templates[0].name);
      await longhorn.waitFor();
      assert.equal(await longhorn.isChecked(), false, "a fresh form starts with the local Home default");
      await longhorn.check();
      await chooseTemplate(templates[1].name);
      assert.equal(await longhorn.isChecked(), true, "template edits keep the explicit Longhorn choice");
      await chooseTemplate(templates[0].name);
      assert.equal(await longhorn.isChecked(), true);
      await page.getByRole("textbox", { name: messages.name, exact: true }).fill("Payment development in Strait");
      await location.click();
      await page.getByRole("treeitem", { name: pools[1].display_name, exact: true }).getByText(pools[1].display_name, { exact: true }).click();
      assert.equal(await location.innerText(), pools[1].display_name);
      await page.getByRole("spinbutton", { name: messages.cpuLimitMillis, exact: true }).fill(String(creationResources.cpu_millis + 1));
      await page.getByRole("spinbutton", { name: messages.memoryLimitMib, exact: true }).fill(String(creationResources.memory_mib + 1));
      await storageTotal.fill("33");
      const secondPost = page.waitForRequest((request) => request.method() === "POST" && new URL(request.url()).pathname === "/api/v1/workspaces");
      await page.getByRole("button", { name: messages.submitCreate, exact: true }).click();
      const selectedPayload = (await secondPost).postDataJSON();
      assert.equal(selectedPayload.node_pool, pools[1].name);
      assert.equal(Object.hasOwn(selectedPayload, "node_name"), false);
      assert.deepEqual(selectedPayload.resources, { ...creationResources, cpu_millis: creationResources.cpu_millis + 1, memory_mib: creationResources.memory_mib + 1, disk_gib: 33 });
      assert.equal(selectedPayload.temporary_storage_gib, 0);
      assert.equal(selectedPayload.use_longhorn, true, "the checked box reaches the create command");
      await storageTotal.waitFor({ state: "hidden" });
      await page.getByRole("button", { name: messages.newWorkspace, exact: true }).click();
      await longhorn.waitFor();
      assert.equal(await longhorn.isChecked(), false, "a successful create resets the Longhorn choice");
      assert.equal(submissions.length, 2);
      assert.deepEqual(unexpected, [], "unexpected creation requests");
      assert.deepEqual(errors, [], "creation browser errors");
      await context.close();
    }

    // A manual-only pool with one node is a single explicit choice, not a pool selection.
    {
      const host = "westlake";
      const manual = { ...pools[1], display_name: "Westlake", selectable: false, nodes: [{ name: host, manual_only: true }] };
      const { context, page, unexpected, errors, submissions, chooseTemplate } = await openCreationPage({ availablePools: [pools[0], manual] });
      await page.route("**/api/v1/workspace-storage-capacities?*", (route) => route.fulfill({ json: [
        { node_pool: manual.name, node_name: host, available_bytes: 42 * 1024 ** 3 },
      ] }));
      await chooseTemplate(templates[0].name);
      const location = locationTrigger(page);
      await location.click();
      const leaf = page.getByRole("treeitem", { name: messages.workspaceRunLocationManualNode.replace("{{name}}", host), exact: true });
      assert.equal(await leaf.getAttribute("aria-expanded"), null);
      await leaf.click();
      assert.equal(await location.innerText(), host);
      await page.getByText(messages.workspaceVolumeAvailable.replace("{{size}}", "42 GiB")).waitFor();
      await chooseTemplate(templates[1].name);
      assert.equal(await location.innerText(), messages.workspaceRunLocationTemplateDefault);
      await location.click();
      const search = page.getByRole("searchbox", { name: messages.workspaceRunLocationSearch });
      await search.fill(manual.name);
      await search.press("ArrowDown");
      await page.keyboard.press("Enter");
      assert.equal(await location.innerText(), host);
      const name = page.getByRole("textbox", { name: messages.name, exact: true });
      await name.fill("Manual node");
      await page.getByRole("button", { name: messages.submitCreate, exact: true }).click();
      await name.waitFor({ state: "hidden" });
      assert.deepEqual(submissions.map(({ node_pool, node_name }) => [node_pool, node_name]), [[manual.name, host]]);
      assert.deepEqual(unexpected, []);
      assert.deepEqual(errors, []);
      await context.close();
    }

    // A template with one pool still supports choosing that pool or pinning
    // one of its nodes. Searching and choosing do not select unrelated hosts.
    {
      const { context, page, unexpected, errors, submissions, chooseTemplate } = await openCreationPage({ availablePools: pools, useClock: true });
      const capacityUrl = "**/api/v1/workspace-storage-capacities?*";
      let capacityFailure = false;
      let capacityGiB = 29.6;
      let pendingRefresh;
      const capacityQueries = [];
      await page.route(capacityUrl, async (route) => {
        capacityQueries.push(Object.fromEntries(new URL(route.request().url()).searchParams));
        await pendingRefresh;
        if (capacityFailure) return route.fulfill({ status: 503, json: {} });
        return route.fulfill({ json: [
          { node_pool: pools[1].name, node_name: "westlake-b", available_bytes: 99 * 1024 ** 3 },
          { node_pool: pools[0].name, node_name: "westlake-a", available_bytes: 40 * 1024 ** 3 },
          { node_pool: pools[0].name, node_name: "westlake-b", available_bytes: Math.floor(capacityGiB * 1024 ** 3) },
        ] });
      });
      await chooseTemplate(templates[2].name);
      const location = locationTrigger(page);
      await location.click();
      const search = page.getByRole("searchbox", { name: messages.workspaceRunLocationSearch });
      const pool = page.getByRole("treeitem", { name: pools[0].display_name, exact: true });
      const firstNode = page.getByRole("treeitem", { name: "westlake-a", exact: true });
      assert.equal(await pool.getAttribute("aria-expanded"), "false");
      await firstNode.waitFor({ state: "hidden" });
      await pool.locator(".fui-TreeItemLayout__expandIcon").click();
      await firstNode.waitFor();
      await pool.locator(".fui-TreeItemLayout__expandIcon").click();
      await firstNode.waitFor({ state: "hidden" });
      await search.press("ArrowDown");
      await page.keyboard.press("ArrowDown");
      assert.equal(await pool.evaluate((element) => element === document.activeElement), true);
      await pool.press("ArrowRight");
      await firstNode.waitFor();
      await pool.press("ArrowLeft");
      await firstNode.waitFor({ state: "hidden" });
      if (process.env.RUNNER_TEMP) {
        const screenshotDir = `${process.env.RUNNER_TEMP}/mwc-settings-screenshots`;
        await mkdir(screenshotDir, { recursive: true });
        await page.screenshot({ path: `${screenshotDir}/workspace-location-picker.png`, fullPage: true });
      }
      await search.fill("unrelated");
      await page.getByText(messages.workspaceRunLocationNoMatch, { exact: true }).waitFor();
      await search.fill("westlake-b");
      assert.deepEqual(capacityQueries, [], "automatic placement does not request a node hint");
      const manualNode = messages.workspaceRunLocationManualNode.replace("{{name}}", "westlake-b");
      await pool.getByRole("treeitem", { name: manualNode, exact: true }).waitFor();
      assert.equal(await firstNode.count(), 0);
      await search.press("ArrowDown");
      await page.keyboard.press("ArrowDown");
      await page.keyboard.press("Enter");
      assert.equal(await location.innerText(), "westlake-b · West Lake");
      const available = (size) => page.getByText(messages.workspaceVolumeAvailable.replace("{{size}}", `${size} GiB`));
      const insufficient = page.getByText(messages.workspaceVolumeInsufficient.replace("{{size}}", "29 GiB"));
      const total = page.getByRole("spinbutton", { name: messages.workspaceStorageTotalGiB, exact: true });
      await available(29).waitFor();
      assert.deepEqual(capacityQueries[0], { organization_id: organizationId, template_id: templates[2].id, use_longhorn: "false" });
      await total.fill("29");
      await available(29).waitFor();
      await total.fill("30");
      await insufficient.waitFor();
      const refresh = Promise.withResolvers();
      pendingRefresh = refresh.promise;
      capacityGiB = 35;
      await Promise.all([page.waitForRequest(capacityUrl), page.clock.fastForward(10_001)]);
      assert.equal(await insufficient.isVisible(), true, "same-node refresh keeps the last report visible");
      refresh.resolve();
      await available(35).waitFor();
      await location.click();
      await Promise.all([page.waitForRequest(capacityUrl), firstNode.click()]);
      await available(40).waitFor();
      assert.equal(await insufficient.count(), 0);
      const longhorn = page.getByRole("checkbox", { name: messages.workspaceUseLonghorn, exact: true });
      await longhorn.check();
      await available(40).waitFor({ state: "hidden" });
      await location.click();
      await page.getByRole("treeitem", { name: manualNode, exact: true }).click();
      assert.equal(await available(35).count(), 0);
      assert.equal(await insufficient.count(), 0);
      await longhorn.uncheck();
      await available(35).waitFor();
      capacityFailure = true;
      await page.clock.fastForward(10_001);
      await available(35).waitFor({ state: "hidden" });
      capacityFailure = false;
      capacityGiB = 29.6;
      await Promise.all([
        page.waitForRequest(capacityUrl),
        page.evaluate(() => window.dispatchEvent(new Event("visibilitychange"))),
      ]);
      await insufficient.waitFor();
      await page.getByRole("textbox", { name: messages.name, exact: true }).fill("Single pool with pinned node");
      const post = page.waitForRequest((request) => request.method() === "POST" && new URL(request.url()).pathname === "/api/v1/workspaces");
      await page.getByRole("button", { name: messages.submitCreate, exact: true }).click();
      const payload = (await post).postDataJSON();
      assert.equal(payload.node_pool, pools[0].name);
      assert.equal(payload.node_name, "westlake-b");
      assert.equal(payload.resources.disk_gib, 30, "a recent capacity report must not cap the request");
      await page.getByRole("textbox", { name: messages.name, exact: true }).waitFor({ state: "hidden" });
      assert.equal(submissions.length, 1);
      assert.deepEqual(unexpected, [], "pinned node: unexpected requests");
      assert.deepEqual(errors, [], "pinned node: browser errors");
      await context.close();
    }

    // A late catalog response cannot reset manual mode. Template switches keep
    // common selections and remove choices the API would reject.
    {
      const { promise: ready, resolve: release } = Promise.withResolvers();
      const item = (key, options = {}) => ({
        key, target: key, kind: "environment_variable", scope: "organization", scope_id: organizationId,
        template_selector: null, labels: {}, locked: false, ...options,
      });
      const referenceCatalog = { ready,
        organization: [item("FIRST_ONLY", { template_selector: templates[0].id }), item("SHARED"),
          item("FIRST_LOCKED", { template_selector: templates[0].id, locked: true })],
        user: [item("SECOND_ONLY", { scope: "user", scope_id: "fixture-user", labels: { template_id: templates[1].id } })],
      };
      try {
        const { context, page, unexpected, errors, submissions, chooseTemplate } = await openCreationPage({ availablePools: pools, referenceCatalog });
        await chooseTemplate(templates[0].name);
        const mode = page.getByRole("combobox", { name: messages.injectionReferences });
        await mode.click();
        await page.getByRole("option", { name: messages.selectedReferences, exact: true }).click();
        const picker = page.getByRole("button", { name: messages.organizationAndUserCredentials });
        await picker.click();
        release();
        const row = (key) => page.getByRole("checkbox", { name: key, exact: true });
        await row("FIRST_ONLY").check();
        await row("SHARED").check();
        assert.equal(await row("FIRST_LOCKED").isDisabled(), true);
        await page.getByRole("button", { name: messages.close, exact: true }).click();
        await chooseTemplate(templates[1].name);
        await picker.click();
        await row("SECOND_ONLY").check();
        assert.equal(await row("SHARED").isChecked(), true);
        assert.equal(await row("FIRST_ONLY").count(), 0);
        assert.equal(await row("FIRST_LOCKED").count(), 0);
        await page.getByRole("button", { name: messages.close, exact: true }).click();
        await page.getByRole("textbox", { name: messages.name, exact: true }).fill("Same-template credentials only");
        const post = page.waitForRequest((request) => request.method() === "POST" && new URL(request.url()).pathname === "/api/v1/workspaces");
        await page.getByRole("button", { name: messages.submitCreate, exact: true }).click();
        const payload = (await post).postDataJSON();
        assert.deepEqual(payload.organization_injection_refs, ["SHARED"]);
        assert.deepEqual(payload.user_injection_refs, ["SECOND_ONLY"]);
        await page.getByRole("textbox", { name: messages.name, exact: true }).waitFor({ state: "hidden" });
        assert.equal(submissions.length, 1);
        assert.deepEqual(unexpected, []);
        assert.deepEqual(errors, []);
        await context.close();
      } finally { release(); }
    }

    // A failed catalog still allows creation with the template's default;
    // the API, not the browser or its cached list, validates that default.
    {
      const { context, page, unexpected, errors, submissions, chooseTemplate } = await openCreationPage({ availablePools: pools, nodePoolFailures: 1 });
      await chooseTemplate(templates[0].name);
      await page.getByText(messages.workspaceRunLocationCatalogFailed, { exact: true }).waitFor();
      assert.equal(await locationTrigger(page).innerText(), messages.workspaceRunLocationTemplateDefault);
      await page.getByRole("textbox", { name: messages.name, exact: true }).fill("Automatic without node catalog");
      const post = page.waitForRequest((request) => request.method() === "POST" && new URL(request.url()).pathname === "/api/v1/workspaces");
      await page.getByRole("button", { name: messages.submitCreate, exact: true }).click();
      const payload = (await post).postDataJSON();
      assert.equal(Object.hasOwn(payload, "node_pool"), false);
      assert.equal(Object.hasOwn(payload, "node_name"), false);
      await page.getByRole("textbox", { name: messages.name, exact: true }).waitFor({ state: "hidden" });
      assert.equal(submissions.length, 1);
      assert.deepEqual(unexpected, [], "unavailable catalog: unexpected requests");
      assert.deepEqual(errors, [], "unavailable catalog: browser errors");
      await context.close();
    }
  } finally { await browser.close(); }
});

test("workspace sorting defaults to newest, resets paging on change, and ignores stale sort responses", { timeout: 90_000 }, async () => {
  const sortableNames = ["Alpha sorting workspace", "Beta sorting workspace", "Gamma sorting workspace"];
  const sortable = sortableNames.map((name, index) => ({
    workspace: {
      id: `sortable-${index}`, short_id: `sortable-${index}`, name, state: "starting", resources,
      organization_id: organizationId, owner_id: "fixture-user", template_id: "fixture-template",
      node_pool: "default", image: "example.invalid/fixture:latest", access_mode: "internal",
      pod_requests: { cpu_millis: 2000, memory_mib: 4096 }, workspace_user: "fixture", workspace_home: "/home/fixture",
      buildkit: false, storage_policy: { temporary_storage_gib: 8 }, cluster_access: false,
      egress_policy: "internet_only", runtime_class_name: null,
      placement: { allowed_node_pools: ["default"], default_node_pool: "default" },
      generation: 1, created_at: 1_700_000_000 + index, updated_at: 1_700_000_000 + index,
    },
    namespace: "fixture", ssh_connection: null, ssh_host: null, ssh_port: null, ssh_command: null,
    ssh_config: null, web_shell_url: null, injection_sources: [], workspace_host_key: null, jump_host_key: null,
  }));
  const [alpha, beta, gamma] = sortable;
  const sortSummary = { total_count: 3, requested: resources, temporary_requested_gib: 24, state_counts: { starting: 3 } };
  const browser = await chromium.launch({ executablePath: process.env.CHROMIUM_BIN || chromium.executablePath(), headless: true, args: ["--no-sandbox", "--disable-dev-shm-usage"] });
  try {
    for (const locale of ["en", "zh-CN", "ru"]) {
      const messages = JSON.parse(await readFile(new URL(`../src/locales/${locale}.json`, import.meta.url), "utf8"));
      const context = await browser.newContext();
      const unexpected = [];
      const errors = [];
      const listRequests = [];
      const searchRequests = [];
      let oldestRequested;
      const oldestRequestSeen = new Promise((resolve) => { oldestRequested = resolve; });
      let releaseOldest;
      const oldestHeld = new Promise((resolve) => { releaseOldest = resolve; });
      await context.addInitScript(({ locale, organizationId }) => {
        sessionStorage.setItem("mwc.api-token", "scheduling-fixture-token");
        localStorage.setItem("mwc.locale", locale);
        localStorage.setItem("mwc.organization-id", organizationId);
        localStorage.setItem("mwc.view", "workspaces");
      }, { locale, organizationId });
      await context.route("**/*", async (route) => {
        const request = route.request();
        const url = new URL(request.url());
        if (url.origin !== new URL(baseUrl).origin) { unexpected.push("external request"); return route.abort(); }
        if (!url.pathname.startsWith("/api/")) return route.continue();
        if (request.method() === "GET" && url.pathname === "/api/v1/auth/oidc/status") return route.fulfill({ json: { enabled: false, signed_in: false } });
        if (request.method() === "GET" && url.pathname === "/api/v1/workspaces") {
          const sort = url.searchParams.get("sort");
          const cursor = url.searchParams.get("cursor");
          const search = url.searchParams.get("search");
          if (search !== null) {
            searchRequests.push({ search, state: url.searchParams.get("search_state"), cursor });
            return route.fulfill({ json: { items: [alpha], next_cursor: null, summary: sortSummary } });
          }
          listRequests.push({ sort, cursor });
          if (sort === "oldest") {
            // Hold the old-sort response until the newest scope has settled, so a
            // late response can only corrupt the list if staleness checks fail.
            oldestRequested();
            await oldestHeld;
            return route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify({ items: [alpha, beta], next_cursor: null, summary: sortSummary }) });
          }
          const pageItems = cursor === "newest-page-2" ? [alpha] : [gamma, beta];
          const nextCursor = cursor === "newest-page-2" ? null : "newest-page-2";
          return route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify({ items: pageItems, next_cursor: nextCursor, summary: sortSummary }) });
        }
        if (request.method() === "GET" && url.pathname === "/api/v1/workspace-runtimes") {
          return route.fulfill({ status: 200, contentType: "application/json", body: "[]" });
        }
        const detail = sortable.find(({ workspace }) => url.pathname === `/api/v1/workspaces/${workspace.id}`);
        if (request.method() === "GET" && detail) return route.fulfill({ json: detail });
        const body = request.method() === "GET" ? fixture(url.pathname) : undefined;
        if (body === undefined) unexpected.push(`${request.method()} ${url.pathname}`);
        await route.fulfill({ status: body === undefined ? 501 : 200, contentType: "application/json", body: JSON.stringify(body ?? null) });
      });
      const page = await context.newPage();
      page.on("pageerror", (error) => errors.push(error.message));
      await page.goto(baseUrl, { waitUntil: "domcontentloaded" });
      const sortControl = page.getByRole("combobox", { name: messages.sortWorkspaces, exact: true });
      await sortControl.waitFor();
      assert.equal((await sortControl.innerText()).trim(), messages.sortNewestFirst, `${locale}: default sort shows newest first`);
      await sortControl.click();
      await page.getByRole("option", { name: messages.sortNewestFirst, exact: true }).waitFor();
      await page.getByRole("option", { name: messages.sortOldestFirst, exact: true }).waitFor();
      await page.keyboard.press("Escape");
      await page.getByRole("group", { name: sortableNames[2], exact: true }).waitFor();
      assert.deepEqual(listRequests[0], { sort: "newest", cursor: null }, `${locale}: the default listing requests newest first without a cursor`);
      assert.deepEqual(unexpected, [], `${locale}: unexpected requests`);
      assert.deepEqual(errors, [], `${locale}: browser errors`);
      if (locale === "zh-CN") {
        const searchInput = page.getByRole("searchbox", { name: messages.searchWorkspaces });
        for (const [search, state] of [[messages.stateStopped, "stopped"], [messages.stateReady, "ready"], ["ready", null], ["已停止的项目", null]]) {
          const searched = page.waitForResponse((response) => {
            const url = new URL(response.url());
            return url.pathname === "/api/v1/workspaces" && url.searchParams.get("search") === search;
          });
          await searchInput.fill(search);
          await searched;
          await page.getByRole("group", { name: sortableNames[0], exact: true }).waitFor();
          assert.deepEqual(searchRequests.at(-1), { search, state, cursor: null });
        }
      }
      if (locale !== "en") { await context.close(); continue; }
      const headings = () => page.getByRole("heading", { level: 2 }).allInnerTexts();
      assert.deepEqual((await headings()).map((text) => text.trim()), [sortableNames[2], sortableNames[1]], "newest first: Gamma before Beta");
      await page.getByRole("button", { name: messages.nextPage, exact: true }).click();
      await page.getByRole("group", { name: sortableNames[0], exact: true }).waitFor();
      await page.getByText(`${messages.workspacePageStatus} 2`, { exact: true }).waitFor();
      assert.deepEqual(listRequests[1], { sort: "newest", cursor: "newest-page-2" }, "page two continues the newest keyset");
      await sortControl.click();
      await page.getByRole("option", { name: messages.sortOldestFirst, exact: true }).click();
      await oldestRequestSeen;
      assert.deepEqual(listRequests[2], { sort: "oldest", cursor: null }, "switching the sort restarts the keyset without the old cursor");
      await page.getByText(`${messages.workspacePageStatus} 1`, { exact: true }).waitFor();
      await sortControl.click();
      await page.getByRole("option", { name: messages.sortNewestFirst, exact: true }).click();
      await page.getByRole("group", { name: sortableNames[2], exact: true }).waitFor();
      assert.deepEqual(listRequests[3], { sort: "newest", cursor: null }, "switching back refetches the newest first page");
      const staleResponse = page.waitForResponse((response) => new URL(response.url()).pathname === "/api/v1/workspaces" && new URL(response.url()).searchParams.get("sort") === "oldest");
      releaseOldest();
      await staleResponse;
      // Let the page event loop process the late response before asserting it was discarded.
      await page.evaluate(() => new Promise((resolve) => setTimeout(resolve, 100)));
      assert.deepEqual((await headings()).map((text) => text.trim()), [sortableNames[2], sortableNames[1]], "a stale old-sort response must not overwrite the newest list");
      await page.getByText(`${messages.workspacePageStatus} 1`, { exact: true }).waitFor();
      assert.deepEqual(errors, [], "browser errors after stale response");
      await context.close();
    }
  } finally { await browser.close(); }
});
