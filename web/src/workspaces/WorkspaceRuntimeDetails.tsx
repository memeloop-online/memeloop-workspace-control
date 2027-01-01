import { Fragment, useMemo } from "react";
import { Badge, Caption1, Divider, Spinner, Text, Title3 } from "@fluentui/react-components";
import { useI18n } from "../i18n";
import type { Locale, MessageKey } from "../i18n";
import { formatBytes, ResourceMeter } from "../shared";
import type { WorkspaceResponse, WorkspaceRuntimeEvent, WorkspaceRuntimePod, WorkspaceRuntimeStatus, WorkspaceRuntimeView } from "../types";
import { aggregateRuntimeUsage, formatCpuMillis, formatMemoryMiB, parseCpuMillis, parseMemoryMiB, usagePercent } from "../workspaceMetrics";
import { containerNameLabelKey, containerStateLabelKey, formatDurationSeconds, startupStageLabelKey } from "../workspaceStartup";
import { eventPresentationKeys, eventSchedulingPresentationKeys } from "../workspaceEvents";
import { StorageMeter } from "./StorageMeter";
import { sharedHomeScratchClaim } from "./workspaceStorage";
import { useWorkspaceStyles } from "./workspaceStyles";

export function ResourceOverview({ item, runtime, locale }: { item: WorkspaceResponse; runtime?: WorkspaceRuntimeStatus; locale: Locale }) {
  const { t } = useI18n();
  const styles = useWorkspaceStyles();
  const { workspace } = item;
  const stopped = workspace.state === "stopped";
  const usage = useMemo(() => runtime && !stopped ? aggregateRuntimeUsage(runtime) : { cpuMillis: null, memoryMiB: null }, [stopped, runtime]);
  const { resources } = workspace;
  const cpuLimit = `${resources.cpu_millis}m`;
  const memoryLimit = formatMemoryMiB(resources.memory_mib);
  const configured = t("configuredAllocation");
  const sharedStorage = sharedHomeScratchClaim(workspace);
  const scratchReleased = stopped && !workspace.scratch_volume_binding;
  const configuredResource = (label: string, value: string, caption: string) => <div className={styles.meter}>
    <div className={styles.meterHeader}><Text>{label}</Text><Text className={styles.meterValue}>{value}</Text></div>
    <Caption1 className={styles.meterHint}>{caption}</Caption1>
  </div>;
  return <>
    {stopped ? <>
      {configuredResource("CPU", cpuLimit, configured)}
      {configuredResource(t("memory"), memoryLimit, configured)}
    </> : <>
      <ResourceMeter label="CPU" actual={formatCpuMillis(usage.cpuMillis)} requested={cpuLimit} percent={usagePercent(usage.cpuMillis, resources.cpu_millis)} unavailableLabel={t("metricsUnavailable")} usageOfLimitLabel={t("usageOfLimit")} />
      <ResourceMeter label={t("memory")} actual={formatMemoryMiB(usage.memoryMiB)} requested={memoryLimit} percent={usagePercent(usage.memoryMiB, resources.memory_mib)} unavailableLabel={t("metricsUnavailable")} usageOfLimitLabel={t("usageOfLimit")} />
    </>}
    {sharedStorage
      ? <StorageMeter label={t("workspaceStorage")} telemetry={runtime?.persistent_storage} configuredGiB={resources.disk_gib} locale={locale}
        configuredCaption={stopped ? t("usageRequested") : undefined} />
      : <>
        <StorageMeter label={t("persistentDisk")} telemetry={runtime?.persistent_storage} configuredGiB={resources.disk_gib} locale={locale}
          configuredCaption={stopped ? t("usageRequested") : undefined} />
        <StorageMeter label={t("temporaryStorage")} telemetry={scratchReleased ? undefined : runtime?.temporary_storage}
          configuredGiB={workspace.storage_policy.temporary_storage_gib} locale={locale}
          configuredCaption={scratchReleased ? t("temporaryStorageReleased") : stopped ? t("usageRequested") : undefined} />
      </>}
    {resources.gpu_count > 0 && configuredResource("GPU", `${resources.gpu_count} GPU`, stopped ? configured : `${configured} · ${t("gpuTelemetryUnavailable")}`)}
  </>;
}

export function RuntimeStatus({ id, runtime }: { id: string; runtime: WorkspaceRuntimeStatus }) {
  const { t } = useI18n();
  const styles = useWorkspaceStyles();
  return <section id={id} className={styles.statusPanel} aria-label={t("runtimeStatus")}><div className={styles.panelHeading}><Title3 as="h3">{t("containers")}</Title3><Caption1>{runtime.metrics_available ? t("usageAvailable") : t("metricsUnavailable")}</Caption1></div>{runtime.pods.length === 0 && runtime.metrics.length === 0 && <Text>{t("noRuntimeData")}</Text>}<div className={styles.podGrid}>{runtime.pods.map((pod) => <div className={styles.podRow} key={pod.name}><Text className={styles.code}>{pod.name}</Text><Text>{pod.phase ?? "unknown"}</Text><Badge appearance="tint" color={pod.ready ? "success" : "danger"}>{pod.ready ? t("ready") : t("notReady")}</Badge><Caption1>{pod.restarts} {t("restarts")}</Caption1></div>)}</div>{runtime.metrics.length > 0 && <Divider />}{runtime.metrics.length > 0 && <div className={styles.podGrid}>{runtime.metrics.map((metric) => <div className={styles.podRow} key={`${metric.pod}-${metric.container}`}><Text className={styles.code}>{metric.container}</Text><Text>CPU {formatCpuMillis(parseCpuMillis(metric.cpu))}</Text><Text>{t("memory")} {formatMemoryMiB(parseMemoryMiB(metric.memory))}</Text></div>)}</div>}</section>;
}

export function EventLog({ id, runtime, loading, locale }: { id: string; runtime?: WorkspaceRuntimeView; loading: boolean; locale: Locale }) {
  const { t } = useI18n();
  const styles = useWorkspaceStyles();
  const startupPods = runtime?.pods.filter((pod) => pod.startup || (pod.containers && pod.containers.length > 0));
  const events = runtime?.events;
  return <section id={id} className={styles.statusPanel} aria-label={t("eventLog")}>
    <Title3 as="h3">{t("eventLog")}</Title3>
    {startupPods?.map((pod) => <StartupSummary key={pod.name} pod={pod} />)}
    {events === undefined && loading && <Spinner size="tiny" label={t("loading")} />}
    {events?.length === 0 && <Text>{t("noEvents")}</Text>}
    {events && events.length > 0 && <div className={styles.eventList}>{events.map((event) => <EventEntry key={event.id} event={event} locale={locale} />)}</div>}
  </section>;
}

function EventEntry({ event, locale }: { event: WorkspaceRuntimeEvent; locale: Locale }) {
  const { t } = useI18n();
  const styles = useWorkspaceStyles();
  const blockerKeys = eventSchedulingPresentationKeys(event);
  const entries = blockerKeys.length > 0 ? blockerKeys : [eventPresentationKeys(event)];
  const details = event.details;
  const diagnostic = eventDiagnosticText(event, t);
  const showLast = event.last_observed_at && event.last_observed_at !== event.observed_at;
  return <article className={styles.event}>
    {entries.map((keys) => <Fragment key={keys.label}>
      <Text weight="semibold">{t(keys.label)}</Text>
      {!diagnostic && <Text>{t(keys.description)}</Text>}
    </Fragment>)}
    {diagnostic && <Text>{diagnostic}</Text>}
    <Caption1 className={styles.eventMeta}>
      {t("observedAt")} {formatTimestamp(event.observed_at, locale)}
      {showLast && <> · {t("eventLastObserved")} {formatTimestamp(event.last_observed_at ?? null, locale)}</>}
      {event.count !== null && <> · {t("eventCount")} {event.count}</>}
      {details.reason && <> · {t("eventReason")} <span className={styles.code}>{details.reason}</span></>}
    </Caption1>
    {(details.event_uid || details.pod_uid) && <details className={styles.eventMeta}>
      <summary>{t("eventDetails")}</summary>
      <Caption1>
        {details.event_uid && <>{t("eventUid")} <span className={styles.code}>{details.event_uid}</span></>}
        {details.event_uid && details.pod_uid && " · "}
        {details.pod_uid && <>{t("eventPodUid")} <span className={styles.code}>{details.pod_uid}</span></>}
      </Caption1>
    </details>}
  </article>;
}

function eventDiagnosticText(event: WorkspaceRuntimeEvent, t: ReturnType<typeof useI18n>["t"]): string | null {
  const diagnostic = event.details.diagnostic;
  if (!diagnostic) return null;
  if (diagnostic.kind === "container_local_ephemeral_limit") {
    const values = { container: diagnostic.container, limit: formatBytes(diagnostic.limit_bytes) };
    return event.details.reason === "Evicted" ? t("eventDiagnosticContainerLocalLimitEvicted", values) : t("eventDiagnosticContainerLocalLimit", values);
  }
  if (diagnostic.kind === "pod_local_ephemeral_limit") return t("eventDiagnosticPodLocalLimit", { limit: formatBytes(diagnostic.limit_bytes) });
  if (diagnostic.kind === "node_resource_pressure") {
    if (diagnostic.resource === "memory") return t("eventDiagnosticNodeMemoryPressure");
    if (diagnostic.resource === "pids") return t("eventDiagnosticNodePidPressure");
    return t("eventDiagnosticNodeEphemeralPressure");
  }
  return null;
}

function StartupSummary({ pod }: { pod: WorkspaceRuntimePod }) {
  const { t } = useI18n();
  const styles = useWorkspaceStyles();
  const startup = pod.startup;
  const containers = pod.containers ?? [];
  return <section className={styles.event} aria-label={`${t("startupTiming")} ${pod.name}`}>
    <div className={styles.panelHeading}>
      <Text weight="semibold">{t("startupTiming")} <span className={styles.code}>{pod.name}</span></Text>
      {startup?.total_seconds != null && <Badge appearance="tint" color="informative">{t("startupReadyIn")} {formatDurationSeconds(startup.total_seconds)}</Badge>}
    </div>
    {startup && startup.stages.length > 0 && <div className={styles.podGrid}>{startup.stages.map((stage, index) => {
      const labelKey = startupStageLabelKey(stage.name) ?? containerNameLabelKey(stage.name);
      return <div className={styles.podRow} key={`${stage.name}-${index}`}>
        <Text>{labelKey ? t(labelKey) : stage.name}</Text>
        <Caption1>{formatDurationSeconds(stage.duration_seconds)}</Caption1>
      </div>;
    })}</div>}
    {containers.length > 0 && <div className={styles.podGrid}>{containers.map((container) => {
      const nameKey = containerNameLabelKey(container.name);
      const stateKey = containerStateLabelKey(container.state);
      return <div className={styles.podRow} key={container.name}>
        <Text>{nameKey ? t(nameKey) : <span className={styles.code}>{container.name}</span>}</Text>
        <Text>{stateKey ? t(stateKey) : container.state}</Text>
        <Badge appearance="tint" color={container.ready ? "success" : "danger"}>{container.ready ? t("ready") : t("notReady")}</Badge>
        <Caption1>{container.restarts} {t("restarts")}{container.reason ? ` · ${container.reason}` : ""}{container.exit_code != null ? ` · ${t("exitCode")} ${container.exit_code}` : ""}</Caption1>
      </div>;
    })}</div>}
  </section>;
}

function formatTimestamp(value: string | null, locale: Locale): string {
  if (!value) return "—";
  const parsed = new Date(value);
  return Number.isNaN(parsed.valueOf()) ? value : parsed.toLocaleString(locale);
}
