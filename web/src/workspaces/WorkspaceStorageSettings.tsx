import { useEffect, useRef, useState } from "react";
import { Badge, Button, Caption1, Checkbox, Field, Input, MessageBar, MessageBarBody, Text } from "@fluentui/react-components";
import type { ApiClient } from "../api";
import { ConfirmDialog } from "../components/ConfirmDialog";
import { WorkspaceLocationPicker, type NodePoolCatalogStatus } from "../forms/WorkspaceLocationPicker";
import { useI18n } from "../i18n";
import type {
  AvailableNodePool, StorageGrowthStatus, StorageGrowthVolume, StorageShrinkOperation,
  WorkspaceLocationChoice, WorkspacePlacement, WorkspaceResponse, WorkspaceRuntimeView,
  WorkspaceStorageTelemetry,
} from "../types";
import { formatBytes } from "./StorageMeter";
import { WorkspaceMoveProgress } from "./WorkspaceMoveProgress";
import {
  showStorageVolumeStats, storageMoveCutoverErrorKey, storageMovePaused, storageRecoveryActions, storageShrinkInFlight,
  storageShrinkPhaseLabelKey, storageShrinkReclaimable, storageShrinkResumable,
} from "./storageShrink";
import { formatBytesAsGiB } from "./usageSummaryPresentation";
import {
  sameStorageClaim, sharedHomeScratchClaim, showStorageOperationVolumeDetails, storageCapacityReading, storageResizeDraft,
} from "./workspaceStorage";
import { useWorkspaceStyles } from "./workspaceStyles";

interface Props {
  api: ApiClient;
  item: WorkspaceResponse;
  runtime?: WorkspaceRuntimeView;
  capacityOnly?: boolean;
  templatePlacement?: WorkspacePlacement;
  nodePools: AvailableNodePool[];
  nodePoolsStatus: NodePoolCatalogStatus;
  onNodePoolsRetry: () => void;
  canShrink: boolean;
  canMove: boolean;
  canManage: boolean;
  disabled: boolean;
  stale: boolean;
  expectedGeneration: number;
  onUpdated: (item: WorkspaceResponse) => void;
  onSettled: () => Promise<void>;
  onBusyChange: (busy: boolean) => void;
  onConflict: () => void;
}

const GIB = 1024 ** 3;

export function WorkspaceStorageSettings({
  api, item, runtime, capacityOnly, templatePlacement, nodePools, nodePoolsStatus, onNodePoolsRetry,
  canShrink, canMove, canManage, disabled, stale, expectedGeneration, onUpdated, onSettled, onBusyChange, onConflict,
}: Props) {
  const { t } = useI18n();
  const styles = useWorkspaceStyles();
  const workspace = item.workspace;
  const ready = workspace.state === "ready";
  const sshAvailable = ready && runtime?.ssh_endpoint_health === "available";
  const stopped = workspace.state === "stopped";
  const placement = templatePlacement ?? workspace.placement;
  const source = runtime?.node_name ?? workspace.node_name;
  const currentLocation: WorkspaceLocationChoice =
    workspace.node_pool === placement.default_node_pool && !workspace.node_name ? {}
      : { node_pool: workspace.node_pool, node_name: workspace.node_name ?? undefined };
  const [location, setLocation] = useState<WorkspaceLocationChoice>();
  const [home, setHome] = useState<string>();
  const [temporary, setTemporary] = useState<string>();
  const [operation, setOperation] = useState<StorageShrinkOperation | null>(null);
  const [growth, setGrowth] = useState<StorageGrowthStatus | null>(null);
  const [loadingIssue, setLoadingIssue] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [writing, setWriting] = useState(false);
  const [reclaimSource, setReclaimSource] = useState(false);
  const [confirmReclaim, setConfirmReclaim] = useState(false);
  const [rollbackId, setRollbackId] = useState<string | null>(null);
  const [readVersion, setReadVersion] = useState(0);
  const epoch = useRef(0);
  const refresh = useRef(onSettled);
  refresh.current = onSettled;
  const operationActive = storageShrinkInFlight(operation);
  const listedActive = storageShrinkInFlight(item.storage_move ?? null);
  const active = operationActive || listedActive;
  const growthActive = growth?.status === "pending" || growth?.status === "running";
  const recovering = operation?.phase === "failed" && operation.switched;
  const eligible = ready || stopped;
  const busy = disabled || writing || active || growthActive;
  const changeDisabled = busy || stale;
  const locationDraft = location ?? currentLocation;
  const locationChanged = (locationDraft.node_pool ?? placement.default_node_pool) !== workspace.node_pool
    || locationDraft.node_name !== (workspace.node_name ?? undefined);
  const sharedStorage = sharedHomeScratchClaim(workspace);
  const canStartMove = !capacityOnly && canMove && !sharedStorage;
  const canStartShrink = canShrink && !sharedStorage;
  const canGrowHome = canManage || canShrink;
  const canSaveLocation = !capacityOnly && canManage && stopped;
  const moveTo = canStartMove && locationChanged && locationDraft.node_pool && locationDraft.node_name && locationDraft.node_name !== source
    ? { node_pool: locationDraft.node_pool, node_name: locationDraft.node_name }
    : null;
  const originalHome = workspace.resources.disk_gib;
  const originalTemporary = workspace.storage_policy.temporary_storage_gib;
  const homeLabel = t(sharedStorage ? "workspaceStorage" : "homeStorage");
  const canSetTemporary = stopped && canManage && !workspace.scratch_volume_binding;
  const { nextHome, nextTemporary, invalidHome, invalidTemporary, changes, shrink } = storageResizeDraft({
    home, temporary, originalHome, originalTemporary, sharedStorage, canSetTemporary,
  });
  const liveUsage = ready ? runtime : undefined;
  const exceedsUsageFloor = (used: number | null | undefined, current: number, next: number) =>
    used != null && next < current && next * GIB <= used;
  const homeError = invalidHome ? t("shrinkErrorInvalid")
    : sharedStorage && nextHome < originalHome ? t("workspaceStorageShrinkUnavailable") : undefined;
  const temporaryError = invalidTemporary ? t("shrinkErrorInvalid") : undefined;
  const homeFitWarning = !homeError && exceedsUsageFloor(liveUsage?.persistent_storage?.used_bytes, originalHome, nextHome);
  const temporaryFitWarning = !temporaryError && exceedsUsageFloor(liveUsage?.temporary_storage?.used_bytes, originalTemporary, nextTemporary);
  const valid = !homeError && !temporaryError;
  const canShrinkInPlace = canStartShrink && !moveTo && shrink !== null && eligible && !recovering;

  useEffect(() => {
    if (!canShrink && !canManage) return;
    let canceled = false;
    let timer: ReturnType<typeof setTimeout>;
    async function poll() {
      const reading = epoch.current;
      let keepPolling = active;
      try {
        const latest = await api.storageShrinkOperation(workspace.id);
        if (canceled || reading !== epoch.current) return;
        setOperation(latest);
        setLoadingIssue(false);
        if (operationActive && latest && !storageShrinkInFlight(latest)) void refresh.current();
        keepPolling = storageShrinkInFlight(latest);
      } catch {
        if (!canceled && reading === epoch.current) setLoadingIssue(true);
      }
      if (!canceled && keepPolling) timer = setTimeout(() => void poll(), 4_000);
    }
    void poll();
    return () => { canceled = true; clearTimeout(timer); };
  }, [active, api, canManage, canShrink, operationActive, readVersion, workspace.id]);

  useEffect(() => {
    if (!canGrowHome || (!ready && !growthActive)) return;
    let canceled = false;
    let timer: ReturnType<typeof setTimeout>;
    async function poll() {
      const reading = epoch.current;
      let keepPolling = growthActive;
      try {
        const latest = await api.storageGrowth(workspace.id);
        if (canceled || reading !== epoch.current) return;
        if (latest?.status === "completed" && !growthActive) {
          // A historical result is not new feedback. Keep a result completed by this session.
          setGrowth((current) => current?.status === "completed" ? latest : null);
        } else {
          setGrowth(latest);
        }
        if (growthActive && latest?.status === "completed") void refresh.current();
        keepPolling = latest?.status === "pending" || latest?.status === "running";
      } catch {
        // Existing measurements remain visible while polling is unavailable.
      }
      if (!canceled && keepPolling) timer = setTimeout(() => void poll(), 2_500);
    }
    void poll();
    return () => { canceled = true; clearTimeout(timer); };
  }, [api, canGrowHome, growthActive, ready, workspace.id]);

  async function perform(action: () => Promise<void>) {
    if (writing) return;
    epoch.current += 1;
    setWriting(true);
    onBusyChange(true);
    setError(null);
    setNotice(null);
    try {
      await action();
    } catch (failure) {
      const code = (failure as { code?: string } | null)?.code;
      if (code === "workspace_placement_update_conflict" || code === "workspace_temporary_storage_update_conflict"
        || code === "workspace_storage_shrink_conflict" || code === "workspace_storage_growth_conflict") {
        onConflict();
      }
      setError(failure instanceof Error && "code" in failure && failure.code === "workspace_storage_growth_unavailable"
        ? t("storageGrowthUnavailable")
        : failure instanceof Error ? failure.message : t("operationFailed"));
    } finally {
      setWriting(false);
      setReadVersion((version) => version + 1);
      onBusyChange(false);
    }
  }

  async function startMoveOrShrink() {
    setOperation(await api.startStorageShrink(workspace.id, {
      expected_generation: expectedGeneration,
      ...(moveTo ? { move_to: moveTo, ...changes } : {
        ...shrink,
        ...(reclaimSource ? { reclaim_source: true } : {}),
      }),
    }));
    setReclaimSource(false);
    setLoadingIssue(false);
  }

  async function startGrowth(volume: StorageGrowthVolume) {
    setGrowth(await api.startStorageGrowth(workspace.id, {
      volume, capacity_gib: volume === "home" ? nextHome : nextTemporary,
      expected_generation: expectedGeneration,
    }));
    if (volume === "home") setHome(undefined);
    else setTemporary(undefined);
  }

  function editFailedRequest(latest: StorageShrinkOperation) {
    setHome(latest.request.home_gib == null ? undefined : String(latest.request.home_gib));
    setTemporary(latest.request.temporary_storage_gib == null ? undefined : String(latest.request.temporary_storage_gib));
    setLocation(latest.request.move_to ?? undefined);
    setReclaimSource(false);
  }

  const useListedMove = !operation || (listedActive && !operationActive);
  const move = useListedMove ? item.storage_move : operation.request.move_to ? {
    phase: operation.phase,
    target_node: operation.request.move_to.node_name,
    progress: operation.move_progress ?? null,
    paused: storageMovePaused(operation),
  } : null;
  const notSwitched = !useListedMove && operation.switched === false && (move?.paused || move?.phase === "failed");
  const runtimeUpgrade = operation?.request.upgrade_scratch_runtime === true;
  const mayManageOperation = operation?.request.move_to ? canMove : runtimeUpgrade ? canManage : canShrink;
  const canEditFailedRequest = !capacityOnly && operation?.phase === "failed" && !operation.switched && !runtimeUpgrade && !sharedStorage && mayManageOperation;
  const cutoverError = operation && storageMoveCutoverErrorKey(operation);
  const mayResume = operation && mayManageOperation && (operation.request.move_to
    ? recovering && operation.resume && operation.sources_retained && !operation.reclaimable && eligible
    : storageShrinkResumable(operation, workspace));
  const recovery = storageRecoveryActions(operation, { canManage, canShrink });
  const movePauseDisabled = disabled || writing;
  const mayReclaim = operation && (operation.request.move_to || runtimeUpgrade ? canManage : canShrink)
    && storageShrinkReclaimable(operation);
  // Two independent sources may have moved to a single destination.
  const sharedSource = operation && operation.home.target_gib !== null
    && sameStorageClaim(operation.home.source, operation.temporary.source);
  const volumeDetails = operation && showStorageOperationVolumeDetails(operation) ? [
    { label: t(sharedSource ? "workspaceStorage" : "homeStorage"), volume: operation.home },
    ...(sharedSource ? [] : [{ label: t("temporaryStorage"), volume: operation.temporary }]),
  ].filter(({ volume }) => volume.target_gib !== null) : [];
  function capacityHint(size: number, draft: number, telemetry?: WorkspaceStorageTelemetry) {
    const requested = !canGrowHome || size !== draft ? t("workspaceStorageCurrent", { size }) : undefined;
    const reading = storageCapacityReading(size, telemetry);
    if (!reading) return requested;
    const displayed = formatBytes(reading.bytes);
    if (displayed === formatBytes(size * GIB) && telemetry?.coverage !== "stale") return requested;
    const capacity = `${t(reading.label)} ${displayed}`;
    return requested ? `${capacity} · ${requested}` : capacity;
  }
  const homeCapacity = capacityHint(originalHome, nextHome, runtime?.persistent_storage);
  const temporaryCapacity = capacityHint(originalTemporary, nextTemporary, stopped && !workspace.scratch_volume_binding ? undefined : runtime?.temporary_storage);
  const capacityDisabled = busy || recovering || !eligible;
  const manualHosts = new Set(workspace.automatic_excluded_hosts);
  const workspacePools = nodePools.map((pool) => {
    const nodes = pool.nodes.filter((node) => canManage || node.name !== source)
      .map((node) => ({ ...node, manual_only: node.manual_only || manualHosts.has(node.name) }));
    return { ...pool, nodes, selectable: nodes.length ? nodes.some((node) => !node.manual_only) : pool.selectable };
  });
  const growthDisk = growth?.volume === "home" ? homeLabel : t("temporaryStorage");

  return <section className={styles.dialogSection} aria-label={t("workspaceStorageSettings")}>
    {!capacityOnly && <Text weight="semibold">{t("workspaceStorageSettings")}</Text>}
    {(canStartMove || canSaveLocation) && <WorkspaceLocationPicker pools={workspacePools} status={nodePoolsStatus} nodesOnly={!canManage}
      placement={placement} value={locationDraft} disabled={busy || recovering || !eligible}
      onChange={setLocation} onRetry={onNodePoolsRetry} />}
    {canGrowHome ? <div className={styles.formGrid}>
      <Field label={t(sharedStorage ? "workspaceStorageGiB" : "workspaceHomeStorageGiB")} validationState={homeError ? "error" : homeFitWarning ? "warning" : undefined}
        validationMessage={homeError ?? (homeFitWarning ? t("workspaceStorageUsageWarning") : undefined)}
        hint={homeCapacity}>
        <Input type="number" disabled={capacityDisabled} placeholder={String(originalHome)} value={home ?? String(originalHome)}
          contentAfter="GiB" onChange={(_, data) => setHome(data.value)} />
      </Field>
      {!capacityOnly && !sharedStorage && <Field label={t("workspaceTemporaryStorageGiB")} validationState={temporaryError ? "error" : temporaryFitWarning ? "warning" : undefined}
        validationMessage={temporaryError ?? (temporaryFitWarning ? t("workspaceStorageUsageWarning") : undefined)}
        hint={temporaryCapacity}>
        <Input type="number" disabled={capacityDisabled} placeholder={String(originalTemporary)} value={temporary ?? String(originalTemporary)}
          contentAfter="GiB" onChange={(_, data) => setTemporary(data.value)} />
      </Field>}
    </div> : <>
      <Text>{!sharedStorage && `${homeLabel} · `}{homeCapacity}</Text>
      {!sharedStorage && <Text>{t("temporaryStorage")} · {temporaryCapacity}</Text>}
    </>}
    {moveTo && !recovering && <Caption1>
      {source && <>{source} → </>}{moveTo.node_name}
      {changes.home_gib !== undefined && <> · {homeLabel} {originalHome} → {nextHome} GiB</>}
      {changes.temporary_storage_gib !== undefined && <> · {t("temporaryStorage")} {originalTemporary} → {nextTemporary} GiB</>}
      {" · "}{t("workspaceMoveCutoverHint")}
    </Caption1>}
    {canManage && ready && locationChanged && !moveTo && <Caption1>{t("workspaceLocationChangeHelp")}</Caption1>}
    {sharedStorage && canSaveLocation && locationChanged && <Caption1>{t("workspaceLocationWithoutMove")}</Caption1>}
    {canShrinkInPlace && <>
      <Caption1>{t("shrinkStorageDowntime")}</Caption1>
      <Checkbox checked={reclaimSource} label={t("shrinkStorageAutoReclaim")} disabled={changeDisabled}
        onChange={(_, data) => setReclaimSource(data.checked === true)} />
      {reclaimSource && <MessageBar intent="warning"><MessageBarBody>{t("shrinkStorageAutoReclaimWarning")}</MessageBarBody></MessageBar>}
    </>}
    {eligible && !recovering && <div className={styles.formActions}>
      {moveTo && <Button appearance="primary" disabled={changeDisabled || !valid}
        onClick={() => void perform(startMoveOrShrink)}>{t("workspaceMoveSubmit", { node: moveTo.node_name })}</Button>}
      {moveTo && !canManage && <Button appearance="subtle" disabled={busy} onClick={() => setLocation(undefined)}>
        {t("workspaceMoveClearTarget")}
      </Button>}
      {!moveTo && <>
        {canSaveLocation && locationChanged && <Button disabled={changeDisabled} onClick={() => void perform(async () => {
          const updated = await api.updateWorkspacePlacement(workspace.id, { ...locationDraft, expected_generation: expectedGeneration });
          onUpdated(updated);
          setLocation(undefined);
        })}>{t("saveLocation")}</Button>}
        {canSetTemporary && changes.temporary_storage_gib !== undefined && <Button disabled={changeDisabled || Boolean(temporaryError)} onClick={() => void perform(async () => {
          const updated = await api.updateWorkspaceTemporaryStorage(workspace.id, { temporary_storage_gib: nextTemporary, expected_generation: expectedGeneration });
          onUpdated(updated);
          setTemporary(undefined);
          setNotice(t("settingsStorageSaved"));
        })}>{t("saveTemporaryStorage")}</Button>}
        {canShrinkInPlace && <Button disabled={changeDisabled || !valid}
          onClick={() => void perform(startMoveOrShrink)}>{t("shrinkStorageSubmit")}</Button>}
        {canGrowHome && ready && nextHome > originalHome && <Button disabled={changeDisabled || Boolean(homeError)}
          onClick={() => void perform(() => startGrowth("home"))}>{t(sharedStorage ? "storageGrowthAction" : "workspaceGrowHome")}</Button>}
        {canManage && ready && nextTemporary > originalTemporary && <Button disabled={changeDisabled || Boolean(temporaryError)}
          onClick={() => void perform(() => startGrowth("temporary_storage"))}>{t("workspaceGrowTemporary")}</Button>}
      </>}
    </div>}
    {!moveTo && !canManage && nextTemporary > originalTemporary && <Caption1>{t("temporaryGrowthAdmin")}</Caption1>}
    {!moveTo && stopped && ((canGrowHome && nextHome > originalHome)
      || (canManage && !canSetTemporary && nextTemporary > originalTemporary))
      && <Caption1>{t("workspaceGrowthNeedsRunning")}</Caption1>}
    {move && <WorkspaceMoveProgress move={move} ready={sshAvailable}
      sourceReady={notSwitched && move.phase === "failed" && operation?.sources_retained} />}
    {notSwitched && cutoverError !== "workspaceMoveCutoverFailed" && <Text>
      {t("workspaceMoveNotSwitched")}
      {operation?.sources_retained && <> {t("workspaceStorageSourcesRetained")}</>}
    </Text>}
    {operation && !move && operation.phase !== "reclaimed" && <Text role="status">
      {runtimeUpgrade && <>{t("workspaceScratchRuntimeUpgrade")} · </>}
      {t(operation.paused ? "workspaceStorageRecoveryPaused" : storageShrinkPhaseLabelKey(operation.phase))}
    </Text>}
    {volumeDetails.length > 0 && <div className={styles.dialogFacts}>
      {volumeDetails.map(({ label, volume }) => <div className={styles.dialogFact} key={label}>
        <Text weight="semibold">{label} · {volume.target_gib} GiB</Text>
        {showStorageVolumeStats(operation, volume) && (volume.used_bytes !== null || volume.verified) && <Caption1>
          {volume.used_bytes !== null && <>{`${t("shrinkStorageUsed")} ${formatBytesAsGiB(volume.used_bytes)} GiB`} · </>}
          <Badge appearance="tint" color={volume.verified ? "success" : "informative"}>
            {t(volume.verified ? "shrinkVolumeVerified" : "shrinkVolumeNotVerified")}
          </Badge>
        </Caption1>}
      </div>)}
    </div>}
    {operation?.error && operation.phase !== "reclaimed" && <Text role="alert">
      {operation.phase === "completed" && operation.reclaimable && <>{t("shrinkReclaimFailed")} </>}
      {cutoverError ? t(cutoverError) : operation.error}
      {cutoverError && operation.phase === "failed" && operation.sources_retained && <> {t("workspaceStorageSourcesRetained")}</>}
      {cutoverError && canEditFailedRequest && eligible && !changeDisabled && <> {t("workspaceMoveCutoverRetry", { action: t("workspaceEditFailedStorageRequest") })}</>}
    </Text>}
    {!capacityOnly && <>
    {recovery && operation && <div className={styles.formActions}>
      <Button appearance="primary" disabled={movePauseDisabled} onClick={() => void perform(async () => {
        setOperation(await api.recoverStorageMove(workspace.id, operation.id, false));
      })}>{t(recovery.recoveryOnly ? "workspaceStorageContinueRecovery" : "workspaceMoveContinue")}</Button>
      {recovery.canRollback && <Button appearance="subtle" disabled={movePauseDisabled}
        onClick={() => setRollbackId(operation.id)}>{t("workspaceMoveRollback")}</Button>}
    </div>}
    {recovery && !recovery.recoveryOnly && operation?.switched && <Caption1>{t("workspaceMoveSwitchedContinueHint")}</Caption1>}
    {canEditFailedRequest && <Button appearance="subtle" disabled={busy}
      onClick={() => editFailedRequest(operation)}>{t("workspaceEditFailedStorageRequest")}</Button>}
    {mayResume && operation && <Button disabled={busy} onClick={() => void perform(async () => {
      setOperation(await api.retryStorageShrinkResume(workspace.id, operation.id));
    })}>{t("workspaceStorageContinueRecovery")}</Button>}
    {!move && operation?.phase === "completed" && operation.sources_retained && <Caption1>
      {t(mayReclaim ? "shrinkStorageRetained" : "workspaceStorageSourcesRetained")}
    </Caption1>}
    {mayReclaim && <Button appearance="subtle" disabled={busy} onClick={() => setConfirmReclaim(true)}>{t("shrinkStorageReclaim")}</Button>}
    </>}
    {growth && <Text role={growth.status === "failed" ? "alert" : "status"}>{growthActive
      ? t("storageGrowthPending", { disk: growthDisk, requested: growth.requested_gib })
      : growth.status === "completed" ? t("storageGrowthCompleted", { disk: growthDisk, requested: growth.requested_gib })
      : t("storageGrowthFailed")}</Text>}
    {loadingIssue && <div>{t("workspaceStorageOperationUnavailable")}{" "}
      <Button appearance="subtle" size="small" onClick={() => setReadVersion((version) => version + 1)}>{t("retry")}</Button></div>}
    {error && <Text role="alert">{error}</Text>}
    {notice && <Text role="status">{notice}</Text>}
    {mayReclaim && operation && <ConfirmDialog open={confirmReclaim} title={t("shrinkStorageReclaim")}
      description={t("shrinkStorageReclaimWarning")} confirmLabel={t("shrinkStorageReclaimConfirm")}
      cancelLabel={t("cancel")} busy={writing} danger onClose={() => setConfirmReclaim(false)}
      onConfirm={() => void perform(async () => {
        setOperation(await api.confirmStorageShrinkReclaim(workspace.id, operation.id));
        setConfirmReclaim(false);
      })} />}
    {recovery?.canRollback && operation && <ConfirmDialog open={rollbackId === operation.id} title={t("workspaceMoveRollback")}
      description={t("workspaceMoveRollbackWarning")} confirmLabel={t("workspaceMoveRollbackConfirm")}
      cancelLabel={t("cancel")} busy={writing} danger onClose={() => setRollbackId(null)}
      onConfirm={() => void perform(async () => {
        setOperation(await api.recoverStorageMove(workspace.id, operation.id, true));
        setRollbackId(null);
      })} />}
  </section>;
}
