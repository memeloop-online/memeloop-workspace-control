---
id: security-model
title: Security model
sidebar_label: Security model
sidebar_position: 9
---

# Security model

This page covers workspace isolation, network and cluster access, how MWC
stores credentials, and what administrators configure at deployment.

## Isolation

- **Workload isolation** — every workspace is a separate Kubernetes workload
  with its own durable volume. Templates can select a sandboxed
  `runtime_class_name` (for example a gVisor RuntimeClass) for stronger
  kernel isolation.
- **Network isolation** — the template's `egress_policy` selects
  `unrestricted` or `internet_only`. The platform renders a NetworkPolicy
  selecting the workspace's own Pod labels, even when workspaces share a
  namespace. A namespace boundary alone is not the isolation mechanism.
- **Cluster access** — `cluster_access: false` templates give the workspace
  no Kubernetes API credentials.

## Supply chain

- **Default-deny images** — no workspace can be created from an image that a
  system administrator has not explicitly allowed (Image Contract v1).
- **Reviewed templates** — users create workspaces only from templates; they
  cannot inject arbitrary images, resources, or host paths.

## Authentication and authorization

- **RBAC** — system administrator, organization administrator, and member
  roles with distinct permissions.
- **Scoped API keys** — keys carry fine-grained scopes, mandatory expiry
  (≤ 365 days), and optional template restrictions. Personal key lists return
  metadata. The owner or an authorized administrator can retrieve a retained
  key value with **Copy**. See [Settings](./settings.md) to replace an older key
  stored only as a hash.
- **Short-lived tickets** — web terminal and port-mapping sessions are
  established through single-use tickets, then held in `HttpOnly`, `Secure`,
  `SameSite=Lax` session cookies.

## Data protection

- **Encryption at rest** — sensitive injection values are stored with
  AES-256-GCM envelope encryption when `MWC_ENCRYPTION_KEY` is configured.
- **Mutual TLS** — the hop from the gateway/proxy into the workspace web
  terminal validates client certificates.
- **Secret hygiene** — wildcard certificates for port mappings are held by
  the gateway only; private keys are never copied into workspace namespaces.
- **Operation records** — privileged administrative actions are recorded as
  operation records; the API endpoint retains the historical `/api/v1/audit` path.

## Deployer responsibilities

- Inject `MWC_ENCRYPTION_KEY` and `MWC_INTERNAL_AUTH_TOKEN` from a Secret,
  not from shell history.
- Restrict template `egress_policy`, `cluster_access`, and runtime class to
  reviewed values for external tenants.
- Bind automation API keys to the specific template IDs they need.
- Keep the gateway external-auth and wildcard-certificate configuration under
  change control.
