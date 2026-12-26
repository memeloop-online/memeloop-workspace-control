---
id: access
title: "Access: SSH, web terminal, port mappings"
sidebar_label: Access (SSH / terminal / ports)
sidebar_position: 5
---

# Access: SSH, web terminal, port mappings

Ready workspaces can expose SSH, a web terminal, and HTTPS port mappings. The
available controls depend on the selected template and the deployment's access
configuration.

## SSH

Internal deployments can publish a per-workspace SSH port through
`workspace.internalSshHost`. Public deployments can route connections through
the standard OpenSSH jump host in `images/ssh-jump`. Authentication uses the
caller's key pair. Copy the connection details from the workspace page. Public
connections use the jump host; internal connections use the configured host
and assigned workspace port. Set `workspace.internalSshNodeHosts` to map a
Kubernetes node name to its reachable private DNS name or address when clients
should connect directly to that node. MWC uses the node of the running Pod;
workspaces on other nodes keep the shared host. The port and host key stay the same.

Inject additional public keys into the workspace with `ssh_public_key`
injection items (see [Credentials and files](./credentials-and-files.md)).

## Web terminal

The console shows the browser terminal when the deployment has a Web Shell
origin and the workspace template enables that access path. The terminal is
backed by ttyd:

1. The client requests a short-lived, single-use ticket with
   `POST /api/v1/workspaces/{workspace_id}/web-shell-tickets`.
2. The browser loads the terminal page. The gateway checks the ticket with
   the control plane when the browser opens the WebSocket, consuming it once.

With the MWC ttyd image, the first connection starts ttyd on demand. Each
terminal opens its own SSH session. Closing one tab leaves the others running;
ttyd exits shortly after the last connection closes. Opening a new terminal
does not restart the workspace or interrupt port mappings.

The hop into the workspace uses mutual TLS; the ttyd server build validates
client certificates, so only the platform proxy can reach the shell upstream.
Tickets expire quickly and cannot be reused.

## Port mappings

Port mappings are available when the deployment configures a mapping domain.
They publish an application port inside the workspace as an authenticated
HTTPS URL:

- `POST /api/v1/workspaces/{workspace_id}/port-mappings` — create a mapping
  with `internal_port` and an optional `display_name`. Send a unique
  `Idempotency-Key` header and reuse it for retries of the same request.
- `PUT /api/v1/workspaces/{workspace_id}/port-mappings/{mapping_id}` — edit a
  user mapping. To rename it, keep its port and subdomain unchanged.
- `GET /api/v1/workspaces/{workspace_id}/port-mappings` — list mappings with
  status and the stable `https_url`.
- `POST /api/v1/workspaces/{workspace_id}/port-mappings/{mapping_id}/open` —
  mint a one-time browser launch URL.
- `DELETE /api/v1/workspaces/{workspace_id}/port-mappings/{mapping_id}` —
  delete the mapping and immediately invalidate its tickets and sessions.

### Handing a link request to an agent

In **Port mappings**, expand the Agent section and copy the instructions.
They include the current workspace's API endpoint, not the operator's login.

1. Read `cat "$MWC_PORT_MAPPINGS_FILE"` in the workspace. Match the app's
   `internal_port` and return its `https_url` if already mapped. The file is
   updated asynchronously; `MWC_PORT_MAPPINGS_JSON` is a session snapshot.
   `configured` describes a route, not a successful application health check.
2. For a new mapping, an agent with an authorized Bearer key can GET the
   endpoint to check for recent changes, then POST JSON such as
   `{"internal_port":3000,"display_name":"Research UI"}` while the workspace
   is ready. Use the app's actual port and the requested label. The key needs
   `connect_workspace` in the organization and access to the template.
   A workspace does not receive that permission from the file. Without a
   credential, ask the user to add the port and label in the console.
3. The creation response includes `id` and `https_url`. GET the same list
   endpoint and check the matching `id` for `ready` before reporting success.
   Share the stable `https_url`; never share a bootstrap ticket or API key.

### How it works

- Copy or bookmark the stable `https_url`, not a one-time launch URL.
  With `MWC_OIDC_ORIGIN` or, for non-SSO deployments, `MWC_PORT_LOGIN_ORIGIN`
  set to the HTTPS console origin, opening
  a link in a fresh browser takes you to MWC for sign-in and access checks,
  then returns to the mapped path and query. The gateway forwards `Accept`
  and Fetch Metadata to distinguish page navigation from API requests.
- Each mapping receives a dedicated hostname under the MWC console domain.
  For `https://workspace.example.com`, set `public.portMappingDomain` to
  `workspace.example.com`. A mapping with subdomain `preview` opens at
  `https://p-preview.workspace.example.com`. Higress routes it to a
  ClusterIP Service in front of the workspace. Mappings never use NodePort or
  hostPort.
- The one-time launch URL performs a single browser exchange and then sets a
  `__Host-mwc-port-session` cookie (`HttpOnly`, `Secure`, `SameSite=Lax`).
  Subsequent requests are authorized by the gateway's external-auth check
  against the control plane.
- Deployment requires wildcard DNS for `*.<portMappingDomain>` and a wildcard
  certificate configured centrally in the Higress `credentialConfig` (with
  `fallbackForInvalidSecret`). Certificate private keys are never copied into
  workspace namespaces.

When changing the domain, provision DNS and TLS for the new wildcard first.
For example, `*.example.com` does not cover `p-preview.workspace.example.com`.
The API serves one suffix. First set `public.portMappingTransitionDomain`
to the new suffix and confirm gateway authorization covers both domains.
Then swap `public.portMappingDomain` and `public.portMappingTransitionDomain`
so the old routes remain protected during the transition.
The old hosts may return 401 once the API uses the new suffix.
After updating the console configuration, refresh each running workspace's
routes by saving one user-managed mapping with its existing settings.
If all mappings are managed by the desktop template, restart the workspace
at a convenient time. Stopped workspaces refresh on their next start.
Check that the API's
`https_url` and the Ingress host agree and that a fresh browser must sign in.
Retire old routes before clearing `public.portMappingTransitionDomain`. A bookmark
redirect, if needed, should match only the previously assigned hosts.
