# Guarded workspace rescue

Optional, per installation. Requires `admissionregistration.k8s.io/v1`
ValidatingAdmissionPolicy (VAP) enforcement on **every** API server.

## Trust boundary before enabling guarded mode

With the [chart defaults](../helm/memeloop-workspace-control/values.yaml)
(`serviceAccount.rbacScope: cluster`, `workspace.clusterAccess: true`), the
[controller service account](../helm/memeloop-workspace-control/templates/serviceaccount-rbac.yaml)
can create, patch and delete ClusterRoleBindings and `bind` the `cluster-admin`
ClusterRole. Treat it as a trusted cluster administrator. Even without direct
VAP write permissions, it can grant administrative privileges. The exec
policy limits requests from that identity; it is not an independent defense
against compromise of that controller.

**Keep `named` (empty list to disable) unless the cluster independently
protects the policy and binding for the lifetime of the grant.** Before
proceeding, verify that neither the controller nor identities it can empower
can change or remove those protections. If either object disappears,
`failurePolicy: Fail` does not apply and the namespace exec grant remains.
The isolated CI uses namespace RBAC with `workspace.clusterAccess: false`;
its CONNECT checks do not establish that isolation for your installation.

Use the source revision matching the controller image, Python 3, kubectl,
and the chart's exact `installationId` (`example` below). Use the same
explicit, single-cluster kubeconfig throughout. The verifier needs permission
to read the two admission objects and impersonate the controller SA. The
renderer prints manifests; it never applies them.

## 1. Install the guard without a namespace grant

Keep the controller disabled or on its existing named list. Run from the repo
root. These examples are read-only inspection; for manual termination add
`--termination` to **both** renderer calls and set `workspace.processTermination:
true` in step 2. This adds the Python sampling and termination vectors.

```sh
python3 deploy/guarded-rescue/render.py policy example > policy.json
kubectl --kubeconfig "$cluster_config" apply -f policy.json
```

This installs VAP + Deny binding and probe-only RBAC for two reserved,
nonexistent Pod names (`w-0000000000000000-0` and `w-0000000000000000-1`).
The policy matches only `CONNECT pods/exec` by `mwc-example` in
`memeloop-workspace-control`. It denies anything except an ordinal-zero
workspace name, the `workspace` container, exact argv including script bytes,
stdout, no TTY or stderr, and stdin only for termination.

## 2. Verify live CONNECT, then authorize

```sh
python3 deploy/guarded-rescue/render.py grant example --kubeconfig "$cluster_config" > grant.json
```

Stop on any error. The live specs must match. Both GET and POST must reach
Pod lookup (404) for allowed vectors and return the named policy's denial
for disallowed requests. No protocol upgrade or command execution is needed
on the target cluster. A generic RBAC denial, `auth can-i`, or a clean VAP
status is not evidence. Retry after admission and RBAC caches converge.
For HA, check every API server, not just one load-balanced response.

Review and apply only the freshly verified grant to that same cluster.
Keep the two manifests separate, including in GitOps.

```sh
kubectl --kubeconfig "$cluster_config" apply -f grant.json
```

Now upgrade the chart with `workspace.processInspectionMode: guarded` and
`workspace.processInspectionPods: []`. No workspace restart, agent, or SSH
connection is needed. The controller still enforces organization, template,
Ready and restricted SSH checks, confirmation tickets and audit. VAP sees
neither Pod labels/UID nor stdin contents; it cannot independently enforce
ownership, restricted SSH, or user confirmation against a compromised SA.

## Rollback, changes and uninstall

Delete `grant.json` resources **first** and verify the SA no longer has
namespace exec. Switch back to `named` (empty list to disable). Only then
delete `policy.json` resources. Do this before removing the Helm release;
these resources are independent of Helm and a recreated SA can reuse its name.
For helper, identity or termination changes, revoke the grant, update the
guard and repeat verification before regranting. Never prune the guard first.

The isolated `guarded-rescue.yml` job also executes the actual Rust
WebSocket commands on a disposable Pod and its replacement, without SSH.
