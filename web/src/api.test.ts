import assert from "node:assert/strict";
import test from "node:test";
import { ApiClient } from "./api.ts";

test("administrator API-key requests page summaries and send the revocation reason", async () => {
  const originalFetch = globalThis.fetch;
  const requests: Array<{ input: RequestInfo | URL; init?: RequestInit }> = [];
  globalThis.fetch = async (input, init) => {
    requests.push({ input, init });
    if (requests.length === 1) return Response.json({
      items: [{
        id: "key-1",
        name: "CI runner",
        prefix: "mwc_abc",
        scopes: ["read_workspace"],
        created_at: 100,
        last_used_at: null,
        expires_at: 200,
        revoked_at: null,
      }],
      next_cursor: "next-page",
    });
    return new Response(null, { status: 204 });
  };

  try {
    const api = new ApiClient("operator-token");
    const page = await api.adminUserApiKeys("user-1", { status: "all", limit: 25, cursor: "prior-page" });
    await api.revokeAdminUserApiKey("user-1", "key-1", "No longer needed");

    assert.equal(page.next_cursor, "next-page");
    assert.equal(page.items[0]?.prefix, "mwc_abc");
    assert.equal(Object.hasOwn(page.items[0] ?? {}, "token"), false);
    assert.equal(String(requests[0]?.input), "/api/v1/admin/users/user-1/api-keys?status=all&limit=25&cursor=prior-page");
    assert.equal(requests[1]?.init?.method, "DELETE");
    assert.deepEqual(JSON.parse(String(requests[1]?.init?.body)), { reason: "No longer needed" });
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test("organization usage summary uses the dedicated aggregate endpoint", async () => {
  const originalFetch = globalThis.fetch;
  let request = "";
  globalThis.fetch = async (input) => {
    request = String(input);
    return Response.json({ total_count: 0, state_counts: {}, requested: {}, actual: {}, observed_at: null, availability: {}, coverage: {} });
  };
  try {
    await new ApiClient("operator-token").usageSummary("organization / one");
    assert.equal(request, "/api/v1/organizations/organization%20%2F%20one/usage-summary");
  } finally { globalThis.fetch = originalFetch; }
});

test("storage move recovery posts the operation id with the rollback choice", async () => {
  const originalFetch = globalThis.fetch;
  const requests: Array<{ input: RequestInfo | URL; init?: RequestInit }> = [];
  globalThis.fetch = async (input, init) => {
    requests.push({ input, init });
    return Response.json({ id: "op-1", phase: "queued" });
  };
  try {
    const api = new ApiClient("operator-token");
    await api.recoverStorageMove("workspace-1", "op-1", false);
    await api.recoverStorageMove("workspace-1", "op-1", true);
    assert.equal(String(requests[0]?.input), "/api/v1/workspaces/workspace-1/storage-shrink/recover");
    assert.equal(requests[0]?.init?.method, "POST");
    assert.deepEqual(JSON.parse(String(requests[0]?.init?.body)), { operation_id: "op-1", rollback: false });
    assert.deepEqual(JSON.parse(String(requests[1]?.init?.body)), { operation_id: "op-1", rollback: true });
    assert.ok(new Headers(requests[0]?.init?.headers).get("Idempotency-Key"));
  } finally { globalThis.fetch = originalFetch; }
});

test("scaling updates send the job worker concurrency and return the refreshed status", async () => {
  const originalFetch = globalThis.fetch;
  const requests: Array<{ input: RequestInfo | URL; init?: RequestInit }> = [];
  globalThis.fetch = async (input, init) => {
    requests.push({ input, init });
    return Response.json({
      database_mode: "sqlite",
      configured_replicas: 1,
      schema_version: 12,
      job_worker_concurrency: 64,
      jobs: { pending: 0, running: 0, completed: 0, failed: 0 },
    });
  };
  try {
    const status = await new ApiClient("operator-token").updateScaling(64);
    assert.equal(status.job_worker_concurrency, 64);
    assert.equal(String(requests[0]?.input), "/api/v1/admin/scaling");
    assert.equal(requests[0]?.init?.method, "PUT");
    assert.deepEqual(JSON.parse(String(requests[0]?.init?.body)), { job_worker_concurrency: 64 });
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test("workspace runtime payload preserves the scheduled Kubernetes node name", async () => {
  const originalFetch = globalThis.fetch;
  let request = "";
  globalThis.fetch = async (input) => {
    request = String(input);
    return Response.json([{ workspace_id: "workspace-1", runtime: { node_name: "worker-a" } }]);
  };
  try {
    const entries = await new ApiClient("operator-token").workspaceRuntimes("organization-1", ["workspace-1"]);
    assert.equal(entries[0]?.runtime.node_name, "worker-a");
    assert.equal(request, "/api/v1/workspace-runtimes?organization_id=organization-1&workspace_ids=workspace-1");
  } finally { globalThis.fetch = originalFetch; }
});


test("scaling partial updates preserve omitted settings in the request", async () => {
  const originalFetch = globalThis.fetch;
  const bodies: unknown[] = [];
  globalThis.fetch = async (_input, init) => {
    bodies.push(JSON.parse(String(init?.body)));
    return Response.json({ cpu_overcommit_ratio: 20, job_worker_concurrency: 64 });
  };
  try {
    const api = new ApiClient("operator-token");
    assert.equal((await api.updateScaling({ cpu_overcommit_ratio: 20 })).cpu_overcommit_ratio, 20);
    await api.updateScaling({ job_worker_concurrency: 64 });
    await api.updateScaling({ cpu_overcommit_ratio: 20, job_worker_concurrency: 64 });
    assert.deepEqual(bodies, [{ cpu_overcommit_ratio: 20 }, { job_worker_concurrency: 64 }, { cpu_overcommit_ratio: 20, job_worker_concurrency: 64 }]);
  } finally { globalThis.fetch = originalFetch; }
});

test("workspace page requests serialize the sort direction", async () => {
  const originalFetch = globalThis.fetch;
  const requests: string[] = [];
  globalThis.fetch = async (input) => {
    requests.push(String(input));
    return Response.json({ items: [], next_cursor: null, summary: { total_count: 0, requested: {}, temporary_requested_gib: 0, state_counts: {} } });
  };
  try {
    const api = new ApiClient("operator-token");
    await api.workspacesPage("org-1", { limit: 50, cursor: "cursor-1", search: "ops", sort: "oldest" });
    await api.workspacesPage("org-1", { sort: "newest" });
    await api.workspaces("org-1");
    assert.equal(requests[0], "/api/v1/workspaces?organization_id=org-1&limit=50&cursor=cursor-1&search=ops&sort=oldest");
    assert.equal(requests[1], "/api/v1/workspaces?organization_id=org-1&sort=newest");
    assert.equal(requests[2], "/api/v1/workspaces?organization_id=org-1", "omitted sort relies on the backend newest-first default");
  } finally { globalThis.fetch = originalFetch; }
});

test("run location administration uses the admin endpoints with an idempotent upsert", async () => {
  const originalFetch = globalThis.fetch;
  const requests: Array<{ input: RequestInfo | URL; init?: RequestInit }> = [];
  const pool = {
    name: "gpu-west", display_name: "West GPU",
    placement: { selector: { accelerator: "gpu" }, required_hosts: ["node-a"], preferred_hosts: [] },
    enabled: true, created_at: 100, updated_at: 100,
  };
  globalThis.fetch = async (input, init) => {
    requests.push({ input, init });
    if (requests.length === 1) return Response.json([pool]);
    if (requests.length === 2) return Response.json({ ...pool, updated_at: 200 });
    return new Response(null, { status: 204 });
  };
  try {
    const api = new ApiClient("operator-token");
    assert.deepEqual((await api.adminNodePools())[0]?.name, "gpu-west");
    await api.putNodePool("gpu-west", { display_name: "West GPU", placement: pool.placement, enabled: false });
    await api.deleteNodePool("gpu-west");
    assert.equal(String(requests[0]?.input), "/api/v1/admin/node-pools");
    assert.equal(String(requests[1]?.input), "/api/v1/admin/node-pools/gpu-west");
    assert.equal(requests[1]?.init?.method, "PUT");
    assert.deepEqual(JSON.parse(String(requests[1]?.init?.body)), { display_name: "West GPU", placement: pool.placement, enabled: false });
    assert.ok(new Headers(requests[1]?.init?.headers).get("Idempotency-Key"), "upsert must be retry-safe");
    assert.equal(requests[2]?.init?.method, "DELETE");
    assert.equal(String(requests[2]?.input), "/api/v1/admin/node-pools/gpu-west");
  } finally { globalThis.fetch = originalFetch; }
});

test("run location deletion surfaces actionable backend conflicts instead of a silent success", async () => {
  const originalFetch = globalThis.fetch;
  globalThis.fetch = async () => Response.json(
    { error: { code: "node_pool_in_use", message: "disable the node pool and remove all template and workspace references before deleting it" } },
    { status: 409 },
  );
  try {
    const failure = await new ApiClient("operator-token").deleteNodePool("gpu-west").catch((reason: unknown) => reason);
    assert.ok(failure instanceof Error);
    const error = failure as Error & { code?: string; status?: number };
    assert.equal(error.message, "disable the node pool and remove all template and workspace references before deleting it");
    assert.equal(error.code, "node_pool_in_use");
    assert.equal(error.status, 409);
  } finally { globalThis.fetch = originalFetch; }
});

test("mapping edits preserve the mapping route and explicitly clear its display name", async () => {
  const prior = globalThis.fetch;
  const requests: Array<{ path: string; init?: RequestInit }> = [];
  globalThis.fetch = async (input, init) => {
    requests.push({ path: String(input), init });
    return Response.json({ id: "mapping-one", internal_port: 4000, display_name: null });
  };
  try {
    const api = new ApiClient("fixture-token");
    await api.updatePortMapping("workspace-one", "mapping-one", { internal_port: 4000, display_name: null });
    assert.equal(requests[0]?.path, "/api/v1/workspaces/workspace-one/port-mappings/mapping-one");
    assert.equal(requests[0]?.init?.method, "PUT");
    assert.deepEqual(JSON.parse(String(requests[0]?.init?.body)), { internal_port: 4000, display_name: null });
    assert.ok(new Headers(requests[0]?.init?.headers).get("Idempotency-Key"));
  } finally { globalThis.fetch = prior; }
});

test("workspace and temporary settings carry the current generation in separate writes", async () => {
  const prior = globalThis.fetch;
  const requests: Array<{ path: string; init?: RequestInit }> = [];
  globalThis.fetch = async (input, init) => {
    requests.push({ path: String(input), init });
    return Response.json({ workspace: { generation: 8 } });
  };
  try {
    const api = new ApiClient("fixture-token");
    const settings = { name: "支付开发", cpu_millis: 2000, memory_mib: 4096, gpu_count: 0, expected_generation: 7 };
    const updated = await api.updateWorkspaceSettings("workspace-one", settings);
    await api.updateWorkspaceTemporaryStorage("workspace-one", { temporary_storage_gib: 10, expected_generation: updated.workspace.generation });
    assert.deepEqual(requests.map(({ path }) => path), ["/api/v1/workspaces/workspace-one/settings", "/api/v1/workspaces/workspace-one/temporary-storage"]);
    assert.deepEqual(JSON.parse(String(requests[0]?.init?.body)), settings);
    assert.deepEqual(JSON.parse(String(requests[1]?.init?.body)), { temporary_storage_gib: 10, expected_generation: 8 });
    for (const { init } of requests) {
      assert.equal(init?.method, "PUT");
      assert.ok(new Headers(init?.headers).get("Idempotency-Key"));
    }
  } finally { globalThis.fetch = prior; }
});

test("workspace settings carry the BuildKit switch only when it is provided", async () => {
  const prior = globalThis.fetch;
  const bodies: unknown[] = [];
  globalThis.fetch = async (_input, init) => {
    bodies.push(JSON.parse(String(init?.body)));
    return Response.json({ workspace: { generation: 4 } });
  };
  try {
    const api = new ApiClient("fixture-token");
    const unchanged = { name: "构建环境", cpu_millis: 2000, memory_mib: 4096, gpu_count: 0, expected_generation: 3 };
    await api.updateWorkspaceSettings("workspace-one", unchanged);
    await api.updateWorkspaceSettings("workspace-one", { ...unchanged, buildkit: true });
    await api.updateWorkspaceSettings("workspace-one", { ...unchanged, buildkit_on_start: false });
    assert.deepEqual(bodies, [unchanged, { ...unchanged, buildkit: true }, { ...unchanged, buildkit_on_start: false }]);
  } finally { globalThis.fetch = prior; }
});
