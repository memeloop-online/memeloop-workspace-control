#!/usr/bin/env python3
"""Supply scheduled MWC Home claims on this node using provision.py --existing-claim."""
import argparse
import json
from pathlib import Path
import re
import subprocess
import sys
import time
from urllib.parse import urlencode
from uuid import UUID


INSTALLATION = "workspace.memeloop.dev/owner-installation"
WORKSPACE = "workspace.memeloop.dev/workspace-id"
ROLE = "workspace.memeloop.dev/storage-role"
MANAGER = "app.kubernetes.io/managed-by"
COMPONENT = "app.kubernetes.io/component"
SELECTED = "volume.kubernetes.io/selected-node"
DATA = "workspace-data"
RESCAN_SECONDS = 15


def require(ok, message):
    if not ok:
        raise ValueError(message)


def kube(env, *args):
    return json.loads(subprocess.check_output(
        ["kubectl", "--request-timeout=20s", *args, "-o", "json"], env=env))


def node_identity(a):
    require(a.kubeconfig.is_absolute() and ":" not in str(a.kubeconfig)
            and a.kubeconfig.is_file(), "expected one absolute node kubeconfig")
    # Inherit neither an operator's context nor in-cluster credentials.
    env = {"KUBECONFIG": str(a.kubeconfig), "PATH": "/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
           "LC_ALL": "C"}
    user = kube(env, "auth", "whoami")["status"]["userInfo"]
    expected = f"mwc-supply:{a.installation_id}:{a.namespace}:{a.node}"
    require(user["username"] == expected and "system:masters" not in user.get("groups", []),
            "expected the dedicated node client certificate")
    access = subprocess.run(
        ["kubectl", "--request-timeout=20s", "auth", "can-i", "*", "*", "--all-namespaces"],
        env=env, stdout=subprocess.PIPE, text=True)
    require(access.returncode == 1 and access.stdout.strip().partition(" - ")[0] == "no",
            "cannot confirm absence of cluster-admin access")
    return env


def matches(obj, labels):
    meta = obj["metadata"]
    actual = meta.get("labels") or {}
    return not meta.get("deletionTimestamp") and all(actual.get(k) == v for k, v in labels.items())


def selected(a, pvc, labels):
    meta = pvc["metadata"]
    return (matches(pvc, labels) and meta["namespace"] == a.namespace
            and pvc.get("status", {}).get("phase") == "Pending"
            and (meta.get("annotations") or {}).get(SELECTED) == a.node
            and pvc["spec"].get("storageClassName") == a.storage_class
            and not pvc["spec"].get("volumeName"))


def requested_gib(pvc, template):
    size = pvc["spec"]["resources"]["requests"]["storage"]
    # Kubernetes canonicalizes integral multiples of 1024 GiB to Ti, Pi or Ei.
    quantity = re.fullmatch(r"([1-9][0-9]*)(Gi|Ti|Pi|Ei)", size)
    require(quantity and template["spec"]["resources"]["requests"]["storage"] == size
            and template["spec"].get("storageClassName") == pvc["spec"]["storageClassName"],
            "claim size or class does not match the Home template")
    return int(quantity[1]) * 1024 ** ("Gi", "Ti", "Pi", "Ei").index(quantity[2])


def authorize(a, env, pvc, labels):
    meta = pvc["metadata"]
    workspace = UUID(meta["labels"][WORKSPACE])
    name = f"w-{workspace.hex[-16:]}"
    identity = {**labels, WORKSPACE: str(workspace)}
    require(matches(pvc, identity) and meta["name"] == f"{DATA}-{name}-0",
            "unexpected workspace claim")
    ns = ["--namespace", a.namespace]
    # Retain PVCs have no StatefulSet owner. Find every actual consumer, not
    # just Pods whose labels claim to be MWC-managed.
    pods = kube(env, "get", "pods", *ns)["items"]
    consumers = [(pod, volume["name"]) for pod in pods
                 for volume in pod["spec"].get("volumes", [])
                 if volume.get("persistentVolumeClaim", {}).get("claimName") == meta["name"]]
    require(len(consumers) == 1 and consumers[0][1] == DATA, "expected one workspace consumer")
    pod = consumers[0][0]
    sts = kube(env, "get", "statefulset", name, *ns)
    require(matches(sts, identity) and sts["metadata"]["namespace"] == a.namespace
            and sts["metadata"]["name"] == name and sts["spec"]["replicas"] == 1,
            "expected an active MWC StatefulSet")
    controllers = [ref for ref in pod["metadata"].get("ownerReferences", [])
                   if ref.get("controller") is True]
    owner = {"apiVersion": "apps/v1", "kind": "StatefulSet", "name": name,
             "uid": sts["metadata"]["uid"]}
    require(len(controllers) == 1 and owner["uid"] and owner.items() <= controllers[0].items()
            and pod["metadata"]["namespace"] == a.namespace
            and pod["metadata"]["name"] == f"{name}-0"
            and pod.get("status", {}).get("phase") == "Pending"
            and pod["spec"].get("nodeName", a.node) == a.node,
            "consumer is not the current StatefulSet's pending Pod")
    for source in (sts["spec"]["template"], pod):
        require(matches(source, {**identity, COMPONENT: "workspace"})
                and source["spec"].get("hostUsers") is False
                and all(v["name"] != "workspace-scratch" for v in source["spec"].get("volumes", [])),
                "expected a single-volume workspace in a private user namespace")
    claims = sts["spec"]["volumeClaimTemplates"]
    require(len(claims) == 1 and claims[0]["metadata"]["name"] == DATA
            and matches(claims[0], {**identity, ROLE: "home"}), "expected one MWC Home template")
    return workspace, requested_gib(pvc, claims[0])


def scan(a, env):
    labels = {INSTALLATION: a.installation_id, MANAGER: "memeloop-workspace-control"}
    home = {**labels, ROLE: "home"}
    selector = ",".join(f"{key}={value}" for key, value in home.items())
    # kubectl's normal JSON printer rebuilds the list with an empty resourceVersion.
    path = f"/api/v1/namespaces/{a.namespace}/persistentvolumeclaims?" + urlencode(
        {"labelSelector": selector})
    page = json.loads(subprocess.check_output(
        ["kubectl", "--request-timeout=20s", "get", "--raw", path], env=env))
    cursor = (path, page["metadata"]["resourceVersion"])
    pending = [pvc for pvc in page["items"] if selected(a, pvc, home)]
    if not pending:
        return cursor
    require(matches(kube(env, "get", "namespace", a.namespace), labels),
            "namespace is not owned by this installation")
    for pvc in pending:
        meta = pvc["metadata"]
        try:
            workspace, gib = authorize(a, env, pvc, labels)
            # Only the existing-claim CLI allocates, rechecks the selected
            # node/UID and publishes the retained PV. Retry with the same UID.
            subprocess.run([
                sys.executable, "-I", str(Path(__file__).with_name("provision.py")),
                "--node", a.node, "--namespace", a.namespace, "--installation-id", a.installation_id,
                "--mount", str(a.mount), "--filesystem-uuid", str(a.filesystem_uuid),
                "--range", *map(str, a.range), "--tenant-userns", "--workspace", str(workspace),
                "--existing-claim", meta["name"], "--claim-uid", meta["uid"],
                "--storage-class", a.storage_class, "--gib", str(gib),
                "--inodes", str(gib * a.inodes_per_gib),
            ], env=env, check=True)
        except (ValueError, KeyError, TypeError, subprocess.CalledProcessError) as exc:
            print(f"deferred {meta['name']}: {exc}", file=sys.stderr)
    return cursor


def wait_for_claim(env, path, version):
    # Watch from the list snapshot, including changes made while provisioning.
    # Events only wake the next scan; authorization always uses fresh objects.
    path += "&" + urlencode(dict(watch="true", resourceVersion=version, timeoutSeconds=RESCAN_SECONDS))
    deadline = time.monotonic() + RESCAN_SECONDS
    with subprocess.Popen(["kubectl", f"--request-timeout={RESCAN_SECONDS + 1}s",
                           "get", "--raw", path], env=env, stdout=subprocess.PIPE) as watch:
        line = watch.stdout.readline()
        if line:
            watch.terminate()
            try:
                event = json.loads(line)
            except json.JSONDecodeError:
                event = {}
            if event.get("type") in ("ADDED", "MODIFIED", "DELETED"):
                return
    # Older Roles may only grant get/list. Keep their previous polling rate.
    time.sleep(max(0, deadline - time.monotonic()))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--kubeconfig", required=True, type=Path)
    parser.add_argument("--namespace", required=True)
    parser.add_argument("--installation-id", required=True)
    parser.add_argument("--node", required=True)
    parser.add_argument("--storage-class", required=True)
    parser.add_argument("--mount", required=True, type=Path)
    parser.add_argument("--filesystem-uuid", required=True, type=UUID)
    parser.add_argument("--range", nargs=2, required=True, type=int)
    parser.add_argument("--inodes-per-gib", required=True, type=int)
    parser.add_argument("--tenant-userns", action="store_true", required=True,
                        help="all writers are confined to non-initial user namespaces")
    a = parser.parse_args()
    if not all((a.namespace, a.installation_id, a.node, a.storage_class)) or a.inodes_per_gib <= 0:
        parser.error("a single target scope and a positive inode density are required")
    env = node_identity(a)
    while True:
        wait_for_claim(env, *scan(a, env))


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError, TypeError, subprocess.CalledProcessError) as exc:
        sys.exit(f"cannot supply local projects: {exc}")
