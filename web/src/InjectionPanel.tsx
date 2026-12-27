import { useCallback, useEffect, useImperativeHandle, useLayoutEffect, useMemo, useRef, useState, type RefObject } from "react";
import {
  Badge,
  Button,
  Card,
  CardHeader,
  Divider,
  Tab,
  TabList,
  Text,
  makeStyles,
  tokens,
} from "@fluentui/react-components";
import { EyeRegular } from "@fluentui/react-icons";

import type { ApiClient } from "./api";
import { ConfirmDialog } from "./components/ConfirmDialog";
import { Page } from "./design-system/Page";
import { WorkspaceCombobox } from "./forms/WorkspaceCombobox";
import { useI18n } from "./i18n";
import { canManageOrganization as mayManageOrganization } from "./permissions";
import { CredentialScopeTabs } from "./shared";
import type {
  InjectionScope,
  Principal,
  ResolvedInjection,
  StoredInjection,
  WorkspaceResponse,
  WorkspaceTemplate,
} from "./types";
import { InjectionEditorForm } from "./injections/InjectionEditorForm";
import { InjectionList } from "./injections/InjectionList";
import {
  draftFromStored,
  emptyInjectionDraft,
  hasSubstantiveInjectionChanges,
  injectionDraftForSave,
} from "./injections/editorModel";
import type { InjectionEditorDraft } from "./injections/editorModel";

interface Props {
  api: ApiClient;
  principal: Principal;
  organizationId: string;
  workspaces: WorkspaceResponse[];
  onError: (message: string) => void;
}

const useStyles = makeStyles({
  controls: {
    display: "grid",
    gap: tokens.spacingVerticalS,
    justifyItems: "start",
  },
  workspace: {
    width: "100%",
  },
  mobileTabs: {
    display: "none",
    [`@media (max-width: 760px)`]: {
      display: "flex",
      width: "100%",
    },
  },
  layout: {
    display: "grid",
    gridTemplateColumns: "minmax(17rem, 0.8fr) minmax(0, 1.4fr)",
    gap: tokens.spacingVerticalL,
    alignItems: "start",
    [`@media (max-width: 900px)`]: {
      gridTemplateColumns: "minmax(15rem, 0.9fr) minmax(0, 1.2fr)",
    },
    [`@media (max-width: 760px)`]: {
      display: "block",
    },
  },
  list: {
    minWidth: 0,
    [`@media (max-width: 760px)`]: {
      display: "block",
    },
  },
  editor: {
    minWidth: 0,
    [`@media (max-width: 760px)`]: {
      marginTop: tokens.spacingVerticalL,
    },
  },
  mobileHidden: {
    [`@media (max-width: 760px)`]: {
      display: "none",
    },
  },
  preview: {
    display: "grid",
    gap: tokens.spacingVerticalM,
  },
  previewGrid: {
    display: "grid",
    gridTemplateColumns: "repeat(auto-fit, minmax(14rem, 1fr))",
    gap: tokens.spacingVerticalS,
  },
  previewItem: {
    display: "grid",
    gap: tokens.spacingVerticalXXS,
    minWidth: 0,
    padding: tokens.spacingHorizontalM,
    borderRadius: tokens.borderRadiusMedium,
    backgroundColor: tokens.colorNeutralBackground2,
  },
  previewWrap: {
    overflowWrap: "anywhere",
  },
  previewMeta: {
    color: tokens.colorNeutralForeground2,
    fontSize: tokens.fontSizeBase200,
  },
});

export function InjectionPanel(props: Props) {
  return <OrganizationInjections key={props.organizationId} {...props} />;
}

function OrganizationInjections(props: Props) {
  const { t } = useI18n();
  const styles = useStyles();
  const canManageOrganization = mayManageOrganization(props.principal, props.organizationId, "manage_organization");
  const scopeValues: InjectionScope[] = [...(canManageOrganization ? ["organization" as const] : []), "user", "workspace"];
  const [scope, setScope] = useState<InjectionScope>("user");
  const [workspaceId, setWorkspaceId] = useState(() => props.workspaces.find((item) => !item.workspace.organization_id || item.workspace.organization_id === props.organizationId)?.workspace.id ?? "");
  const workspaceSelectionTouchedRef = useRef(false);
  const [templates, setTemplates] = useState<WorkspaceTemplate[]>([]);
  const [preview, setPreview] = useState<ResolvedInjection[] | null>(null);
  const [previewBusy, setPreviewBusy] = useState(false);
  const previewRequestRef = useRef(0);
  const previewDraftRef = useRef<InjectionEditorDraft>(null);

  const scopeId = scope === "organization" ? props.organizationId : scope === "user" ? props.principal.user_id : workspaceId;
  const workspaceItems = useMemo(
    () => props.workspaces.filter((item) => !item.workspace.organization_id || item.workspace.organization_id === props.organizationId),
    [props.workspaces, props.organizationId],
  );
  const searchWorkspaces = useCallback(
    (query: string) => props.api.workspacesPage(props.organizationId, { limit: 30, search: query.trim() || undefined }).then((page) => page.items),
    [props.api, props.organizationId],
  );

  // A different preview workspace need not be a different editing target.
  useLayoutEffect(() => {
    setPreview(null);
    setPreviewBusy(false);
    return () => { previewRequestRef.current += 1; };
  }, [scope, scopeId, workspaceId]);

  useEffect(() => {
    if (workspaceId || workspaceSelectionTouchedRef.current || workspaceItems.length === 0) return;
    setWorkspaceId(workspaceItems[0].workspace.id);
  }, [workspaceId, workspaceItems]);

  useEffect(() => {
    let active = true;
    props.api.templates(props.organizationId)
      .then((value) => { if (active) setTemplates(value); })
      .catch((error) => active && props.onError(message(error, t("operationFailed"))));
    return () => { active = false; };
  }, [props.api, props.organizationId, props.onError]);

  async function runPreview() {
    if (previewBusy) return;
    const requestId = ++previewRequestRef.current;
    setPreviewBusy(true);
    try {
      const draft = previewDraftRef.current;
      const inline = scope === "workspace" && draft?.key ? [injectionDraftForSave(draft)] : [];
      const resolved = await props.api.previewInjections({ organization_id: props.organizationId, user_id: props.principal.user_id, workspace_id: workspaceId || null, inline_workspace_injections: inline });
      if (previewRequestRef.current !== requestId) return;
      setPreview(resolved);
    } catch (error) {
      if (previewRequestRef.current === requestId) props.onError(message(error, t("operationFailed")));
    } finally {
      if (previewRequestRef.current === requestId) setPreviewBusy(false);
    }
  }

  return (
    <Page title={t("credentialsTitle")} actions={<Button type="button" appearance="secondary" icon={previewBusy ? undefined : <EyeRegular aria-hidden="true" />} disabled={!workspaceId || previewBusy} onClick={() => void runPreview()}>{previewBusy ? t("credentialsPreviewLoading") : t("credentialsPreview")}</Button>}>
      <div className={styles.controls}>
        <CredentialScopeTabs
          scopes={scopeValues}
          selected={scope}
          labels={{ organization: t("scopeOrganization"), user: t("scopeUser"), workspace: t("scopeWorkspace") }}
          ariaLabel={t("credentials")}
          onChange={setScope}
        />
        <div className={styles.workspace}><WorkspaceCombobox items={workspaceItems} loadItems={searchWorkspaces} selectedId={workspaceId} onChange={(id) => { workspaceSelectionTouchedRef.current = id === ""; setWorkspaceId(id); }} /></div>
      </div>
      <InjectionTarget key={`${scope}:${scopeId}`} api={props.api} scope={scope} scopeId={scopeId} templates={templates} onError={props.onError} draftRef={previewDraftRef} />
      {preview !== null && (
        <Card className={styles.preview} appearance="outline">
          <CardHeader header={<Text weight="semibold">{t("resolvedSources")}</Text>} description={<Badge appearance="tint">{preview.length}</Badge>} />
          <Divider />
          {preview.length === 0 ? <Text className={styles.previewMeta} role="status">{t("credentialsPreviewEmpty")}</Text> : <div className={styles.previewGrid}>
            {preview.map((item) => <div className={styles.previewItem} key={item.key}><Text className={styles.previewWrap} weight="semibold">{item.key}</Text><Text className={styles.previewMeta}>{item.source === "organization" ? t("fromOrganization") : item.source === "user" ? t("fromUser") : t("fromWorkspace")}</Text><Text className={`${styles.previewMeta} ${styles.previewWrap}`}>{item.target}{item.locked ? ` · ${t("lockedState")}` : ""}</Text></div>)}
          </div>}
        </Card>
      )}
    </Page>
  );
}

interface TargetProps {
  api: ApiClient;
  scope: InjectionScope;
  scopeId: string;
  templates: WorkspaceTemplate[];
  onError: (message: string) => void;
  draftRef: RefObject<InjectionEditorDraft | null>;
}

function InjectionTarget({ api, scope, scopeId, templates, onError: reportError, draftRef }: TargetProps) {
  const { t } = useI18n();
  const styles = useStyles();
  const activeRef = useRef(false);
  const injectionLoadRequestRef = useRef(0);
  const [items, setItems] = useState<StoredInjection[]>([]);
  const [draft, setDraft] = useState(emptyInjectionDraft);
  const [baselineDraft, setBaselineDraft] = useState(emptyInjectionDraft);
  const [selectedKey, setSelectedKey] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  const [search, setSearch] = useState("");
  const [mobilePane, setMobilePane] = useState<"list" | "editor">("list");
  const [confirmDelete, setConfirmDelete] = useState(false);

  useLayoutEffect(() => {
    activeRef.current = true;
    return () => { activeRef.current = false; };
  }, []);

  useImperativeHandle(draftRef, () => draft, [draft]);
  const onError = useCallback((text: string) => {
    if (activeRef.current) reportError(text);
  }, [reportError]);

  const load = useCallback(async () => {
    if (!scopeId || !activeRef.current) return;
    const requestId = ++injectionLoadRequestRef.current;
    try {
      const next = await api.injections(scope, scopeId);
      if (injectionLoadRequestRef.current === requestId) setItems(next);
    } catch (error) {
      if (injectionLoadRequestRef.current === requestId) onError(message(error, t("operationFailed")));
    }
  }, [api, onError, scope, scopeId, t]);

  useEffect(() => { void load(); }, [load]);

  function resetDraft() {
    const next = emptyInjectionDraft();
    setSelectedKey(null);
    setDraft(next);
    setBaselineDraft(next);
    setMobilePane("list");
  }

  async function selectItem(item: StoredInjection) {
    if (selectedKey === item.key) {
      resetDraft();
      return;
    }
    setSelectedKey(item.key);
    const selected = draftFromStored(item);
    setDraft(selected);
    setBaselineDraft(selected);
    setMobilePane("editor");
    if (item.sensitive || item.kind === "secret_file" || !scopeId) return;
    try {
      const value = await api.injectionValue(scope, scopeId, item.key);
      // Each selection gets a fresh value object. Only fill it while untouched;
      // unrelated field edits keep that object, typing or reselecting replaces it.
      setDraft((current) => current.value === selected.value
        ? { ...current, value, storedValueAvailable: true }
        : current);
      setBaselineDraft((current) => current === selected
        ? { ...current, value, storedValueAvailable: true }
        : current);
    } catch (error) {
      onError(message(error, t("operationFailed")));
    }
  }

  function startNew() {
    const next = emptyInjectionDraft();
    setSelectedKey(null);
    setDraft(next);
    setBaselineDraft(next);
    setMobilePane("editor");
  }

  async function save() {
    if (!scopeId || !hasSubstantiveInjectionChanges(draft, baselineDraft)) return;
    setSaving(true);
    try {
      const item = injectionDraftForSave(draft);
      await api.replaceInjection(scope, scopeId, { ...item, locked: scope === "organization" && draft.locked });
      if (draftRef.current === draft) resetDraft();
      await load();
    } catch (error) {
      onError(error instanceof Error && error.message === "invalid_file_mode" ? t("invalidFileMode") : message(error, t("operationFailed")));
    } finally {
      setSaving(false);
    }
  }

  async function remove() {
    if (!selectedKey || !scopeId) return;
    setSaving(true);
    try {
      await api.deleteInjection(scope, scopeId, selectedKey);
      resetDraft();
      setConfirmDelete(false);
      await load();
    } catch (error) {
      onError(message(error, t("operationFailed")));
    } finally {
      setSaving(false);
    }
  }

  return (
    <>
      <TabList className={styles.mobileTabs} selectedValue={mobilePane} onTabSelect={(_, data) => data.value === "editor" ? (selectedKey ? setMobilePane("editor") : startNew()) : setMobilePane("list")} aria-label={t("credentials")}>
        <Tab value="list">{t("mobileTabList")}</Tab>
        <Tab value="editor">{selectedKey ? t("mobileTabEdit") : t("mobileTabNew")}</Tab>
      </TabList>
      <div className={styles.layout}>
        <div className={`${styles.list} ${mobilePane === "editor" ? styles.mobileHidden : ""}`}>
          <InjectionList items={items} selectedKey={selectedKey} search={search} title={t("savedCredentials")} emptyLabel={t("noCredentials")} onSearchChange={setSearch} onSelect={selectItem} />
        </div>
        <Card className={`${styles.editor} ${mobilePane === "list" ? styles.mobileHidden : ""}`} appearance="outline">
          <InjectionEditorForm draft={draft} baseline={baselineDraft} update={setDraft} scope={scope} templates={templates} selectedKey={selectedKey} saving={saving} disabled={!scopeId} onReset={resetDraft} onSubmit={save} onDelete={() => setConfirmDelete(true)} />
        </Card>
      </div>
      <ConfirmDialog open={confirmDelete} title={t("delete")} description={t("deleteCredentialConfirm")} confirmLabel={t("delete")} cancelLabel={t("cancel")} busy={saving} danger details={selectedKey && <code>{selectedKey}</code>} onClose={() => setConfirmDelete(false)} onConfirm={() => void remove()} />
    </>
  );
}

function message(error: unknown, fallback: string) {
  return error instanceof Error ? error.message : fallback;
}
