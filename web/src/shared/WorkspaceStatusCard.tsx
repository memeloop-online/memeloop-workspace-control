import { Card, Title3 } from "@fluentui/react-components";
import type { ReactNode } from "react";

import type { WorkspaceState } from "../types";
import { WorkspaceStateBadge } from "./WorkspaceStateBadge";
import { useSharedStyles } from "./styles";

export interface WorkspaceStatusCardProps {
  title: string;
  state: WorkspaceState;
  /** Visible label per state; falls back to the raw state string when missing. */
  stateLabels: Partial<Record<WorkspaceState, string>>;
  statusBadge?: ReactNode;
  metadata?: ReactNode;
  /** Prominent finding rendered directly under the title row. */
  alert?: ReactNode;
  /** Product controls and expandable details rendered after the summary. */
  children?: ReactNode;
  titleId?: string;
  resources?: ReactNode;
}

/** Read-only workspace summary card: identity, state, metadata, and usage meters. */
export function WorkspaceStatusCard({ title, state, stateLabels, statusBadge, metadata, alert, children, titleId, resources }: WorkspaceStatusCardProps) {
  const styles = useSharedStyles();
  return (
    <Card className={styles.card} appearance="filled-alternative" role="article" aria-labelledby={titleId}>
      <div className={styles.cardHeader}>
        <div className={styles.cardTitle}>
          <Title3 as="h2" id={titleId} className={styles.titleText}>{title}</Title3>
        </div>
        {statusBadge ?? <WorkspaceStateBadge state={state} labels={stateLabels} />}
      </div>
      {alert}
      {metadata}
      {resources && <div className={styles.resourceGrid}>{resources}</div>}
      {children}
    </Card>
  );
}
