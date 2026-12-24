import { useEffect, useRef, useState } from "react";
import type { FormEvent } from "react";
import { Button, Dropdown, Field, Input, MessageBar, MessageBarBody, Option, Spinner, Text } from "@fluentui/react-components";
import { AddRegular, ChevronLeftRegular, ChevronRightRegular, DismissRegular, SearchRegular } from "@fluentui/react-icons";
import type { ApiClient } from "./api";
import { useI18n } from "./i18n";
import { MAX_VOLUME_GIB } from "./shared/volumeSize";
import { canManageSystem, canShrinkWorkspaceStorage, hasApiKeyScope } from "./permissions";
import { ConfirmDialog } from "./components/ConfirmDialog";
import { WorkspaceCard } from "./WorkspaceCard";
import { WorkspaceSettingsDialog } from "./workspaces/WorkspaceSettingsDialog";
import { previousWorkspaceCursor } from "./workspacePaging";
import { reserveWebShellWindow } from "./workspaceShell";
import { aggregateRuntimeUsage } from "./workspaceMetrics";
import { workspacesWithDiagnostics } from "./workspaceDiagnostics";
import { workspaceStateLabelKeys } from "./workspaceStateLabels";
import { WorkspaceCreationForm } from "./workspaces/WorkspaceCreationForm";
import { availableReferenceKeys, creationReferenceChoices } from "./workspaces/workspaceCreationReferences";
import { storageDraftsAfterEdit, type StorageDrafts } from "./workspaces/workspaceStorage";
import type { NodePoolCatalogStatus } from "./forms/WorkspaceLocationPicker";
import { WorkspaceStats } from "./workspaces/WorkspaceStats";
import { useWorkspaceStyles } from "./workspaces/workspaceStyles";
import { Page } from "./design-system/Page";
import type { AvailableNodePool, CreateWorkspace, OrganizationUsageSummary, Principal, QuotaResources, Resources, StoredInjection, WorkspaceLocationChoice, WorkspaceResponse, WorkspaceRuntimeStatus, WorkspaceRuntimeView, WorkspaceSort, WorkspaceState, WorkspaceSummary, WorkspaceTemplate } from "./types";

const PAGE_SIZE = 50;
const EMPTY_WORKSPACES: WorkspaceResponse[] = [];
type Action = "start" | "stop" | "restart" | "delete";
type PendingAction = { item: WorkspaceResponse; action: Action } | null;
type ActiveAction = { workspaceId: string; action: Action } | null;
type WorkspacePageResult = { items: WorkspaceResponse[]; next_cursor: string | null; summary?: WorkspaceSummary };

interface Props {
  api: ApiClient;
  principal: Principal;
  organizationId: string;
  workspaces: WorkspaceResponse[];
  busy: boolean;
  onRefresh: () => Promise<void>;
  onError: (message: string) => void;
}

export function WorkspacePanel(props: Props) {
  const { t } = useI18n();
  const [showCreate, setShowCreate] = useState(false);
  const [templates, setTemplates] = useState<WorkspaceTemplate[]>([]);
  const [templateId, setTemplateId] = useState("");
  const [name, setName] = useState("");
  const [nodePools, setNodePools] = useState<AvailableNodePool[]>([]);
  const [nodePoolsStatus, setNodePoolsStatus] = useState<NodePoolCatalogStatus>("loading");
  const [nodePoolsRetry, setNodePoolsRetry] = useState(0);
  const [location, setLocation] = useState<WorkspaceLocationChoice>({});
  const [resourceDraft, setResourceDraft] = useState<Record<keyof Resources, string> | null>(null);
  const [storageTotalGiB, setStorageTotalGiB] = useState("");
  const [temporaryStorageGiB, setTemporaryStorageGiB] = useState("");
  const [storageTotalLocked, setStorageTotalLocked] = useState(false);
  const [useLonghorn, setUseLonghorn] = useState(false);
  const [organizationInjections, setOrganizationInjections] = useState<StoredInjection[]>([]);
  const [userInjections, setUserInjections] = useState<StoredInjection[]>([]);
  const [explicitInjectionRefs, setExplicitInjectionRefs] = useState(false);
  const [organizationRefs, setOrganizationRefs] = useState<string[]>([]);
  const [userRefs, setUserRefs] = useState<string[]>([]);
  const [submitting, setSubmitting] = useState(false);
  const [runtime, setRuntime] = useState<Record<string, WorkspaceRuntimeView>>({});
  const [search, setSearch] = useState("");
  const [debouncedSearch, setDebouncedSearch] = useState("");
  const [sort, setSort] = useState<WorkspaceSort>("newest");
  const [items, setItems] = useState<WorkspaceResponse[]>([]);
  const [summary, setSummary] = useState<WorkspaceSummary | null>(null);
  const [quota, setQuota] = useState<QuotaResources | null>(null);
  const [usageSummary, setUsageSummary] = useState<OrganizationUsageSummary | null>(null);
  const [usageSummaryOrganization, setUsageSummaryOrganization] = useState<string | null>(null);
  const [usageSummaryStale, setUsageSummaryStale] = useState(false);
  const [nextCursor, setNextCursor] = useState<string | null>(null);
  const [history, setHistory] = useState<(string | null)[]>([null]);
  const [page, setPage] = useState(1);
  const [loading, setLoading] = useState(false);
  const [loadedScope, setLoadedScope] = useState<string | null>(null);
  const [runtimeError, setRuntimeError] = useState<string | null>(null);
  const [runtimeRetry, setRuntimeRetry] = useState(0);
  const [onlyIssues, setOnlyIssues] = useState(false);
  const [pendingAction, setPendingAction] = useState<PendingAction>(null);
  const [activeAction, setActiveAction] = useState<ActiveAction>(null);
  const [pendingCreate, setPendingCreate] = useState<CreateWorkspace | null>(null);
  const [settingsTargetId, setSettingsTargetId] = useState<string | null>(null);
  const [actionBusy, setActionBusy] = useState(false);
  const generation = useRef(0);
  const requestActive = useRef(false);
  const cursorRef = useRef<string | null>(null);
  const nextCursorRef = useRef<string | null>(null);
  const activeIdsRef = useRef<string[]>([]);
  const listAnchorRef = useRef<HTMLDivElement>(null);
  const runtimeGeneration = useRef(0);
  const runtimeRequestActive = useRef(false);
  const runtimeRefreshRef = useRef<(() => Promise<void>) | null>(null);
  const usageGeneration = useRef(0);
  const usageRequestActive = useRef(false);
  const actionBusyRef = useRef(false);
  const createIdempotencyRef = useRef<{ fingerprint: string; key: string } | null>(null);
  const searchTerm = debouncedSearch.trim();
  const normalizedSearch = searchTerm.toLowerCase();
  const searchState = normalizedSearch ? (Object.keys(workspaceStateLabelKeys) as WorkspaceState[]).find((state) =>
    state !== normalizedSearch && t(workspaceStateLabelKeys[state]).toLowerCase() === normalizedSearch) : undefined;
  const scope = `${props.organizationId}\u0000${searchTerm}\u0000${searchState ?? ""}\u0000${sort}`;
  const scopeRef = useRef(scope);
  scopeRef.current = scope;
  const organizationRef = useRef(props.organizationId);
  organizationRef.current = props.organizationId;
  const scopeIsCurrent = loadedScope === scope;
  const workspaces = scopeIsCurrent ? items : EMPTY_WORKSPACES;
  const settingsItem = settingsTargetId ? workspaces.find((item) => item.workspace.id === settingsTargetId) ?? null : null;
  const runtimeKey = workspaces.map(({ workspace }) => `${workspace.id}:${workspace.state}`).join(",");
  activeIdsRef.current = workspaces.map(({ workspace }) => workspace.id);
  const runtimeHasData = Object.keys(runtime).length > 0;
  const selectedTemplate = templates.find((template) => template.id === templateId);
  const creationReferences = creationReferenceChoices(selectedTemplate, props.organizationId, props.principal.user_id, organizationInjections, userInjections);
  const canCreate = hasApiKeyScope(props.principal, "create_workspace");
  const canConnect = hasApiKeyScope(props.principal, "connect_workspace");
  const canChangeState = hasApiKeyScope(props.principal, "change_workspace_state");
  const canDelete = hasApiKeyScope(props.principal, "delete_workspace");
  const canManagePlacementAndTemporaryStorage = canManageSystem(props.principal) && props.principal.allowed_template_ids === null;
  const settingsTemplateId = settingsItem?.workspace.template_id;
  const canShrinkSelectedStorage = settingsItem ? canShrinkWorkspaceStorage(props.principal, settingsItem.workspace) : false;
  const canMoveSelectedStorage = canManagePlacementAndTemporaryStorage || (canShrinkSelectedStorage
    && (props.principal.allowed_template_ids === null
      || (settingsTemplateId != null && props.principal.allowed_template_ids.includes(settingsTemplateId))));

  useEffect(() => {
    const timer = window.setTimeout(() => setDebouncedSearch(search), 250);
    return () => window.clearTimeout(timer);
  }, [search]);

  useEffect(() => {
    const nextGeneration = ++generation.current;
    requestActive.current = true;
    cursorRef.current = null; nextCursorRef.current = null;
    setLoading(true); setItems([]); setSummary(null); setRuntime({}); setNextCursor(null); setHistory([null]); setPage(1); setLoadedScope(null); setRuntimeError(null);
    void fetchPage(null, scope, nextGeneration).finally(() => finishRequest(nextGeneration, scope));
  }, [props.api, props.organizationId, searchTerm, searchState, sort]);

  useEffect(() => {
    let active = true;
    void props.api.quota(props.organizationId).then((value) => active && setQuota(value)).catch(() => active && setQuota(null));
    return () => { active = false; };
  }, [props.api, props.organizationId]);

  useEffect(() => {
    const requestGeneration = ++usageGeneration.current;
    usageRequestActive.current = false;
    setUsageSummary(null); setUsageSummaryOrganization(null); setUsageSummaryStale(false);
    const refresh = async () => {
      if (usageRequestActive.current || document.visibilityState !== "visible") return;
      usageRequestActive.current = true;
      try {
        const value = await props.api.usageSummary(props.organizationId);
        if (usageGeneration.current === requestGeneration) { setUsageSummary(value); setUsageSummaryOrganization(props.organizationId); setUsageSummaryStale(false); }
      } catch {
        // Keep the last organization observation visible; an absent metric remains unknown, never zero.
        if (usageGeneration.current === requestGeneration) setUsageSummaryStale(true);
      } finally {
        if (usageGeneration.current === requestGeneration) usageRequestActive.current = false;
      }
    };
    void refresh();
    const timer = window.setInterval(() => void refresh(), 30_000);
    return () => { ++usageGeneration.current; window.clearInterval(timer); };
  }, [props.api, props.organizationId]);

  useEffect(() => {
    const timer = window.setInterval(() => {
      if (document.visibilityState === "visible" && scopeIsCurrent && !requestActive.current) void loadPage(cursorRef.current, scope, true);
    }, 10_000);
    return () => window.clearInterval(timer);
  }, [scopeIsCurrent, scope]);

  useEffect(() => {
    let active = true;
    const nextGeneration = ++runtimeGeneration.current;
    const refresh = async () => {
      if (!active || document.visibilityState !== "visible" || !scopeIsCurrent || workspaces.length === 0) return;
      // A slow runtime request must never overlap the next poll tick.
      if (runtimeRequestActive.current) return;
      runtimeRequestActive.current = true;
      try {
        const batches = workspaceIdBatches(workspaces.map(({ workspace }) => workspace.id));
        const responses = await Promise.all(batches.map((workspaceIds) => props.api.workspaceRuntimes(props.organizationId, workspaceIds)));
        if (!active || runtimeGeneration.current !== nextGeneration) return;
        setRuntime((current) => Object.fromEntries(responses.flat().map((entry) => [entry.workspace_id, { ...entry.runtime, events: current[entry.workspace_id]?.events }])));
        setRuntimeError(null);
      } catch (error) {
        // Keep the last runtime observation visible; it is marked stale, never reset to zero.
        if (active && runtimeGeneration.current === nextGeneration) setRuntimeError(errorMessage(error, t("operationFailed")));
      } finally {
        runtimeRequestActive.current = false;
        // A scope change while this request was in flight made the new scope's
        // immediate refresh defer; run it now instead of waiting a full tick.
        if (runtimeGeneration.current !== nextGeneration) void runtimeRefreshRef.current?.();
      }
    };
    runtimeRefreshRef.current = refresh;
    void refresh();
    const timer = window.setInterval(() => void refresh(), 30_000);
    return () => { active = false; window.clearInterval(timer); };
  }, [props.api, props.organizationId, runtimeKey, scopeIsCurrent, runtimeRetry]);

  useEffect(() => {
    let active = true;
    void props.api.templates(props.organizationId).then((value) => active && setTemplates(value.filter(({ enabled }) => enabled))).catch((error) => props.onError(errorMessage(error, t("operationFailed"))));
    return () => { active = false; };
  }, [props.api, props.organizationId, props.onError]);

  useEffect(() => {
    let active = true;
    setNodePoolsStatus("loading");
    void props.api.nodePools()
      .then((value) => { if (active) { setNodePools(value); setNodePoolsStatus("ready"); } })
      .catch(() => { if (active) { setNodePools([]); setNodePoolsStatus("failed"); } });
    return () => { active = false; };
  }, [props.api, nodePoolsRetry]);

  useEffect(() => {
    setExplicitInjectionRefs(false);
    setOrganizationRefs([]);
    setUserRefs([]);
    setPendingCreate(null);
  }, [props.organizationId, props.principal.user_id]);

  useEffect(() => {
    let active = true;
    void Promise.all([props.api.injections("organization", props.organizationId), props.api.injections("user", props.principal.user_id)])
      .then(([organization, user]) => {
        if (!active) return;
        setOrganizationInjections(organization); setUserInjections(user);
      }).catch((error) => props.onError(errorMessage(error, t("operationFailed"))));
    return () => { active = false; };
  }, [props.api, props.organizationId, props.principal.user_id, props.onError]);

  async function fetchPage(cursor: string | null, requestScope: string, requestGeneration: number) {
    try {
      const result = await props.api.workspacesPage(props.organizationId, { limit: PAGE_SIZE, cursor: cursor ?? undefined, search: searchTerm || undefined, search_state: searchState, sort }) as WorkspacePageResult;
      if (generation.current !== requestGeneration || scopeRef.current !== requestScope) return false;
      cursorRef.current = cursor; nextCursorRef.current = result.next_cursor;
      setItems(result.items); setSummary(result.summary ?? null); setNextCursor(result.next_cursor); setLoadedScope(requestScope);
      return true;
    } catch (error) {
      if (generation.current === requestGeneration && scopeRef.current === requestScope) props.onError(errorMessage(error, t("operationFailed")));
      return false;
    }
  }

  function finishRequest(requestGeneration: number, requestScope: string, scroll = false) {
    if (generation.current !== requestGeneration || scopeRef.current !== requestScope) return;
    requestActive.current = false; setLoading(false);
    if (scroll) listAnchorRef.current?.scrollIntoView({ behavior: "smooth", block: "start" });
  }

  async function loadPage(cursor: string | null, requestScope: string, preserveRuntime = false, scroll = false) {
    if (requestActive.current || scopeRef.current !== requestScope) return false;
    const nextGeneration = ++generation.current;
    requestActive.current = true; setLoading(true);
    if (!preserveRuntime) setRuntime({});
    try { return await fetchPage(cursor, requestScope, nextGeneration); }
    finally { finishRequest(nextGeneration, requestScope, scroll); }
  }

  async function create(event: FormEvent) {
    event.preventDefault();
    if (!templateId) return props.onError(t("chooseTemplateError"));
    const trimmedName = name.trim();
    if (!trimmedName) return props.onError(t("workspaceNameRequired"));
    const resources = resourceDraft && {
      cpu_millis: Number(resourceDraft.cpu_millis),
      memory_mib: Number(resourceDraft.memory_mib),
      disk_gib: Number(resourceDraft.disk_gib),
      gpu_count: Number(resourceDraft.gpu_count),
    };
    if (resources && selectedTemplate && (
      Object.values(resourceDraft ?? {}).some((value) => value.trim() === "")
      || !Object.values(resources).every(Number.isSafeInteger)
      || resources.cpu_millis < selectedTemplate.pod_requests.cpu_millis
      || resources.memory_mib < selectedTemplate.pod_requests.memory_mib
      || resources.disk_gib < 1
      || resources.gpu_count < 0
    )) return props.onError(t("workspaceResourcesInvalid"));
    if (resources && (storageTotalGiB.trim() === "" || !Number.isSafeInteger(Number(storageTotalGiB)))) return props.onError(t("workspaceStorageTotalInvalid"));
    const temporaryStorage = Number(temporaryStorageGiB);
    if (!Number.isInteger(temporaryStorage) || temporaryStorage < 1 || temporaryStorage > MAX_VOLUME_GIB) return props.onError(t("workspaceTemporaryStorageInvalid"));
    const command: CreateWorkspace = {
      organization_id: props.organizationId, owner_id: props.principal.user_id, name: trimmedName, template_id: templateId,
      ...location,
      resources: resources && selectedTemplate && !sameResources(resources, selectedTemplate.resources) ? resources : null,
      ...(selectedTemplate && temporaryStorage !== selectedTemplate.storage_policy.temporary_storage_gib ? { temporary_storage_gib: temporaryStorage } : {}),
      use_longhorn: useLonghorn,
      organization_injection_refs: explicitInjectionRefs ? availableReferenceKeys(creationReferences.organization, organizationRefs) : null,
      user_injection_refs: explicitInjectionRefs ? availableReferenceKeys(creationReferences.user, userRefs) : null,
    };
    if (selectedTemplate?.cluster_access) {
      setPendingCreate(command);
      return;
    }
    await submitCreate(command);
  }

  async function submitCreate(command: CreateWorkspace) {
    setSubmitting(true);
    try {
      const created = await props.api.createWorkspace(command, createIdempotencyKey(command));
      createIdempotencyRef.current = null;
      // The user may have switched organization while the POST was in flight;
      // the form and list then belong to the new organization, so leave them alone.
      if (organizationRef.current !== command.organization_id) return;
      setName(""); setTemplateId(""); setLocation({}); setResourceDraft(null); setTemporaryStorageGiB(""); setUseLonghorn(false); setShowCreate(false); setPendingCreate(null);
      // The confirmed POST already settles the submission; the page-one reload
      // runs detached so a slow list fetch never holds submitting open.
      void showCreated(created);
    } catch (error) { props.onError(errorMessage(error, t("operationFailed"))); }
    finally { setSubmitting(false); }
  }

  // Retries of the identical submission reuse one idempotency key so the
  // backend can deduplicate an ambiguous (possibly accepted) earlier attempt.
  function createIdempotencyKey(command: CreateWorkspace): string {
    const fingerprint = JSON.stringify(command);
    if (createIdempotencyRef.current?.fingerprint !== fingerprint) createIdempotencyRef.current = { fingerprint, key: crypto.randomUUID() };
    return createIdempotencyRef.current.key;
  }

  // Surface the accepted workspace without a global refresh: insert it at the
  // top of the newest first page when that page is already on screen, otherwise
  // reload page one within the untouched search/sort scope.
  async function showCreated(created: WorkspaceResponse) {
    // A scope changed during the flight is left untouched: its own loading flow
    // already reflects whatever the user is looking at now.
    if (scopeRef.current !== scope) return;
    // Live refs keep this check valid even if the user paged while the create
    // request was in flight.
    if (sort === "newest" && debouncedSearch.trim() === "" && page === 1 && scopeIsCurrent && cursorRef.current === null) {
      // Supersede any in-flight page poll so it cannot overwrite the insertion.
      ++generation.current; requestActive.current = false; setLoading(false);
      setItems((current) => [created, ...current.filter((item) => item.workspace.id !== created.workspace.id)]);
      return;
    }
    if (sort === "newest") await resetPage(); else setSort("newest");
  }

  function retryNodePools() {
    setNodePoolsRetry((value) => value + 1);
  }

  function chooseTemplate(id: string) {
    setTemplateId(id);
    setLocation({});
    const template = templates.find((item) => item.id === id);
    const references = creationReferenceChoices(template, props.organizationId, props.principal.user_id, organizationInjections, userInjections);
    setOrganizationRefs((current) => availableReferenceKeys(references.organization, current));
    setUserRefs((current) => availableReferenceKeys(references.user, current));
    const resources = template?.resources;
    setResourceDraft(resources ? {
      cpu_millis: String(resources.cpu_millis),
      memory_mib: String(resources.memory_mib),
      disk_gib: String(resources.disk_gib),
      gpu_count: String(resources.gpu_count),
    } : null);
    setStorageTotalGiB(template ? String(template.resources.disk_gib + template.storage_policy.temporary_storage_gib) : "");
    setTemporaryStorageGiB(template ? String(template.storage_policy.temporary_storage_gib) : "");
    setStorageTotalLocked(false);
  }

  function applyStorageDrafts(next: StorageDrafts) {
    setResourceDraft((current) => current ? { ...current, disk_gib: next.disk } : current);
    setTemporaryStorageGiB(next.temporary);
    setStorageTotalGiB(next.total);
    setStorageTotalLocked(next.totalLocked);
  }

  function storageDrafts(): StorageDrafts {
    return { disk: resourceDraft?.disk_gib ?? "", temporary: temporaryStorageGiB, total: storageTotalGiB, totalLocked: storageTotalLocked };
  }

  function updateResource(key: keyof Resources, value: string) {
    if (key === "disk_gib") return applyStorageDrafts(storageDraftsAfterEdit(storageDrafts(), "disk", value));
    setResourceDraft((current) => current ? { ...current, [key]: value } : current);
  }

  function updateTemporaryStorage(value: string) {
    applyStorageDrafts(storageDraftsAfterEdit(storageDrafts(), "temporary", value));
  }

  function updateStorageTotal(value: string) {
    applyStorageDrafts(storageDraftsAfterEdit(storageDrafts(), "total", value));
  }

  // A settings save returns the authoritative workspace; swap it into the page
  // without a global refresh, and supersede any in-flight poll so its stale
  // snapshot cannot overwrite the mutation result. A different organization or
  // scope that became current while the save was in flight is left untouched.
  function applyWorkspaceUpdate(updated: WorkspaceResponse) {
    if (organizationRef.current !== updated.workspace.organization_id) return;
    if (scopeRef.current !== scope) return;
    ++generation.current; requestActive.current = false; setLoading(false);
    setItems((current) => current.map((item) =>
      item.workspace.id === updated.workspace.id && updated.workspace.generation >= item.workspace.generation ? updated : item,
    ));
  }

  async function refreshAfterShrink() {
    await props.onRefresh();
    await loadPage(cursorRef.current, scopeRef.current);
  }

  function setReferenceMode(explicit: boolean) {
    setExplicitInjectionRefs(explicit);
    if (explicit) { setOrganizationRefs([]); setUserRefs([]); }
  }

  function requestAction(item: WorkspaceResponse, action: Action) {
    if (actionBusyRef.current || pendingAction) return;
    if (!actionNeedsConfirmation(action, runtime[item.workspace.id])) return void executeAction(item, action);
    setPendingAction({ item, action });
  }

  async function executeAction(item: WorkspaceResponse, action: Action) {
    if (actionBusyRef.current) return;
    actionBusyRef.current = true;
    setActionBusy(true);
    setActiveAction({ workspaceId: item.workspace.id, action });
    try {
      await props.api.workspaceAction(item.workspace.id, action);
      await props.onRefresh();
      await loadPage(cursorRef.current, scopeRef.current);
      setPendingAction(null);
    } catch (error) { props.onError(errorMessage(error, t("operationFailed"))); }
    finally {
      actionBusyRef.current = false;
      setActionBusy(false);
      setActiveAction(null);
    }
  }

  async function openShell(workspaceId: string) {
    const target = reserveWebShellWindow(undefined, t("connectionPreparing"));
    try {
      const ticket = await props.api.issueWebShellTicket(workspaceId);
      if (target) target.location.href = ticket.web_shell_url; else window.location.href = ticket.web_shell_url;
    } catch (error) { target?.close(); props.onError(errorMessage(error, t("operationFailed"))); }
  }

  async function refreshRuntime(workspaceId: string) {
    try {
      const observation = await props.api.workspaceRuntime(workspaceId);
      if (scopeRef.current !== scope || !activeIdsRef.current.includes(workspaceId)) return;
      setRuntime((current) => ({ ...current, [workspaceId]: observation })); setRuntimeError(null);
    } catch (error) { if (scopeRef.current === scope) { setRuntimeError(errorMessage(error, t("operationFailed"))); props.onError(errorMessage(error, t("operationFailed"))); } }
  }

  async function resetPage() {
    if (scopeRef.current !== scope) return;
    setHistory([null]); setPage(1); cursorRef.current = null;
    // Refresh after creation supersedes any in-flight poll of the previous page.
    requestActive.current = false;
    await loadPage(null, scope, false, true);
  }

  async function nextPage() {
    const cursor = nextCursorRef.current;
    if (!cursor || loading || requestActive.current || !scopeIsCurrent) return;
    if (await loadPage(cursor, scope, false, true)) { setHistory((current) => [...current, cursor]); setPage((current) => current + 1); }
  }

  async function previousPage() {
    if (page <= 1 || loading || requestActive.current || !scopeIsCurrent) return;
    const cursor = previousWorkspaceCursor(history, page);
    if (await loadPage(cursor, scope, false, true)) { setHistory((current) => current.slice(0, -1)); setPage((current) => current - 1); }
  }

  const affected = workspacesWithDiagnostics(workspaces, runtime);
  useEffect(() => setOnlyIssues(false), [scope, page]);
  useEffect(() => { if (!affected.length) setOnlyIssues(false); }, [affected.length]);
  const visibleItems = onlyIssues && affected.length ? affected : workspaces;
  const actionDescription = pendingAction?.action === "delete"
    ? t("deleteWorkspaceConfirm")
    : pendingAction?.action === "stop"
      ? t("stopWorkspaceConfirm")
        : pendingAction?.action === "restart"
        ? t("restartWorkspaceConfirm")
        : "";
  const styles = useWorkspaceStyles();
  return <Page title={t("workspaces")} wide actions={canCreate ? <Button appearance="primary" icon={<AddRegular />} aria-expanded={showCreate} onClick={() => setShowCreate((current) => !current)}>{t("newWorkspace")}</Button> : undefined}>
    <WorkspaceStats summary={usageSummaryOrganization === props.organizationId ? usageSummary : null} quota={quota} stale={usageSummaryStale} />
    {canCreate && showCreate && <WorkspaceCreationForm name={name} templateId={templateId} templates={templates} nodePools={nodePools} nodePoolsStatus={nodePoolsStatus} location={location} resourceDraft={resourceDraft} storageTotalGiB={storageTotalGiB} temporaryStorageGiB={temporaryStorageGiB} useLonghorn={useLonghorn} explicitInjectionRefs={explicitInjectionRefs} organizationInjections={creationReferences.organization} userInjections={creationReferences.user} organizationRefs={organizationRefs} userRefs={userRefs} submitting={submitting} onNameChange={setName} onTemplateChange={chooseTemplate} onLocationChange={setLocation} onNodePoolsRetry={retryNodePools} onResourceChange={updateResource} onStorageTotalChange={updateStorageTotal} onTemporaryStorageChange={updateTemporaryStorage} onUseLonghornChange={setUseLonghorn} onReferenceModeChange={setReferenceMode} onOrganizationRefsChange={setOrganizationRefs} onUserRefsChange={setUserRefs} onSubmit={create} />}
    <div className={styles.filters}><Field className={styles.searchField} label={t("searchWorkspaces")}><Input type="search" contentBefore={<SearchRegular aria-hidden="true" />} contentAfter={search ? <Button appearance="transparent" size="small" icon={<DismissRegular aria-hidden="true" />} aria-label={t("clearSearch")} onClick={() => setSearch("")} /> : undefined} value={search} onChange={(_, data) => setSearch(data.value)} placeholder={t("searchWorkspacesHint")} /></Field><Field className={styles.sortField} label={t("sortWorkspaces")}><Dropdown value={sort === "newest" ? t("sortNewestFirst") : t("sortOldestFirst")} selectedOptions={[sort]} onOptionSelect={(_, data) => { if (data.optionValue === "newest" || data.optionValue === "oldest") setSort(data.optionValue); }}><Option value="newest" text={t("sortNewestFirst")}>{t("sortNewestFirst")}</Option><Option value="oldest" text={t("sortOldestFirst")}>{t("sortOldestFirst")}</Option></Dropdown></Field><div className={styles.pagination} role="group" aria-label={t("workspacePagination")}><Button icon={<ChevronLeftRegular />} aria-label={t("previousPage")} disabled={page <= 1 || loading} onClick={() => void previousPage()}>{t("previousPage")}</Button><Text className={styles.paginationStatus} role="status">{t("workspacePageStatus")} {page}</Text><Button icon={<ChevronRightRegular />} iconPosition="after" aria-label={t("nextPage")} disabled={!nextCursor || loading} onClick={() => void nextPage()}>{t("nextPage")}</Button></div></div>
    {runtimeError && workspaces.length > 0 && <MessageBar intent="warning"><MessageBarBody>{runtimeHasData ? t("runtimeDataStale", { message: runtimeError }) : t("runtimeDataUnavailable", { message: runtimeError })}</MessageBarBody><Button appearance="subtle" onClick={() => setRuntimeRetry((value) => value + 1)}>{t("retryRuntime")}</Button></MessageBar>}
    {affected.length > 0 && <MessageBar intent="warning">
      <MessageBarBody>{t("workspaceAnomaliesSummary", { count: affected.length })}</MessageBarBody>
      <Button appearance="subtle" aria-pressed={onlyIssues} onClick={() => setOnlyIssues(!onlyIssues)}>
        {t(onlyIssues ? "workspaceAnomaliesShowAll" : "workspaceAnomaliesOnly")}
      </Button>
    </MessageBar>}
    <div ref={listAnchorRef} className={styles.list} aria-busy={props.busy || loading}>
      {workspaces.length === 0 && loading && <div className={styles.empty} role="status"><Spinner label={t("loadingWorkspaces")} /></div>}
      {workspaces.length === 0 && !loading && scopeIsCurrent && <div className={styles.empty}>{debouncedSearch.trim() ? t("noMatchingWorkspaces") : t("noWorkspaces")}</div>}
      {visibleItems.map((item) => <WorkspaceCard key={item.workspace.id} api={props.api} item={item} runtime={runtime[item.workspace.id]} nodePools={nodePools} busyAction={activeAction?.workspaceId === item.workspace.id ? activeAction.action : null} onAction={requestAction} onOpenShell={openShell} onRequestRuntime={refreshRuntime} onError={props.onError} canConnect={canConnect} canChangeState={canChangeState} canDelete={canDelete} canEditWorkspace={canChangeState || canManagePlacementAndTemporaryStorage || canShrinkWorkspaceStorage(props.principal, item.workspace)} onEditSettings={(target) => setSettingsTargetId(target.workspace.id)} templateName={templates.find((template) => template.id === item.workspace.template_id)?.name} />)}
    </div>
    <WorkspaceSettingsDialog
      api={props.api}
      item={settingsItem}
      canChangeState={canChangeState}
      canShrinkStorage={canShrinkSelectedStorage}
      canMoveStorage={canMoveSelectedStorage}
      canManageStorage={canManagePlacementAndTemporaryStorage}
      runtime={settingsItem ? runtime[settingsItem.workspace.id] : undefined}
      templatePlacement={templates.find((template) => template.id === settingsItem?.workspace.template_id)?.placement}
      nodePools={nodePools}
      nodePoolsStatus={nodePoolsStatus}
      onNodePoolsRetry={retryNodePools}
      onStorageSettled={refreshAfterShrink}
      onUpdated={applyWorkspaceUpdate}
      onClose={() => setSettingsTargetId(null)}
    />
    <ConfirmDialog open={pendingAction !== null} title={pendingAction ? t(pendingAction.action) : ""} description={actionDescription} details={pendingAction?.item.workspace.name} confirmLabel={pendingAction ? t(pendingAction.action) : ""} cancelLabel={t("cancel")} busy={actionBusy} danger={pendingAction?.action === "delete"} onClose={() => !actionBusy && setPendingAction(null)} onConfirm={() => pendingAction && void executeAction(pendingAction.item, pendingAction.action)} />
    <ConfirmDialog open={pendingCreate !== null} title={t("submitCreate")} description={t("workspaceHighRiskConfirm")} details={pendingCreate?.name} confirmLabel={t("submitCreate")} cancelLabel={t("cancel")} busy={submitting} danger onClose={() => !submitting && setPendingCreate(null)} onConfirm={() => pendingCreate && void submitCreate(pendingCreate)} />
  </Page>;
}



function currentCpu(runtime: WorkspaceRuntimeStatus | undefined) { return runtime ? aggregateRuntimeUsage(runtime).cpuMillis : null; }
function actionNeedsConfirmation(action: Action, runtime: WorkspaceRuntimeStatus | undefined) {
  if (action === "start") return false;
  if (action === "stop" || action === "restart") return currentCpu(runtime) !== 0;
  return true;
}
function workspaceIdBatches(ids: string[]) { return Array.from({ length: Math.ceil(ids.length / 100) }, (_, index) => ids.slice(index * 100, index * 100 + 100)); }
function sameResources(left: Resources, right: Resources) { return left.cpu_millis === right.cpu_millis && left.memory_mib === right.memory_mib && left.disk_gib === right.disk_gib && left.gpu_count === right.gpu_count; }
function errorMessage(error: unknown, fallback: string) { return error instanceof Error ? error.message : fallback; }
