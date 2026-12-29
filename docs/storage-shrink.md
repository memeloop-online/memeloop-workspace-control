---
id: storage-shrink
title: Shrink workspace storage
sidebar_label: Storage shrink
---

# Shrink workspace storage

If a workspace's Home or temporary disk is larger than it needs to be, you can
shrink it and keep the files on it. The control plane creates smaller
claims, stops the workspace, copies the contents offline, verifies the
replacement, and atomically exchanges the bindings. A workspace that was
originally Ready is restored; one that was stopped stays stopped. Both durable
Home and CSI temporary storage can be shrunk when they use separate volumes.

Ordinary shrink and node moves require independent source volumes. This rules
out both dynamic single-volume workspaces (`temporary_storage_gib: 0`) and
workspaces whose Home and temporary bindings refer to the same PVC, even if
both report a positive capacity. Copying the PVC root as Home would include
the temporary directory and change the layout. Where supported, expanding
the shared volume increases its total capacity without splitting it. A system
administrator can move just Home from a shared TopoLVM volume to a prepared
local ext4 project volume.

## Enable the feature

An administrator must build and review the dedicated helper described in
`images/storage-shrink`, then configure its immutable image digest:

```yaml
workspace:
  storageShrink:
    helperImage: registry.example/mwc-storage-shrink@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
    xattrPolicy: posix-user
    longhornNamespace: longhorn-system
```

The digest is illustrative: replace it with the actual reviewed artifact. The
workspace image is never trusted as a migration helper. No runtime dependency
installation or network download occurs in a helper Pod. Leaving the image or
the explicit xattr policy unset disables creation with `503`, without stopping
the workspace. The Helm chart grants the additional PV, StorageClass and Longhorn
read permissions only when a helper is configured.

Source claims must be filesystem CSI volumes. A live generic ephemeral scratch claim
is retained before its Pod is stopped, and subsequently uses an explicit binding.
Its contents therefore survive the migration and subsequent Pod replacement.
Node-local `emptyDir` is refused because stopping would destroy its contents.
To shrink scratch on a stopped workspace, a retained scratch binding must exist;
otherwise start the workspace before requesting the operation.

Supported metadata is numeric ownership, modes, nanosecond modification times,
symlinks, hardlink equivalence, POSIX ACLs and `user.*` extended attributes. Visible
unsupported xattrs fail verification. `trusted.*` cannot be certified without
elevated privileges: configuring `posix-user` is an explicit administrator
attestation that unsupported namespaces are not used. No `SYS_ADMIN` capability
is granted. Unsupported special files, inaccessible metadata, or copy errors fail
closed rather than silently excluding data.

## Start a one-click operation

Use the console's storage shrink action, review the downtime and irreversible
source-reclamation warning, and choose the desired integer GiB sizes. The console
can send `reclaim_source: true` so the durable background job finishes recovery
and source reclamation even if the browser closes.
The console entry is hidden while the workspace transitions between states
(`starting`/`stopping`); reopen it once the state settles to follow progress —
the operation itself is unaffected, and the backend rejects overlapping requests.

The API also supports retaining backups by default:

```http
POST /api/v1/workspaces/{workspace_id}/storage-shrink
Authorization: Bearer API_KEY
Idempotency-Key: unique-request-key
Content-Type: application/json

{"home_gib":20,"temporary_storage_gib":8,"expected_generation":12,"reclaim_source":true}
```

Omit either size to leave that volume's capacity unchanged. At least one target
is required. Each target must be positive, smaller than the current capacity and
strictly larger than measured offline usage. The worker uses the greater of
allocated file bytes and filesystem-used bytes, then checks the destination's
actual free bytes and free inodes. It does not impose an arbitrary percentage
headroom requirement. Sparse files and hardlinks remain sparse/hardlinked.

The endpoint returns `202` with a durable operation object. Repeat the same
idempotency key and body to replay the response; conflicting reuse returns `409`.
The workspace owner, an organization administrator or a system administrator may
request the operation with `change_workspace_state`, subject to template-key
restrictions. Status requires `read_workspace` and the same ownership/admin
boundary; unrelated organization members cannot inspect another owner's operation.

## Follow progress and understand capacity

`GET /api/v1/workspaces/{workspace_id}/storage-shrink` returns the latest operation
or `null`. It contains the operation ID, phase, error, source/destination claim
identities, used bytes/inodes and verification evidence. Phases are:

`queued → stopping → measuring → copying → verifying → switching → resuming`

In `queued`, a credential-free, no-volume Pod checks helper tools before downtime.
The StatefulSet controller must observe `Retain` for both deletion and scale-down
before validated Pod owner references are removed from source claims. Lifecycle,
placement, image and storage mutations are transactionally blocked while an
operation is active; ordinary reconciliation cannot race the migration.

For a running two-volume TopoLVM workspace, the controller seeds the destination
from separate Home and temporary volume clones while the workspace runs. The seed
does not authorize cutover. After the source stops and releases its original
claims, the controller updates both destination volumes from those original
claims. It exchanges bindings only after all selected volumes pass verification.
A slow transfer can continue past ten minutes without discarding its progress.

For a Home-only project move, the shared TopoLVM source can be dynamic
(`temporary_storage_gib: 0`) or have two explicit bindings to the same PVC.
A system administrator with `manage_system` and no template restriction sets
`home_gib` to the target capacity and omits `temporary_storage_gib`. In
`move_to.local_project`, set both `source_home_uid` and `source_temporary_uid`
to the actual source PVC UID and `discard_temporary: true`. Only `home/` is
copied; the target temporary directory starts empty. A running workspace uses
one Home clone, stops for the final pass and returns to Ready after cutover.

For a **stopped** workspace with a separate Home volume and no temporary
binding or temporary PVC, use the same project move with `discard_temporary: true`
and omit `source_temporary_uid`. Set `source_home_uid` to the Home PVC UID.
The controller copies the root of that volume and keeps the workspace stopped.
For example, a 20 GiB Home and an unused 10 GiB temporary allocation can move
to one prepared 30 GiB project volume. If a temporary PVC exists, supply its
actual UID instead. Repeating the Home UID means the source already uses a
shared layout, where `home/` is a subdirectory.

Online project moves fully verify the snapshot copy while the workspace runs.
During downtime the final pass compares all paths, sizes and metadata, but
hashes only selected contents:
files changed since operation creation (by source change time with a clock
margin), changed directory subtrees and hardlink contents.

An administrator upgrading the workspace's temporary storage runtime on the
same node can reuse an existing XFS claim in the configured managed scratch
class. The workspace briefly stops while the original files are moved into the
managed layout within that claim. Its Home, temporary storage capacity and claim
identity stay the same. Only an incompatible scratch class needs a replacement
claim. Before switching runtimes, a failed conversion restores the original
layout before restarting the workspace. If startup fails after the switch, the
workspace stops with its current volume and any new writes intact.

With `reclaim_source: false`, success becomes `completed`, with
`sources_retained: true` and `reclaimable: true`. **This is recovery success, not
freed backend capacity.** Both old and new allocations remain until confirmation.
Verify your files and application before explicitly discarding the old volumes:

Another shrink is blocked with `409` while a completed operation retains a
reclaimable backup, so that the latest-operation status cannot hide an older
backup awaiting confirmation. Workspace deletion also cleans recorded bindings
and backups, durably capturing any missing PV identity before deleting a claim.

```http
POST /api/v1/workspaces/{workspace_id}/storage-shrink/confirm
Idempotency-Key: unique-confirmation-key
Content-Type: application/json

{"operation_id":"OPERATION_UUID"}
```

With original one-click consent or explicit confirmation, the job enters
`reclaiming`. It verifies PV UID, claimRef UID, storage class and CSI driver/handle,
changes only the verified old PV to `Delete`, and deletes the old claim using UID
preconditions. Released orphan PVs use the same identity-preconditioned cleanup.
It waits for PVC/PV disappearance and, for Longhorn, the captured backend Volume
UID to disappear. Only then is the phase `reclaimed` with
`sources_retained: false`. Longhorn `Retain` sources therefore do not silently
remain allocated while the product claims to have freed space.

## Failures and recovery

For a cross-node move, the worker retries from the recorded phase. If retries
run out, the move pauses with an error, retaining the source, destination and
operation lock. A workspace already stopped for cutover stays offline.
After fixing the cause, use **Continue migration** or POST to
`/api/v1/workspaces/{workspace_id}/storage-shrink/recover` with
`{"operation_id":"…","rollback":false}`. This reuses the same operation.
Before switching, an explicit rollback (`rollback:true`) abandons the move
and restores the original workspace state. After switching, resume on the
destination to preserve new writes.

In **Edit workspace → Storage**, a paused cleanup or rollback offers
**Continue recovery**. This resumes the interrupted step. API clients should
read `paused` from `GET /api/v1/workspaces/{workspace_id}/storage-shrink`:
an error can remain visible while recovery is running. When `paused` and
`recovery_only` are both true, send the same recovery request with
`rollback: false`, even for an interrupted in-place shrink. A completed
manual return leaves the move marked `failed`; check that it is no longer
paused, `switched` is false, and the original workspace is back in its
previous state (Ready or stopped).

For a local project move, a failed ownership probe can use the queued phase's
one automatic helper reset. If the move pauses, correct the cause before
continuing. The worker can then replace the failed probes on the same target
and source clones. A missing or replaced probe is not proof of failure.

Reclamation failures return to `completed` with an error and leave the recovered
workspace running. Confirmation may be retried safely even if one old claim has
already been deleted. Reclamation never rolls back onto deleted sources.
`rolling_back` stays active until offline safety can be established; an external
mount, altered UID or changed ownership requires administrator attention rather
than unsafe cleanup. Each migration phase has a 24-hour deadline.

Helper source mounts are read-only, use no workspace injections or service-account
token, and have a distinct component selector. A validated deny NetworkPolicy is
created before execution and rechecked on reuse. NetworkPolicy rules are additive;
cluster-level allow policies and CNI enforcement remain operator responsibilities.
The dedicated helper is trusted, not an arbitrary workspace image.

Workspace deletion also removes product-managed migration bindings, retained
scratch claims and backups using their recorded identities. The older temporary
storage-size update endpoint cannot rewrite the quota of a retained explicit
binding; use the shrink operation instead.
