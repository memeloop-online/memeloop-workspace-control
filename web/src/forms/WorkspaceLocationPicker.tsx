import { useRef, useState } from "react";
import { Button, Field, InfoLabel, Input, Popover, PopoverSurface, PopoverTrigger, Tree, TreeItem, TreeItemLayout, makeStyles, tokens, type TreeItemValue } from "@fluentui/react-components";
import { CheckmarkRegular, ChevronDownRegular, SearchRegular } from "@fluentui/react-icons";
import { useI18n } from "../i18n";
import type { AvailableNodePool, WorkspaceLocationChoice, WorkspacePlacement } from "../types";
import { nodePoolDisplayName } from "./NodePoolPicker";

const useStyles = makeStyles({
  trigger: { minWidth: 0, width: "100%", justifyContent: "space-between" },
  surface: { padding: tokens.spacingHorizontalS },
  search: { width: "100%", marginBottom: tokens.spacingVerticalXS },
  tree: { maxHeight: "min(20rem, 45vh)", overflowY: "auto" },
  empty: { padding: tokens.spacingHorizontalS, color: tokens.colorNeutralForeground2 },
  status: { display: "flex", alignItems: "center", flexWrap: "wrap", columnGap: tokens.spacingHorizontalS, color: tokens.colorNeutralForeground2, fontSize: tokens.fontSizeBase200 },
});

export type NodePoolCatalogStatus = "loading" | "ready" | "failed";

function nodeLabel(host: string, pool: string, standalone: boolean) {
  return standalone && host.toLowerCase() === pool.toLowerCase() ? host : `${host} · ${pool}`;
}

interface Props {
  pools: AvailableNodePool[];
  status: NodePoolCatalogStatus;
  placement: WorkspacePlacement;
  value: WorkspaceLocationChoice;
  onChange: (value: WorkspaceLocationChoice) => void;
  onRetry: () => void;
  disabled?: boolean;
  nodesOnly?: boolean;
  flattenSingleManual?: boolean;
}

export function WorkspaceLocationPicker({ pools, status, placement, value, onChange, onRetry, disabled, nodesOnly, flattenSingleManual }: Props) {
  const { t } = useI18n();
  const styles = useStyles();
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState("");
  const [expanded, setExpanded] = useState<Iterable<TreeItemValue>>(() => value.node_name && value.node_pool ? [value.node_pool] : []);
  const [searchExpanded, setSearchExpanded] = useState<Iterable<TreeItemValue>>();
  const trigger = useRef<HTMLButtonElement>(null);
  const tree = useRef<HTMLDivElement>(null);
  const needle = query.trim().toLowerCase();
  const matches = (name: string) => name.toLowerCase().includes(needle);
  const allowed = placement.allowed_node_pools;
  const locations = allowed.flatMap((name) => {
    const pool = pools.find((item) => item.name === name);
    if (pool) return [pool];
    return status === "ready" ? [] : [{ name, display_name: name, selectable: true, nodes: [] }];
  });
  const defaultPool = locations.find((pool) => pool.name === placement.default_node_pool);
  const label = t("workspaceRunLocation");
  const auto = t("workspaceRunLocationTemplateDefault");
  const poolLabel = value.node_pool ? nodePoolDisplayName(pools, value.node_pool) : auto;
  const standalone = (pool: AvailableNodePool) => flattenSingleManual && !pool.selectable && pool.nodes.length === 1;
  const selectedLabel = value.node_name
    ? nodeLabel(value.node_name, poolLabel, locations.some((pool) => pool.name === value.node_pool && standalone(pool)))
    : poolLabel;
  const visible = locations.flatMap((pool) => {
    const poolMatches = matches(pool.display_name) || matches(pool.name);
    const nodes = poolMatches ? pool.nodes : pool.nodes.filter((node) => matches(node.name));
    return (!nodesOnly && pool.selectable && poolMatches) || nodes.length ? [{ pool, nodes }] : [];
  });
  const showAuto = !nodesOnly && (!needle || matches(auto) || (defaultPool && (matches(defaultPool.name) || matches(defaultPool.display_name))));
  const statusText = status === "loading" ? t("loading") : status === "failed" ? t("workspaceRunLocationCatalogFailed")
    : !nodesOnly && !value.node_pool && !defaultPool?.selectable ? t("workspaceRunLocationDefaultUnavailable") : undefined;

  function choose(choice: WorkspaceLocationChoice) {
    onChange(choice);
    const pool = choice.node_pool;
    if (pool && choice.node_name) setExpanded((current) => new Set([...current, pool]));
    setOpen(false);
    setQuery("");
    trigger.current?.focus();
  }

  function nodeItem(pool: AvailableNodePool, node: AvailableNodePool["nodes"][number]) {
    const pinned = value.node_pool === pool.name && value.node_name === node.name;
    const flat = standalone(pool);
    const name = flat ? nodeLabel(node.name, pool.display_name, flat) : node.name;
    return <TreeItem key={flat ? pool.name : node.name} itemType="leaf" aria-selected={pinned}
      onClick={() => choose({ node_pool: pool.name, node_name: node.name })}>
      <TreeItemLayout iconAfter={pinned ? <CheckmarkRegular aria-hidden="true" /> : undefined}>
        {node.manual_only ? t("workspaceRunLocationManualNode", { name }) : name}
      </TreeItemLayout>
    </TreeItem>;
  }

  return <Field label={<InfoLabel info={t(nodesOnly ? "workspaceRunLocationMoveHelp" : "workspaceRunLocationHelp")}>{label}</InfoLabel>}>
    <Popover
      inline
      open={open}
      positioning={{ position: "below", align: "start", matchTargetSize: "width", strategy: "fixed" }}
      onOpenChange={(_, data) => {
        setOpen(data.open);
        if (!data.open) setQuery("");
      }}
    >
      <PopoverTrigger disableButtonEnhancement>
        <Button ref={trigger} type="button" className={styles.trigger} disabled={disabled}
          aria-label={`${label}: ${selectedLabel}`} aria-haspopup="dialog" iconPosition="after" icon={<ChevronDownRegular />}>
          {selectedLabel}
        </Button>
      </PopoverTrigger>
      <PopoverSurface className={styles.surface} role="dialog" aria-label={label} onKeyDown={(event) => {
        if (event.key === "Escape") {
          event.stopPropagation();
          trigger.current?.focus();
        }
      }}>
        <Input type="search" className={styles.search} value={query} aria-label={t("workspaceRunLocationSearch")}
          placeholder={t("workspaceRunLocationSearch")} contentBefore={<SearchRegular aria-hidden="true" />}
          onChange={(_, data) => { setQuery(data.value); setSearchExpanded(undefined); }}
          onKeyDown={(event) => {
            if (event.key === "Enter") event.preventDefault();
            if (event.key === "ArrowDown") {
              event.preventDefault();
              tree.current?.querySelector<HTMLElement>('[role="treeitem"]')?.focus();
            }
          }} />
        {!showAuto && visible.length === 0 ? <div className={styles.empty} role="status">{t("workspaceRunLocationNoMatch")}</div> : (
          <Tree ref={tree} className={styles.tree} aria-label={label}
            openItems={needle ? searchExpanded ?? visible.map(({ pool }) => pool.name) : expanded}
            onOpenChange={(_, data) => (needle ? setSearchExpanded : setExpanded)(data.openItems)}>
            {showAuto && <TreeItem itemType="leaf" aria-selected={!value.node_pool} onClick={() => choose({})}>
              <TreeItemLayout iconAfter={!value.node_pool ? <CheckmarkRegular aria-hidden="true" /> : undefined}>{auto}</TreeItemLayout>
            </TreeItem>}
            {visible.map(({ pool, nodes }) => {
              if (standalone(pool)) return nodeItem(pool, pool.nodes[0]);
              const selectable = !nodesOnly && pool.selectable;
              const selected = selectable && value.node_pool === pool.name && !value.node_name;
              return <TreeItem key={pool.name} value={pool.name} itemType={nodes.length ? "branch" : "leaf"} aria-label={pool.display_name}
                aria-selected={selectable ? selected : undefined}
                onClick={selectable ? (event) => { event.preventDefault(); choose({ node_pool: pool.name }); } : undefined}>
                <TreeItemLayout iconAfter={selected ? <CheckmarkRegular aria-hidden="true" /> : undefined}>{pool.display_name}</TreeItemLayout>
                {nodes.length > 0 && <Tree>{nodes.map((node) => nodeItem(pool, node))}</Tree>}
              </TreeItem>;
            })}
          </Tree>
        )}
      </PopoverSurface>
    </Popover>
    {statusText && <div className={styles.status} role="status">
      <span>{statusText}</span>
      {status === "failed" && <Button type="button" size="small" appearance="subtle" disabled={disabled} onClick={onRetry}>{t("retry")}</Button>}
    </div>}
  </Field>;
}
