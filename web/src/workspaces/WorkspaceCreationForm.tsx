import { useState, type FormEvent } from "react";
import { Button, Card, Caption1, Checkbox, Dropdown, Field, InfoLabel, Input, Option, Text } from "@fluentui/react-components";
import { AddRegular } from "@fluentui/react-icons";
import { CredentialReferencePicker } from "../forms/CredentialReferencePicker";
import { WorkspaceLocationPicker, type NodePoolCatalogStatus } from "../forms/WorkspaceLocationPicker";
import { useI18n } from "../i18n";
import { MAX_VOLUME_GIB } from "../shared/volumeSize";
import type { AvailableNodePool, Resources, StoredInjection, WorkspaceLocationChoice, WorkspaceTemplate } from "../types";
import { syncedHomeFromTotal } from "./workspaceStorage";
import { useWorkspaceStyles } from "./workspaceStyles";

interface Props {
  name: string;
  templateId: string;
  templates: WorkspaceTemplate[];
  nodePools: AvailableNodePool[];
  nodePoolsStatus: NodePoolCatalogStatus;
  location: WorkspaceLocationChoice;
  resourceDraft: Record<keyof Resources, string> | null;
  storageTotalGiB: string;
  temporaryStorageGiB: string;
  useLonghorn: boolean;
  explicitInjectionRefs: boolean;
  organizationInjections: StoredInjection[];
  userInjections: StoredInjection[];
  organizationRefs: string[];
  userRefs: string[];
  submitting: boolean;
  onNameChange: (value: string) => void;
  onTemplateChange: (id: string) => void;
  onLocationChange: (value: WorkspaceLocationChoice) => void;
  onNodePoolsRetry: () => void;
  onResourceChange: (key: keyof Resources, value: string) => void;
  onStorageTotalChange: (value: string) => void;
  onTemporaryStorageChange: (value: string) => void;
  onUseLonghornChange: (value: boolean) => void;
  onReferenceModeChange: (explicit: boolean) => void;
  onOrganizationRefsChange: (keys: string[]) => void;
  onUserRefsChange: (keys: string[]) => void;
  onSubmit: (event: FormEvent) => void;
}

export function WorkspaceCreationForm(props: Props) {
  const { t } = useI18n();
  const styles = useWorkspaceStyles();
  const selectedTemplate = props.templates.find((template) => template.id === props.templateId);
  const [attempted, setAttempted] = useState(false);
  const nameError = attempted && !props.name.trim() ? t("workspaceNameRequired") : undefined;
  return <Card className={styles.createCard} appearance="filled-alternative">
    <form className={styles.formGrid} onSubmit={(event) => { setAttempted(true); props.onSubmit(event); }}>
    <Field label={t("name")} required validationState={nameError ? "error" : undefined} validationMessage={nameError}><Input value={props.name} onChange={(_, data) => props.onNameChange(data.value)} /></Field>
    <Field label={<InfoLabel info={t("templatePersistenceHelp")}>{t("template")}</InfoLabel>} required>
      <Dropdown value={selectedTemplate?.name ?? ""} selectedOptions={props.templateId ? [props.templateId] : []} placeholder={t("chooseTemplate")} onOptionSelect={(_, data) => props.onTemplateChange(data.optionValue ?? "")}>
        {props.templates.map((template) => <Option key={template.id} value={template.id}>{template.name}</Option>)}
      </Dropdown>
    </Field>
    {selectedTemplate && <TemplateSummary template={selectedTemplate} />}
    {selectedTemplate && <div className={styles.formWide}>
      <WorkspaceLocationPicker key={selectedTemplate.id} pools={props.nodePools} status={props.nodePoolsStatus} placement={selectedTemplate.placement} value={props.location} onChange={props.onLocationChange} onRetry={props.onNodePoolsRetry} />
    </div>}
    {selectedTemplate && props.resourceDraft && <ResourceEditor template={selectedTemplate} resources={props.resourceDraft} onChange={props.onResourceChange} />}
    {selectedTemplate && props.resourceDraft && <StorageEditor total={props.storageTotalGiB} disk={props.resourceDraft.disk_gib} temporary={props.temporaryStorageGiB}
      onTotalChange={props.onStorageTotalChange} onDiskChange={(value) => props.onResourceChange("disk_gib", value)} onTemporaryChange={props.onTemporaryStorageChange} />}
    <Field className={styles.formWide} label={<InfoLabel info={t("workspaceUseLonghornHelp")}>{t("workspaceUseLonghorn")}</InfoLabel>}>
      <Checkbox aria-label={t("workspaceUseLonghorn")} checked={props.useLonghorn} onChange={(_, data) => props.onUseLonghornChange(data.checked === true)} />
    </Field>
    <Field className={styles.formWide} label={t("injectionReferences")}>
      <Dropdown value={props.explicitInjectionRefs ? t("selectedReferences") : t("allMatching")} selectedOptions={[props.explicitInjectionRefs ? "selected" : "all"]} onOptionSelect={(_, data) => props.onReferenceModeChange(data.optionValue === "selected")}>
        <Option value="all">{t("allMatching")}</Option><Option value="selected">{t("selectedReferences")}</Option>
      </Dropdown>
    </Field>
    {selectedTemplate && props.explicitInjectionRefs && <div className={styles.formWide}><CredentialReferencePicker organizationItems={props.organizationInjections} userItems={props.userInjections} organizationSelected={props.organizationRefs} userSelected={props.userRefs} onOrganizationSelected={props.onOrganizationRefsChange} onUserSelected={props.onUserRefsChange} /></div>}
    <div className={`${styles.formActions} ${styles.formWide}`}><Button appearance="primary" icon={<AddRegular />} type="submit" disabled={props.submitting || !props.templateId}>{props.submitting ? t("creating") : t("submitCreate")}</Button></div>
    </form>
  </Card>;
}

function TemplateSummary({ template }: { template: WorkspaceTemplate }) {
  const { t } = useI18n();
  const styles = useWorkspaceStyles();
  return <dl className={`${styles.templateSummary} ${styles.formWide}`}>
    <div className={styles.summaryItem}><Caption1 className={styles.summaryLabel}>{t("image")}</Caption1><Text className={`${styles.summaryValue} ${styles.code}`}>{template.image}</Text></div>
    <div className={styles.summaryItem}><Caption1 className={styles.summaryLabel}><InfoLabel info={template.access_mode === "internal" ? t("internalHelp") : t("publicHelp")}>{t("accessMode")}</InfoLabel></Caption1><Text>{template.access_mode === "internal" ? t("internal") : t("public")}</Text></div>
    <div className={styles.summaryItem}><Caption1 className={styles.summaryLabel}>{t("resources")}</Caption1><Text>{template.resources.cpu_millis}m CPU · {template.resources.memory_mib} MiB · {template.resources.gpu_count} GPU</Text></div>
    <div className={styles.summaryItem}><Caption1 className={styles.summaryLabel}>{t("workspaceStorage")}</Caption1><Text>{template.resources.disk_gib + template.storage_policy.temporary_storage_gib} GiB</Text></div>
    <div className={styles.summaryItem}><Caption1 className={styles.summaryLabel}>{t("workspaceUser")}</Caption1><Text className={styles.summaryValue}>{template.workspace_user} · {template.workspace_home}</Text></div>
  </dl>;
}

function ResourceEditor({ template, resources, onChange }: { template: WorkspaceTemplate; resources: Record<keyof Resources, string>; onChange: (key: keyof Resources, value: string) => void }) {
  const { t } = useI18n();
  const styles = useWorkspaceStyles();
  function field(key: keyof Resources, label: string, minimum: number, shortcut?: { amount: number; unit: string }) {
    const draft = resources[key];
    const value = Number(draft);
    const invalid = draft !== "" && (!Number.isSafeInteger(value) || value < minimum);
    return <Field label={label} validationState={invalid ? "error" : undefined} validationMessage={invalid ? t("workspaceResourcesInvalid") : undefined}>
      <Input type="number" required value={draft} onChange={(_, data) => onChange(key, data.value)}
        contentAfter={shortcut && <Button type="button" size="small" appearance="subtle"
          onClick={() => onChange(key, String((draft !== "" && Number.isSafeInteger(value) ? value : minimum) + shortcut.amount))}>
          +{shortcut.amount} {shortcut.unit}
        </Button>} />
    </Field>;
  }
  return <div className={styles.formWide}><Field label={<InfoLabel info={t("workspaceResourcesHelp")}>{t("workspaceResources")}</InfoLabel>}><div className={styles.formGrid}>
    {field("cpu_millis", t("cpuLimitMillis"), template.pod_requests.cpu_millis, { amount: 100, unit: "mCPU" })}
    {field("memory_mib", t("memoryLimitMib"), template.pod_requests.memory_mib, { amount: 256, unit: "MiB" })}
    {field("gpu_count", t("gpuCount"), 0)}
  </div></Field></div>;
}

function StorageEditor({ total, disk, temporary, onTotalChange, onDiskChange, onTemporaryChange }: {
  total: string;
  disk: string;
  temporary: string;
  onTotalChange: (value: string) => void;
  onDiskChange: (value: string) => void;
  onTemporaryChange: (value: string) => void;
}) {
  const { t } = useI18n();
  const styles = useWorkspaceStyles();
  const totalInvalid = total !== "" && !Number.isSafeInteger(Number(total));
  const derivedDisk = syncedHomeFromTotal(total, temporary);
  const totalTooSmall = !totalInvalid && derivedDisk !== null && Number(derivedDisk) < 1;
  const totalError = totalInvalid ? t("workspaceStorageTotalInvalid") : totalTooSmall ? t("workspaceStorageTotalTooSmall", { temporary }) : undefined;
  const diskInvalid = disk !== "" && (!Number.isSafeInteger(Number(disk)) || Number(disk) < 1);
  const temporaryValue = Number(temporary);
  const temporaryInvalid = temporary !== "" && (!Number.isSafeInteger(temporaryValue) || temporaryValue < 1 || temporaryValue > MAX_VOLUME_GIB);
  return <div className={styles.formWide}>
    <Field label={t("workspaceStorageTotalGiB")} hint={t("workspaceStorageTotalHelp")}
      validationState={totalError ? "error" : undefined} validationMessage={totalError}>
      <Input type="number" required value={total} contentAfter="GiB" onChange={(_, data) => onTotalChange(data.value)} />
    </Field>
    <details className={styles.storageDetails}>
      <summary>{t("workspaceStorageDetails")}</summary>
      <div className={styles.formGrid}>
        <Field label={t("diskSizeGib")} validationState={diskInvalid ? "error" : undefined} validationMessage={diskInvalid ? t("workspaceResourcesInvalid") : undefined}>
          <Input type="number" required value={disk} onChange={(_, data) => onDiskChange(data.value)} />
        </Field>
        <Field label={t("workspaceTemporaryStorageGiB")} hint={t("workspaceTemporaryStorageHelp")}
          validationState={temporaryInvalid ? "error" : undefined} validationMessage={temporaryInvalid ? t("workspaceTemporaryStorageInvalid") : undefined}>
          <Input type="number" required value={temporary} onChange={(_, data) => onTemporaryChange(data.value)} />
        </Field>
      </div>
    </details>
  </div>;
}
