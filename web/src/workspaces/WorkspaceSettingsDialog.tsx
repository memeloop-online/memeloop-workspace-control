import { useEffect, useState } from "react";
import {
  Button,
  Caption1,
  Checkbox,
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
import { DismissRegular, SaveRegular } from "@fluentui/react-icons";

import type { ApiClient } from "../api";
import { useI18n } from "../i18n";
import type { AvailableNodePool, WorkspacePlacement, WorkspaceResponse, WorkspaceRuntimeView } from "../types";
import type { NodePoolCatalogStatus } from "../forms/WorkspaceLocationPicker";
import { buildkitTarget, buildkitUpdate } from "./buildkitSettings";
import { useWorkspaceStyles } from "./workspaceStyles";
import { WorkspaceStorageSettings } from "./WorkspaceStorageSettings";

interface Props {
  api: ApiClient;
  item: WorkspaceResponse | null;
  storageOnly?: boolean;
  canChangeState: boolean;
  canManageStorage: boolean;
  canMoveStorage: boolean;
  canShrinkStorage: boolean;
  runtime?: WorkspaceRuntimeView;
  templatePlacement?: WorkspacePlacement;
  nodePools: AvailableNodePool[];
  nodePoolsStatus: NodePoolCatalogStatus;
  onNodePoolsRetry: () => void;
  onStorageSettled: () => Promise<void>;
  /** Receives the server's authoritative response so the card can update in place. */
  onUpdated: (updated: WorkspaceResponse) => void;
  onClose: () => void;
}

interface Draft {
  name: string;
  cpu: string;
  memory: string;
  gpu: string;
  buildkit: boolean | null;
}

function draftFor(item: WorkspaceResponse): Draft {
  const workspace = item.workspace;
  return {
    name: workspace.name,
    cpu: String(workspace.resources.cpu_millis),
    memory: String(workspace.resources.memory_mib),
    gpu: String(workspace.resources.gpu_count),
    buildkit: null,
  };
}

/**
 * Edits workspace settings. An eligible memory increase can apply while
 * running. The draft keeps the generation it was based on. Only reloading
 * the draft or saving one of its sections can advance that generation.
 */
export function WorkspaceSettingsDialog({ api, item, storageOnly, canChangeState, canManageStorage, canMoveStorage, canShrinkStorage, runtime, templatePlacement, nodePools, nodePoolsStatus, onNodePoolsRetry, onStorageSettled, onUpdated, onClose }: Props) {
  const { t } = useI18n();
  const styles = useWorkspaceStyles();
  const workspaceId = item?.workspace.id ?? null;
  const [draftGeneration, setDraftGeneration] = useState(item?.workspace.generation ?? 0);
  const [draft, setDraft] = useState<Draft>(() => item ? draftFor(item) : { name: "", cpu: "", memory: "", gpu: "", buildkit: null });
  const [savingSettings, setSavingSettings] = useState(false);
  const [savingStorage, setSavingStorage] = useState(false);
  const [storageFormRevision, setStorageFormRevision] = useState(0);
  const [reloading, setReloading] = useState(false);
  const [saveConflict, setSaveConflict] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [memoryObservation, setMemoryObservation] = useState<{ id: string; generation: number; applied: number | null; failed: boolean } | null>(null);
  const liveResizeEligible = !storageOnly && item?.workspace.state === "ready" && item.live_memory_resize_supported === true;
  const requestedMemory = item?.workspace.resources.memory_mib ?? 0;
  const settingsGeneration = item?.workspace.generation ?? 0;

  useEffect(() => {
    if (!item) return;
    setDraftGeneration(item.workspace.generation);
    setDraft(draftFor(item));
    setSaveConflict(false);
    setError(null);
  }, [workspaceId]);

  useEffect(() => {
    if (!workspaceId || !liveResizeEligible || !canChangeState) return;
    let cancelled = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const deadline = Date.now() + 190_000;
    const load = async () => {
      try {
        const observation = await api.workspaceRuntime(workspaceId);
        if (cancelled) return;
        const applied = observation.pods.find((pod) => pod.ready && pod.phase === "Running")?.containers
          ?.find((container) => container.name === "workspace")?.applied_memory_mib ?? null;
        const failed = Boolean(observation.memory_resize_failure) && applied !== requestedMemory;
        setMemoryObservation({ id: workspaceId, generation: settingsGeneration, applied, failed });
        if (failed || applied === requestedMemory) return;
      } catch {
        // Retry without claiming the saved limit has taken effect.
      }
      if (!cancelled && Date.now() < deadline) timer = setTimeout(() => void load(), 3_000);
    };
    void load();
    return () => { cancelled = true; clearTimeout(timer); };
  }, [api, canChangeState, workspaceId, liveResizeEligible, requestedMemory, settingsGeneration]);

  if (!item) return null;
  const workspace = item.workspace;
  const stopped = workspace.state === "stopped";
  const ready = workspace.state === "ready";
  const settingsBusy = savingSettings || reloading;
  const busy = settingsBusy || savingStorage;
  const stale = draftGeneration !== settingsGeneration || saveConflict;
  const nameInvalid = !draft.name.trim();
  const cpu = Number(draft.cpu);
  const memory = Number(draft.memory);
  const gpu = Number(draft.gpu);
  // Pending choices can change in another tab without rolling the Pod generation.
  const savedBuildkit = buildkitTarget(workspace);
  const selectedBuildkit = draft.buildkit ?? savedBuildkit;
  const buildkitChange = buildkitUpdate(workspace, selectedBuildkit);
  const buildkitChangesOnNextStart = ready && selectedBuildkit !== workspace.buildkit;
  const currentMemory = memoryObservation?.id === workspaceId && memoryObservation.generation === settingsGeneration ? memoryObservation : null;
  const appliedMemory = currentMemory?.applied ?? null;
  const resizeFailure = currentMemory?.failed ?? false;
  const cpuValid = draft.cpu.trim() !== "" && Number.isSafeInteger(cpu) && cpu >= workspace.pod_requests.cpu_millis;
  const memoryValid = draft.memory.trim() !== "" && Number.isSafeInteger(memory) && memory >= workspace.pod_requests.memory_mib
    && (!liveResizeEligible || memory >= requestedMemory);
  const memoryIncreaseInvalid = liveResizeEligible && !memoryValid;
  const gpuValid = draft.gpu.trim() !== "" && Number.isSafeInteger(gpu) && gpu >= 0;
  const settingsChanged = draft.name.trim() !== workspace.name
    || (stopped && (cpu !== workspace.resources.cpu_millis || memory !== requestedMemory || gpu !== workspace.resources.gpu_count))
    || (liveResizeEligible && !stopped && memoryValid && memory !== requestedMemory)
    || buildkitChange !== null;
  const settingsValid = (stopped || ready) && !nameInvalid
    && (stopped ? cpuValid && memoryValid && gpuValid : !liveResizeEligible || memoryValid);
  async function saveSettings() {
    if (!canChangeState || !settingsValid || !settingsChanged || busy || stale) return;
    setSavingSettings(true); setError(null);
    try {
      const updated = await api.updateWorkspaceSettings(workspace.id, {
        name: draft.name.trim(),
        cpu_millis: stopped ? cpu : workspace.resources.cpu_millis,
        memory_mib: stopped || liveResizeEligible ? memory : workspace.resources.memory_mib,
        gpu_count: stopped ? gpu : workspace.resources.gpu_count,
        ...buildkitChange,
        expected_generation: draftGeneration,
      });
      setDraftGeneration(updated.workspace.generation);
      setDraft(draftFor(updated));
      onUpdated(updated);
    } catch (errorValue) {
      handleSaveError(errorValue);
    } finally { setSavingSettings(false); }
  }

  function handleSaveError(failure: unknown) {
    const code = (failure as { code?: string } | null)?.code;
    if (code === "workspace_settings_update_conflict" || code === "workspace_temporary_storage_update_conflict") {
      setSaveConflict(true);
    } else {
      setError(messageOf(failure, t));
    }
  }

  async function reloadSettings() {
    setReloading(true); setError(null);
    try {
      const updated = await api.workspaceDetail(workspace.id);
      setDraft(draftFor(updated));
      setDraftGeneration(updated.workspace.generation);
      setStorageFormRevision((revision) => revision + 1);
      setSaveConflict(false);
      onUpdated(updated);
    } catch (failure) {
      setError(messageOf(failure, t));
    } finally { setReloading(false); }
  }

  return (
    <Dialog open onOpenChange={(_, data) => { if (!data.open && !busy) onClose(); }}>
      <DialogSurface className={styles.dialogSurface}>
        <DialogBody>
          <DialogTitle action={<Button appearance="subtle" icon={<DismissRegular />} aria-label={t("cancel")} disabled={busy} onClick={onClose} />}>{t(storageOnly ? "workspaceStorageTitle" : "workspaceSettingsTitle", { name: workspace.name })}</DialogTitle>
          <DialogContent className={styles.dialogBody}>
            {!storageOnly && <>
            {!canChangeState && <Text role="status">{t("workspaceSettingsPermissionRequired")}</Text>}
            <section className={styles.dialogSection} aria-label={t("workspaceGeneralSettings")}>
              <Field label={t("workspaceName")} required validationState={nameInvalid ? "error" : undefined} validationMessage={nameInvalid ? t("workspaceNameRequired") : undefined}>
                <Input aria-label={t("workspaceName")} value={draft.name} disabled={!canChangeState || busy} onChange={(_, data) => setDraft((current) => ({ ...current, name: data.value }))} />
              </Field>
            </section>
            <section className={styles.dialogSection} aria-label={t("workspaceComputeSettings")}>
              <Text weight="semibold">{t("workspaceComputeSettings")}</Text>
              {!stopped && !liveResizeEligible && <Caption1 className={styles.summaryLabel}>{t("workspaceSettingsComputeNeedsStop")}</Caption1>}
              {liveResizeEligible && <Caption1 className={styles.summaryLabel}>{t("workspaceSettingsMemoryLiveResizeHint")}</Caption1>}
              <div className={styles.formGrid}>
                <Field label={t("workspaceCpuMillis")} validationState={stopped && !cpuValid ? "error" : undefined} validationMessage={stopped && !cpuValid ? t("workspaceSettingsCpuMin", { value: workspace.pod_requests.cpu_millis }) : undefined}>
                  <Input type="number" value={draft.cpu} disabled={!stopped || !canChangeState || busy} onChange={(_, data) => setDraft((current) => ({ ...current, cpu: data.value }))} contentAfter="m" />
                </Field>
                <Field label={t("workspaceMemoryMiB")} validationState={(stopped && !memoryValid) || memoryIncreaseInvalid ? "error" : undefined} validationMessage={stopped && !memoryValid ? t("workspaceSettingsMemoryMin", { value: workspace.pod_requests.memory_mib }) : memoryIncreaseInvalid ? t("workspaceSettingsMemoryIncreaseMin", { value: requestedMemory }) : undefined}>
                  <Input type="number" value={draft.memory} disabled={(!stopped && !liveResizeEligible) || !canChangeState || busy} onChange={(_, data) => setDraft((current) => ({ ...current, memory: data.value }))} contentAfter="MiB" />
                </Field>
                <Field label={t("workspaceGpuCount")} validationState={stopped && !gpuValid ? "error" : undefined} validationMessage={stopped && !gpuValid ? t("workspaceSettingsGpuInvalid") : undefined}>
                  <Input type="number" value={draft.gpu} disabled={!stopped || !canChangeState || busy} onChange={(_, data) => setDraft((current) => ({ ...current, gpu: data.value }))} />
                </Field>
              </div>
              {liveResizeEligible && canChangeState && <Caption1 className={styles.summaryLabel} aria-live="polite">
                {resizeFailure
                  ? t("workspaceSettingsMemoryResizeFailed")
                  : appliedMemory === null
                    ? t("workspaceSettingsMemoryUnconfirmed", { requested: requestedMemory })
                  : appliedMemory !== requestedMemory
                    ? t("workspaceSettingsMemoryResizePending", { requested: requestedMemory, applied: appliedMemory })
                    : t("workspaceSettingsMemoryApplied", { value: appliedMemory })}
              </Caption1>}
              <Caption1 className={styles.summaryLabel}>{t("workspaceSettingsComputeHelp", { cpu: workspace.pod_requests.cpu_millis, memory: workspace.pod_requests.memory_mib })}</Caption1>
            </section>
            {!workspace.restricted_ssh && <section className={styles.dialogSection} aria-label={t("workspaceBuildkitSettings")}>
              <Text weight="semibold">{t("workspaceBuildkitSettings")}</Text>
              <Caption1 className={styles.summaryLabel} aria-live="polite">
                {t("workspaceBuildkitCurrent", { value: t(workspace.buildkit ? "enabled" : "disabled") })}{" "}
                {workspace.buildkit_on_start != null && t("workspaceBuildkitScheduled", { value: t(workspace.buildkit_on_start ? "enabled" : "disabled") })}
              </Caption1>
              <Field hint={t("imageBuildServiceHelp")}>
                <Checkbox checked={selectedBuildkit} disabled={(!stopped && !ready) || !canChangeState || busy}
                  onChange={(_, data) => setDraft((current) => ({ ...current, buildkit: data.checked === savedBuildkit ? null : Boolean(data.checked) }))}
                  label={t("imageBuildService")} />
              </Field>
              {buildkitChangesOnNextStart && <Caption1 className={styles.summaryLabel}>{t("workspaceBuildkitNextStart")}</Caption1>}
            </section>}
            </>}
            <WorkspaceStorageSettings key={`${workspace.id}:${storageFormRevision}`} api={api} item={item} runtime={runtime} capacityOnly={storageOnly}
              templatePlacement={templatePlacement} nodePools={nodePools} nodePoolsStatus={nodePoolsStatus}
              onNodePoolsRetry={onNodePoolsRetry} canShrink={canShrinkStorage} canMove={canMoveStorage} canManage={canManageStorage}
              disabled={settingsBusy} stale={stale} expectedGeneration={draftGeneration}
              onUpdated={(updated) => { setDraftGeneration(updated.workspace.generation); onUpdated(updated); }}
              onSettled={onStorageSettled} onBusyChange={setSavingStorage} onConflict={() => setSaveConflict(true)} />
            {stale && <div>
              <Text role="alert">{t("workspaceSettingsDraftStale")}</Text>{" "}
              <Button appearance="subtle" disabled={busy} onClick={() => void reloadSettings()}>{t("workspaceSettingsReload")}</Button>
            </div>}
            {error && <Text role="alert">{error}</Text>}
            {savingSettings && <Spinner size="tiny" label={t("saving")} />}
          </DialogContent>
          {!storageOnly && <DialogActions className={styles.dialogActions}>
            <Button appearance="secondary" disabled={busy} onClick={onClose}>{t("cancel")}</Button>
            <Button appearance="primary" icon={<SaveRegular />} disabled={!canChangeState || !settingsValid || !settingsChanged || busy || stale} onClick={() => void saveSettings()}>{savingSettings ? t("saving") : t("saveSettings")}</Button>
          </DialogActions>}
        </DialogBody>
      </DialogSurface>
    </Dialog>
  );
}

function messageOf(error: unknown, t: ReturnType<typeof useI18n>["t"]): string {
  const code = (error as { code?: string } | null)?.code;
  if (code === "quota_exceeded") return t("workspaceSettingsQuotaExceeded");
  if (code === "invalid_workspace") return t("workspaceResourcesInvalid");
  return error instanceof Error ? error.message : t("operationFailed");
}
