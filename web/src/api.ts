import { BROWSER_SESSION } from "./browserAuth.ts";
import type {
  ApiFailure,
  ApiKeyPage,
  ApiKeySummary,
  ApiKeyScope,
  AuditPage,
  AvailableNodePool,
  CreatedApiKey,
  CreateUserInput,
  CreateWorkspace,
  InjectionDraft,
  InjectionScope,
  ImagePolicy,
  MembershipPage,
  NodePool,
  Organization,
  OrganizationPage,
  OrganizationUsageSummary,
  Principal,
  PutNodePoolInput,
  QuotaResources,
  ResolvedInjection,
  Role,
  ScalingStatus,
  ScalingSettingsPatch,
  StorageGrowthStatus,
  StorageGrowthVolume,
  StorageShrinkOperation,
  StorageShrinkRequest,
  StoredInjection,
  UserProfile,
  UserSummary,
  UserPage,
  WebShellTicket,
  WebhookSubscription,
  WorkspaceLocationChoice,
  WorkspaceResponse,
  WorkspacePage,
  WorkspaceRuntime,
  WorkspaceRuntimeEntry,
  WorkspaceSort,
  WorkspaceState,
  WorkspaceTemplate,
} from "./types";
import i18next from "i18next";
import type { CreatePortMappingInput, PortMapping, UpdatePortMappingInput } from "./portMappings";

/** Options shared by the keyset-paginated list endpoints. */
export interface PageOptions {
  limit?: number;
  cursor?: string;
  search?: string;
}

export interface UsersPageOptions extends PageOptions {
  organization_id?: string;
}

export interface AdminApiKeyPageOptions extends PageOptions {
  status?: "all" | "active" | "revoked";
}

/** Workspace listing adds creation-time sorting on top of keyset paging. */
export interface WorkspacesPageOptions extends PageOptions {
  sort?: WorkspaceSort;
  search_state?: WorkspaceState;
}

function queryString(values: object): string {
  const query = new URLSearchParams();
  for (const [key, value] of Object.entries(values as Record<string, string | number | undefined>)) {
    if (value !== undefined && value !== "") query.set(key, String(value));
  }
  return query.toString();
}

export class ApiClient {
  readonly token: string;
  private readonly onUnauthorized?: () => void;

  constructor(token: string, onUnauthorized?: () => void) {
    this.token = token;
    this.onUnauthorized = onUnauthorized;
  }

  me(): Promise<Principal> {
    return this.request("/api/v1/me");
  }

  profile(): Promise<UserProfile> {
    return this.request("/api/v1/me/profile");
  }

  updateProfile(profile: Partial<UserProfile>): Promise<UserProfile> {
    return this.request("/api/v1/me/profile", {
      method: "PUT", body: JSON.stringify(profile),
    });
  }

  apiKeys(): Promise<ApiKeySummary[]> {
    return this.request("/api/v1/me/api-keys");
  }

  apiKeyToken(keyId: string): Promise<{ token: string }> {
    return this.request(`/api/v1/me/api-keys/${encodeURIComponent(keyId)}/token`, { cache: "no-store" });
  }

  createApiKey(input: { name: string; scopes: ApiKeyScope[]; expires_at: number; allowed_template_ids: string[] | null }): Promise<CreatedApiKey> {
    return this.request("/api/v1/me/api-keys", {
      method: "POST", body: JSON.stringify(input),
    });
  }

  deleteApiKey(id: string): Promise<void> {
    return this.request(`/api/v1/me/api-keys/${encodeURIComponent(id)}`, { method: "DELETE" });
  }

  /**
   * Return only the requested page's items. Call organizationsPage when the
   * caller needs to continue past this page or distinguish a complete list.
   */
  organizations(options: PageOptions = {}): Promise<Organization[]> {
    return this.organizationsPage(options).then((page) => page.items);
  }

  organizationsPage(options: PageOptions = {}): Promise<OrganizationPage> {
    return this.request(`/api/v1/organizations?${queryString(options)}`);
  }

  async allOrganizations(): Promise<Organization[]> {
    const items: Organization[] = [];
    let cursor: string | undefined;
    do {
      const page = await this.organizationsPage({ limit: 200, cursor });
      items.push(...page.items);
      cursor = page.next_cursor ?? undefined;
    } while (cursor);
    return items;
  }

  createOrganization(name: string): Promise<Organization> {
    return this.request("/api/v1/organizations", {
      method: "POST",
      body: JSON.stringify({ name, owner_user_id: "00000000-0000-0000-0000-000000000000" }),
      idempotent: true,
    });
  }

  updateOrganization(id: string, name: string): Promise<Organization> {
    return this.request(`/api/v1/organizations/${id}`, {
      method: "PUT", body: JSON.stringify({ name }),
    });
  }

  deleteOrganization(id: string): Promise<void> {
    return this.request(`/api/v1/organizations/${id}`, { method: "DELETE" });
  }

  /** Return only one page; use usersPage for cursor metadata. */
  users(options: UsersPageOptions = {}): Promise<UserSummary[]> {
    return this.usersPage(options).then((page) => page.items);
  }

  usersPage(options: UsersPageOptions = {}): Promise<UserPage> {
    return this.request(`/api/v1/admin/users?${queryString(options)}`);
  }

  createUser(input: CreateUserInput): Promise<UserSummary> {
    return this.request("/api/v1/admin/users", {
      method: "POST", body: JSON.stringify(input), idempotent: true,
    });
  }

  updateUser(id: string, input: { display_name?: string; system_admin?: boolean; disabled?: boolean }): Promise<UserSummary> {
    return this.request(`/api/v1/admin/users/${id}`, {
      method: "PUT", body: JSON.stringify(input),
    });
  }

  adminUserApiKeys(userId: string, options: AdminApiKeyPageOptions = {}): Promise<ApiKeyPage> {
    return this.request(`/api/v1/admin/users/${encodeURIComponent(userId)}/api-keys?${queryString(options)}`);
  }

  createAdminUserApiKey(userId: string, input: { name: string; scopes: ApiKeyScope[]; expires_at: number; allowed_template_ids: string[] | null }): Promise<CreatedApiKey> {
    return this.request(`/api/v1/admin/users/${encodeURIComponent(userId)}/api-keys`, {
      method: "POST", body: JSON.stringify(input),
    });
  }

  revokeAdminUserApiKey(userId: string, keyId: string, reason: string): Promise<void> {
    return this.request(`/api/v1/admin/users/${encodeURIComponent(userId)}/api-keys/${encodeURIComponent(keyId)}`, {
      method: "DELETE", body: JSON.stringify({ reason }),
    });
  }

  setMembership(organizationId: string, userId: string, role: Role): Promise<void> {
    return this.request(`/api/v1/organizations/${organizationId}/members/${userId}`, {
      method: "PUT", body: JSON.stringify({ role }), idempotent: true,
    });
  }

  removeMembership(organizationId: string, userId: string): Promise<void> {
    return this.request(`/api/v1/organizations/${organizationId}/members/${userId}`, {
      method: "DELETE", idempotent: true,
    });
  }

  membersPage(organizationId: string, options: PageOptions = {}): Promise<MembershipPage> {
    return this.request(`/api/v1/organizations/${encodeURIComponent(organizationId)}/members?${queryString(options)}`);
  }

  quota(organizationId: string): Promise<QuotaResources | null> {
    return this.request(`/api/v1/organizations/${organizationId}/quota`);
  }

  usageSummary(organizationId: string): Promise<OrganizationUsageSummary> {
    return this.request(`/api/v1/organizations/${encodeURIComponent(organizationId)}/usage-summary`);
  }

  setQuota(organizationId: string, resources: QuotaResources): Promise<void> {
    return this.request(`/api/v1/organizations/${organizationId}/quota`, {
      method: "PUT", body: JSON.stringify(resources), idempotent: true,
    });
  }

  userQuota(userId: string): Promise<QuotaResources | null> {
    return this.request(`/api/v1/admin/users/${userId}/quota`);
  }

  setUserQuota(userId: string, resources: QuotaResources): Promise<void> {
    return this.request(`/api/v1/admin/users/${userId}/quota`, {
      method: "PUT", body: JSON.stringify(resources), idempotent: true,
    });
  }

  nodePools(): Promise<AvailableNodePool[]> {
    return this.request("/api/v1/node-pools");
  }

  workspaceStorageCapacities(organizationId: string, templateId: string): Promise<Array<{ node_pool: string; node_name: string; available_bytes: number }>> {
    const query = queryString({ organization_id: organizationId, template_id: templateId, use_longhorn: "false" });
    return this.request(`/api/v1/workspace-storage-capacities?${query}`);
  }

  /** Administrator list of every run location, including disabled ones. */
  adminNodePools(): Promise<NodePool[]> {
    return this.request("/api/v1/admin/node-pools");
  }

  /** Upsert a run location; `name` is the stable ID and never changes. */
  putNodePool(name: string, input: PutNodePoolInput): Promise<NodePool> {
    return this.request(`/api/v1/admin/node-pools/${encodeURIComponent(name)}`, {
      method: "PUT", body: JSON.stringify(input), idempotent: true,
    });
  }

  /** Only a disabled, unreferenced, non-default location can be deleted. */
  deleteNodePool(name: string): Promise<void> {
    return this.request(`/api/v1/admin/node-pools/${encodeURIComponent(name)}`, { method: "DELETE", idempotent: true });
  }

  updateWorkspacePlacement(workspaceId: string, input: WorkspaceLocationChoice & { expected_generation: number }): Promise<WorkspaceResponse> {
    return this.request(`/api/v1/workspaces/${workspaceId}/placement`, {
      method: "PUT", body: JSON.stringify(input), idempotent: true,
    });
  }

  /** Update the workspace name, compute limits and optional image building settings. */
  updateWorkspaceSettings(workspaceId: string, input: {
    name: string;
    cpu_millis: number;
    memory_mib: number;
    gpu_count: number;
    /** Apply while stopped and clear any scheduled change. */
    buildkit?: boolean;
    /** While ready, schedule the next start or send the current value to cancel. */
    buildkit_on_start?: boolean;
    expected_generation: number;
  }): Promise<WorkspaceResponse> {
    return this.request(`/api/v1/workspaces/${workspaceId}/settings`, {
      method: "PUT", body: JSON.stringify(input), idempotent: true,
    });
  }

  /** Admin-only temporary-storage resize for a stopped workspace. */
  updateWorkspaceTemporaryStorage(workspaceId: string, input: {
    temporary_storage_gib: number;
    expected_generation: number;
  }): Promise<WorkspaceResponse> {
    return this.request(`/api/v1/workspaces/${workspaceId}/temporary-storage`, {
      method: "PUT", body: JSON.stringify(input), idempotent: true,
    });
  }

  startStorageShrink(workspaceId: string, input: StorageShrinkRequest): Promise<StorageShrinkOperation> {
    return this.request(`/api/v1/workspaces/${workspaceId}/storage-shrink`, {
      method: "POST", body: JSON.stringify(input), idempotent: true,
    });
  }

  startStorageGrowth(workspaceId: string, input: {
    volume: StorageGrowthVolume; capacity_gib: number; expected_generation: number;
  }): Promise<StorageGrowthStatus> {
    return this.request(`/api/v1/workspaces/${workspaceId}/storage-growth`, {
      method: "POST", body: JSON.stringify(input), idempotent: true,
    });
  }

  storageGrowth(workspaceId: string): Promise<StorageGrowthStatus | null> {
    return this.request(`/api/v1/workspaces/${workspaceId}/storage-growth`);
  }

  workspaceDetail(workspaceId: string): Promise<WorkspaceResponse> {
    return this.request(`/api/v1/workspaces/${workspaceId}`);
  }

  async storageShrinkOperation(workspaceId: string): Promise<StorageShrinkOperation | null> {
    try {
      return await this.request(`/api/v1/workspaces/${workspaceId}/storage-shrink`);
    } catch (error) {
      if ((error as { status?: number } | null)?.status === 404) return null;
      throw error;
    }
  }

  confirmStorageShrinkReclaim(workspaceId: string, operationId: string): Promise<StorageShrinkOperation> {
    return this.request(`/api/v1/workspaces/${workspaceId}/storage-shrink/confirm`, {
      method: "POST", body: JSON.stringify({ operation_id: operationId }), idempotent: true,
    });
  }

  retryStorageShrinkResume(workspaceId: string, operationId: string): Promise<StorageShrinkOperation> {
    return this.request(`/api/v1/workspaces/${workspaceId}/storage-shrink/retry`, {
      method: "POST", body: JSON.stringify({ operation_id: operationId }), idempotent: true,
    });
  }

  /** Resume a paused storage migration, or roll it back before cutover. */
  recoverStorageMove(workspaceId: string, operationId: string, rollback: boolean): Promise<StorageShrinkOperation> {
    return this.request(`/api/v1/workspaces/${workspaceId}/storage-shrink/recover`, {
      method: "POST", body: JSON.stringify({ operation_id: operationId, rollback }), idempotent: true,
    });
  }

  audit(organizationId: string | undefined, options: { limit?: number; offset?: number; action?: string; actor?: string; workspace?: string; q?: string } = {}): Promise<AuditPage> {
    const query = new URLSearchParams();
    if (organizationId) query.set("organization_id", organizationId);
    for (const [key, value] of Object.entries(options)) {
      if (value !== undefined && value !== "") query.set(key, String(value));
    }
    return this.request(`/api/v1/audit?${query}`);
  }

  scaling(): Promise<ScalingStatus> {
    return this.request("/api/v1/admin/scaling");
  }

  updateScaling(settings: number | ScalingSettingsPatch): Promise<ScalingStatus> {
    return this.request("/api/v1/admin/scaling", {
      method: "PUT", body: JSON.stringify(typeof settings === "number" ? { job_worker_concurrency: settings } : settings), idempotent: true,
    });
  }

  images(): Promise<ImagePolicy[]> {
    return this.request("/api/v1/admin/images");
  }

  putImage(image: string, enabled = true): Promise<ImagePolicy> {
    return this.request("/api/v1/admin/images", {
      method: "PUT", body: JSON.stringify({ image, enabled }), idempotent: true,
    });
  }

  templates(organizationId: string): Promise<WorkspaceTemplate[]> {
    return this.request(`/api/v1/templates?organization_id=${organizationId}`);
  }

  createTemplate(input: { organization_id: string | null; yaml: string }): Promise<WorkspaceTemplate> {
    return this.request("/api/v1/templates", {
      method: "POST", body: JSON.stringify(input), idempotent: true,
    });
  }

  replaceTemplate(templateId: string, expectedYaml: string, yaml: string): Promise<WorkspaceTemplate> {
    return this.request(`/api/v1/templates/${templateId}`, {
      method: "PUT", body: JSON.stringify({ expected_yaml: expectedYaml, yaml }), idempotent: true,
    });
  }

  deleteTemplate(templateId: string): Promise<void> {
    return this.request(`/api/v1/templates/${templateId}`, { method: "DELETE" });
  }

  webhooks(organizationId: string): Promise<WebhookSubscription[]> {
    return this.request(`/api/v1/webhooks?organization_id=${organizationId}`);
  }

  createWebhook(input: { organization_id: string; url: string; event_prefix: string; signing_secret: string }): Promise<WebhookSubscription> {
    return this.request("/api/v1/webhooks", {
      method: "POST", body: JSON.stringify(input), idempotent: true,
    });
  }

  /**
   * Return only one organization-scoped page. WorkspacePanel owns loading
   * additional pages; callers such as the workspace combobox should use
   * workspacesPage with a search and bounded limit.
   */
  workspaces(organizationId: string, options: WorkspacesPageOptions = {}): Promise<WorkspaceResponse[]> {
    return this.workspacesPage(organizationId, options).then((page) => page.items);
  }

  workspacesPage(organizationId: string, options: WorkspacesPageOptions = {}): Promise<WorkspacePage> {
    return this.request(`/api/v1/workspaces?${queryString({ organization_id: organizationId, ...options })}`);
  }

  createWorkspace(command: CreateWorkspace, idempotencyKey?: string): Promise<WorkspaceResponse> {
    return this.request("/api/v1/workspaces", {
      method: "POST",
      body: JSON.stringify(command),
      idempotent: true,
      idempotencyKey,
    });
  }

  workspaceAction(
    workspaceId: string,
    action: "start" | "stop" | "restart" | "delete",
  ): Promise<WorkspaceResponse> {
    return this.request(
      `/api/v1/workspaces/${workspaceId}/actions/${action}`,
      { method: "POST", idempotent: true },
    );
  }

  workspaceRuntime(workspaceId: string): Promise<WorkspaceRuntime> {
    return this.request(`/api/v1/workspaces/${workspaceId}/runtime`);
  }

  /** Top memory processes and any known reason this sample is read-only; requires connect_workspace. */
  workspaceRuntimeProcesses(workspaceId: string): Promise<WorkspaceRuntime> {
    return this.request(`/api/v1/workspaces/${workspaceId}/runtime?${queryString({ processes: "true" })}`);
  }

  terminateWorkspaceProcess(workspaceId: string, terminationToken: string): Promise<void> {
    return this.request(`/api/v1/workspaces/${workspaceId}/processes/terminate`, {
      method: "POST",
      body: JSON.stringify({ termination_token: terminationToken }),
    });
  }

  workspaceRuntimes(organizationId: string, workspaceIds: string[]): Promise<WorkspaceRuntimeEntry[]> {
    return this.request(`/api/v1/workspace-runtimes?${queryString({ organization_id: organizationId, workspace_ids: workspaceIds.join(",") })}`);
  }

  issueWebShellTicket(workspaceId: string): Promise<WebShellTicket> {
    return this.request(
      `/api/v1/workspaces/${workspaceId}/web-shell-tickets`,
      { method: "POST" },
    );
  }

  portMappings(workspaceId: string): Promise<PortMapping[]> {
    return this.request(`/api/v1/workspaces/${workspaceId}/port-mappings`);
  }

  createPortMapping(workspaceId: string, input: CreatePortMappingInput): Promise<PortMapping> {
    return this.request(`/api/v1/workspaces/${workspaceId}/port-mappings`, {
      method: "POST", body: JSON.stringify(input), idempotent: true,
    });
  }

  updatePortMapping(workspaceId: string, mappingId: string, input: UpdatePortMappingInput): Promise<PortMapping> {
    return this.request(`/api/v1/workspaces/${workspaceId}/port-mappings/${mappingId}`, {
      method: "PUT", body: JSON.stringify(input), idempotent: true,
    });
  }

  deletePortMapping(workspaceId: string, mappingId: string): Promise<void> {
    return this.request(`/api/v1/workspaces/${workspaceId}/port-mappings/${mappingId}`, {
      method: "DELETE", idempotent: true,
    });
  }

  bootstrapPortMapping(workspaceId: string, mappingId: string): Promise<{ bootstrap_url: string }> {
    return this.request(`/api/v1/workspaces/${workspaceId}/port-mappings/${mappingId}/open`, {
      method: "POST",
    });
  }

  injections(scope: InjectionScope, scopeId: string): Promise<StoredInjection[]> {
    return this.request(`/api/v1/injections/${scope}/${scopeId}`);
  }

  injectionValue(scope: InjectionScope, scopeId: string, key: string): Promise<{ encoding: "utf8" | "base64"; value: string }> {
    return this.request(`/api/v1/injections/${scope}/${scopeId}/${encodeURIComponent(key)}/value`);
  }

  replaceInjection(
    scope: InjectionScope,
    scopeId: string,
    item: InjectionDraft,
  ): Promise<StoredInjection> {
    return this.request(
      `/api/v1/injections/${scope}/${scopeId}/${encodeURIComponent(item.key)}`,
      { method: "PUT", body: JSON.stringify(item), idempotent: true },
    );
  }

  deleteInjection(scope: InjectionScope, scopeId: string, key: string): Promise<void> {
    return this.request(
      `/api/v1/injections/${scope}/${scopeId}/${encodeURIComponent(key)}`,
      { method: "DELETE", idempotent: true },
    );
  }

  previewInjections(input: {
    organization_id: string | null;
    user_id: string;
    workspace_id: string | null;
    template_id?: string | null;
    organization_injection_refs?: string[] | null;
    user_injection_refs?: string[] | null;
    inline_workspace_injections: InjectionDraft[];
  }): Promise<ResolvedInjection[]> {
    return this.request("/api/v1/injections/preview", {
      method: "POST",
      body: JSON.stringify(input),
    });
  }

  private async request<T>(
    path: string,
    init: RequestInit & { idempotent?: boolean; idempotencyKey?: string } = {},
  ): Promise<T> {
    const headers = new Headers(init.headers);
    if (this.token !== BROWSER_SESSION) headers.set("Authorization", `Bearer ${this.token}`);
    if (init.body) headers.set("Content-Type", "application/json");
    if (init.idempotent) headers.set("Idempotency-Key", init.idempotencyKey ?? crypto.randomUUID());
    const response = await fetch(path, { ...init, headers });
    if (!response.ok) {
      if (response.status === 401) this.onUnauthorized?.();
      let failure: ApiFailure = {};
      try {
        failure = (await response.json()) as ApiFailure;
      } catch {
        // Keep the stable HTTP fallback below.
      }
      const error = new Error(
        failure.error?.message ?? `${i18next.t("requestFailed")} (HTTP ${response.status})`,
      ) as Error & { status: number; code?: string };
      error.status = response.status;
      error.code = failure.error?.code;
      throw error;
    }
    if (response.status === 204) return undefined as T;
    return (await response.json()) as T;
  }
}
