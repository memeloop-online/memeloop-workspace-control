---
id: administration
title: Administration in Settings
sidebar_label: Administration
sidebar_position: 6
---

# Administration in Settings

This page is for administrators setting up a team to use AI workspaces: define
the templates people create workspaces from, allow the images those templates
reference, assign roles and quotas, and review what changed. Find these tools under **Settings**, in the Organization and System categories. See the [Settings guide](./settings.md) for
navigation and personal settings. Every management operation is also available
through the REST API.

## Roles

MWC has three roles:

- **System administrator** — full control of images, users, organizations,
  node pools, and platform settings. Operation records have their own
  navigation entry.
- **Organization administrator** — manages members, quotas, locked injection
  items, and workspaces within their organization.
- **Member** — creates workspaces for themselves and manages their personal
  credentials. Members cannot delete workspaces, even their own.

**Workspace access is shared within an organization.** Adding a member can
give them access to other members' existing workspaces, not just one preview.
The following API key scopes apply even when someone else owns the workspace:

- `read_workspace` — list and view workspaces.
- `change_workspace_state` — start, stop and restart workspaces.
- `connect_workspace` — connect to workspaces and manage user-created
  [port mappings](./access.md).

Template restrictions, workspace state and access settings still apply.
Only the owner, an organization administrator or a system administrator with
the required permissions can terminate a process or
[shrink storage](./storage-shrink.md).

## Image allowlist (Image Contract v1)

Workspace images are default-deny. A system administrator must explicitly
allow each image before any template can reference it:

- `GET /api/v1/admin/images` — list allowed images.
- `PUT /api/v1/admin/images` — allow or update an image entry.

Allow standard platform images or reviewed third-party OCI images. Removing an
image from the allowlist does not stop running workspaces but blocks new ones
from referencing it.

## Templates

Templates are the unit users create workspaces from (see
[Workspaces](./workspaces.md)). Administrators can create, update, and delete templates. A template can be deleted when no workspace references it:

- `GET /api/v1/templates` / `POST /api/v1/templates`
- `PUT /api/v1/templates/{template_id}` / `DELETE /api/v1/templates/{template_id}`

## Users and organizations

- Users: `GET /api/v1/admin/users`, `POST /api/v1/admin/users`,
  `PUT /api/v1/admin/users/{user_id}`. Administrators can also list and revoke
  a user's API keys.
- Organizations: `GET /api/v1/organizations`, `POST /api/v1/organizations`,
  `PUT`/`DELETE /api/v1/organizations/{organization_id}`.
- Members: `GET /api/v1/organizations/{organization_id}/members`,
  `PUT`/`DELETE .../members/{user_id}`.
- Usage: `GET /api/v1/organizations/{organization_id}/usage-summary`.

List endpoints use cursor pagination (`limit`, `cursor`, `search`) and return
`items` plus an optional `next_cursor`.

## Database snapshots

`database export` writes an **unencrypted JSON file**. Treat the entire file
as a secret. Restrict access and use encrypted storage and secure transfer.

- `user_api_keys.token` contains the **plaintext API key** if retained, even
  for expired or revoked keys. Hash-only keys have no token to export.
- Account data, OIDC identities, plugin settings (`plugin_configurations.value_json`)
  and webhook URLs (`webhook_subscriptions.url`) are also readable without a key.
- Injection values (`injection_items`), webhook signing secrets
  (`webhook_subscriptions`) and workspace SSH private keys
  (`workspace_ssh_identities`) stay encrypted in their `ciphertext` fields.
  Keep the original `MWC_ENCRYPTION_KEY` separately to decrypt these fields
  after migration. It does not encrypt the snapshot itself.

## Quotas

Quotas cap resource consumption at both levels:

- Organization: `GET`/`PUT /api/v1/organizations/{organization_id}/quota`.
- User: `GET`/`PUT /api/v1/admin/users/{user_id}/quota`.

## Run locations and scaling

Open **Settings → System → Run locations** to manage the node pools that
templates and workspaces use. A location ID is stable and cannot be changed
after creation. Required hostnames restrict placement; preferred hostnames
influence scheduling when those nodes have room. Neither setting reserves
capacity. To keep a location assigned to existing workspaces while removing
it from new workspace choices, disable it.

![Run locations in System settings](/img/screenshots/run-locations-desktop.png)

![Location editor with required and preferred hostnames](/img/screenshots/run-location-editor.png)

- `GET`/`PUT`/`DELETE /api/v1/admin/node-pools[/{name}]` — manage node pools
  that templates and placements reference.
- `GET /api/v1/admin/scaling` — capacity and scaling overview.

## Operation records and observability

- **Operation records** remain a separate console navigation entry, not a
  searchable Settings section.
- `GET /api/v1/audit` — operation records for privileged actions (the API path
  retains its historical name).
- `GET /api/v1/events` — SSE stream of workspace and platform events.
- `GET /livez` / `GET /readyz` — probe endpoints on both listeners.
- `GET /metrics` — Prometheus metrics on the internal listener only.

## Webhooks

Signed outbound webhooks notify external systems of platform events:

- `GET /api/v1/webhooks` / `POST /api/v1/webhooks` — list and create
  subscriptions.

Deliveries are signed so receivers can verify authenticity.
