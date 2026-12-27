import { parse, stringify } from "yaml";
import { MAX_U16 } from "../shared/integerRange.ts";
import { MAX_VOLUME_GIB } from "../shared/volumeSize.ts";

import type { AccessMode, EgressPolicy, WorkspacePlacement, WorkspaceStoragePolicy, WorkspaceTemplate } from "../types";

export const DEFAULT_PLACEMENT: WorkspacePlacement = {
  allowed_node_pools: ["default"],
  default_node_pool: "default",
};

export interface TemplateDraft {
  name: string;
  image: string;
  prepullImage: boolean;
  accessMode: AccessMode;
  cpu: string;
  memory: string;
  gpu: string;
  disk: string;
  requestCpu: string;
  requestMemory: string;
  /** Optional YAML policy retained when switching between the form and YAML. */
  cpuOvercommitRatio?: number;
  user: string;
  codexDaemonUid?: number;
  home: string;
  buildkit: boolean;
  storagePolicy: Pick<WorkspaceStoragePolicy, "use_longhorn">;
  clusterAccess: boolean;
  egressPolicy: EgressPolicy;
  runtimeClassName: string;
  allowedNodePools: string[];
  defaultNodePool: string;
  desktopEnabled: boolean;
  desktopPort: string;
  desktopDisplayName: string;
}

type TemplateFieldSchema = { readonly [field: string]: TemplateFieldSchema | null };

const TEMPLATE_FIELD_SCHEMA: TemplateFieldSchema = {
  apiVersion: null,
  kind: null,
  metadata: { name: null },
  spec: {
    image: null,
    prepull_image: null,
    access_mode: null,
    resources: {
      cpu_millis: null,
      memory_mib: null,
      gpu_count: null,
      disk_gib: null,
    },
    pod_requests: {
      cpu_millis: null,
      memory_mib: null,
    },
    cpu_overcommit_ratio: null,
    workspace_user: null,
    codex_daemon_uid: null,
    workspace_home: null,
    buildkit: null,
    storage_policy: {
      temporary_storage_gib: null,
      use_longhorn: null,
    },
    cluster_access: null,
    egress_policy: null,
    runtime_class_name: null,
    placement: {
      allowed_node_pools: null,
      default_node_pool: null,
    },
    desktop: {
      internal_port: null,
      display_name: null,
    },
  },
};

export type TemplateDraftErrorCode =
  | "invalid_template_number"
  | "resource_request_exceeds_limit"
  | "invalid_node_pool_placement";

export class TemplateDraftError extends Error {
  readonly code: TemplateDraftErrorCode;

  constructor(code: TemplateDraftErrorCode) {
    super(code);
    this.code = code;
  }
}

export function emptyTemplateDraft(): TemplateDraft {
  return {
    name: "",
    image: "",
    prepullImage: false,
    accessMode: "internal",
    cpu: "2000",
    memory: "4096",
    gpu: "0",
    disk: "30",
    requestCpu: "500",
    requestMemory: "1024",
    user: "workspace",
    home: "/workspace",
    buildkit: false,
    storagePolicy: { use_longhorn: false },
    clusterAccess: false,
    egressPolicy: "unrestricted",
    runtimeClassName: "",
    allowedNodePools: [...DEFAULT_PLACEMENT.allowed_node_pools],
    defaultNodePool: DEFAULT_PLACEMENT.default_node_pool,
    desktopEnabled: false,
    desktopPort: "6080",
    desktopDisplayName: "",
  };
}

export function templateDraftToYaml(draft: TemplateDraft, purpose: "edit" | "save" = "edit"): string {
  const cpu = parseRequiredNumber(draft.cpu);
  const memory = parseRequiredNumber(draft.memory);
  const gpu = parseRequiredNumber(draft.gpu, 0);
  // Two valid volumes may exceed the single-disk limit. Keep their total editable.
  const disk = parseRequiredNumber(draft.disk, 1, purpose === "save" ? MAX_VOLUME_GIB : undefined);
  const requestCpu = parseRequiredNumber(draft.requestCpu);
  const requestMemory = parseRequiredNumber(draft.requestMemory);
  const desktopPort = draft.desktopEnabled ? parseDesktopPort(draft.desktopPort) : null;
  const storagePolicy: WorkspaceStoragePolicy = {
    temporary_storage_gib: 0,
    use_longhorn: draft.storagePolicy.use_longhorn,
  };
  const placement = placementFromDraft(draft);

  if (requestCpu > cpu || requestMemory > memory) {
    throw new TemplateDraftError("resource_request_exceeds_limit");
  }

  const spec: Record<string, unknown> = {
    image: draft.image,
    ...(draft.prepullImage ? { prepull_image: true } : {}),
    access_mode: draft.accessMode,
    resources: { cpu_millis: cpu, memory_mib: memory, gpu_count: gpu, disk_gib: disk },
    pod_requests: { cpu_millis: requestCpu, memory_mib: requestMemory },
    workspace_user: draft.user,
    workspace_home: draft.home,
    buildkit: draft.buildkit,
    storage_policy: storagePolicy,
    cluster_access: draft.clusterAccess,
    egress_policy: draft.egressPolicy,
    placement: {
      allowed_node_pools: placement.allowed_node_pools,
      default_node_pool: placement.default_node_pool,
    },
  };
  if (draft.cpuOvercommitRatio !== undefined) spec.cpu_overcommit_ratio = parseCpuOvercommitRatio(draft.cpuOvercommitRatio);
  if (draft.codexDaemonUid !== undefined) spec.codex_daemon_uid = draft.codexDaemonUid;
  if (draft.runtimeClassName.trim()) spec.runtime_class_name = draft.runtimeClassName.trim();
  if (desktopPort !== null) {
    spec.desktop = {
      internal_port: desktopPort,
      ...(draft.desktopDisplayName.trim() ? { display_name: draft.desktopDisplayName.trim() } : {}),
    };
  }
  return stringify({ apiVersion: "workspace.memeloop.dev/v1", kind: "WorkspaceTemplate", metadata: { name: draft.name }, spec }, { lineWidth: 0 });
}

function placementFromDraft(draft: TemplateDraft): WorkspacePlacement {
  const allowed = [...new Set(draft.allowedNodePools.map((pool) => pool.trim()).filter(Boolean))];
  const defaultPool = draft.defaultNodePool.trim();
  if (
    allowed.length === 0
    || allowed.length > 32
    || allowed.some((pool) => !isValidNodePoolName(pool))
    || !isValidNodePoolName(defaultPool)
    || !allowed.includes(defaultPool)
  ) {
    throw new TemplateDraftError("invalid_node_pool_placement");
  }
  return { allowed_node_pools: allowed, default_node_pool: defaultPool };
}

function isValidNodePoolName(value: string): boolean {
  return value.length <= 63
    && (/^[a-z]$/u.test(value) || /^[a-z][a-z0-9-]*[a-z0-9]$/u.test(value));
}

type StorageBaseline = Pick<WorkspaceTemplate, "yaml" | "storage_policy">;

export function templateDraftFromYaml(yaml: string, original: StorageBaseline | null = null): TemplateDraft {
  const value = knownFields(parse(yaml), TEMPLATE_FIELD_SCHEMA, "document");
  const metadata = requiredRecord(value.metadata);
  const spec = requiredRecord(value.spec);
  const resources = requiredRecord(spec.resources);
  const podRequests = requiredRecord(spec.pod_requests);
  const storage = parseTemplateStorage(resources.disk_gib, spec.storage_policy, original, yaml);
  const placement = spec.placement === undefined
    ? DEFAULT_PLACEMENT
    : parsePlacement(spec.placement);
  const desktop = spec.desktop === undefined ? null : parseDesktop(spec.desktop);
  const codexDaemonUid = spec.codex_daemon_uid;
  if (codexDaemonUid != null && (typeof codexDaemonUid !== "number" || !Number.isInteger(codexDaemonUid) || codexDaemonUid < 0 || codexDaemonUid > 0xffff_ffff)) {
    throw new TemplateDraftError("invalid_template_number");
  }
  if (!metadata.name) throw new Error("Invalid WorkspaceTemplate YAML");
  return {
    name: String(metadata.name),
    image: String(spec.image ?? ""),
    prepullImage: parsePrepullImage(spec.prepull_image),
    accessMode: spec.access_mode === "public" ? "public" : "internal",
    cpu: numberText(resources.cpu_millis),
    memory: numberText(resources.memory_mib),
    gpu: numberText(resources.gpu_count),
    disk: storage.disk,
    requestCpu: numberText(podRequests.cpu_millis),
    requestMemory: numberText(podRequests.memory_mib),
    ...(spec.cpu_overcommit_ratio === undefined || spec.cpu_overcommit_ratio === null ? {} : { cpuOvercommitRatio: parseCpuOvercommitRatio(spec.cpu_overcommit_ratio) }),
    user: String(spec.workspace_user ?? ""),
    ...(codexDaemonUid == null ? {} : { codexDaemonUid }),
    home: String(spec.workspace_home ?? ""),
    buildkit: Boolean(spec.buildkit),
    storagePolicy: storage.storagePolicy,
    clusterAccess: Boolean(spec.cluster_access),
    egressPolicy: spec.egress_policy === "internet_only" ? "internet_only" : "unrestricted",
    runtimeClassName: String(spec.runtime_class_name ?? ""),
    allowedNodePools: placement.allowed_node_pools,
    defaultNodePool: placement.default_node_pool,
    desktopEnabled: desktop !== null,
    desktopPort: desktop === null ? "6080" : String(desktop.internal_port),
    desktopDisplayName: desktop?.display_name ?? "",
  };
}

function parsePlacement(value: unknown): WorkspacePlacement {
  const record = requiredRecord(value);
  const allowed = record.allowed_node_pools;
  const defaultPool = record.default_node_pool;
  if (
    !Array.isArray(allowed)
    || allowed.some((pool) => typeof pool !== "string")
    || typeof defaultPool !== "string"
  ) {
    throw new Error("Invalid WorkspaceTemplate YAML: placement requires string node pool names");
  }
  return { allowed_node_pools: allowed as string[], default_node_pool: defaultPool };
}

function parseDesktop(value: unknown): { internal_port: number; display_name?: string } {
  const desktop = requiredRecord(value);
  const port = desktop.internal_port;
  if (typeof port !== "number" || !Number.isSafeInteger(port) || !isDesktopPort(port)) {
    throw new Error("Invalid WorkspaceTemplate YAML: desktop.internal_port is unavailable for browser desktop access");
  }
  if (desktop.display_name !== undefined && typeof desktop.display_name !== "string") {
    throw new Error("Invalid WorkspaceTemplate YAML: desktop.display_name must be a string");
  }
  return {
    internal_port: port,
    ...(typeof desktop.display_name === "string" && desktop.display_name ? { display_name: desktop.display_name } : {}),
  };
}

function parseCpuOvercommitRatio(value: unknown): number {
  if (typeof value !== "number" || !Number.isSafeInteger(value) || value < 1 || value > MAX_U16) {
    throw new TemplateDraftError("invalid_template_number");
  }
  return value;
}

function parseDesktopPort(value: string): number {
  const port = parseRequiredNumber(value);
  if (!isDesktopPort(port)) throw new TemplateDraftError("invalid_template_number");
  return port;
}

function isDesktopPort(port: number): boolean {
  return port >= 1_024
    && port <= 65_535
    && ![22, 2222, 7681, 8080, 8081, 8443, 3389].includes(port);
}

function omittedScratchGiB(original: StorageBaseline | null, yaml: string, disk: unknown): number {
  if (!original) return 0;
  if (original.yaml === yaml) return original.storage_policy.temporary_storage_gib;
  const previous = parse(original.yaml).spec;
  if (previous.resources.disk_gib !== disk || previous.storage_policy?.temporary_storage_gib !== undefined) return 0;
  return original.storage_policy.temporary_storage_gib;
}

function parseTemplateStorage(
  disk: unknown, value: unknown = {}, original: StorageBaseline | null, yaml: string,
): Pick<TemplateDraft, "disk" | "storagePolicy"> {
  const {
    temporary_storage_gib: temporary = omittedScratchGiB(original, yaml, disk),
    use_longhorn: useLonghorn = false,
  } = requiredRecord(value);
  if (typeof useLonghorn !== "boolean") {
    throw new Error("Invalid WorkspaceTemplate YAML: storage_policy.use_longhorn must be a boolean");
  }
  if (typeof disk !== "number" || !Number.isSafeInteger(disk) || disk < 1
    || typeof temporary !== "number" || !Number.isSafeInteger(temporary) || temporary < 0
    || !Number.isSafeInteger(disk + temporary)) {
    throw new TemplateDraftError("invalid_template_number");
  }
  return { disk: String(disk + temporary), storagePolicy: { use_longhorn: useLonghorn } };
}

function parsePrepullImage(value: unknown): boolean {
  if (value === undefined || value === null) return false;
  if (typeof value !== "boolean") {
    throw new Error("Invalid WorkspaceTemplate YAML: prepull_image must be a boolean");
  }
  return value;
}

function requiredRecord(value: unknown): Record<string, unknown> {
  if (value === null || typeof value !== "object" || Array.isArray(value)) {
    throw new Error("Invalid WorkspaceTemplate YAML");
  }
  return value as Record<string, unknown>;
}

function knownFields(value: unknown, schema: TemplateFieldSchema, path: string): Record<string, unknown> {
  const record = requiredRecord(value);
  for (const key of Object.keys(record)) {
    if (!Object.prototype.hasOwnProperty.call(schema, key)) {
      throw new Error(`Invalid WorkspaceTemplate YAML: unknown field ${path}.${key}`);
    }
    const nested = schema[key];
    if (nested !== null) knownFields(record[key], nested, `${path}.${key}`);
  }
  return record;
}

export function templateDraftFromTemplate(template: StorageBaseline): TemplateDraft {
  return templateDraftFromYaml(template.yaml, template);
}

function parseRequiredNumber(value: string, min = 1, max = Number.MAX_SAFE_INTEGER): number {
  const parsed = Number(value);
  if (!value.trim() || !Number.isSafeInteger(parsed) || parsed < min || parsed > max) {
    throw new TemplateDraftError("invalid_template_number");
  }
  return parsed;
}

function numberText(value: unknown) {
  return value === undefined || value === null ? "0" : String(value);
}
