import { useState } from "react";
import { Button, Combobox, Field, InfoLabel, Option, OptionGroup, makeStyles, tokens } from "@fluentui/react-components";
import { useI18n } from "../i18n";
import type { AvailableNodePool, WorkspaceLocationChoice, WorkspacePlacement } from "../types";
import { nodePoolDisplayName } from "./NodePoolPicker";

const useStyles = makeStyles({
  combobox: { minWidth: 0, width: "100%" },
  node: { paddingInlineStart: tokens.spacingHorizontalL },
  status: { display: "flex", alignItems: "center", flexWrap: "wrap", columnGap: tokens.spacingHorizontalS, color: tokens.colorNeutralForeground2, fontSize: tokens.fontSizeBase200 },
});

export type NodePoolCatalogStatus = "loading" | "ready" | "failed";

interface Props {
  pools: AvailableNodePool[];
  status: NodePoolCatalogStatus;
  placement: WorkspacePlacement;
  value: WorkspaceLocationChoice;
  onChange: (value: WorkspaceLocationChoice) => void;
  onRetry: () => void;
  disabled?: boolean;
}

export function WorkspaceLocationPicker({ pools, status, placement, value, onChange, onRetry, disabled }: Props) {
  const { t } = useI18n();
  const styles = useStyles();
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState<string | null>(null);
  const needle = query?.trim().toLowerCase() ?? "";
  const matches = (name: string) => name.toLowerCase().includes(needle);
  const allowed = placement.allowed_node_pools;
  const locations = allowed.flatMap((name) => {
    const pool = pools.find((item) => item.name === name);
    if (pool) return [pool];
    return status === "ready" ? [] : [{ name, display_name: name, selectable: true, nodes: [] }];
  });
  const defaultPool = locations.find((pool) => pool.name === placement.default_node_pool);
  const auto = t("workspaceRunLocationTemplateDefault");
  const poolLabel = value.node_pool ? nodePoolDisplayName(pools, value.node_pool) : auto;
  const selectedLabel = value.node_name ? `${value.node_name} · ${poolLabel}` : poolLabel;
  const selectedKey = value.node_pool ? value.node_name ? `node:${value.node_pool}:${value.node_name}` : `pool:${value.node_pool}` : "auto";
  const options = new Map<string, WorkspaceLocationChoice>([["auto", {}]]);
  const visible = locations.flatMap((pool) => {
    const showPool = matches(pool.display_name) || matches(pool.name);
    const nodes = showPool ? pool.nodes : pool.nodes.filter((node) => matches(node.name));
    if (!(pool.selectable && showPool) && nodes.length === 0) return [];
    const poolKey = `pool:${pool.name}`;
    if (pool.selectable && showPool) options.set(poolKey, { node_pool: pool.name });
    for (const node of nodes) options.set(`node:${pool.name}:${node.name}`, { node_pool: pool.name, node_name: node.name });
    return [{ pool, poolKey, showPool, nodes }];
  });
  const showAuto = !needle || matches(auto) || (defaultPool && (matches(defaultPool.name) || matches(defaultPool.display_name)));
  const statusText = status === "loading" ? t("loading") : status === "failed" ? t("workspaceRunLocationCatalogFailed")
    : !value.node_pool && !defaultPool?.selectable ? t("workspaceRunLocationDefaultUnavailable") : undefined;

  return <Field label={<InfoLabel info={t("workspaceRunLocationHelp")}>{t("workspaceRunLocation")}</InfoLabel>} hint={t("workspaceRunLocationSearch")}>
    <Combobox
      aria-label={t("workspaceRunLocation")}
      className={styles.combobox}
      disabled={disabled}
      inlinePopup
      open={open}
      value={query ?? selectedLabel}
      placeholder={selectedLabel}
      selectedOptions={[selectedKey]}
      onChange={(event) => { setQuery(event.currentTarget.value); setOpen(true); }}
      onOpenChange={(_, data) => {
        setOpen(data.open);
        setQuery((current) => data.open ? current ?? "" : null);
      }}
      onOptionSelect={(_, { optionValue }) => {
        if (optionValue === undefined) return;
        const choice = options.get(optionValue);
        if (choice) onChange(choice);
        setQuery(null);
      }}
    >
      {showAuto && <Option value="auto">{auto}</Option>}
      {visible.map(({ pool, poolKey, showPool, nodes }) => pool.nodes.length ? (
        <OptionGroup key={pool.name} label={pool.display_name}>
          {pool.selectable && showPool && <Option value={poolKey}>{t("workspaceRunLocationAnyNode")}</Option>}
          {nodes.map((node) => <Option key={node.name} className={styles.node} value={`node:${pool.name}:${node.name}`}>
            {node.manual_only ? t("workspaceRunLocationManualNode", { name: node.name }) : node.name}
          </Option>)}
        </OptionGroup>
      ) : <Option key={pool.name} value={poolKey}>{pool.display_name}</Option>)}
      {!showAuto && visible.length === 0 && <Option disabled value="no-match">{t("workspaceRunLocationNoMatch")}</Option>}
    </Combobox>
    {statusText && <div className={styles.status} role="status">
      <span>{statusText}</span>
      {status === "failed" && <Button type="button" size="small" appearance="subtle" disabled={disabled} onClick={onRetry}>{t("retry")}</Button>}
    </div>}
  </Field>;
}
