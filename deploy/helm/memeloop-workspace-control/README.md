# Memeloop Workspace Control Helm chart

This chart installs the MWC control plane, workspace reconciler, optional SSH
jump host, access routes, and monitoring resources.

## Requirements

- Kubernetes with a default StorageClass or an explicitly selected class
- the `memeloop-workspace-control` release namespace
- an immutable installation ID
- existing Secrets for the envelope-encryption key and internal-auth token
- a persistent OpenSSH host-key Secret when the jump host is enabled
- pinned MWC, ttyd, BuildKit, and jump-host images for reproducible deployments

The chart supports two database modes:

- `sqlite`: one StatefulSet replica with one RWO control-plane PVC
- `postgresql`: a Deployment backed by an external PostgreSQL database, with
  optional horizontal autoscaling

## Install

For an existing installation, read [Upgrade and recovery](#upgrade-and-recovery)
**before** running Helm. For a new installation, create the namespace and
required Secrets through your secret manager. The default Secret entries are
`encryption-key` (32 random bytes encoded as Base64) and `internal-auth-token`
(a separate random token of at least 32 bytes). Prepare a values file:

```yaml
installationId: example
mode: sqlite

image:
  repository: ghcr.io/memeloop-online/memeloop-workspace-control
  digest: sha256:<verified-digest>

secrets:
  encryptionSecretName: mwc-encryption
  internalAuthSecretName: mwc-internal-auth

workspace:
  storageClassName: longhorn
  ttydImage: ghcr.io/memeloop-online/memeloop-workspace-control-ttyd@sha256:<verified-ttyd-digest>
  buildkitImage: moby/buildkit@sha256:<verified-digest>

jumpHost:
  enabled: false
```

Use an existing StorageClass for the shared workspace PVC. Set `sqlite.storageClassName`
if the cluster has no default class. The optional `workspace.buildkitImage` must use the rootless Moby BuildKit
image layout, including `/usr/bin/rootlesskit`, `buildkitd`, and `buildctl`.

Install or update the release:

```bash
helm upgrade --install memeloop-workspace-control \
  deploy/helm/memeloop-workspace-control \
  --namespace memeloop-workspace-control \
  --create-namespace \
  --values values.production.yaml
```

Use image digests in production. A configured digest takes precedence over its
tag.

### First administrator

On a fresh database, create the administrator once. The chart starts the
server, not `admin create-user`. Generate and save a high-entropy API key
(for example, 32 random bytes encoded as hex) in your password manager.
This Bash example passes it over stdin to the running control-plane container,
which already has the database URL and, for SQLite, the mounted data volume.
Use the actual `installationId` and a ready control-plane Pod from that
installation. The names below match the SQLite example above.

```bash
kubectl -n memeloop-workspace-control rollout status statefulset/mwc-example
read -rs -p 'Initial administrator API key: ' initial_key
printf '\n'
printf '%s\n' "$initial_key" | kubectl -n memeloop-workspace-control exec -i \
  mwc-example-0 -c control-plane -- sh -ec '
    IFS= read -r MWC_ADMIN_TOKEN
    export MWC_ADMIN_TOKEN
    exec memeloop-workspace-control --installation-id example \
      admin create-user --display-name Administrator --system-admin
  '
unset initial_key
```

After the CLI confirms creation, sign in according to the installation:

- **Without OIDC**, use the saved API key at the console. For local access,
  run `kubectl -n memeloop-workspace-control port-forward svc/mwc-example 8080:8080`
  and open `http://127.0.0.1:8080/`.
- **With OIDC**, [configure the callback, scopes and required claims](../../../docs/quickstart.md#enable-single-sign-on),
  open `oidc.origin` and choose **Sign in with single sign-on**.
  If the identity is not linked, choose **Link single sign-on**, confirm with
  the saved administrator key, then sign in again with SSO. The key still
  authenticates API requests, but cannot sign you into the console directly.

Rotate the initial key before it expires (30 days by default). Create an
organization before provisioning workspaces. Do not repeat bootstrap on upgrades.

## Upgrade and recovery

The control plane runs migrations **before** serving requests or executing
admin and database commands. Even a failed startup can leave a newer schema.
This revision accepts existing schemas 31–35 on SQLite and PostgreSQL and
migrates 31–34 to 35. For SQLite 30 only, the
[offline converter](../../../scripts/upgrade-runtime-events-v30-v31.ts)
creates a separate v31 database with all controllers stopped. Verify the
copy before switching; keep the original. It is not a PostgreSQL converter.

1. **Before upgrading**, record the installation ID, chart, values and image
   digests. Finish in-flight storage operations, pause writes and stop all
   control-plane replicas, including background workers. Coordinate workspace
   writes separately: stopping the controller does not freeze volume contents.
2. **Establish a recovery point.** Take a consistent, restorable native database
   backup (account for SQLite WAL), store the matching Secrets including
   the original encryption key separately, and back up workspace volumes
   and their bindings. A database backup does not contain workspace files.
   [MWC snapshots](../../../docs/administration.md#database-snapshots) are
   sensitive migration files, not a general downgrade mechanism. If an older
   JSON export recorded `failed` jobs as `pending`, import cannot recover
   their original status; re-export from the source database with the fixed
   build on the same schema version, then import the new snapshot.
   Rehearse restoration in isolation before using the new binary on the live database.
3. **Upgrade** with the same installation ID and database using the Helm
   command above. Check `/readyz`, administrator sign-in and representative
   workspace bindings and files before reopening writes.
4. **If reverting**, pause writes again, stop all controllers and preserve the
   current state. Helm rollback does not downgrade the schema. Account for
   writes since the backup first: restoring it can lose data or undo key
   revocations. If the old release cannot read the current state, restore the
   pre-upgrade database with its matching keys and reconcile the actual volumes
   and bindings **before** starting the old controller. Restore the previous
   chart, values and image digests,
   repeat the checks above, then reopen writes.

Moving **one workspace** back is a separate storage operation. For a
[recoverable move](../../../docs/storage-shrink.md#failures-and-recovery),
manual rollback is available only before cutover. After cutover, continue
recovery on the destination to preserve new writes. To return to the original
node, request a new move when eligible; do not reattach stale source volumes
or restore the installation database for that purpose.

## Initial execution settings

To choose the initial settings of an installation, set either or both:

```yaml
runtimeSettings:
  initialJobWorkerConcurrency: 64
  initialCpuOvercommitRatio: 10
```

Concurrency counts running jobs per control plane replica. CPU overcommit
affects newly created workspaces and can be overridden by a template. If you
omit a field, MWC uses its application default (32 concurrent jobs, 10 for the
CPU ratio). These chart values initialize settings that have not been saved
yet. After initialization, change the values in MWC settings; a Helm update
does not replace saved settings.

## Optional guarded process inspection

`workspace.processInspectionMode: named` (default) keeps the exact
`workspace.processInspectionPods` list. An empty list grants no exec. For
automatic coverage of new and rebuilt unrestricted workspaces, follow the
[two-stage guard procedure](../../guarded-rescue/README.md) **before** setting
`workspace.processInspectionMode: guarded`. The chart never installs the
namespace-wide exec grant. Revoke the separate grant before uninstalling.

With the defaults `serviceAccount.rbacScope: cluster` and
`workspace.clusterAccess: true`, the controller can create ClusterRoleBindings
and bind `cluster-admin`. The exec policy alone cannot protect against a
compromised controller. Keep `named` unless the cluster independently protects
the admission policy and binding for the lifetime of the grant.

## Storage

New workspaces use one PVC for Home and temporary data. To select an existing
StorageClass at first provisioning, configure either or both maps:

```yaml
workspace:
  storageClassName: local-home
  sharedStorageClassByNodePool:
    compute: local-pool
    "compute/worker-1": local-fast
  longhornStorageClassByNodePool:
    compute: replicated-home
```

For local storage, an explicit `node_name` selects `pool/hostname` first,
then the pool, then `workspace.storageClassName` (cluster default if unset).
Automatic placement skips the hostname key. With `use_longhorn: true`, only
the Longhorn pool map applies; unmapped pools use `longhorn`. The chart passes
these maps as `MWC_SHARED_STORAGE_CLASS_BY_NODE_POOL_JSON` and
`MWC_LONGHORN_STORAGE_CLASS_BY_NODE_POOL_JSON`. Changing them does not migrate
existing volumes or replace retained claims.

Leave `workspace.scratchStorageClassName` unset for shared PVCs. For legacy split
volumes, keep the existing class on upgrade. If you relied on the former chart
default, set `workspace.scratchStorageClassName: mwc-local-scratch` explicitly.
Without it, operations that provision or recover a separate temporary PVC or
upgrade its runtime fail with a missing `MWC_SCRATCH_STORAGE_CLASS_NAME` error.
Neither Home, the cluster default nor the fallback class substitutes for it.

To allow a same-node TopoLVM
fallback, set `workspace.scratchFallback.storageClassName` to the permitted
alternative and `workspace.scratchFallback.capacityNamespace` to the namespace
that publishes its CSI storage capacities. On explicit Start, MWC can replace
an untouched default scratch claim of the same size if the node that already
holds Home lacks default capacity and the alternative has room. Bound or
user-selected storage is retained. This option is off by default and requires
cluster RBAC. Enabling fallback grants the controller `get` and `list` on Nodes,
even without the storage move helper. It lists `CSIStorageCapacity` only in
`capacityNamespace`. Creation hints match each explicit hostname to CSI reports
for its selected local class only. Missing data is unknown, not capacity from
another class, and never blocks creation. Longhorn has no local capacity hint.

SQLite uses the `sqlite.size` and `sqlite.storageClassName` settings. Set
`sqlite.existingClaim` on a fresh installation to mount a pre-created claim;
it cannot be combined with `sqlite.storageClassName`.

### Storage shrink

Build and review the dedicated helper in `images/storage-shrink` in image CI.
Configure `workspace.storageShrink.helperImage` with its exact `@sha256:` image
reference and explicitly set `workspace.storageShrink.xattrPolicy: posix-user`.
There is no workspace-image fallback and no runtime package installation.
Leaving these unset makes the shrink creation endpoint return `503`, without
stopping workspaces. The chart validates digest/policy and conditionally grants
PV `get/patch/delete`, StorageClass `get`, and Longhorn Volume `get` to the control
plane. The helper receives none of these permissions or a service-account token.

`workspace.storageShrink.longhornNamespace` defaults to `longhorn-system`.
Leave `workspace.storageShrink.sourceNodeSnat` off unless the cluster network
rewrites cross-node copy traffic to the source Node's primary InternalIP.
Enabling it allows that single address to reach only the migration's receiving
Pod on TCP 7443. The copy still requires the operation's mutual TLS credentials.

Home and scratch must use filesystem CSI volumes; live scratch is retained before
Pod scale-down. Read [the product guide](../../../docs/storage-shrink.md) for
one-click `reclaim_source`, retained-backup confirmation and xattr limitations.

After installing the managed runtime on eligible workers, a system administrator
can upgrade a ready or stopped workspace by posting `upgrade_scratch_runtime: true`
and its `expected_generation` to `POST /api/v1/workspaces/{id}/storage-shrink`.
The upgrade preserves gVisor when already in use, keeps Home and placement,
copies any existing temporary volume into the configured scratch class, and
keeps the source for recovery. A ready workspace stops for the verified copy and
starts automatically afterward; a stopped workspace stays stopped.

Set `workspace.manualOnlyNodes` to the `kubernetes.io/hostname` labels that
users must explicitly select when creating a workspace. New workspaces keep this
rule for automatic and pool placement; existing workspace placement does not change.
Leave it empty until every template's default pool has an eligible automatic node.
Clearing the setting stops applying the rule to future creations. Once a nonempty
rule has been saved, keep a controller version that understands it.

## GPU devices by hostname

Use the exact `kubernetes.io/hostname` labels of the nodes in each pool.
Replace the examples with extended resources advertised by the device plugin
and, only when needed, an installed RuntimeClass:

```yaml
workspace:
  gpuByNode:
    worker-a:
      resourceName: devices.example.org/graphics
      runtimeClassName: graphics
    worker-b:
      resourceName: devices.example.org/compute
```

The chart passes this administrator-owned map as `MWC_GPU_BY_NODE_JSON`.
For positive `gpu_count`, the main container requests and limits the same
number of units of the selected resource. The node runtime is used only if
the template leaves `runtime_class_name` unset. Check that an explicit
sandbox runtime supports the device; MWC does not remove isolation.

MWC looks up an explicit `node_name` first, otherwise the pool's exact
`kubernetes.io/hostname` selector. Without either, it uses `required_hosts`
minus the workspace's manual-only exclusions. At least one host must remain
and all must have the same `resourceName` and `runtimeClassName` (including
omission). `preferred_hosts` never narrows this set.

Missing or mixed mappings and unconstrained placement keep `nvidia.com/gpu`
and the existing runtime selection. A zero count
requests no device and never changes the runtime. The map does not select
a node, install a plugin, or grant additional quota.

## Access

Access features appear in the console when their values and template settings
are present:

| Feature | Main values |
| --- | --- |
| Internal SSH | `workspace.internalSshViaJump`, `workspace.internalSshHost`, optional `workspace.internalSshNodeHosts` |
| Public SSH | `public.sshHost`, `jumpHost.*`, `higress.*` |
| Web terminal | `public.webShellDomain`, `public.webShellOrigin`, `workspace.ttydMtls.*`, `higress.ttydMtls.*` |
| Port mappings | `public.portMappingDomain`, `higress.extAuthPluginUrl`, `oidc.origin` or `public.apiDomain` for login redirects |

Set `public.sshHost` (`MWC_SSH_PUBLIC_HOST`) to the client-facing jump address:
a lowercase DNS name or IPv4 address with an optional port (1–65535), for
example `ssh.example.com` or `10.50.0.1:2222`. The port applies to OpenSSH
`-J` and `ProxyJump` only. It does not configure a listener or change the
workspace SSH port. For a separate TCP load balancer or a Tailnet VIP,
set `higress.sshListenerPort: 0` to skip the SSH `TCPRoute`. Point that
entry at the jump Service's port 22, not at individual workspaces.

To move existing Internal workspaces onto the same jump host:

1. Set `workspace.internalSshViaJump: true` (`MWC_INTERNAL_SSH_VIA_JUMP`),
   `public.sshHost` and the jump host key. Keep `workspace.internalSshHost`
   during the transition. The API publishes ProxyJump while existing direct
   ports keep working. No workspace template or user credentials are rewritten.
2. Test new sessions with each client's existing alias and host key. The first
   hop requires a user SSH key accepted by MWC. The destination still checks
   the key inside the workspace.
3. Once clients use the jump host, clear `workspace.internalSshHost` and
   `workspace.internalSshNodeHosts` while keeping `internalSshViaJump: true`.
   This retires the direct SSH NodePorts and applies jump-only SSH ingress.
   If direct access is later re-enabled, Kubernetes may assign different ports.

Public routes use the configured Higress Gateway. Web terminal and port
mapping domains require matching DNS and TLS configuration. Port mappings use
ClusterIP Services and authenticated HTTPS URLs. When port mappings are enabled
and `public.apiDomain` is set, the chart sets `MWC_PORT_LOGIN_ORIGIN` to
`https://<public.apiDomain>` for redirects to the main site. An existing
`oidc.origin` takes precedence so sign-in stays on the configured browser origin.

With `public.portMappingDomain` set and `serviceAccount.rbacScope: cluster`
(the default scope), workspaces can manage their own port mappings through
the `mwc-<installationId>-workspace-ports` ClusterIP Service. By default its
TCP 8082 listener requires the source IP of the authenticated workspace Pod.
The controller gains `create` on `tokenreviews` for this API.
No public route or workspace cluster access is required for the listener.

If the cluster rewrites the source to the workspace node IP, set
`workspace.portApiSnatIPs` to the affected node IPs (e.g. `["192.0.2.10"]`;
default `[]`). The chart allows those individual addresses only on TCP 8082
and passes the same list to the controller. The peer must match the live,
token-bound Pod's `status.hostIP` and the Pod must have an assigned IP.
Sources sharing a node IP are distinguished only by the short-lived
`mwc-workspace-ports` token. Leave the list empty when Pod IPs are preserved.

## Workspace networking

Templates can select the `internet_only` egress policy. Configure
`workspace.egress.dnsNamespace` and `workspace.egress.dnsPodLabels` to match
the cluster DNS Pods. Add cluster- or provider-specific address ranges to
`workspace.egress.additionalBlockedCidrs` and public hostnames to
`workspace.egress.dynamicBlockedHosts`.

Keep `networkPolicy.enabled` enabled for installations that host untrusted
workloads, and validate policy enforcement with the installed CNI.

## Monitoring

The internal Service exposes `/metrics`. The chart can create:

- a `ServiceMonitor` with `monitoring.serviceMonitor.enabled`
- storage and queue alerts with `monitoring.prometheusRule.enabled`
- PostgreSQL HPA metrics with `autoscaling.customMetrics.enabled`

Set `monitoring.prometheusUrl` when the console should display PVC usage.
Runtime diagnostics are opt-in through `monitoring.diagnostics.enabled` and
remain on the authenticated internal listener.

## Plugins

Administrators can install and configure plugin packages through the product.
For operator-managed startup packages, set one of
`plugins.existingConfigMap` or `plugins.existingClaim`. The two sources are
mutually exclusive.

## Example values

- `values.example.yaml`: PostgreSQL installation with public access settings

Review `values.yaml` for the complete value reference.
