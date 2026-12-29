import { useRef, useState } from "react";
import { Button, MessageBar, MessageBarBody, Spinner, Text } from "@fluentui/react-components";
import type { ApiClient } from "../api";
import type { IoWaitPercent, WorkspaceProcess, WorkspaceRuntime, WorkspaceRuntimeView } from "../types";
import { useI18n } from "../i18n";
import { formatBytes } from "../shared";
import { diagnosticActionTarget, diagnosticTargetLabelKey, diagnosticFactKey, primaryDiagnostic, sshTimeoutRescue } from "../workspaceDiagnostics";
import { useWorkspaceStyles } from "./workspaceStyles";
import { DiagnosticHandoff } from "./DiagnosticHandoff";

interface Props {
  api: ApiClient;
  id: string;
  runtime?: WorkspaceRuntimeView;
  inspect: boolean;
  refresh: () => Promise<void>;
  events: () => void;
  settings?: () => void;
  /** Restarts the workspace through the card's usual confirmation flow. */
  restart?: () => void;
  open: boolean;
  setOpen: (open: boolean) => void;
}

export function WorkspaceDiagnostics(props: Props) {
  // Inspection changes invalidate process samples and tokens, not the user's handoff.
  return <>
    <RuntimeDiagnostics key={String(props.inspect)} {...props} />
    {props.open && <DiagnosticHandoff id={props.id} runtime={props.runtime} />}
  </>;
}

function waitPercentages({ avg10, avg60, avg300 }: IoWaitPercent) {
  return [avg10, avg60, avg300].map(value => `${value}%`).join(" / ");
}

function RuntimeDiagnostics({ api, id, runtime, inspect, refresh, events, settings, restart, open, setOpen }: Props) {
  const { t } = useI18n();
  const styles = useWorkspaceStyles();
  const [busy, setBusy] = useState(false);
  const [snapshot, setSnapshot] = useState<{
    rows: WorkspaceProcess[];
    pressure: WorkspaceRuntime["io_pressure"];
    time: string;
    reason: WorkspaceRuntime["process_termination_unavailable_reason"];
  }>();
  const [error, setError] = useState("");
  // Distinguishes a failed sample from a failed termination: only the former
  // may be blamed on the SSH timeout.
  const [sampleFailed, setSampleFailed] = useState(false);
  const [confirming, setConfirming] = useState<WorkspaceProcess>();
  const [notice, setNotice] = useState("");
  const terminating = useRef(false);
  const findings = runtime?.diagnostics ?? [];
  const primary = primaryDiagnostic(findings);
  const sshTimeout = !runtime?.diagnostics && runtime?.ssh_endpoint_health === "unavailable";
  // The banner keeps the historical definition; the rescue only needs the
  // probe result, so coexisting diagnostics cannot make it unreachable.
  const rescueTimeout = runtime?.ssh_endpoint_health === "unavailable";
  const suggested = primary ? diagnosticActionTarget(primary, inspect) : "refresh";
  const target = suggested === "resource_settings" && !settings ? "refresh" : suggested;

  async function sample(noticeAfter = "") {
    setOpen(true);
    setConfirming(undefined);
    setBusy(true);
    setError("");
    setNotice(noticeAfter);
    try {
      const result = await api.workspaceRuntimeProcesses(id);
      if (!result.top_processes) {
        setError(t(rescueTimeout ? "diagnosticSshTimeoutSamplingFailed" : "topProcessesUnavailable"));
        setSampleFailed(true);
      } else {
        setSnapshot({
          rows: result.top_processes,
          pressure: result.io_pressure,
          time: new Date().toLocaleTimeString(),
          reason: result.process_termination_unavailable_reason,
        });
        setSampleFailed(false);
      }
    } catch {
      setError(t(rescueTimeout ? "diagnosticSshTimeoutSamplingFailed" : "topProcessesUnavailable"));
      setSampleFailed(true);
    } finally {
      setBusy(false);
    }
  }

  async function recheck() {
    setConfirming(undefined);
    setBusy(true);
    try { await refresh(); } finally { setBusy(false); }
  }

  async function terminateProcess(target: WorkspaceProcess) {
    const token = target.termination_token;
    if (!token || busy || terminating.current) return;
    terminating.current = true;
    setConfirming(undefined);
    setBusy(true);
    setError("");
    setNotice("");
    setSampleFailed(false);
    setSnapshot(current => current && {
      ...current,
      rows: current.rows.map(row => row === target ? { ...row, termination_token: null } : row),
    });
    try {
      await api.terminateWorkspaceProcess(id, token);
      await sample(t("terminateProcessSent"));
    } catch (failure) {
      setSnapshot(current => current && {
        ...current,
        rows: current.rows.map(row => ({ ...row, termination_token: null })),
      });
      const status = failure instanceof Error && "status" in failure ? failure.status : undefined;
      setError(t(status === 409 ? "terminateProcessFailed" : "terminateProcessRetry"));
    } finally {
      terminating.current = false;
      setBusy(false);
    }
  }

  const run = { inspect_processes: sample, resource_settings: settings ?? recheck, view_events: events, refresh: recheck }[target];
  const retrySample = inspect && open && !!error;
  const hasProcessActions = snapshot?.rows.some(row => !!row.termination_token) ?? false;
  // Retain the previous table after errors, but not its recovery advice.
  const rows = inspect && !error && !busy ? snapshot?.rows.length ?? 0 : 0;
  const reason = rows > 0 && !hasProcessActions ? snapshot?.reason : undefined;
  const rescue = sshTimeoutRescue(runtime, {
    samplingFailed: inspect && sampleFailed,
    rows,
    terminatable: hasProcessActions,
  });
  const advice = reason === "signal_denied" ? "diagnosticProcessSignalDenied"
    : reason === "fallback_sample" ? "diagnosticProcessFallback"
    : rescue === "view_only" ? "diagnosticSshTimeoutViewOnly" : null;
  const offerRestart = !!restart && (rescue !== null || reason === "signal_denied");
  return <>
    {(primary || sshTimeout) && <MessageBar intent="warning">
      <MessageBarBody>
        {sshTimeout ? t("workspaceSshNotResponding") : findings.map(f =>
          t(diagnosticFactKey(f.code), { percent: f.percent == null ? "—" : Math.round(f.percent) })
        ).join(" · ")}
      </MessageBarBody>
      {!(retrySample && run === sample) && <Button size="small" disabled={busy} onClick={() => void run()}>
        {t(diagnosticTargetLabelKey(target))}
      </Button>}
    </MessageBar>}
    <div className={styles.toolbarGroup}>
      <Button size="small" appearance="subtle" aria-expanded={open} onClick={() => {
        setOpen(!open);
        setConfirming(undefined);
        if (!open && !busy) void recheck();
      }}>{t("diagnostics")}</Button>
      {open && <>
        {(!primary && !sshTimeout || run !== recheck) && <Button size="small" disabled={busy} onClick={() => void recheck()}>{t("retryRuntime")}</Button>}
        {inspect && !error && run !== sample && <Button size="small" disabled={busy} onClick={() => void sample()}>{t("diagnosticActionInspectProcesses")}</Button>}
        <Button size="small" onClick={() => { setConfirming(undefined); events(); }}>{t("diagnosticActionViewEvents")}</Button>
      </>}
    </div>
    {open && <section className={styles.statusPanel} aria-label={t("diagnostics")} aria-live="polite">
      {busy ? <Spinner size="tiny" label={t("loading")} /> : <Text>
        {t(runtime?.ssh_endpoint_health === "available" ? "sshProbeAvailable" :
          runtime?.ssh_endpoint_health === "unavailable" ? "diagnosticSshTimeout" : "sshProbeUnknown")}
      </Text>}
      {notice && <Text role="status">{notice}</Text>}
      {retrySample && <div className={styles.toolbarGroup}>
        <Text>{error}</Text>
        <Button size="small" disabled={busy} onClick={() => void sample()}>{t("retryProcessSampling")}</Button>
      </div>}
      {inspect && snapshot && (snapshot.rows.length ? <table>
        <caption>{t("topProcesses")} · {snapshot.time}</caption>
        <thead><tr><th>{t("processPid")}</th><th>{t("name")}</th><th>RSS</th>{hasProcessActions && <th>{t("actions")}</th>}</tr></thead>
        <tbody>{snapshot.rows.map(row => <tr key={row.pid}>
          <td>{row.pid}</td><td>{row.name}</td><td>{formatBytes(row.rss_bytes)}</td>
          {hasProcessActions && <td>{confirming === row ? <div className={styles.toolbarGroup}>
            <Text>{t("terminateProcessConfirm", { name: row.name, pid: row.pid })}</Text>
            <Button size="small" appearance="primary" disabled={busy} onClick={() => void terminateProcess(row)}>{t("terminateProcessConfirmButton")}</Button>
            <Button size="small" disabled={busy} onClick={() => setConfirming(undefined)}>{t("cancel")}</Button>
          </div> : !!row.termination_token && <Button size="small" disabled={busy} onClick={() => {
            setNotice("");
            setConfirming(row);
          }}>{t("terminateProcess")}</Button>}</td>}
        </tr>)}</tbody>
      </table> : <Text>{t("topProcessesEmpty")}</Text>)}
      {inspect && snapshot?.pressure && <div>
        <Text weight="semibold">{t("ioWaitTitle")}</Text>
        <div>{t("ioWaitSome", { values: waitPercentages(snapshot.pressure.some) })}</div>
        <div>{t("ioWaitFull", { values: waitPercentages(snapshot.pressure.full) })}</div>
      </div>}
      {(advice || offerRestart) && <div className={styles.toolbarGroup}>
        {advice && <Text>{t(advice)}</Text>}
        {offerRestart && <Button size="small" appearance="primary" disabled={busy} onClick={restart}>{t("restart")}</Button>}
      </div>}
    </section>}
  </>;
}
