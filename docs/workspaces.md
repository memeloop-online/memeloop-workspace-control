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

![Workspace list with resource usage and status](/img/screenshots/workspaces-desktop.png)

The same resource summary and lifecycle actions adapt to narrow screens:

![Workspace navigation on mobile](/img/screenshots/workspaces-mobile.png)

## Workspace diagnostics

The runtime API reports independent observations. A running workspace can
still time out while sending its SSH identification line. This check is from
the controller network, not a login from the user's desktop. Memory is the
workspace container's working set relative to its live limit (95% or more).
Storage alerts use fresh critical samples for each volume. These observations
do not identify a root cause.

Process snapshots are optional. The Helm value `workspace.processInspectionPods`
defaults to an empty list. Adding an exact workspace Pod name grants the
controller **Kubernetes exec access to that entire named Pod**, including
other containers. Only opt in where that trust is acceptable. Remove the
name to revoke the grant. No exec access is needed for routine diagnostics.

With read and connect permissions, `GET /api/v1/workspaces/{workspace_id}/runtime?processes=true`
requests a single sample from a ready, unrestricted, opted-in workspace.
It runs a fixed `/bin/sh` and `/usr/bin/awk` collector against `/proc` inside
the workspace container. Only PID, short name and RSS for up to five processes
are returned. Shared pages can count toward several processes. The workspace
controls this output. If it cannot run the collector, the normal runtime
response remains available without `top_processes`.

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
| `codex_daemon_uid` | Optional numeric UID of `workspace_user` in the image. Gives Codex a private 1 MiB socket mount independent of ordinary temporary storage. For Restricted SSH use its fixed UID `1000`. |
| `buildkit` | Enable an in-workspace BuildKit daemon for image builds. It starts alongside SSH and reports its own health. |
| `storage_policy.temporary_storage_gib` | Total temporary-storage capacity. |
| `cluster_access` | Whether the workspace receives Kubernetes API credentials. |
| `egress_policy` | `unrestricted` or `internet_only` network egress. |
| `runtime_class_name` | Optional Kubernetes RuntimeClass (for example a sandboxed runtime). |
| `placement` | `allowed_node_pools` and `default_node_pool` scheduling constraints. |
| `desktop` | Optional browser desktop endpoint. |

Update a template with `PUT /api/v1/templates/{template_id}`. Delete it when no workspace references it.

## Storage

MWC separates durable user data from regenerable data:

- **Durable home** — a persistent volume mounted at the template's
  `workspace_home`. It survives stop/start and is sized independently.
- **Temporary storage** — `temporary_storage_gib` sizes the scratch PVC used by
  `TMPDIR`, `/tmp`, `/var/tmp`, `/run/lock`, build output and shared build caches. Filesystem
  capacity is enforced by the storage class. When the class supports expansion,
  the workspace storage settings can grow the disk without restarting. Shrinking
  pauses a running workspace to copy the data, then starts it again.

On the standard container runtime, writes outside these volumes and container
logs use node storage. Exceeding the workspace container's separate 2 GiB local
storage limit can cause Kubernetes to evict the Pod even if both disks have
space. On nodes configured for `mwc-native` or `mwc-runsc`, the workspace's
writable layer and logs use its temporary disk. Writes that reach that disk's
capacity get a filesystem error. Kubernetes can still evict Pods for pressure on
the node itself, such as a full image filesystem.

## Placement and node pools

A node pool is a group of locations for running a workspace. A template can
limit which pools are available. In **New workspace → Run location**, leave
**Automatic (template default)** selected to use the template's default pool.
Search by pool or node name and expand a pool to see its nodes. Choose the
pool to let Kubernetes pick a node, or choose an individual node. A node
marked **manual only** must be selected directly when creating a workspace.

`GET /api/v1/node-pools` lists enabled pools, whether each pool can be selected as
a group, and the individually selectable nodes. On create, omit `node_pool`
for the template default; for a specific node, send both `node_pool` and
`node_name`. The workspace's `node_name` is the requested hostname; the runtime
endpoint reports the node where the Pod is running.

Administrators can open **Change workspace location** on a stopped workspace or use
`PUT /api/v1/workspaces/{workspace_id}/placement`. If its persistent Home or
retained temporary volume is tied to a node, the new placement must include
that node. Changing placement does not move storage.

## Updating the image

A workspace's image can be updated in place through
`PUT /api/v1/workspaces/{workspace_id}/image`, subject to the same Image
Contract v1 allowlist. On a stopped workspace the image is used at the next start.
For a ready workspace, send `restart: true` with the current `expected_generation`.
The update schedules a restart of its Pod, leaving the mounted Home and temporary
volume claims in place. Running processes and SSH sessions are interrupted; the
new image is available when the workspace returns to Ready.

## Runtime inspection

- `GET /api/v1/workspaces/{workspace_id}` — authoritative workspace state.
- `GET /api/v1/workspaces/{workspace_id}/runtime` — live runtime details, recent events, and the last memory resize failure.
- `GET /api/v1/workspace-runtimes` — live status and resource usage across visible workspaces.
