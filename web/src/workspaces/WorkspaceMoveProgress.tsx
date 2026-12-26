import { Badge, Caption1, Text } from "@fluentui/react-components";
import { useI18n } from "../i18n";
import type { MessageKey } from "../i18n";
import { formatBytes } from "../shared/StorageMeter";
import type { StorageShrinkPhase, WorkspaceStorageMoveStatus } from "../types";
import { storageShrinkPhaseLabelKey } from "./storageShrink";
import { useWorkspaceStyles } from "./workspaceStyles";

export function workspaceMovePhaseLabelKey(move: WorkspaceStorageMoveStatus): MessageKey {
  if (move.phase === "queued" || move.phase === "copying") {
    switch (move.progress?.stage) {
      case "home": return "workspaceMoveCopyingHome";
      case "temporary": return "workspaceMoveCopyingTemporary";
      case "verifying": return "shrinkPhaseVerifying";
    }
  }
  const labels: Partial<Record<StorageShrinkPhase, MessageKey>> = {
    queued: "workspaceMovePreparing",
    copying: "workspaceMoveCopying",
    switching: "workspaceMoveSwitching",
    completed: "workspaceMoveCompleted",
    failed: "workspaceMoveFailed",
  };
  return labels[move.phase] ?? storageShrinkPhaseLabelKey(move.phase);
}

export function WorkspaceMoveProgress({ move, ready, sourceReady, expandable }: {
  move: WorkspaceStorageMoveStatus;
  ready: boolean;
  sourceReady?: boolean;
  expandable?: boolean;
}) {
  const { locale, t } = useI18n();
  const styles = useWorkspaceStyles();
  const paused = move.paused === true;
  const status = <Badge
    appearance="tint"
    color={paused || move.phase === "failed" ? "danger" : move.phase === "completed" ? "success" : "informative"}
  >{t(paused ? "workspaceMovePaused" : workspaceMovePhaseLabelKey(move))}</Badge>;
  const destination = t("workspaceMoveToNode", { node: move.target_node });
  const progress = move.progress;
  const detail = <div className={styles.moveProgressDetails}>
    {ready && <Text>{t(sourceReady ? "workspaceMoveSourceAvailable" : "workspaceMoveAvailable")}</Text>}
    {progress && <Caption1>
      {t("workspaceMoveTransferred", { size: formatBytes(progress.archive_bytes) })}
      {" · "}<time dateTime={new Date(progress.observed_at * 1000).toISOString()}>
        {t("workspaceMoveLastUpdate", { time: new Date(progress.observed_at * 1000).toLocaleString(locale) })}
      </time>
    </Caption1>}
  </div>;
  if (!expandable || !(ready || progress)) return <div className={styles.moveProgressDetails}>
    <div role="status"><Text>{destination}</Text>{" "}{status}</div>
    {detail}
  </div>;
  return <details className={styles.moveProgress}>
    <summary><Text>{destination}</Text>{" "}{status}</summary>
    {detail}
  </details>;
}
