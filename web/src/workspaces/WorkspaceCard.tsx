import { useState } from "react";
import { Badge, Button, Spinner, Tooltip } from "@fluentui/react-components";
import { ArrowClockwiseRegular, ChevronDownRegular, ChevronUpRegular, DeleteRegular, DesktopRegular, EditRegular, PlayRegular, StopRegular, WindowConsoleRegular, WrenchRegular } from "@fluentui/react-icons";
import type { ApiClient } from "../api";
import { WorkspaceAlert, WorkspaceDiagnostics } from "../diagnostics/WorkspaceDiagnostics";
import { processInspectionAllowed } from "../diagnostics/findings";
import { messageFromError } from "../errors";
import { nodePoolDisplayName } from "../forms/NodePoolPicker";
import { useI18n } from "../i18n";
import { safeBootstrapUrl } from "../portMappings";
import { WorkspaceStatusCard } from "../shared";
import type { AvailableNodePool, WorkspaceResponse, WorkspaceRuntimeView } from "../types";
import { WorkspaceConnectionDialog } from "../WorkspaceConnectionDialog";
import { WorkspacePortMappings } from "../WorkspacePortMappings";
import { reserveWebShellWindow } from "../workspaceShell";
import { workspaceStateLabelKeys } from "../workspaceStateLabels";
import { workspaceMoveVisible } from "./moveProgressPresentation";
import { WorkspaceMoveProgress } from "./WorkspaceMoveProgress";
import { EventLog, ResourceOverview, RuntimeStatus } from "./WorkspaceRuntimeDetails";
import { workspaceCardState, type WorkspaceAction } from "./workspaceActions";
import { useWorkspaceStyles } from "./workspaceStyles";

type DetailView = "status" | "events" | "diagnostics";

interface Props {
  api: ApiClient;
  item: WorkspaceResponse;
  runtime?: WorkspaceRuntimeView;
  nodePools: AvailableNodePool[];
  onAction: (item: WorkspaceResponse, action: WorkspaceAction) => void;
  busyAction: WorkspaceAction | null;
  onOpenShell: (id: string) => Promise<void>;
  onRequestRuntime: (id: string) => Promise<void>;
  onEditSettings: () => void;
  onAdjustStorage?: () => void;
  onError: (message: string) => void;
  canConnect: boolean;
  canChangeState: boolean;
  canDelete: boolean;
  canEditWorkspace: boolean;
  templateName?: string;
}

export function WorkspaceCard({ api, item, runtime, nodePools, busyAction, onAction, onOpenShell, onRequestRuntime, onEditSettings, onAdjustStorage, onError, canConnect, canChangeState, canDelete, canEditWorkspace, templateName }: Props) {
  const { locale, t } = useI18n();
  const styles = useWorkspaceStyles();
  const [detailView, setDetailView] = useState<DetailView | null>(null);
  const [eventsLoading, setEventsLoading] = useState(false);
  const [openingDesktop, setOpeningDesktop] = useState(false);
  const workspace = item.workspace;
  const titleId = `workspace-${workspace.id}-title`;
  const statusId = `workspace-${workspace.id}-runtime-status`;
  const eventsId = `workspace-${workspace.id}-event-log`;
  const diagnosticsId = `workspace-${workspace.id}-diagnostics`;
  const toggleDetail = (view: DetailView) => {
    setDetailView((current) => current === view ? null : view);
    if (view === "diagnostics" && detailView !== view) void onRequestRuntime(workspace.id);
    if (view === "events" && detailView !== "events" && !eventsLoading) {
      setEventsLoading(true);
      void onRequestRuntime(workspace.id).finally(() => setEventsLoading(false));
    }
  };
  const card = workspaceCardState(
    workspace.state,
    busyAction,
    !!item.storage_move && workspaceMoveVisible(item.storage_move),
  );
  const { running, stopped, transition } = card;
  const inspect = running && processInspectionAllowed(runtime, canConnect, !!workspace.restricted_ssh);
  const actualNode = stopped ? null : runtime?.node_name;

  return <WorkspaceStatusCard
    title={workspace.name}
    titleId={titleId}
    state={workspace.state}
    stateLabels={{ [workspace.state]: t(workspaceStateLabelKeys[workspace.state]) }}
    alert={<WorkspaceAlert runtime={runtime} adjustStorage={card.adjustStorage ? onAdjustStorage : undefined} />}
    metadata={<div className={styles.workspaceMetadata}>
      <div className={styles.workspaceContext}>
        {templateName && <dl className={styles.workspaceFacts}>
          <div className={styles.workspaceFact}>
            <dt>{t("template")}</dt>
            <dd className={styles.workspaceTemplate}>{templateName}</dd>
          </div>
        </dl>}
        <Badge appearance="tint">{workspace.access_mode === "public" ? t("public") : t("internal")}</Badge>
      </div>
      <dl className={styles.workspaceFacts}>
        <div className={styles.workspaceFact}>
          <dt>{t("workspaceRunLocation")}</dt>
          <dd>{nodePoolDisplayName(nodePools, workspace.node_pool)}</dd>
        </div>
        {actualNode && <div className={styles.workspaceFact}>
          <dt>{t("workspaceActualNode")}</dt>
          <dd>{actualNode}</dd>
        </div>}
      </dl>
      {item.storage_move && <WorkspaceMoveProgress move={item.storage_move} ready={running && runtime?.ssh_endpoint_health === "available"} expandable />}
      <details className={styles.workspaceEnvironmentDetails}>
        <summary>{t("workspaceEnvironmentDetails")}</summary>
        <dl className={styles.workspaceFacts}>
          <div className={styles.workspaceFact}><dt>{t("workspaceShortId")}</dt><dd><code>{workspace.short_id}</code></dd></div>
          <div className={styles.workspaceFact}><dt>{t("workspaceUser")}</dt><dd><code>{workspace.workspace_user}</code></dd></div>
          <div className={styles.workspaceFact}><dt>{t("image")}</dt><dd><code>{workspace.image}</code></dd></div>
        </dl>
      </details>
    </div>}
    resources={<ResourceOverview item={item} runtime={runtime} locale={locale} />}
  >
    <div className={styles.toolbar} role="group" aria-labelledby={titleId} aria-busy={transition ? "true" : "false"}>
      <div className={styles.toolbarGroup}>
        {transition ? <Button appearance="subtle" disabled icon={<Spinner size="tiny" />} aria-busy="true">{t(transition.label)}</Button> : <>
          {canConnect && running && item.ssh_connection && <WorkspaceConnectionDialog connection={item.ssh_connection} hostKey={item.workspace_host_key} />}
          {canConnect && running && !workspace.restricted_ssh && <Tooltip content={t("webShellClipboardHelp")} relationship="description"><Button appearance="primary" icon={<WindowConsoleRegular />} onClick={() => void onOpenShell(workspace.id)}>{t("webShell")}</Button></Tooltip>}
          {canConnect && running && item.desktop?.status === "ready" && item.desktop.https_url && <Button appearance="outline" icon={<DesktopRegular />} disabled={openingDesktop} onClick={() => void openDesktop(api, workspace.id, item.desktop!.mapping_id, setOpeningDesktop, onError, t)}>{openingDesktop ? t("desktopOpening") : t("openDesktop")}</Button>}
          {canConnect && (running || stopped) && !workspace.restricted_ssh && <WorkspacePortMappings api={api} workspaceId={workspace.id} workspaceName={workspace.name} workspaceState={workspace.state} onError={onError} />}
          {canChangeState && card.stop && <Button appearance="subtle" icon={<StopRegular />} onClick={() => onAction(item, "stop")}>{t("stop")}</Button>}
          {canChangeState && card.restart && <Button appearance="subtle" icon={<ArrowClockwiseRegular />} onClick={() => onAction(item, "restart")}>{t("restart")}</Button>}
          {canChangeState && card.start && <Button appearance="primary" icon={<PlayRegular />} onClick={() => onAction(item, "start")}>{t("start")}</Button>}
        </>}
        {canChangeState && card.stopDuringStartup && <Button appearance="subtle" icon={<StopRegular />} onClick={() => onAction(item, "stop")}>{t("stop")}</Button>}
        {canEditWorkspace && card.edit && <Button appearance="subtle" icon={<EditRegular />} onClick={onEditSettings}>{t("editParameters")}</Button>}
      </div>
      <div className={styles.toolbarGroupEnd}>
        <Button appearance={detailView === "diagnostics" || runtime?.diagnostics?.length ? "secondary" : "subtle"}
          icon={<WrenchRegular />} aria-expanded={detailView === "diagnostics"} aria-controls={diagnosticsId}
          onClick={() => toggleDetail("diagnostics")}>{t("diagnostics")}</Button>
        {runtime && card.showRuntimeStatus && <Button appearance={detailView === "status" ? "secondary" : "subtle"} icon={detailView === "status" ? <ChevronUpRegular /> : <ChevronDownRegular />} aria-expanded={detailView === "status"} aria-controls={statusId} onClick={() => toggleDetail("status")}>{t("runtimeStatus")}</Button>}
        {runtime && <Button appearance={detailView === "events" ? "secondary" : "subtle"} icon={detailView === "events" ? <ChevronUpRegular /> : <ChevronDownRegular />} aria-expanded={detailView === "events"} aria-controls={eventsId} onClick={() => toggleDetail("events")}>{t("eventLog")}</Button>}
        {canDelete && card.delete && <Button appearance="subtle" className={styles.dangerButton} icon={<DeleteRegular />} onClick={() => onAction(item, "delete")}>{t("delete")}</Button>}
      </div>
    </div>
    {detailView === "diagnostics" && <WorkspaceDiagnostics api={api} runtime={runtime} id={workspace.id} panelId={diagnosticsId}
      inspect={inspect} refresh={() => onRequestRuntime(workspace.id)}
      restart={canChangeState && card.restart ? () => onAction(item, "restart") : undefined} />}
    {runtime && !stopped && detailView === "status" && <RuntimeStatus id={statusId} runtime={runtime} />}
    {detailView === "events" && <EventLog id={eventsId} runtime={runtime} loading={eventsLoading} locale={locale} />}
  </WorkspaceStatusCard>;
}

async function openDesktop(api: ApiClient, workspaceId: string, mappingId: string, setOpening: (value: boolean) => void, onError: (message: string) => void, t: ReturnType<typeof useI18n>["t"]) {
  const target = reserveWebShellWindow(undefined, t("connectionPreparing"));
  setOpening(true);
  try {
    const bootstrap = await api.bootstrapPortMapping(workspaceId, mappingId);
    const destination = safeBootstrapUrl(bootstrap.bootstrap_url);
    if (!destination) throw new Error(t("desktopUnsafeBootstrapUrl"));
    if (target) target.location.replace(destination); else window.location.assign(destination);
  } catch (error) { target?.close(); onError(messageFromError(error, t("desktopOpenFailed"))); }
  finally { setOpening(false); }
}
