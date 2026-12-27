import { StorageMeter as SharedStorageMeter } from "../shared";
import { useI18n } from "../i18n";
import type { Locale } from "../i18n";
import type { WorkspaceStorageTelemetry } from "../types";
import { storageCapacityReading } from "./workspaceStorage";

export { formatBytes } from "../shared";

interface Props {
  label: string;
  /** Storage telemetry can be available even when the workspace is stopped. */
  telemetry?: WorkspaceStorageTelemetry;
  /** Configured capacity from the workspace snapshot, shown when telemetry is absent. */
  configuredGiB: number;
  locale: Locale;
  configuredCaption?: string;
}

/** Product adapter for the shared storage meter. */
export function StorageMeter({ label, telemetry, configuredGiB, locale, configuredCaption }: Props) {
  const { t } = useI18n();
  const reading = storageCapacityReading(configuredGiB, telemetry);
  const capacityLabel = t(reading?.label ?? "usageRequested");
  return (
    <SharedStorageMeter
      label={label}
      telemetry={telemetry}
      configuredGiB={configuredGiB}
      locale={locale}
      configuredCaption={configuredCaption && reading ? capacityLabel : configuredCaption}
      labels={{
        telemetryStale: t("storageTelemetryStale"),
        telemetryDisabled: t("storageTelemetryDisabled"),
        telemetryAvailable: t("storageTelemetryAvailable"),
        telemetryUnavailable: t("storageTelemetryUnavailable"),
        pressureCritical: t("storagePressureCritical"),
        pressureWarning: t("storagePressureWarning"),
        observedAt: t("observedAt"),
        usageNotObserved: t("usageNotObserved"),
        storageUsage: t("storageUsage"),
        usageOfLimit: `${t("storageUsage")} / ${capacityLabel}`,
      }}
    />
  );
}
