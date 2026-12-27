---
id: api
title: API reference
sidebar_label: API
sidebar_position: 7
---

# API reference

Use the REST API to drive MWC from your own tool or script — create and operate
workspaces, and manage keys, templates, and organizations. The API is versioned under `/api/v1`. Each deployment serves the
authoritative machine-readable contract at `GET /api/v1/openapi.json`; this
page explains how authentication, pagination, events, and errors work.

## Authentication

API consumers authenticate with personal API keys:

```bash
curl "$BASE/api/v1/me" -H "Authorization: Bearer $API_KEY"
```

Administrators manage user keys from **Settings → Organization → Users and
roles → Credential configuration**. Users manage their own keys from
**Settings → Personal → API keys**, or through `GET`/`POST /api/v1/me/api-keys`, `GET
/api/v1/me/api-keys/{key_id}/token`, and `DELETE
/api/v1/me/api-keys/{key_id}`. Rules:

- Every key carries at least one fine-grained scope.
- Expiry is a Unix timestamp at most 365 days in the future.
- Authorized system administrators with both `manage_system` and
  `manage_api_keys` can copy a user's retained key from the editor. Personal
  key list responses contain metadata.
- Keys can optionally be restricted to specific template IDs: `null` means no
  additional restriction, `[]` means the key cannot create workspaces from any
  template.

`GET /api/v1/me/api-keys/{key_id}/token` retrieves only the authenticated
user's own active, unexpired key. The authenticating key must have
`manage_api_keys`. Use `read_workspace` for workspace reads. A successful
response is `{"token":"..."}` with `Cache-Control: no-store`. Store tokens in a
credential manager. Missing, other-user, other-installation, revoked, and
expired keys return `404`. A key stored only as a hash returns
`409 api_key_token_unavailable`; create a replacement and update its clients
before revoking the old key. Failed authentication returns `401`; insufficient
scope returns `403`. The operation record identifies the key by ID.

Available scopes: `create_workspace`, `read_workspace`, `connect_workspace`,
`change_workspace_state`, `delete_workspace`, `manage_organization`,
`manage_members`, `manage_locked_injections`, `manage_system`,
`manage_api_keys`.

## Pagination

List endpoints use cursor pagination. Requests accept `limit`, `cursor`, and
`search`; responses return `items` and an optional `next_cursor`. Cursors are
server-generated and returned verbatim by clients — no offset arithmetic:

- `GET /api/v1/workspaces?organization_id=<id>`
- `GET /api/v1/organizations`
- `GET /api/v1/admin/users`
- `GET /api/v1/organizations/{id}/members`

## Endpoint map

| Area | Endpoints |
| --- | --- |
| Identity | `GET /api/v1/me`, `GET`/`PUT /api/v1/me/profile` |
| API keys | `GET`/`POST /api/v1/me/api-keys`, `GET .../api-keys/{key_id}/token`, `DELETE .../api-keys/{key_id}` |
| Workspaces | `GET`/`POST /api/v1/workspaces`, `GET /api/v1/workspaces/{id}`, `POST .../actions/{action}`, `PUT .../temporary-storage` |
| Templates | `GET`/`POST /api/v1/templates`, `PUT`/`DELETE .../{id}` |
| Injections | `GET`/`PUT`/`DELETE /api/v1/injections/{scope}/{scope_id}[/{key}]`, `POST .../batch-delete`, `POST /api/v1/injections/preview` |
| Access | `POST .../web-shell-tickets`, `GET`/`POST`/`DELETE .../port-mappings[/{id}]`, `POST .../open` |
| Organizations | `GET`/`POST /api/v1/organizations`, `PUT`/`DELETE .../{id}`, members, quota, usage-summary |
| Admin | `GET`/`POST /api/v1/admin/users`, `GET`/`PUT /api/v1/admin/images`, `GET`/`PUT`/`DELETE /api/v1/admin/node-pools[/{name}]`, `GET /api/v1/audit`, `GET /api/v1/admin/scaling` |
| Plugins | `GET /api/v1/plugins`, inspections, installs, configuration |
| Webhooks | `GET`/`POST /api/v1/webhooks` |
| Events | `GET /api/v1/events` (SSE) |
| System | `GET /api/v1/system/info`, `GET /api/v1/openapi.json`, `GET /livez`, `GET /readyz` |

To replace a template, send `yaml` with the edited document and `expected_yaml`
with the exact `yaml` returned by the catalog before editing. If someone has
changed the document, the API returns `409 template_update_conflict`. Read the
latest document and review the changes before saving again.

## Storage when creating a workspace

When creating or replacing a template, `spec.resources.disk_gib: 20` means
20 GiB total if `storage_policy` or its `temporary_storage_gib` is omitted.
An explicit extra 10 GiB counts once, for 30 GiB total. The sum must fit one
volume. Existing templates and workspace snapshots are not migrated. On PUT,
if both `expected_yaml` and the replacement omit scratch and `disk_gib` is
unchanged, the existing effective capacity is preserved. To set a new total,
change `disk_gib` or explicitly set `temporary_storage_gib: 0` when keeping
the same disk number. A stale baseline still returns `409 template_update_conflict`.

`POST /api/v1/workspaces` defaults to the same single volume as the web form
when both `resources` and `temporary_storage_gib` are omitted or `null`.
For a template with 20 GiB of Home and 10 GiB of scratch, the response reports
`workspace.resources.disk_gib: 30` and `workspace.storage_policy.temporary_storage_gib: 0`.
Home and temporary files share those 30 GiB, counted once against disk quota.

For a custom disk, set `resources.disk_gib` to the desired total. For example,
`27` requests one 27 GiB disk regardless of the template's old scratch capacity.
If an older client explicitly supplies `temporary_storage_gib`, those GiB are
added to `resources.disk_gib` (or to the template's Home size when `resources`
is omitted). A request for 20 + 10 GiB creates one 30 GiB volume.

Template-restricted keys also default to one shared volume. Existing authorization
rules still apply to explicit layouts: these keys can request only a shared volume
with the template's exact combined capacity and unchanged CPU, memory, and GPU.

## Organization disk usage

`GET /api/v1/organizations/{organization_id}/usage-summary` counts all non-deleted
workspaces visible to the key in `coverage.total_workspaces`, including stopped
ones. Only Home volumes mounted as `workspace-data` by a Pending or Running
workspace Pod with a usage sample contribute to the observed sum. A shared
Home and temporary volume counts once. Retained migration volumes do not count
just because they still have Home labels.

For example, with 16 measured workspaces and one stopped workspace,
`coverage.observed_disk_workspaces` is `16` out of `17` and
`coverage.observed_disk_bytes` is the sum for those 16. `actual.disk_bytes`
stays `null` and `availability.disk` is `unknown`. With full coverage the
observed sum and the total are equal.

With no samples the observed count is `0` and observed bytes are `null`.
A measured zero is `0` bytes. If the count is unavailable or inconsistent
with workspace counts, both observed fields are `null`.

## Events and webhooks

- **Server-sent events** — `GET /api/v1/events` streams workspace state
  changes and platform events for live dashboards.
- **Webhooks** — outbound deliveries to external HTTPS endpoints, signed so
  receivers can verify the sender.

## Errors and idempotency

Errors return a JSON body with a machine-readable code and message. Mutating
endpoints are idempotent where retries are expected (creation, actions), so
clients can safely retry on network failure.

For existing workspaces with a separate scratch volume, system administrators
can resize that volume while the workspace is stopped with
`PUT /api/v1/workspaces/{workspace_id}/temporary-storage`, providing
`temporary_storage_gib` (a positive whole number of GiB whose byte count
fits in a signed 64-bit integer) and
`expected_generation`. Include an `Idempotency-Key`; the accepted snapshot and
accounting update are reconciled on the next start.

## Adopt or bind an existing workspace Home PVC

`PUT /api/v1/workspaces/{workspace_id}/home-pvc` requires an unrestricted system
administrator with `manage_system`, an `Idempotency-Key`, and this JSON body:

```json
{
  "namespace": "memeloop-workspace-control",
  "claim_name": "migrated-home-20gi",
  "claim_uid": "the-current-pvc-uid",
  "capacity_gib": 20,
  "expected_generation": 13
}
```

The binding is workspace-specific `home_volume_binding`, never a reusable template
option. The namespace must equal the workspace runtime namespace. The claim must
exist, be Bound and non-terminating, and have the requested UID, filesystem mode,
and matching requested/actual whole-GiB capacity. Claims reserved by other
workspaces or referenced by another workload are rejected. Kubernetes API failure
fails closed. This endpoint does not create, resize, delete, or move a PVC.

Ordinary binding requires `Stopped`, no workspace Pod, and no Pod mounting the
target claim. A `Ready` workspace may instead **adopt its current Home**: its live
StatefulSet and Ready Pod must already mount that exact claim, with matching MWC
ownership, Pod controller UID, Home mounts, and no volume claim templates. Ready
adoption cannot switch to another volume. It rejects running reconcile jobs and
held workspace leases. Pending jobs do not block adoption: after the generation
CAS, they reload the workspace and use its persisted binding, not an old volume
snapshot. Do not stop an unadopted migrated workspace just to use this API.

An unpersisted custom Home blocks StatefulSet mutation during reconciliation and
defers the job without consuming failure attempts or changing workspace state.
If terminal job failure has marked the workspace `Failed`, this endpoint permits
the same adoption only when the live workload passes every Ready adoption check.
It atomically restores `Ready` with the binding and generation update, without
queueing reconciliation or changing the live volume. Running reconcile
jobs, a held workspace lease, and stale generations still reject recovery.

The operation holds the existing workspace lease and applies a generation CAS.
One database transaction persists namespace/name/UID/capacity, corrects both the
workspace template snapshot and accounting `disk_gib`, increments generation, and
writes an audit record. Stopped binding queues reconciliation; Ready adoption
does not queue it or directly modify the StatefulSet. An already-pending reconcile
may subsequently update the Pod template generation annotation and cause a rolling
restart; adoption does not guarantee zero downtime. New Pods still use the
persisted Home binding, never the old generated claim. GET workspace and runtime
allocation show the bound capacity;
runtime metrics resolve the bound claim by name and UID rather than the obsolete
generated claim. Missing/replaced claims never fall back to the old Home.

Responses: `200` success or idempotent replay; `400` invalid binding; `403` role,
scope, or template-restricted key; `409` generation/lease/state/ownership/reference
conflict; `422` missing or mismatched PVC; `502/503` unavailable Kubernetes. An
external Home PVC is retained when its workspace is deleted. Release both API and
reconciler support together before using this endpoint.

## Correct managed Home capacity after a migration

`PUT /api/v1/workspaces/{workspace_id}/home-capacity` corrects persisted Home
capacity/accounting to an existing managed PVC's actual size. It is not a PVC
resize or binding endpoint. It requires an unrestricted system administrator
with `manage_system`, an `Idempotency-Key`, and this body:

```json
{
  "capacity_gib": 40,
  "claim_uid": "the-current-managed-pvc-uid",
  "expected_generation": 19
}
```

The server derives `workspace-data-w-{short_id}-0` in the runtime namespace;
clients cannot select a different claim or namespace. The workspace must be
`Stopped`, have no Home binding and no Pod, and its owned StatefulSet must have
zero replicas and a managed Home claim template. PVC ownership labels and UID
must match; the claim must be Bound, non-terminating, filesystem-mode, and its
request and actual capacity must both equal the supplied whole-GiB size. Shared
references, PVC owner references, and StatefulSet claim-retention policies that
could delete the existing data volume are rejected. Kubernetes read failures
fail closed.

The operation holds the workspace lease and uses generation CAS. A transaction
updates only this workspace's `disk_gib`, template snapshot and accounting,
increments generation, records the verified claim UID in the audit log, and
queues reconciliation. `home_volume_binding` stays absent, the shared template
is unchanged, and the normal managed-PVC lifecycle is preserved. No Kubernetes
resources are mutated by the API, and no physical PVC expansion/shrink is issued.

After releasing this feature, stop each workspace through the normal action API,
wait for `Stopped` and Pod disappearance, then correct capacity using a freshly
read generation and PVC UID. Wait for the stopped StatefulSet's claim template
to reflect the new capacity before starting. Reconciliation may recreate the
StatefulSet to change its immutable template, but must retain the same data PVC;
verify its UID before and after restart. This is a single-replica maintenance
operation, not a zero-downtime migration or a request for an additional backup PV.

Responses follow `/home-pvc`: `200` success/replay; `400` invalid capacity/UID;
`403` restricted principal; `409` state, lease, generation, ownership or reference
conflict; `422` mismatched/missing PVC; `502/503` Kubernetes unavailable.
