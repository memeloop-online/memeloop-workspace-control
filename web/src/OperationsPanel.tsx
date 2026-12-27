import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import {
  Button,
  DataGrid,
  DataGridBody,
  DataGridCell,
  DataGridHeader,
  DataGridHeaderCell,
  DataGridRow,
  Dialog,
  DialogActions,
  DialogBody,
  DialogContent,
  DialogSurface,
  DialogTitle,
  Field,
  Input,
  Spinner,
  Text,
} from "@fluentui/react-components";
import type { TableColumnDefinition } from "@fluentui/react-components";
import { AddRegular, SaveRegular } from "@fluentui/react-icons";

import { CreateUserForm } from "./admin/CreateUserForm";
import { RunLocationsCard } from "./admin/RunLocationsCard";
import { workspaceStateCounts } from "./admin/workspaceSummary";
import { AdminCard, SaveButton, useAdminStyles } from "./admin/fluentAdmin";
import type { ApiClient } from "./api";
import type { ScalingDraft, SettingsSectionId } from "./settings/schema";
import { CPU_OVERCOMMIT_RATIO_MAX, CPU_OVERCOMMIT_RATIO_MIN, InvalidCpuOvercommitRatio, JOB_WORKER_CONCURRENCY_MAX, JOB_WORKER_CONCURRENCY_MIN, changedScalingSettings } from "./settings/schema";
import { ConfirmDialog } from "./components/ConfirmDialog";
import { canManageOrganization, canManageOtherUserApiKeys, canManageSystem, hasApiKeyScope } from "./permissions";
import { SelfApiKeysPanel, UsersDirectory } from "./UsersDirectory";
import { useI18n } from "./i18n";
import { OrganizationManager } from "./OrganizationManager";
import { TemplateEditor } from "./TemplateEditor";
import type {
  ImagePolicy,
  Organization,
  Principal,
  QuotaResources,
  ScalingStatus,
  ScalingSettingsPatch,
  UserSummary,
  WebhookSubscription,
  WorkspaceSummary,
  WorkspaceTemplate,
} from "./types";

interface ResourceDraft {
  cpu_millis: string;
  memory_mib: string;
  gpu_count: string;
  disk_gib: string;
}

const DEFAULT_QUOTA: QuotaResources = { cpu_millis: 4000, memory_mib: 8192, gpu_count: 0, disk_gib: 100 };

interface AdminPanelProps {
  api: ApiClient;
  principal: Principal;
  organizationId: string;
  onError: (message: string) => void;
  onOrganizationsChanged: (preferredOrganizationId?: string) => Promise<void>;
  currentOrganization: Organization | undefined;
  visibleSections: readonly SettingsSectionId[];
}

export function AdminPanel(props: AdminPanelProps) {
  const { api, principal, organizationId, onError, visibleSections } = props;
  const { t } = useI18n();
  const styles = useAdminStyles();
  const [images, setImages] = useState<ImagePolicy[]>([]);
  const [scaling, setScaling] = useState<ScalingStatus | null>(null);
  const [image, setImage] = useState("");
  const [addingImage, setAddingImage] = useState(false);
  const [imageBusy, setImageBusy] = useState<string | null>(null);
  const [newOrganizationName, setNewOrganizationName] = useState("");
  const [editingScaling, setEditingScaling] = useState(false);
  const [scalingDraft, setScalingDraft] = useState<ScalingDraft>({ job_worker_concurrency: "", cpu_overcommit_ratio: "" });
  const [scalingBaseline, setScalingBaseline] = useState<ScalingDraft>(scalingDraft);
  const [scalingSaving, setScalingSaving] = useState(false);
  const canManageGlobalState = canManageSystem(principal);
  // Matches the backend node-pool guard: template-restricted keys never manage locations.
  const canManageRunLocations = canManageGlobalState && principal.allowed_template_ids === null;
  const canManageOwnApiKeys = hasApiKeyScope(principal, "manage_api_keys");
  const show = (id: SettingsSectionId) => visibleSections.includes(id);
  const showImages = canManageGlobalState && show("images");
  const showScaling = canManageGlobalState && show("scaling");

  useEffect(() => {
    if (showImages) void api.images().then(setImages).catch((error) => onError(message(error, t("requestFailed"))));
  }, [api, showImages, onError, t]);

  useEffect(() => {
    if (showScaling) void api.scaling().then(setScaling).catch((error) => onError(message(error, t("requestFailed"))));
  }, [api, showScaling, onError, t]);

  async function allowImage() {
    const value = image.trim();
    if (!value || addingImage) return;
    setAddingImage(true);
    try {
      await api.putImage(value);
      setImage("");
      setImages(await api.images());
    } catch (error) {
      onError(message(error, t("requestFailed")));
    } finally {
      setAddingImage(false);
    }
  }

  async function toggleImage(policy: ImagePolicy) {
    if (imageBusy) return;
    setImageBusy(policy.image);
    try {
      await api.putImage(policy.image, !policy.enabled);
      setImages(await api.images());
    } catch (error) {
      onError(message(error, t("requestFailed")));
    } finally {
      setImageBusy(null);
    }
  }

  async function saveScaling() {
    if (scalingSaving || !canManageGlobalState) return;
    let patch: ScalingSettingsPatch;
    try {
      patch = changedScalingSettings(scalingDraft, scalingBaseline);
    } catch (error) {
      onError(t(error instanceof InvalidCpuOvercommitRatio ? "invalidCpuOvercommitRatio" : "invalidJobWorkerConcurrency"));
      return;
    }
    if (Object.keys(patch).length === 0) {
      setEditingScaling(false);
      return;
    }
    setScalingSaving(true);
    try {
      setScaling(await api.updateScaling(patch));
      setEditingScaling(false);
    } catch (error) {
      onError(message(error, t("requestFailed")));
    } finally {
      setScalingSaving(false);
    }
  }

  return <div className={styles.sectionGrid}>
    {show("api-keys") && canManageOwnApiKeys && <section data-testid="settings-section-api-keys" className={styles.wide}><SelfApiKeysPanel api={api} organizationId={organizationId} principal={principal} onError={onError} /></section>}
    <OrganizationSettings key={organizationId} {...props} newOrganizationName={newOrganizationName} setNewOrganizationName={setNewOrganizationName} />
    {showScaling && scaling && <section data-testid="settings-section-scaling"><ScalingCard scaling={scaling} editing={editingScaling} draft={scalingDraft} saving={scalingSaving} onEdit={() => { const draft = { job_worker_concurrency: String(scaling.job_worker_concurrency), cpu_overcommit_ratio: String(scaling.cpu_overcommit_ratio) }; setScalingDraft(draft); setScalingBaseline(draft); setEditingScaling(true); }} onCancel={() => setEditingScaling(false)} onSave={() => void saveScaling()} onDraftChange={setScalingDraft} /></section>}
    {showImages && <section data-testid="settings-section-images" className={styles.wide}><ImageAllowlist images={images} image={image} adding={addingImage} busyImage={imageBusy} onImageChange={setImage} onAllow={() => void allowImage()} onToggle={(policy) => void toggleImage(policy)} /></section>}
    {show("run-locations") && canManageRunLocations && <section data-testid="settings-section-run-locations" className={styles.wide}><RunLocationsCard api={api} onError={onError} /></section>}
  </div>;
}

interface OrganizationSettingsProps extends AdminPanelProps {
  newOrganizationName: string;
  setNewOrganizationName: (name: string) => void;
}

function OrganizationSettings({
  api, principal, organizationId, currentOrganization, onError: reportError, onOrganizationsChanged,
  visibleSections, newOrganizationName, setNewOrganizationName,
}: OrganizationSettingsProps) {
  const { t } = useI18n();
  const styles = useAdminStyles();
  const [templates, setTemplates] = useState<WorkspaceTemplate[]>([]);
  const [webhooks, setWebhooks] = useState<WebhookSubscription[]>([]);
  const [organizationName, setOrganizationName] = useState(currentOrganization?.name ?? "");
  const [directoryVersion, setDirectoryVersion] = useState(0);
  const [showCreateUser, setShowCreateUser] = useState(false);
  const [workspaceSummary, setWorkspaceSummary] = useState<WorkspaceSummary | null>(null);
  const [confirmOrganizationDelete, setConfirmOrganizationDelete] = useState(false);
  const userQuotaRequest = useRef(0);
  const [userQuotaTarget, setUserQuotaTarget] = useState<UserSummary | null>(null);
  const [userQuotaDraft, setUserQuotaDraft] = useState<ResourceDraft>(() => resourceDraft(DEFAULT_QUOTA));
  const [showWebhookForm, setShowWebhookForm] = useState(false);
  const [webhookUrl, setWebhookUrl] = useState("");
  const [webhookSecret, setWebhookSecret] = useState("");
  const [dialogBusy, setDialogBusy] = useState(false);
  const canManageQuota = canManageOrganization(principal, organizationId, "manage_organization");
  const canManageMembers = canManageOrganization(principal, organizationId, "manage_members");
  const canManageGlobalState = canManageSystem(principal);
  const canManageOtherApiKeys = canManageOtherUserApiKeys(principal);
  const states = workspaceStateCounts(workspaceSummary);
  const show = (id: SettingsSectionId) => visibleSections.includes(id);

  // The key isolates local state. Only callbacks into the shell outlive this organization.
  const active = useRef(false);
  useLayoutEffect(() => {
    active.current = true;
    return () => { active.current = false; };
  }, []);
  const onError = useCallback((text: string) => {
    if (active.current) reportError(text);
  }, [reportError]);

  async function refresh() {
    if (!active.current) return;
    const failed = (error: unknown) => onError(message(error, t("requestFailed")));
    await Promise.all([
      canManageQuota && show("templates") && api.templates(organizationId).then(setTemplates, failed),
      canManageQuota && show("webhooks") && api.webhooks(organizationId).then(setWebhooks, failed),
      show("workspace-state") && api.workspacesPage(organizationId, { limit: 1 }).then((page) => setWorkspaceSummary(page.summary ?? null), failed),
    ]);
  }

  useEffect(() => { void refresh(); }, [api, organizationId, canManageQuota, visibleSections.join(",")]);
  useEffect(() => { setOrganizationName(currentOrganization?.name ?? ""); }, [currentOrganization?.name]);

  async function createOrganization() {
    try {
      const organization = await api.createOrganization(newOrganizationName.trim());
      // A switch during creation still needs the new option, not a forced switch back.
      if (active.current) setNewOrganizationName("");
      await onOrganizationsChanged(active.current ? organization.id : undefined);
    } catch (error) {
      onError(message(error, t("requestFailed")));
    }
  }

  async function saveOrganization() {
    const nextName = organizationName.trim();
    if (!nextName || nextName === currentOrganization?.name) return;
    try {
      await api.updateOrganization(organizationId, nextName);
      if (active.current) await onOrganizationsChanged(organizationId);
    } catch (error) {
      onError(message(error, t("requestFailed")));
    }
  }

  async function deleteOrganization() {
    setDialogBusy(true);
    try {
      await api.deleteOrganization(organizationId);
      setConfirmOrganizationDelete(false);
      if (active.current) await onOrganizationsChanged();
    } catch (error) {
      onError(message(error, t("requestFailed")));
    } finally {
      setDialogBusy(false);
    }
  }

  async function editUserQuota(user: UserSummary) {
    const request = ++userQuotaRequest.current;
    try {
      const current = await api.userQuota(user.id);
      if (request !== userQuotaRequest.current) return;
      setUserQuotaDraft(resourceDraft(current ?? DEFAULT_QUOTA));
      setUserQuotaTarget(user);
    } catch (error) {
      if (request === userQuotaRequest.current) onError(message(error, t("requestFailed")));
    }
  }

  async function saveUserQuota() {
    if (!userQuotaTarget) return;
    setDialogBusy(true);
    try {
      await api.setUserQuota(userQuotaTarget.id, parseResourceDraft(userQuotaDraft));
      setUserQuotaTarget(null);
      await refresh();
    } catch (error) {
      onError(error instanceof InvalidResourceDraft ? t("invalidQuotaNumber") : message(error, t("requestFailed")));
    } finally {
      setDialogBusy(false);
    }
  }

  async function newWebhook() {
    setDialogBusy(true);
    try {
      await api.createWebhook({ organization_id: organizationId, url: webhookUrl.trim(), event_prefix: "workspace.", signing_secret: webhookSecret });
      setShowWebhookForm(false);
      setWebhookUrl("");
      setWebhookSecret("");
      await refresh();
    } catch (error) {
      onError(message(error, t("requestFailed")));
    } finally {
      setDialogBusy(false);
    }
  }

  return <>
      {show("quota") && <section data-testid="settings-section-quota"><IdentityQuotaCard api={api} organizationId={organizationId} principal={principal} canManageQuota={canManageQuota} onError={onError} /></section>}
      {show("workspace-state") && <section data-testid="settings-section-workspace-state"><AdminCard title={t("workspaceState")}>
        <DataGrid items={Object.entries(states) as [string, number][]} columns={stateColumns(t)}>
          <DataGridHeader><DataGridRow<[string, number]>>{(column) => <DataGridHeaderCell>{column.renderHeaderCell()}</DataGridHeaderCell>}</DataGridRow></DataGridHeader>
          <DataGridBody<[string, number]>>{({ item }) => <DataGridRow<[string, number]>>{(column) => <DataGridCell>{column.renderCell(item)}</DataGridCell>}</DataGridRow>}</DataGridBody>
        </DataGrid>
      </AdminCard></section>}
      {show("organization-management") && <section data-testid="settings-section-organization-management"><OrganizationManager organization={currentOrganization} organizationName={organizationName} newOrganizationName={newOrganizationName} canCreate={canManageGlobalState} canEdit={canManageQuota} canDelete={canManageGlobalState} onOrganizationNameChange={setOrganizationName} onNewOrganizationNameChange={setNewOrganizationName} onSave={() => void saveOrganization()} onDelete={() => setConfirmOrganizationDelete(true)} onCreate={() => void createOrganization()} /></section>}

      {show("users") && (canManageMembers || canManageOtherApiKeys) && <section data-testid="settings-section-users" className={styles.wide}><AdminCard title={t("usersRoles")} action={canManageGlobalState ? <Button icon={<AddRegular />} aria-expanded={showCreateUser} onClick={() => setShowCreateUser((visible) => !visible)}>{t("createUser")}</Button> : undefined}>{canManageGlobalState && showCreateUser && <CreateUserForm api={api} principal={principal} organizationId={organizationId} onCancel={() => setShowCreateUser(false)} onError={onError} onCreated={async () => { setShowCreateUser(false); setDirectoryVersion((value) => value + 1); await refresh(); }} />}<UsersDirectory api={api} organizationId={organizationId} principal={principal} canListUsers={principal.system_admin} canManageUsers={canManageGlobalState} canEditMembership={canManageMembers} canEditQuota={canManageGlobalState} refreshVersion={directoryVersion} onError={onError} onEditQuota={editUserQuota} /></AdminCard></section>}
      {show("templates") && canManageQuota && <section data-testid="settings-section-templates" className={styles.wide}><AdminCard title={t("templates")}><TemplateEditor api={api} organizationId={organizationId} templates={templates} canManageSystem={canManageGlobalState} onRefresh={refresh} onError={onError} /></AdminCard></section>}
      {show("webhooks") && canManageQuota && <section data-testid="settings-section-webhooks" className={styles.wide}><AdminCard title={t("webhook")} action={<Button icon={<AddRegular />} onClick={() => setShowWebhookForm(true)}>{t("addWebhook")}</Button>}><DataGrid items={webhooks} columns={webhookColumns(t)}><DataGridHeader><DataGridRow<WebhookSubscription>>{(column) => <DataGridHeaderCell>{column.renderHeaderCell()}</DataGridHeaderCell>}</DataGridRow></DataGridHeader><DataGridBody<WebhookSubscription>>{({ item }) => <DataGridRow<WebhookSubscription>>{(column) => <DataGridCell>{column.renderCell(item)}</DataGridCell>}</DataGridRow>}</DataGridBody></DataGrid>{webhooks.length === 0 && <Text>{t("noWebhooks")}</Text>}</AdminCard></section>}
    <ConfirmDialog open={confirmOrganizationDelete} title={t("deleteOrganization")} description={t("deleteOrganizationConfirm")} confirmLabel={t("deleteOrganization")} cancelLabel={t("cancel")} busy={dialogBusy} danger details={currentOrganization && <strong>{currentOrganization.name}</strong>} onClose={() => setConfirmOrganizationDelete(false)} onConfirm={() => void deleteOrganization()} />
    <Dialog open={userQuotaTarget !== null} onOpenChange={(_, data) => { if (!data.open && !dialogBusy) setUserQuotaTarget(null); }}><DialogSurface><DialogBody>
      <DialogTitle>{t("editUserQuota")} · {userQuotaTarget?.display_name}</DialogTitle>
      <DialogContent className={styles.dialogBody}>
        <Text size={200}>{userQuotaTarget?.id}</Text>
        <div className={styles.formGrid}>
          <ResourceInput label={t("userCpuQuotaPrompt")} value={userQuotaDraft.cpu_millis} onChange={(cpu_millis) => setUserQuotaDraft({ ...userQuotaDraft, cpu_millis })} />
          <ResourceInput label={t("userMemoryQuotaPrompt")} value={userQuotaDraft.memory_mib} onChange={(memory_mib) => setUserQuotaDraft({ ...userQuotaDraft, memory_mib })} />
          <ResourceInput label={t("userGpuQuotaPrompt")} value={userQuotaDraft.gpu_count} onChange={(gpu_count) => setUserQuotaDraft({ ...userQuotaDraft, gpu_count })} />
          <ResourceInput label={t("userDiskQuotaPrompt")} value={userQuotaDraft.disk_gib} onChange={(disk_gib) => setUserQuotaDraft({ ...userQuotaDraft, disk_gib })} />
        </div>
      </DialogContent>
      <DialogActions><Button appearance="secondary" disabled={dialogBusy} onClick={() => setUserQuotaTarget(null)}>{t("cancel")}</Button><SaveButton disabled={dialogBusy} onClick={() => void saveUserQuota()}>{dialogBusy ? t("saving") : t("saveQuota")}</SaveButton></DialogActions>
    </DialogBody></DialogSurface></Dialog>
    <Dialog open={showWebhookForm} onOpenChange={(_, data) => setShowWebhookForm(data.open)}><DialogSurface><DialogBody><DialogTitle>{t("addWebhook")}</DialogTitle><DialogContent className={styles.dialogBody}><Field label={t("webhookUrlPrompt")} required><Input type="url" value={webhookUrl} onChange={(event) => setWebhookUrl(event.target.value)} placeholder="https://example.com/hooks/workspace" /></Field><Field label={t("webhookSecretPrompt")} required><Input type="password" minLength={32} autoComplete="new-password" value={webhookSecret} onChange={(event) => setWebhookSecret(event.target.value)} /></Field></DialogContent><DialogActions><Button appearance="secondary" disabled={dialogBusy} onClick={() => setShowWebhookForm(false)}>{t("cancel")}</Button><SaveButton icon={<SaveRegular />} disabled={dialogBusy || !webhookUrl.trim() || webhookSecret.length < 32} onClick={() => void newWebhook()}>{dialogBusy ? t("saving") : t("addWebhook")}</SaveButton></DialogActions></DialogBody></DialogSurface></Dialog>
  </>;
}

function IdentityQuotaCard({ api, organizationId, principal, canManageQuota, onError }: Pick<AdminPanelProps, "api" | "organizationId" | "principal" | "onError"> & { canManageQuota: boolean }) {
  const { t } = useI18n();
  const styles = useAdminStyles();
  const [quota, setQuota] = useState<QuotaResources | null | "loading" | "failed">("loading");
  const [draft, setDraft] = useState<ResourceDraft | null>(null);

  useEffect(() => {
    if (!canManageQuota || quota !== "loading") return;
    let active = true;
    void api.quota(organizationId).then(
      (current) => { if (active) setQuota(current); },
      () => { if (active) setQuota("failed"); },
    );
    return () => { active = false; };
  }, [api, organizationId, canManageQuota, quota]);

  async function saveQuota(values: ResourceDraft) {
    try {
      const resources = parseResourceDraft(values);
      await api.setQuota(organizationId, resources);
      setQuota(resources);
      setDraft(null);
    } catch (error) {
      onError(error instanceof InvalidResourceDraft ? t("invalidQuotaNumber") : message(error, t("requestFailed")));
    }
  }

  const description = !canManageQuota ? t("usageUnavailable")
    : quota === "loading" ? t("loading")
    : quota === "failed" ? t("quotaLoadFailed")
    : quota ? `${quota.cpu_millis}m / ${quota.memory_mib}Mi / ${quota.disk_gib}Gi / ${quota.gpu_count} ${t("gpu")}` : t("notEnabled");
  return <AdminCard title={t("identityQuota")}>
    <dl className={styles.definitionList}>
      <div className={styles.definitionItem}><dt className={styles.definitionTerm}>{t("user")}</dt><dd className={styles.definitionValue}>{principal.display_name}</dd></div>
      <div className={styles.definitionItem}><dt className={styles.definitionTerm}>{t("systemAdmin")}</dt><dd className={styles.definitionValue}>{principal.system_admin ? t("enabled") : t("disabled")}</dd></div>
      <div className={styles.definitionItem}><dt className={styles.definitionTerm}>{t("orgQuota")}</dt><dd className={styles.definitionValue}>{description}</dd></div>
    </dl>
    {!canManageQuota ? <Button disabled title={t("noQuotaPermission")}>{t("editQuota")}</Button>
      : quota === "failed" ? <Button onClick={() => setQuota("loading")}>{t("retry")}</Button>
      : quota === "loading" ? null
      : !draft ? <Button onClick={() => setDraft(resourceDraft(quota ?? DEFAULT_QUOTA))}>{t("editQuota")}</Button>
      : <div className={styles.stack}>
        <div className={styles.formGrid}>
          <ResourceInput label={`${t("cpu")} (m)`} value={draft.cpu_millis} onChange={(cpu_millis) => setDraft({ ...draft, cpu_millis })} />
          <ResourceInput label={`${t("memory")} (MiB)`} value={draft.memory_mib} onChange={(memory_mib) => setDraft({ ...draft, memory_mib })} />
          <ResourceInput label={t("gpu")} value={draft.gpu_count} onChange={(gpu_count) => setDraft({ ...draft, gpu_count })} />
          <ResourceInput label={`${t("disk")} (GiB)`} value={draft.disk_gib} onChange={(disk_gib) => setDraft({ ...draft, disk_gib })} />
        </div>
        <div className={styles.actions}>
          <SaveButton onClick={() => void saveQuota(draft)}>{t("saveQuota")}</SaveButton>
          <Button appearance="secondary" onClick={() => setDraft(null)}>{t("cancel")}</Button>
        </div>
      </div>}
  </AdminCard>;
}

function ResourceInput({ label, value, onChange }: { label: string; value: string; onChange: (value: string) => void }) {
  return <Field label={label} required><Input type="number" inputMode="numeric" value={value} onChange={(event) => onChange(event.target.value)} /></Field>;
}

function ScalingCard({ scaling, editing, draft, saving, onEdit, onCancel, onSave, onDraftChange }: { scaling: ScalingStatus; editing: boolean; draft: ScalingDraft; saving: boolean; onEdit: () => void; onCancel: () => void; onSave: () => void; onDraftChange: (value: ScalingDraft) => void }) {
  const { t } = useI18n();
  const styles = useAdminStyles();
  return <AdminCard title={t("scaling")}><dl className={styles.definitionList}><div className={styles.definitionItem}><dt className={styles.definitionTerm}>{t("database")}</dt><dd className={styles.definitionValue}>{scaling.database_mode}</dd></div><div className={styles.definitionItem}><dt className={styles.definitionTerm}>{t("replicas")}</dt><dd className={styles.definitionValue}>{scaling.configured_replicas}</dd></div><div className={styles.definitionItem}><dt className={styles.definitionTerm}>{t("jobs")}</dt><dd className={styles.definitionValue}>{scaling.jobs.pending} {t("pendingJobs")} · {scaling.jobs.running} {t("runningJobs")}</dd></div><div className={styles.definitionItem}><dt className={styles.definitionTerm}>{t("schema")}</dt><dd className={styles.definitionValue}>v{scaling.schema_version}</dd></div><div className={styles.definitionItem}><dt className={styles.definitionTerm}>{t("jobWorkerConcurrency")}</dt><dd className={styles.definitionValue}>{scaling.job_worker_concurrency}</dd></div><div className={styles.definitionItem}><dt className={styles.definitionTerm}>{t("cpuOvercommitRatio")}</dt><dd className={styles.definitionValue}>{scaling.cpu_overcommit_ratio}</dd></div></dl>{editing ? <div className={styles.stack}><Field label={t("jobWorkerConcurrency")} hint={t("jobWorkerConcurrencyHelp")} required><Input type="number" inputMode="numeric" min={JOB_WORKER_CONCURRENCY_MIN} max={JOB_WORKER_CONCURRENCY_MAX} step={1} disabled={saving} value={draft.job_worker_concurrency} onChange={(event) => onDraftChange({ ...draft, job_worker_concurrency: event.target.value })} /></Field><Field label={t("cpuOvercommitRatio")} hint={t("cpuOvercommitRatioHelp")} required><Input type="number" inputMode="numeric" min={CPU_OVERCOMMIT_RATIO_MIN} max={CPU_OVERCOMMIT_RATIO_MAX} step={1} disabled={saving} value={draft.cpu_overcommit_ratio} onChange={(event) => onDraftChange({ ...draft, cpu_overcommit_ratio: event.target.value })} /></Field><div className={styles.actions}><SaveButton disabled={saving} onClick={onSave}>{saving ? t("saving") : t("saveScaling")}</SaveButton><Button appearance="secondary" disabled={saving} onClick={onCancel}>{t("cancel")}</Button></div></div> : <Button onClick={onEdit}>{t("editScaling")}</Button>}</AdminCard>;
}

function ImageAllowlist({ images, image, adding, busyImage, onImageChange, onAllow, onToggle }: { images: ImagePolicy[]; image: string; adding: boolean; busyImage: string | null; onImageChange: (value: string) => void; onAllow: () => void; onToggle: (policy: ImagePolicy) => void }) {
  const { t } = useI18n();
  const styles = useAdminStyles();
  return <AdminCard title={t("imageAllowlist")} action={<SaveButton icon={<SaveRegular />} disabled={!image.trim() || adding || busyImage !== null} onClick={onAllow}>{adding ? t("saving") : t("allowImage")}</SaveButton>}><Field label={t("ociImage")}><Input value={image} onChange={(event) => onImageChange(event.target.value)} placeholder={t("imagePlaceholder")} /></Field>{images.length === 0 ? <Text className={styles.empty}>{t("imageAllowlistEmpty")}</Text> : <div className={styles.staticTable} aria-busy={busyImage !== null}><DataGrid items={images} columns={imageColumns(t, busyImage, onToggle)}><DataGridHeader><DataGridRow<ImagePolicy>>{(column) => <DataGridHeaderCell>{column.renderHeaderCell()}</DataGridHeaderCell>}</DataGridRow></DataGridHeader><DataGridBody<ImagePolicy>>{({ item }) => <DataGridRow<ImagePolicy>>{(column) => <DataGridCell>{column.renderCell(item)}</DataGridCell>}</DataGridRow>}</DataGridBody></DataGrid></div>}</AdminCard>;
}

function stateColumns(t: ReturnType<typeof useI18n>["t"]): TableColumnDefinition<[string, number]>[] {
  return [
    { columnId: "state", compare: (a, b) => a[0].localeCompare(b[0]), renderHeaderCell: () => t("workspaceState"), renderCell: (item) => workspaceStateLabel(item[0], t) },
    { columnId: "count", compare: (a, b) => a[1] - b[1], renderHeaderCell: () => t("stateCount"), renderCell: (item) => item[1] },
  ];
}

function webhookColumns(t: ReturnType<typeof useI18n>["t"]): TableColumnDefinition<WebhookSubscription>[] {
  return [
    { columnId: "webhook", compare: (a, b) => a.event_prefix.localeCompare(b.event_prefix), renderHeaderCell: () => t("webhook"), renderCell: (item) => item.event_prefix },
    { columnId: "url", compare: (a, b) => a.url.localeCompare(b.url), renderHeaderCell: () => t("webhookUrlPrompt"), renderCell: (item) => item.url },
  ];
}

function imageColumns(t: ReturnType<typeof useI18n>["t"], busyImage: string | null, onToggle: (policy: ImagePolicy) => void): TableColumnDefinition<ImagePolicy>[] {
  return [
    { columnId: "image", compare: (a, b) => a.image.localeCompare(b.image), renderHeaderCell: () => t("ociImage"), renderCell: (item) => item.image },
    { columnId: "enabled", compare: (a, b) => Number(a.enabled) - Number(b.enabled), renderHeaderCell: () => t("enabled"), renderCell: (item) => item.enabled ? t("enabled") : t("disabled") },
    { columnId: "actions", compare: () => 0, renderHeaderCell: () => t("actions"), renderCell: (item) => <Button size="small" disabled={busyImage !== null} icon={busyImage === item.image ? <Spinner size="tiny" /> : undefined} onClick={() => onToggle(item)}>{item.enabled ? t("pluginDisable") : t("pluginEnable")}</Button> },
  ];
}

function workspaceStateLabel(state: string, t: (key: "stateProvisioning" | "stateReady" | "stateStopping" | "stateStopped" | "stateStarting" | "stateRestarting" | "stateDeleting" | "stateDeleted" | "stateFailed") => string) {
  const labels = { provisioning: "stateProvisioning", ready: "stateReady", stopping: "stateStopping", stopped: "stateStopped", starting: "stateStarting", restarting: "stateRestarting", deleting: "stateDeleting", deleted: "stateDeleted", failed: "stateFailed" } as const;
  return state in labels ? t(labels[state as keyof typeof labels]) : state;
}

function message(error: unknown, fallback: string) {
  return error instanceof Error ? error.message : fallback;
}

class InvalidResourceDraft extends Error {}

function resourceDraft(resources: QuotaResources): ResourceDraft {
  return { cpu_millis: String(resources.cpu_millis), memory_mib: String(resources.memory_mib), gpu_count: String(resources.gpu_count), disk_gib: String(resources.disk_gib) };
}

function parseResourceDraft(draft: ResourceDraft): QuotaResources {
  return { cpu_millis: parseResourceValue(draft.cpu_millis), memory_mib: parseResourceValue(draft.memory_mib), gpu_count: parseResourceValue(draft.gpu_count), disk_gib: parseResourceValue(draft.disk_gib) };
}

function parseResourceValue(value: string) {
  const parsed = Number(value);
  if (!value.trim() || !Number.isSafeInteger(parsed) || parsed < 0) throw new InvalidResourceDraft();
  return parsed;
}
