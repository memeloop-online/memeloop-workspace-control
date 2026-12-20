import { useState } from "react";
import { Button, MessageBar, MessageBarBody, Spinner, Text } from "@fluentui/react-components";
import type { ApiClient } from "../api";
import type { WorkspaceProcess, WorkspaceRuntimeView } from "../types";
import { useI18n } from "../i18n";
import { formatBytes } from "../shared";
import { diagnosticActionKey, diagnosticFactKey, primaryDiagnostic } from "../workspaceDiagnostics";
import { useWorkspaceStyles } from "./workspaceStyles";

interface Props {
  api: ApiClient;
  id: string;
  runtime?: WorkspaceRuntimeView;
  inspect: boolean;
  refresh: () => Promise<void>;
  events: () => void;
  settings?: () => void;
}

export function WorkspaceDiagnostics({ api, id, runtime, inspect, refresh, events, settings }: Props) {
  const { t } = useI18n();
  const styles = useWorkspaceStyles();
  const [open, setOpen] = useState(false);
  const [busy, setBusy] = useState(false);
  const [snapshot, setSnapshot] = useState<{ rows: WorkspaceProcess[]; time: string }>();
  const [error, setError] = useState("");
  const findings = runtime?.diagnostics ?? [];
  const primary = primaryDiagnostic(findings);
  const legacyTimeout = !runtime?.diagnostics && runtime?.ssh_endpoint_health === "unavailable";
  const action = primary?.action === "inspect_processes" && !inspect ? "review_storage" : primary?.action;

  async function sample() {
    setOpen(true);
    setBusy(true);
    setError("");
    setSnapshot(undefined);
    try {
      const result = await api.workspaceRuntimeProcesses(id);
      if (!result.top_processes) setError(t("topProcessesUnavailable"));
      else setSnapshot({ rows: result.top_processes, time: new Date().toLocaleTimeString() });
    } catch {
      setError(t("topProcessesUnavailable"));
    } finally {
      setBusy(false);
    }
  }

  async function recheck() {
    setBusy(true);
    setSnapshot(undefined);
    setError("");
    try { await refresh(); } finally { setBusy(false); }
  }

  function mainAction() {
    if (action === "inspect_processes") return sample;
    if (action === "review_storage" && settings) return settings;
    if (action === "view_events") return events;
    return recheck;
  }
  const run = mainAction();
  return <>
    {(primary || legacyTimeout) && <MessageBar intent="warning">
      <MessageBarBody>
        {legacyTimeout ? t("workspaceSshNotResponding") : findings.map(f =>
          t(diagnosticFactKey(f.code), { percent: f.percent == null ? "—" : Math.round(f.percent) })
        ).join(" · ")}
      </MessageBarBody>
      <Button size="small" disabled={busy} onClick={() => void run()}>
        {t(run === recheck || !action ? "retryRuntime" : diagnosticActionKey(action))}
      </Button>
    </MessageBar>}
    <div className={styles.toolbarGroup}>
      <Button size="small" appearance="subtle" aria-expanded={open} onClick={() => {
        setOpen(!open);
        if (!open && !busy) void recheck();
      }}>{t("diagnostics")}</Button>
      {open && <>
        {(!primary && !legacyTimeout || run !== recheck) && <Button size="small" disabled={busy} onClick={() => void recheck()}>{t("retryRuntime")}</Button>}
        {inspect && run !== sample && <Button size="small" disabled={busy} onClick={() => void sample()}>{t("diagnosticActionInspectProcesses")}</Button>}
        <Button size="small" onClick={events}>{t("diagnosticActionViewEvents")}</Button>
      </>}
    </div>
    {open && <section className={styles.statusPanel} aria-label={t("diagnostics")} aria-live="polite">
      {busy ? <Spinner size="tiny" label={t("loading")} /> : <Text>
        {t(runtime?.ssh_endpoint_health === "available" ? "sshProbeAvailable" :
          runtime?.ssh_endpoint_health === "unavailable" ? "diagnosticSshTimeout" : "sshProbeUnknown")}
      </Text>}
      {inspect && error && <Text>{error}</Text>}
      {inspect && snapshot && (snapshot.rows.length ? <table>
        <caption>{t("topProcesses")} · {snapshot.time}</caption>
        <thead><tr><th>{t("processPid")}</th><th>{t("name")}</th><th>RSS</th></tr></thead>
        <tbody>{snapshot.rows.map(row => <tr key={row.pid}><td>{row.pid}</td><td>{row.name}</td><td>{formatBytes(row.rss_bytes)}</td></tr>)}</tbody>
      </table> : <Text>{t("topProcessesEmpty")}</Text>)}
    </section>}
  </>;
}
