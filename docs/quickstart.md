---
id: quickstart
title: Quick start
sidebar_label: Quick start
sidebar_position: 2
---

# Quick start

Create a workspace, open a terminal, and run your coding agent in your project.

## Sign in to the console

- **Without OIDC**, enter your API key and choose **Sign in**.
- **With OIDC**, choose **Sign in with single sign-on**. If the console says
  your identity is not linked, choose **Link single sign-on**. Confirm with
  a current API key that has your MWC account's full permissions, then
  sign in again with single sign-on.

![Console sign-in options](/img/screenshots/sign-in.png)

## Create your first workspace

1. Open **Workspaces** and choose **New workspace**.
2. Under **Workspace template**, pick one with the tools your agent needs, and fill in **Name**.
3. Choose **Create** and wait until the workspace card shows **Ready**.
4. Open **Web Shell**, or choose **Add SSH connection** and copy the SSH command.
5. Clone your project or open its existing directory in the terminal, then run
   your agent. If the template includes Codex CLI, run `codex`.
6. When you are done, **Stop** the workspace. Files in Home persist across
   stop and start.

See [Workspaces](./workspaces.md) for the full lifecycle and
[Access](./access.md) for SSH details and publishing application ports.

## For administrators

### Run the control plane locally

For a **new local installation**, choose one binary. For Linux amd64, download
the archive and its `.sha256` companion from the same
[release](https://github.com/memeloop-online/memeloop-workspace-control/releases).
In a new directory containing only those downloads, run:

```bash
archive=(memeloop-workspace-control-v*-linux-amd64.tar.gz)
sha256sum -c "${archive[0]}.sha256" && tar -xzf "${archive[0]}"
mwc=./bin/memeloop-workspace-control
```

Alternatively, from the repository root with Node.js 24 and Rust 1.98,
build the console **before** the Rust binary:

```bash
(cd web && npm ci && npm run build)
cargo build --locked --bin memeloop-workspace-control
mwc=./target/debug/memeloop-workspace-control
```

Generate and save an API key in your password manager (for example, 32
random bytes encoded as hex). In the same Bash session, initialize SQLite
and create the first administrator **once**. Paste the key at the hidden prompt:

```bash
mkdir -p data
export MWC_INSTALLATION_ID=demo
export MWC_DATABASE_URL='sqlite://data/control-plane.sqlite?mode=rwc'
export MWC_LISTEN_ADDRESS=127.0.0.1:8080
read -rs -p 'Initial administrator API key: ' initial_key
printf '\n'
MWC_ADMIN_TOKEN="$initial_key" "$mwc" admin create-user --display-name Administrator --system-admin
unset initial_key
```

After the CLI confirms creation, start the server in the same directory
with the same environment:

```bash
"$mwc" serve
```

This local example assumes OIDC is off. Open `http://127.0.0.1:8080/` and
sign in with the saved API key. With OIDC enabled, follow the single sign-on
steps above, using the saved key to confirm the link. Rotate the key before
expiry (30 days by default). For subsequent starts, reuse the same
installation ID and database; do not create the administrator again.

### Kubernetes installation and upgrades

Follow the [Helm guide](https://github.com/memeloop-online/memeloop-workspace-control/blob/main/deploy/helm/memeloop-workspace-control/README.md)
for your release, including first sign-in against the deployed database.
Before upgrading, pause writes, stop controllers and back up the database,
matching keys and workspace volumes. Startup can migrate the database even
if the server never becomes ready. Rolling back Helm alone does not undo
migrations. If the old version needs the earlier state, reconcile later
writes before restoring the matching recovery point; otherwise they may be
lost. Verify access and data before reopening writes.

If an older JSON snapshot recorded `failed` jobs as `pending`, import cannot
recover their original status; re-export from the source database with the
fixed build on the same schema version, then import the new snapshot.

For [one workspace move](./storage-shrink.md#failures-and-recovery), manual
rollback applies only before cutover. After cutover, recover on the destination
and request a new move back when eligible. Neither requires a version rollback.

### Enable single sign-on

Set the chart's `oidc.origin`, `oidc.issuer`, `oidc.clientId`, and
`oidc.clientSecretName`. The Secret key defaults to `client-secret`; change it
with `oidc.clientSecretKey` if needed. Register
`<origin>/api/v1/auth/oidc/callback` on the identity provider's confidential
client. For a standalone binary, set `MWC_OIDC_ORIGIN`, `MWC_OIDC_ISSUER`,
`MWC_OIDC_CLIENT_ID` and `MWC_OIDC_CLIENT_SECRET` (from a secret manager)
before `serve`. Keep the database and installation ID used at bootstrap.
The origin is the public HTTPS origin **without** a trailing slash; terminate
TLS at a proxy forwarding to MWC. Copy the exact HTTPS issuer from discovery,
including its trailing slash if present.

The provider must advertise RS256 and S256 PKCE, with authorization, token
and JWKS endpoints on the issuer's origin. Linking requests `openid` with
`prompt=login` and `max_age=0`; return a fresh `auth_time` in the signed ID
token. Linking does not start a session: sign in again after confirming.

When OIDC is enabled, the web console requests the `mwc-session` scope at sign-in.
Configure the provider to include two signed ID token claims for that scope:
`mwc_session_expires_at` (the provider session's expiry as integer UTC epoch
seconds) and `mwc_session_browser_only` (a boolean that selects a cookie for the
browser session only). Both claims are required for sign-in. API keys still
authenticate API requests, but cannot sign you into the console directly.

For an authorized migration of an existing account, verify the opaque `sub`
against the same provider configured for MWC and verify the original MWC user
UUID independently. An operator with control-plane access and an authenticated
system-administrator key can run `memeloop-workspace-control admin
authorize-oidc-migration` against that installation. It reads a JSON object on
standard input with `operator_key`, `user_id`, `subject`, and `reason`. Feed the
key from the operator's credential store; keep it out of arguments, logs and
GitOps. The configured issuer is used. The approval expires in 24 hours. No
binding is created until a normal OIDC login proves that exact subject; the
original user, roles and CLI keys are unchanged. Both authorization and claim
are audited.

### Health checks and Kubernetes access

Health endpoints:

- `GET /livez` — process liveness.
- `GET /readyz` — database connectivity check.
- `GET /api/v1/system/info` — API version, installation ID and database mode,
  not the application release version.

The local console alone cannot provision workspaces. For Kubernetes, supply
`MWC_ENCRYPTION_KEY` (32 random bytes encoded as Base64) and a separate
`MWC_INTERNAL_AUTH_TOKEN` (at least 32 bytes) from a secret manager. Reuse
these values across restarts. With a working kubeconfig or service account,
set the following **before** starting the server:

```bash
export MWC_KUBERNETES_ENABLED=true
# Publish images/ttyd-ssh to a registry accessible to your nodes first.
export MWC_TTYD_IMAGE='registry.example.com/mwc/ttyd-ssh:1'
```

Shared Home and temporary data need no scratch class. For legacy split volumes,
keep `MWC_SCRATCH_STORAGE_CLASS_NAME` set to the existing class. MWC will not
create a separate temporary PVC using Home or the cluster default if it is unset.

### Create a workspace through the API

On a fresh installation, go to **Settings → Organization management →
Create organization** first. In a second Bash session, use the saved key
to check your identity. The helper passes the header over stdin:

```bash
BASE='http://127.0.0.1:8080'
read -rs -p 'API key: ' api_key
printf '\n'
mwc_api() {
  printf 'Authorization: Bearer %s\n' "$api_key" | curl -H @- "$@"
}
mwc_api "$BASE/api/v1/me"
```

1. **Allow an image.** Workspace images are default-deny (Image Contract v1). A
   system administrator must first allow an image through the admin console or
   `PUT /api/v1/admin/images`.
2. **Create a template.** Templates describe the image, resources, storage,
   network egress policy, and placement of a class of workspaces. Manage them
   in the console or through `POST /api/v1/templates`.
3. **Add credentials.** Define environment variables, files, or SSH public keys
   at organization, user, or workspace scope. See
   [Credentials and files](./credentials-and-files.md).
4. **Create the workspace.** Copy the organization, owner, and template IDs
   from the console or their API responses, then run:

   ```bash
   export ORG_ID='<organization-id>'
   export OWNER_ID='<user-id>'
   export TEMPLATE_ID='<template-id>'

   mwc_api -X POST "$BASE/api/v1/workspaces" \
     -H "Idempotency-Key: workspace-$(date +%s)" \
     -H 'Content-Type: application/json' \
     -d "{\"organization_id\":\"$ORG_ID\",\"owner_id\":\"$OWNER_ID\",\"name\":\"my-workspace\",\"template_id\":\"$TEMPLATE_ID\"}"
   unset api_key
   ```

5. **Connect.** Once the workspace is ready, connect over SSH, the browser
   terminal, or publish an application port. See
   [Access](./access.md).

## Next steps

- [Workspaces](./workspaces.md) — lifecycle, states, storage, placement.
- [API reference](./api.md) — API keys, scopes, pagination, events, webhooks.
- [Security model](./security-model.md) — what the platform guarantees.
