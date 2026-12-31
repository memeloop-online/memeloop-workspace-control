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
connections use the jump host; by default, internal connections use the configured host
and assigned workspace port. Set `workspace.internalSshNodeHosts` to map a
Kubernetes node name to its reachable private DNS name or address when clients
should connect directly to that node. MWC uses the node of the running Pod;
workspaces on other nodes keep the shared host. The port and host key stay the same.

Set `public.sshHost` to the jump host's lowercase DNS name or IPv4 address.
Use `ssh.example.com` to let OpenSSH choose the port, or append `:port`
(1–65535), for example `10.50.0.1:2222`. MWC includes the address in `-J`
and `ProxyJump`. The workspace port (`-p` or `Port`) stays unchanged.

With `workspace.internalSshViaJump: true`, existing and new Internal
workspaces also use the shared jump host. Keep the original `Host` and
`HostKeyAlias` when updating a saved connection. Verify the jump host key
separately from the workspace key. Administrators can keep direct ports open
while clients switch by retaining `workspace.internalSshHost`.

Inject additional public keys into the workspace with `ssh_public_key`
injection items (see [Credentials and files](./credentials-and-files.md)).

### When a jump connection becomes available

The jump host connects to the workspace's Kubernetes Service. On creation,
start or restart, the Pod can be ready before the Service routes connections
to it. MWC waits for a ready TCP port 2222 endpoint for the current Pod before
marking the workspace ready. For example, an endpoint left over from the
previous `w-example-0` Pod has a different UID and does not count.

Upgrade the Helm chart with the controller. Its namespace Role grants
`list` on `endpointslices.discovery.k8s.io`. If the API is absent or access
is forbidden, MWC uses the previous Pod readiness check. Endpoint publication
does not measure how quickly individual nodes update their forwarding rules.

### SSH during jump host upgrades

During a normal rolling replacement, new connections go to ready jump Pods.
An old Pod waits up to 10 minutes for established SSH connections to close.
This includes up to five seconds for routing updates, even when idle. Operators
can set `jumpHost.drainTimeoutSeconds` in Helm to a whole number of seconds
or `0` to disable draining. Reserve capacity for the new replicas and any
terminating Pods still draining. The one-Pod surge limit does not count
terminating Pods.

Use a compatible chart and jump image together: the image must include
`/usr/local/bin/mwc-ssh-jump-drain` for the chart's shutdown hook. Keep the
timeout at `0` with older images, as in `values.example.yaml`, including
when rolling back just the image.

Connections cannot move between Pods. Reconnect if the deadline expires,
a gateway closes the connection, or a Pod is forcibly stopped. For long
tasks, use a persistent session such as `tmux` inside the workspace.
The first upgrade can still disconnect users: only Pods already running
the drain-enabled chart and image can wait during their own termination.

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

In **Port mappings**, expand the agent guide and copy the instructions.
Inside the workspace `cat /var/run/mwc-ports/guide.md` shows a runnable
example. Give the agent the app's port and display name. It can reuse a
mapping or create one, then return its stable `https_url`. App access still
requires the usual browser login.

The Helm deployment enables this for port-enabled, cluster-RBAC installations.
Only newly created or recreated, non-SSH-only workspace containers receive
the mount. Without it, read `cat "$MWC_PORT_MAPPINGS_FILE"` to discover
existing links and use the console to add new ones. This file updates
asynchronously; `MWC_PORT_MAPPINGS_JSON` is a session snapshot. Neither is a
credential. `configured` describes the declaration, `ready` means the route
exists; check the app separately.

### Workspace-local authorization

Any process that can read the mount in the main workspace container can
publish a permitted port in **that workspace**. This is a workload identity,
not proof of which person or agent initiated a request. Treat code running
in the workspace accordingly.

- The `endpoint` file points at a separate ClusterIP listener on TCP 8082.
  Keep it on the trusted cluster network, without ingress or a proxy.
  By default the TCP peer must be a Pod IP. If the cluster applies node
  SNAT, `workspace.portApiSnatIPs` can explicitly allow the bound Pod's
  `status.hostIP`. For sources sharing that node IP, only the short-lived,
  Pod-bound token distinguishes the caller.
- The `token` file is a rotating Pod-bound service account token with the
  dedicated `mwc-workspace-ports` audience. Read it afresh for each request;
  never paste it into prompts or logs. Only the controller needs TokenReview.
  No personal API key or additional workspace RBAC is required.
- MWC checks the token with Kubernetes and matches the live Pod, UID, service
  account, installation, workspace and TCP peer. Forwarded headers cannot
  select the caller. Neither a workspace ID nor a hostname is accepted in
  the body.
- `GET /api/v1/self/port-mappings` lists mappings. `POST` accepts
  `{"internal_port":3000,"display_name":"Research UI"}`. Repeating a port
  reuses its existing mapping; renaming, deleting, selecting a subdomain and
  issuing login tickets remain console/API-user operations.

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
