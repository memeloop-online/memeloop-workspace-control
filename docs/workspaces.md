---
id: workspaces
title: Workspaces
sidebar_label: Workspaces
sidebar_position: 3
---

# Workspaces

A workspace is an isolated, per-user Kubernetes workload created from a
reviewed template. The control plane owns its full lifecycle: provisioning,
credential injection, state transitions, reconciliation, and teardown.

![Workspace list with sanitized demo resource usage captured in CI](/img/screenshots/workspaces-desktop.png)

The same resource summary and lifecycle actions adapt to narrow screens:

![Mobile workspace navigation captured in CI with sanitized demo data](/img/screenshots/workspaces-mobile.png)

## Lifecycle

Workspaces support four actions, in the console or through
`POST /api/v1/workspaces/{workspace_id}/actions/{action}`:

- `start` — provision the workspace workload and inject resolved credentials.
- `stop` — shut the workload down while keeping durable data.
- `restart` — stop and start again.
- `delete` — remove the workload and its ephemeral resources.

Workspace state changes are streamed to clients over the SSE endpoint
`GET /api/v1/events`.

### Increase memory while a workspace is running

On installations with in-place Pod resize enabled, open **Edit parameters** to
raise the memory limit of a Ready workspace. Saving schedules the change; the
dialog shows the limit the kubelet has actually applied. The memory request
stays the same. Lowering the limit or changing CPU or GPU still requires a
stopped workspace.

Operators can enable `workspace.liveMemoryResize` in Helm after verifying the
cluster and container runtime support `pods/resize`. A rejected request is shown
as a failed live change; MWC does not restart the workspace to apply it.

## Storage shrink

For capacity reductions that preserve Home and CSI scratch contents, see
[Shrink workspace storage](storage-shrink.md). Operations stop and restore the
workspace automatically and optionally reclaim old backend allocations after
verification and recovery.

## Templates

Templates define a class of workspaces. Key fields of `spec`:

| Field | Purpose |
| --- | --- |
| `image` | OCI image reference; must be on the allowlist (Image Contract v1). |
| `access_mode` | How users reach the workspace. |
| `resources` / `pod_requests` | CPU, memory, GPU, and disk allocation. |
| `workspace_user` / `workspace_home` | In-container user and home path. |
| `buildkit` | Enable an in-workspace BuildKit daemon for image builds. It starts alongside SSH and reports its own health. |
| `storage_policy.temporary_storage_gib` | Total temporary-storage capacity. |
| `cluster_access` | Whether the workspace receives Kubernetes API credentials. |
| `egress_policy` | `unrestricted` or `internet_only` network egress. |
| `runtime_class_name` | Optional Kubernetes RuntimeClass (for example a sandboxed runtime). |
| `placement` | `allowed_node_pools` and `default_node_pool` scheduling constraints. |
| `desktop` | Optional browser desktop endpoint. |

Templates can be enabled or disabled without deletion, and updated through
`PUT /api/v1/templates/{template_id}`.

## Storage

MWC separates durable user data from regenerable data:

- **Durable home** — a persistent volume mounted at the template's
  `workspace_home`. It survives stop/start and is sized independently.
- **Temporary storage** — when a scratch StorageClass is configured,
  `temporary_storage_gib` becomes the request for a Pod-owned generic
  ephemeral PVC named `workspace-scratch`. The selected class should enforce
  capacity; containers also keep small local `ephemeral-storage` requests and
  limits so writable-layer or log pressure cannot silently consume PVC
  capacity. A system administrator can resize this regenerable storage on a
  stopped workspace through `PUT /api/v1/workspaces/{workspace_id}/temporary-storage`;
  the updated snapshot and capacity accounting apply on its next start.

## Placement and node pools

A node pool is a group of locations for running a workspace. A template can
limit which pools are available. Leave placement automatic to use the template's
default pool, select a pool to let Kubernetes choose a node in it, or select a
specific node if the pool lists its members. Manual-only nodes are excluded
from automatic and pool-wide placement.

`GET /api/v1/node-pools` lists enabled pools, whether each pool can be selected as
a group, and the individually selectable nodes. On create, omit `node_pool`
for the template default; for a specific node, send both `node_pool` and
`node_name`. The workspace's `node_name` is the requested hostname; the runtime
endpoint reports the node where the Pod is running.

Administrators can change placement on a stopped workspace via
`PUT /api/v1/workspaces/{workspace_id}/placement`. If its persistent Home or
retained temporary volume is tied to a node, the new placement must include
that node. Changing placement does not move storage.

## Updating the image

A workspace's image can be updated in place through
`PUT /api/v1/workspaces/{workspace_id}/image`, subject to the same Image
Contract v1 allowlist. The change is reconciled on the next start.

## Runtime inspection

- `GET /api/v1/workspaces/{workspace_id}` — authoritative workspace state.
- `GET /api/v1/workspaces/{workspace_id}/runtime` — live runtime details.
- `GET /api/v1/workspace-runtimes` — runtimes across visible workspaces.
