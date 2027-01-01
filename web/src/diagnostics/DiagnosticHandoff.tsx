import { useState } from "react";
import { Button, Field, Textarea } from "@fluentui/react-components";
import { useI18n } from "../i18n";
import type { WorkspaceRuntimeView, WorkspaceStorageTelemetry } from "../types";
import { ProposalItems, type ProposalItem } from "./ProposalItems";
import { useWorkspaceStyles } from "../workspaces/workspaceStyles";

function storage(value?: WorkspaceStorageTelemetry) {
  return value && { used_bytes: value.used_bytes, capacity_bytes: value.capacity_bytes };
}

function createRequest(runtime?: WorkspaceRuntimeView) {
  return {
    proposalId: crypto.getRandomValues(new Uint32Array(3)).join("-"),
    facts: {
      ssh: runtime?.ssh_endpoint_health ?? "unknown",
      diagnostics: runtime?.diagnostics?.map(({ code, percent }) => ({ code, percent })),
      home: storage(runtime?.persistent_storage),
      temporary: storage(runtime?.temporary_storage),
    },
  };
}

function parseProposal(raw: string, workspace: string, proposal: string): ProposalItem[] | "cleanupInvalid" | "cleanupMismatch" {
  try {
    const data = JSON.parse(raw.trim().replace(/^```(?:json)?\s*([\s\S]*?)\s*```$/i, "$1"));
    if (!Array.isArray(data?.items) || !data.items.every((item: ProposalItem) =>
      [item?.target, item?.reason, item?.recovery].every(value => typeof value === "string" && value.trim()) &&
      Number.isFinite(item.estimated_bytes) && item.estimated_bytes >= 0
    )) return "cleanupInvalid";
    if (data.workspace_id !== workspace || data.proposal_id !== proposal) return "cleanupMismatch";
    return data.items;
  } catch {
    return "cleanupInvalid";
  }
}

function CopyText({ text, label }: { text: string; label: string }) {
  const { t } = useI18n();
  const styles = useWorkspaceStyles();
  const [result, setResult] = useState<"copied" | "cleanupManualCopy">();
  async function copy() {
    try {
      await navigator.clipboard.writeText(text);
      setResult("copied");
    } catch {
      setResult("cleanupManualCopy");
    }
  }
  return <>
    <pre className={styles.copyValue}>{text}</pre>
    <div className={styles.toolbarGroup}>
      <Button size="small" onClick={copy}>{label}</Button>
      {result && <span role="status">{t(result)}</span>}
    </div>
  </>;
}

export function DiagnosticHandoff({ id, runtime }: { id: string; runtime?: WorkspaceRuntimeView }) {
  const { t } = useI18n();
  const styles = useWorkspaceStyles();
  const [request, setRequest] = useState<ReturnType<typeof createRequest>>();
  function regenerate() {
    setRequest(createRequest(runtime));
  }
  return <details className={styles.portHelp} onToggle={event => {
    if (event.currentTarget.open && !request) regenerate();
  }}>
    <summary>{t("cleanupTitle")}</summary>
    {request && <RequestReview key={request.proposalId} id={id} request={request} regenerate={regenerate} />}
  </details>;
}

function RequestReview({ id, request, regenerate }: {
  id: string;
  request: ReturnType<typeof createRequest>;
  regenerate: () => void;
}) {
  const { t } = useI18n();
  const styles = useWorkspaceStyles();
  const { proposalId, facts } = request;
  const [raw, setRaw] = useState("");
  const [selected, setSelected] = useState<number[]>([]);
  const [confirmed, setConfirmed] = useState(false);
  const binding = { workspace_id: id, proposal_id: proposalId };
  const prompt = [
    t("cleanupPrompt"),
    JSON.stringify(facts),
    'df -h "$HOME" /tmp; du -sh "$HOME/.cache" /tmp; free -h; ps -eo pid,rss --sort=-rss | head',
    t("cleanupReply"),
    JSON.stringify({ ...binding, items: [{ target: "", reason: "", estimated_bytes: 0, recovery: "" }] }),
  ].join("\n");
  const items = raw.trim() ? parseProposal(raw, id, proposalId) : null;
  function select(indices: number[]) {
    setSelected(indices);
    setConfirmed(false);
  }
  return (
    <div className={styles.statusPanel}>
      <span>{t("cleanupHelp")}</span>
      <CopyText text={prompt} label={t("portMappingCopyForAgent")} />
      <div className={styles.toolbarGroup}>
        <Button size="small" onClick={regenerate}>{t("cleanupRegenerate")}</Button>
        <span>{t("cleanupRegenerateHelp")}</span>
      </div>
      <Field label={t("cleanupPaste")} validationMessage={typeof items === "string" ? t(items) : undefined}>
        <Textarea rows={3} value={raw} onChange={(_, data) => { setRaw(data.value); select([]); }} />
      </Field>
      {Array.isArray(items) && (items.length === 0 ? <span>{t("cleanupEmpty")}</span> : <>
        <ProposalItems items={items} selected={selected} onChange={select} />
        {!confirmed ? <div className={styles.toolbarGroup}>
          <Button disabled={!selected.length} onClick={() => setConfirmed(true)}>
            {t("cleanupConfirm", { count: selected.length })}
          </Button>
        </div> : <>
          <span>{t("cleanupReturn")}</span>
          <CopyText label={t("cleanupCopy")} text={[
            t("cleanupOnly"),
            JSON.stringify({ ...binding, approved: selected.map(index => ({ item: index + 1, target: items[index].target })) }),
          ].join("\n")} />
        </>}
      </>)}
    </div>
  );
}
