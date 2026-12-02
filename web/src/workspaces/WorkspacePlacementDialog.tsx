import { useState } from "react";
import {
  Button,
  Dialog,
  DialogActions,
  DialogBody,
  DialogContent,
  DialogSurface,
  DialogTitle,
  Text,
} from "@fluentui/react-components";
import { DismissRegular } from "@fluentui/react-icons";

import { useI18n } from "../i18n";
import { nodePoolDisplayName } from "../forms/NodePoolPicker";
import { WorkspaceLocationPicker, type NodePoolCatalogStatus } from "../forms/WorkspaceLocationPicker";
import type { AvailableNodePool, WorkspaceLocationChoice, WorkspacePlacement, WorkspaceResponse } from "../types";
import { useWorkspaceStyles } from "./workspaceStyles";

interface Props {
  item: WorkspaceResponse | null;
  templatePlacement?: WorkspacePlacement;
  nodePools: AvailableNodePool[];
  nodePoolsStatus: NodePoolCatalogStatus;
  onNodePoolsRetry: () => void;
  busy: boolean;
  onClose: () => void;
  onConfirm: (location: WorkspaceLocationChoice) => void;
}

/** Lets an administrator change where a stopped workspace is allowed to start. */
export function WorkspacePlacementDialog({ item, templatePlacement, nodePools, nodePoolsStatus, onNodePoolsRetry, busy, onClose, onConfirm }: Props) {
  const { t } = useI18n();
  const styles = useWorkspaceStyles();
  const workspace = item?.workspace;
  const [draft, setDraft] = useState<WorkspaceLocationChoice>();
  if (!workspace) return null;
  const placement = templatePlacement ?? workspace.placement;
  const automaticExcludedHosts = new Set(workspace.automatic_excluded_hosts);
  const workspacePools = nodePools.map((pool) => {
    const nodes = pool.nodes.map((node) => ({ ...node, manual_only: automaticExcludedHosts.has(node.name) }));
    return { ...pool, nodes, selectable: nodes.length ? nodes.some((node) => !node.manual_only) : pool.selectable };
  });
  const currentNodeName = workspace.node_name ?? undefined;
  const selected = draft ?? (workspace.node_pool === placement.default_node_pool && !currentNodeName
    ? {}
    : { node_pool: workspace.node_pool, node_name: currentNodeName });
  const currentPool = nodePoolDisplayName(nodePools, workspace.node_pool);
  const currentLocation = workspace.node_name ? `${workspace.node_name} · ${currentPool}` : currentPool;
  const unchanged = (selected.node_pool ?? placement.default_node_pool) === workspace.node_pool
    && selected.node_name === currentNodeName;

  return (
    <Dialog open onOpenChange={(_, data) => { if (!data.open && !busy) onClose(); }}>
      <DialogSurface className={styles.dialogSurface}>
        <DialogBody>
          <DialogTitle action={<Button appearance="subtle" icon={<DismissRegular />} aria-label={t("cancel")} disabled={busy} onClick={onClose} />}>
            {t("changeLocationTitle")}
          </DialogTitle>
          <DialogContent className={styles.dialogBody}>
            <Text as="p">{t("changeLocationHelp")}</Text>
            <dl className={styles.dialogFacts}>
              <div className={styles.dialogFact}>
                <Text weight="semibold">{t("workspaces")}</Text>
                <Text>{workspace.name}</Text>
              </div>
              <div className={styles.dialogFact}>
                <Text weight="semibold">{t("workspaceCurrentRunLocation")}</Text>
                <Text>{currentLocation}</Text>
              </div>
            </dl>
            <WorkspaceLocationPicker pools={workspacePools} status={nodePoolsStatus} placement={placement}
              value={selected} disabled={busy} onChange={setDraft} onRetry={onNodePoolsRetry} />
          </DialogContent>
          <DialogActions className={styles.dialogActions}>
            <Button appearance="secondary" disabled={busy} onClick={onClose}>{t("cancel")}</Button>
            <Button appearance="primary" disabled={busy || unchanged} onClick={() => onConfirm(selected)}>
              {busy ? t("saving") : t("saveLocation")}
            </Button>
          </DialogActions>
        </DialogBody>
      </DialogSurface>
    </Dialog>
  );
}
