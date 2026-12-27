import { useEffect, useMemo, useRef, useState } from "react";
import {
  Combobox,
  Field,
  MessageBar,
  MessageBarBody,
  Option,
  Spinner,
  makeStyles,
  tokens,
} from "@fluentui/react-components";

import { useI18n } from "../i18n";
import type { WorkspaceResponse } from "../types";
import { filterWorkspaces, mergeWorkspaces, shouldClearWorkspaceDraft } from "./pickerModel";

interface Props {
  items: WorkspaceResponse[];
  loadItems?: (query: string) => Promise<WorkspaceResponse[]>;
  selectedId: string;
  onChange: (id: string) => void;
}

const useStyles = makeStyles({
  field: {
    width: "100%",
    maxWidth: "42rem",
  },
  combobox: {
    width: "100%",
  },
  option: {
    display: "grid",
    gap: tokens.spacingVerticalXXS,
  },
  optionMeta: {
    color: tokens.colorNeutralForeground2,
    fontSize: tokens.fontSizeBase200,
  },
  status: {
    marginTop: tokens.spacingVerticalXS,
  },
});

export function WorkspaceCombobox({ items, loadItems, selectedId, onChange }: Props) {
  const { t } = useI18n();
  const styles = useStyles();
  const requestIdRef = useRef(0);
  const knownSelectedRef = useRef<WorkspaceResponse | null>(null);
  const [remoteItems, setRemoteItems] = useState<WorkspaceResponse[]>([]);
  // Search text is not a selection. Closing an unfinished search reveals the committed label.
  const [query, setQuery] = useState<string | null>(null);
  const [open, setOpen] = useState(false);
  const [loading, setLoading] = useState(false);
  const [loadError, setLoadError] = useState(false);

  const sourceItems = useMemo(() => {
    const selected = knownSelectedRef.current?.workspace.id === selectedId
      ? knownSelectedRef.current
      : undefined;
    return mergeWorkspaces(items, remoteItems, selected ? [selected] : []);
  }, [items, remoteItems, selectedId]);
  const selected = sourceItems.find((item) => item.workspace.id === selectedId);
  const selectedLabel = selected ? workspaceLabel(selected) : "";
  const matches = useMemo(
    () => filterWorkspaces(sourceItems, query ?? "").slice(0, 30),
    [sourceItems, query],
  );

  useEffect(() => {
    knownSelectedRef.current = selected ?? null;
  }, [selected]);

  useEffect(() => {
    if (!open || !loadItems) return;
    const requestId = ++requestIdRef.current;
    let cancelled = false;
    const timer = window.setTimeout(() => {
      setLoading(true);
      setLoadError(false);
      loadItems(query?.trim() ?? "")
        .then((next) => {
          if (cancelled || requestIdRef.current !== requestId) return;
          setRemoteItems(next);
          setLoading(false);
        })
        .catch(() => {
          if (cancelled || requestIdRef.current !== requestId) return;
          setLoading(false);
          setLoadError(true);
        });
    }, 180);
    return () => {
      cancelled = true;
      window.clearTimeout(timer);
    };
  }, [loadItems, open, query]);

  function choose(item: WorkspaceResponse) {
    knownSelectedRef.current = item;
    setQuery(null);
    setOpen(false);
    onChange(item.workspace.id);
  }

  function clear() {
    knownSelectedRef.current = null;
    setQuery(null);
    setRemoteItems([]);
    setOpen(false);
    onChange("");
  }

  return (
    <Field className={styles.field} label={query !== null && selectedLabel ? `${t("workspaces")}: ${selectedLabel}` : t("workspaces")} hint={t("workspaceAutocomplete")}>
      <Combobox
        className={styles.combobox}
        freeform
        clearable
        open={open}
        value={query ?? selectedLabel}
        placeholder={t("workspaceAutocomplete")}
        onOpenChange={(event, data) => {
          setOpen(data.open);
          if (!data.open) {
            if (event.type === "blur" && query !== null && shouldClearWorkspaceDraft(query)) clear();
            else setQuery(null);
          }
        }}
        onChange={(event) => {
          setQuery(event.currentTarget.value);
          setOpen(true);
        }}
        onOptionSelect={(event, data) => {
          if (!data.optionValue) {
            // Fluent also reports an empty selection while typing an unmatched
            // search. Only the explicit clear control changes the target here.
            if (!(event.target instanceof HTMLInputElement)) clear();
            return;
          }
          const item = sourceItems.find((candidate) => candidate.workspace.id === data.optionValue);
          if (item) choose(item);
        }}
        selectedOptions={selectedId ? [selectedId] : []}
        aria-label={t("workspaceAutocomplete")}
      >
        {matches.map((item) => (
          <Option key={item.workspace.id} value={item.workspace.id} text={workspaceLabel(item)}>
            <span className={styles.option}>
              <span>{item.workspace.name}</span>
              <span className={styles.optionMeta}>{item.workspace.short_id} · {item.workspace.workspace_user}</span>
            </span>
          </Option>
        ))}
      </Combobox>
      {loading && <Spinner className={styles.status} size="tiny" label={t("loadingWorkspaces")} />}
      {loadError && <MessageBar className={styles.status} intent="error"><MessageBarBody>{t("workspaceSearchError")}</MessageBarBody></MessageBar>}
      {!loading && !loadError && open && query !== null && matches.length === 0 && <MessageBar className={styles.status} intent="info"><MessageBarBody>{t("noMatchingWorkspaces")}</MessageBarBody></MessageBar>}
    </Field>
  );
}

function workspaceLabel(item: WorkspaceResponse) {
  return `${item.workspace.name} · ${item.workspace.short_id}`;
}
