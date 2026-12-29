import { Badge, Caption1, Text } from "@fluentui/react-components";
import { Fragment } from "react";
import { useI18n } from "../i18n";
import { formatBytes } from "../shared/StorageMeter";
import type { WorkspaceStorageMoveStatus } from "../types";
import { moveProgressSegments, workspaceMovePhaseLabelKey } from "./moveProgressPresentation";
import { useWorkspaceStyles } from "./workspaceStyles";

export function WorkspaceMoveProgress({ move, ready, sourceReady, expandable }: {
  move: WorkspaceStorageMoveStatus;
  ready: boolean;
  sourceReady?: boolean;
  expandable?: boolean;
}) {
  const { locale, t } = useI18n();
  const styles = useWorkspaceStyles();
  const paused = move.paused === true;
  const pauseLabel = move.phase === "rolling_back" ? "workspaceRollbackPaused" : "workspaceMovePaused";
  const status = <Badge
    appearance="tint"
    color={paused || move.phase === "failed" ? "danger" : move.phase === "completed" ? "success" : "informative"}
  >{t(paused ? pauseLabel : workspaceMovePhaseLabelKey(move))}
    {paused && expandable && <> · {t("editParameters")} → {t("workspaceStorageSettings")}</>}
  </Badge>;
  const destination = t("workspaceMoveToNode", { node: move.target_node });
  const progress = move.progress;
  const segments = progress
    ? moveProgressSegments(progress, Math.floor(Date.now() / 1000), locale, formatBytes)
    : [];
  const detail = <div className={styles.moveProgressDetails}>
    {ready && <Text>{t(sourceReady ? "workspaceMoveSourceAvailable" : "workspaceMoveAvailable")}</Text>}
    {progress && <Caption1>
      {segments.map((segment, index) => <Fragment key={segment.key}>
        {index > 0 && " · "}{t(segment.key, segment.values)}
      </Fragment>)}
      {segments.length > 0 && " · "}<time dateTime={new Date(progress.observed_at * 1000).toISOString()}>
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
