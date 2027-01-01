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

In **Workspaces**, select **Diagnostics and repair** on the card toolbar to
refresh runtime data without signing in over SSH. **Event log** is a separate
button on the same row. Expand **Environment details** to find **Workspace short ID**.

On a disk alert, **Adjust capacity** opens **Adjust storage** directly.
This dialog only changes capacity. For cleanup suggestions, use the workspace
agent workflow below.

If SSH stops responding while the workspace shows **Running**, check the SSH
greeting probe. A timeout, high memory use (at least 95% of the container
limit) and disk alerts are separate clues.

1. In **Diagnostics and repair**, select **View top processes**. Each
   click samples up to five processes by resident memory (RSS). Check the
   name and PID; shared memory can count more than once.
2. To stop a job you recognize, select **End process → Confirm** on its row.
   Unsaved work may be lost. MWC sends `SIGTERM` to that process and samples
   again automatically. **Termination request sent** does not guarantee exit.
3. If sampling fails, the selection expires or delivery is uncertain, select
   **Retry sampling** and check the new list. A fallback sample is read-only;
   select **View top processes** again for a fresh sample.

When available, the same sample shows **I/O wait time** for the main workspace
container. The percentages are averages over 10, 60 and 300 seconds: `some`
means at least one task was waiting for I/O; `full` means all non-idle tasks
were waiting. These are not node disk utilization or proof of which workload
caused a delay. Missing pressure data does not mean zero wait.

**No “View top processes” button?** Inspection requires a running workspace without
Restricted SSH, administrator opt-in, and read and connect access. Select
**Refresh runtime data** in the panel or **Event log** on the card toolbar.

**No “End process” button?** Administrators must also enable `workspace.processTermination`.
Only the workspace owner, organization admins and system admins with the above
access can end eligible workspace-user processes. If the container denies
signals, the list is read-only. **Restart** requires permission to change
workspace state and interrupts **all programs and terminals**.

`GET /api/v1/workspaces/{workspace_id}/runtime?processes=true` returns
`top_processes` and optionally `io_pressure` (`some` and `full`, each with
`avg10`, `avg60`, `avg300` in percent) from the same exec. Guarded deployments
must render the exact-command policy from the matching release when upgrading
the sampling scripts. Eligible rows may include a single-use
`termination_token` valid for 60 seconds.

### Optional handoff to a workspace agent

1. In **Diagnostics and repair**, expand **Let an agent analyze files that can be cleaned up**
   and select **Copy for agent**. Paste the request into an agent already authorized
   in this workspace. Keep the panel open. The request includes workspace and proposal IDs, available SSH, alert
   and disk facts, read-only commands and a JSON reply example. It does not
   include the process table, command lines, credentials or event text.
   Copying again keeps the same snapshot and proposal ID, even when runtime
   data refreshes. **Regenerate request** takes the latest snapshot, assigns a
   new ID and clears the reply, selection and confirmation. Old replies no
   longer match.
2. Paste the agent's JSON reply into the panel, with or without a Markdown
   JSON code fence. Check each numbered target, reason,
   estimated space and recovery advice. These are the agent's estimates, not
   guarantees. An empty `items` array means no cleanup is recommended.
3. Select only the targets you approve and confirm to generate a list. Review
   the preview before choosing **Copy approval list**. Only the selected item
   numbers and targets accompany the IDs. Return it to the same agent in the
   same conversation, then select **Refresh runtime data** to check the result.

MWC does not contact a model, run pasted commands or grant new permissions.
Changing the selection or editing the reply invalidates the preview, not copies
already shared. Closing the panel, switching to **Event log** or leaving the workspace list discards the
draft. If IDs no longer match, start with a fresh request. If clipboard access
is blocked, select and copy the displayed text manually.

### Process inspection for administrators

Routine diagnostics require no exec access.
Helm defaults to `workspace.processInspectionMode: named`.
In `named` mode, an empty `workspace.processInspectionPods` list disables inspection; each exact
Pod name grants the controller exec access to **all containers in that Pod**.
For automatic coverage, follow the [guarded rescue guide](https://github.com/memeloop-online/memeloop-workspace-control/blob/main/deploy/guarded-rescue/README.md).
Independently protect and verify the admission policy and binding before
granting namespace-wide exec and enabling `guarded`.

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
| `prepull_image` | System administrators only. Pre-pull the template image and its updates in allowed pools, including pools explicitly limited to manual-only nodes. |
| `buildkit` | Enable an in-workspace BuildKit daemon for image builds. It starts alongside SSH and reports its own health. |
| `storage_policy.temporary_storage_gib` | Extra GiB from older clients, included in the total disk size at creation. For new templates set it to `0` and put the total in `resources.disk_gib`. |
| `cluster_access` | Whether the workspace receives Kubernetes API credentials. |
| `egress_policy` | `unrestricted` or `internet_only` network egress. |
| `runtime_class_name` | Optional Kubernetes RuntimeClass (for example a sandboxed runtime). |
| `placement` | `allowed_node_pools` and `default_node_pool` scheduling constraints. |
| `desktop` | Optional browser desktop endpoint. |

Update a template with `PUT /api/v1/templates/{template_id}`. Delete it when no workspace references it.

Enable image pre-pulling in the template editor to cache the workspace image,
ttyd and, when enabled, BuildKit. In each allowed pool, MWC excludes manual-only
nodes unless the pool explicitly selects only those nodes by hostname or required
host list. A hostname must also match the required list if one is set.

For example, a general pool contains automatic node A and manual-only node B.
Only A pre-pulls images. If the template also allows a dedicated pool containing
only B, both nodes pre-pull images. Users still select B manually at creation.

After an upgrade, existing templates with pre-pulling enabled also warm these
explicitly targeted pools without a template edit. MWC follows changes to the
template's image reference and placement, not overwrites of the same registry tag.
Use a new tag or digest for each update. MWC removes obsolete pre-pull jobs and
keeps images shared by other enabled templates in the plan.

Change **Build service → Image building** in workspace settings. While running,
the selection applies the next time you stop and start the workspace. SSH and
current builds keep running. Select the current value again to cancel the change.
While stopped, the setting applies directly. Leave BuildKit off if CI handles
all your image builds. Restricted SSH workspaces do not support BuildKit.

For `PUT /api/v1/workspaces/{workspace_id}/settings`, send `buildkit_on_start`
to schedule a change while running, or `buildkit` to change a stopped workspace.
The workspace response reports `buildkit` separately from the pending
`buildkit_on_start`. Omit both when editing unrelated settings.

## Storage

New workspaces use one disk. Home, `/tmp` and build caches share the same
capacity, counted once in usage and quotas. Home persists across stops and
starts. When the storage class supports expansion, use the workspace storage
settings to grow the disk without restarting.

For `POST /api/v1/workspaces`, set `resources.disk_gib` to the total. If you
use the template defaults, an older template with 20 GiB of Home and 10 GiB
of scratch gives you a single 30 GiB disk. An older client that explicitly
sends a positive `temporary_storage_gib` adds those GiB to the disk.
Existing workspaces retain their layout until [migrated](storage-shrink.md).

### Grow Home while running

When the workspace is `ready`, its owner, an administrator of its organization
or a system administrator can grow Home in place. Enter the **new total** in
whole GiB: to grow from 30 to 45 GiB, enter `45`, not `15`.

MWC accepts only storage classes with `allowVolumeExpansion: true` and a
TopoLVM (`topolvm.io`) or Longhorn (`driver.longhorn.io`) CSI provisioner.
Other provisioners return `422 workspace_storage_growth_unavailable` before
queuing. The mounted filesystem must also support online growth: the flag
alone does not guarantee it. MWC does not restart the workspace to remount
the volume, so a job can wait indefinitely in `FileSystemResizePending`.

MWC reserves the new total against the owner's and organization's configured
quotas when it queues the request. The template size is a creation default,
not a growth limit. If quota is exceeded, choose a smaller increase or ask
for more quota. The displayed capacity changes only after expansion completes.

`POST /api/v1/workspaces/{workspace_id}/storage-growth` takes an `Idempotency-Key`
and, for example, `{"volume":"home","capacity_gib":45,"expected_generation":3}`.
Use the current generation. `202` means queued. Use `GET` on the same path
to check the latest job. POST requires `change_workspace_state`, GET requires
`read_workspace`, and the key must allow the workspace's template.
System administrators with unrestricted `manage_system` can also use both
methods for Home and legacy separate temporary volumes. Other authorized
readers receive `null` if there is no job or the latest job is for that
separate volume.

### What happens when the disk fills up

For a 30 GiB workspace, the storage backend enforces the limit:

| Backend | Boundary | Write at the limit |
| --- | --- | --- |
| Local ext4 project | A directory tree with an enforced project quota on a shared filesystem | `EDQUOT` when the project's block or inode quota is exhausted |
| TopoLVM or Longhorn filesystem volume | The workspace's own filesystem on a block volume | Typically `ENOSPC` when that filesystem runs out of space or inodes |

Remove files inside the workspace to free space. Neither error by itself is
a Pod eviction request. If the backing disk or thin pool fills first, other
workspaces on it can also be affected.

For local storage, the operator can select a class by pool or by pool and
explicit node. A `development/chenhouse` mapping alone does not apply to
automatic placement in `development`, even when the scheduler picks
`chenhouse`. Existing claims keep their storage class. The Longhorn option
uses a separate pool mapping.

### Node storage

On the standard runtime, container logs and writes outside mounted volumes use
node storage. MWC sets `ephemeral-storage` requests for scheduling, not fixed
limits for the workspace or BuildKit containers. These requests do not reduce
the workspace disk capacity. Existing Pods retain their original settings
until replaced.

Node-wide disk pressure can still cause Kubernetes to evict
Pods, and a memory limit can cause an out-of-memory kill.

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

For a `ready` workspace, a system administrator can use the same API with an
`Idempotency-Key` and a body such as `{"node_pool":"unified","expected_generation":4}`.
Omit `node_name` to keep the current selection (automatic or pinned). The enabled
pool must be allowed by the current template and match the running node, including
its labels. MWC needs read access to the Pod and Node. The change advances the
workspace generation without rolling the Pod or touching PVCs. The next MWC
workload rollout uses the new pool. On 409, refresh and retry after pending changes
finish; to change nodes, stop the workspace first.

## Request a GPU

Choose a regular template with the software you need. Select a node pool
and enter the GPU count (for example, `1`). Select a **hostname** if you
need a particular device in a mixed pool. To
change the count later, stop the workspace, edit its resources and start it
again. The image stays the same; requesting a device does not install drivers
or application libraries.

For `POST /api/v1/workspaces`, send `node_pool` and optionally `node_name`. Omit
`resources` to inherit the template GPU count, or send the full `resources`
object with `cpu_millis`, `memory_mib`, `disk_gib` and `gpu_count`. A
template-scoped key must keep the template's GPU count.

For a positive count, MWC looks up the selected hostname or, if omitted,
the pool's exact hostname selector in Helm `workspace.gpuByNode`. Otherwise,
MWC can use a pool's required host list if at least one host remains after
excluding manual-only nodes and all remaining hosts map to the same device
resource and optional RuntimeClass. A preference alone is not a requirement.
Mixed or unknown mappings fall back to `nvidia.com/gpu` without a runtime
override. An explicit template `runtime_class_name` takes precedence. A count
of zero skips the mapping entirely.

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
