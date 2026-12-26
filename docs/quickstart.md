---
id: quickstart
title: Quick start
sidebar_label: Quick start
sidebar_position: 2
---

# Quick start

Create a workspace, open a terminal, and run your coding agent in your project.

## Sign in to the console

Open your team’s MWC console and enter your API key. Choose **Sign in** or
**Sign in with API key**. If your team uses single sign-on, you can choose
**Sign in with single sign-on**.
The first time you connect an identity, choose **Link single sign-on** and
confirm with a current API key that has your MWC account's full permissions.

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

MWC is a single Rust binary. Create the database directory and an initial
system administrator before starting the server:

```bash
mkdir -p data
export MWC_ADMIN_TOKEN="$(openssl rand -base64 32)"

cargo run -- \
  --installation-id demo \
  --listen-address 127.0.0.1:8080 \
  --database-url 'sqlite://data/control-plane.sqlite?mode=rwc' \
  --instance-id local \
  admin create-user --display-name Administrator --system-admin
```

`MWC_ADMIN_TOKEN` is the initial API key. Save it in your password manager.
For encrypted injections and signed webhooks, set two independent random
values before starting the server:

```bash
export MWC_ENCRYPTION_KEY="$(openssl rand -base64 32)"
export MWC_INTERNAL_AUTH_TOKEN="$(openssl rand -base64 32)"
```

Start the server in the same terminal with the same database and installation
settings:

```bash
cargo run -- \
  --installation-id demo \
  --listen-address 127.0.0.1:8080 \
  --database-url 'sqlite://data/control-plane.sqlite?mode=rwc' \
  --instance-id local
```

The web console is served from the same listener. For production deployment on
Kubernetes, use the Helm chart under `deploy/helm/memeloop-workspace-control`
in the repository, and inject the encryption and internal-auth values from
Secrets; the chart wires them into the control plane.

### Enable single sign-on

Set the chart's `oidc.origin`, `oidc.issuer`, `oidc.clientId`, and
`oidc.clientSecretName`. The Secret key defaults to `client-secret`; change it
with `oidc.clientSecretKey` if needed. Register
`<origin>/api/v1/auth/oidc/callback` on the identity provider's confidential
client.

When OIDC is enabled, the web console requests the `mwc-session` scope at sign-in.
Configure the provider to include two signed ID token claims for that scope:
`mwc_session_expires_at` (the provider session's expiry as integer UTC epoch
seconds) and `mwc_session_browser_only` (a boolean that selects a cookie for the
browser session only). Both claims are required for sign-in. Existing CLI API keys
are still accepted by the API.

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
- `GET /api/v1/system/info` — version and installation metadata.

Workspace provisioning also requires Kubernetes access. Run the process with a
working kubeconfig or service account and set:

```bash
export MWC_KUBERNETES_ENABLED=true
# Publish images/ttyd-ssh to a registry accessible to your nodes first.
export MWC_TTYD_IMAGE='registry.example.com/mwc/ttyd-ssh:1'
export MWC_SCRATCH_STORAGE_CLASS_NAME='local-nvme-scratch'
```

### Create a workspace through the API

Point the examples at the running server and the saved initial key:

```bash
export BASE='http://127.0.0.1:8080'
export API_KEY='<saved MWC_ADMIN_TOKEN value>'
curl "$BASE/api/v1/me" -H "Authorization: Bearer $API_KEY"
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

   curl -X POST "$BASE/api/v1/workspaces" \
     -H "Authorization: Bearer $API_KEY" \
     -H "Idempotency-Key: workspace-$(date +%s)" \
     -H 'Content-Type: application/json' \
     -d "{\"organization_id\":\"$ORG_ID\",\"owner_id\":\"$OWNER_ID\",\"name\":\"my-workspace\",\"template_id\":\"$TEMPLATE_ID\"}"
   ```

5. **Connect.** Once the workspace is ready, connect over SSH, the browser
   terminal, or publish an application port. See
   [Access](./access.md).

## Next steps

- [Workspaces](./workspaces.md) — lifecycle, states, storage, placement.
- [API reference](./api.md) — API keys, scopes, pagination, events, webhooks.
- [Security model](./security-model.md) — what the platform guarantees.
