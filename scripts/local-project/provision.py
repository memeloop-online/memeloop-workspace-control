#!/usr/bin/env python3
"""Prepare a project on this node and pre-bind a retained local PV and PVC."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
from pathlib import Path
import subprocess
import sys
import time
from uuid import UUID


# Keep these keys aligned with src/kubernetes.rs.
OWNER_INSTALLATION_LABEL = "workspace.memeloop.dev/owner-installation"
WORKSPACE_ID_LABEL = "workspace.memeloop.dev/workspace-id"
STORAGE_ROLE_LABEL = "workspace.memeloop.dev/storage-role"
PROVISIONER = "workspace.memeloop.dev/local-project"


def require(ok, message):
    if not ok:
        sys.exit(message)


def kube(*args, manifest=None):
    result = subprocess.run(
        ["kubectl", "--request-timeout=20s", *args, "-o", "json"],
        input=json.dumps(manifest) if manifest else None,
        text=True, stdout=subprocess.PIPE, check=True)
    return json.loads(result.stdout) if result.stdout.strip() else None


def check(obj, desired, *, released=False):
    """Compare the same spec we create, allowing API-managed reference fields."""
    kind = desired["kind"]
    meta = obj["metadata"]
    require(not meta.get("ownerReferences") and not meta.get("deletionTimestamp"),
            f"{kind} is owned or being deleted")
    actual = dict(obj["spec"])
    if kind == "PersistentVolume":
        actual.setdefault("storageClassName", "")
        ref = actual.get("claimRef") or {}
        actual["claimRef"] = {key: ref.get(key) for key in desired["spec"]["claimRef"]}
    require(actual == desired["spec"], f"{kind} does not match the requested binding")
    labels = meta.get("labels") or {}
    for key, value in (desired["metadata"].get("labels") or {}).items():
        require(labels.get(key) == value, f"{kind} label {key} does not match")
    phase = obj.get("status", {}).get("phase")
    if released:
        require(phase == "Released", "expected a Released PV")
    else:
        require(phase not in ("Lost", "Released", "Failed"), f"{kind} is no longer bindable")
    return meta["uid"]


def check_node(name):
    node = kube("get", "node", name)
    addresses = {entry["address"] for entry in node["status"]["addresses"]
                 if entry["type"] == "InternalIP"}
    interfaces = json.loads(subprocess.check_output(["ip", "-j", "address", "show"], text=True))
    local = {addr["local"] for interface in interfaces for addr in interface.get("addr_info", [])
             if addr.get("scope") != "host" and "local" in addr}
    require(node["metadata"]["labels"].get("kubernetes.io/hostname") == name
            and addresses.intersection(local), "target node does not match this host")


def capacity_gib(size):
    for suffix in ("Gi", "Ti", "Pi", "Ei"):
        if size % 1024:
            break
        size //= 1024
    return {"storage": f"{size}{suffix}"}


def static_names(workspace, filesystem_uuid=None):
    # Keep each DNS label within 63 characters without truncating either UUID.
    suffix = f".{filesystem_uuid.hex}" if filesystem_uuid else ""
    return f"mwc-project-{workspace}{suffix}", f"mwc-project-pv-{workspace}{suffix}"


def volume_manifest(node, name, storage_class, capacity, claim_ref, path, fs_type):
    selector = {"key": "kubernetes.io/hostname", "operator": "In", "values": [node]}
    return {
        "apiVersion": "v1", "kind": "PersistentVolume", "metadata": {"name": name},
        "spec": {
            "accessModes": ["ReadWriteOnce"], "volumeMode": "Filesystem",
            "storageClassName": storage_class or "", "capacity": capacity,
            "persistentVolumeReclaimPolicy": "Retain", "claimRef": claim_ref,
            "local": {"path": path, "fsType": fs_type},
            "nodeAffinity": {"required": {"nodeSelectorTerms": [{"matchExpressions": [selector]}]}},
        },
    }


def wffc_class_uid(name):
    storage = kube("get", "storageclass", name)
    require(not storage["metadata"].get("deletionTimestamp")
            and storage["provisioner"] == PROVISIONER
            and storage.get("volumeBindingMode") == "WaitForFirstConsumer"
            and storage.get("reclaimPolicy") == "Retain",
            f"expected a retained WaitForFirstConsumer class for {PROVISIONER}")
    return storage["metadata"]["uid"]


def check_claim(pvc, pv, desired, args):
    if not args.existing_claim:
        require(pv or pvc.get("status", {}).get("phase") != "Bound", "bound PVC lost its PV")
        return check(pvc, desired)
    require(pvc and pvc["metadata"]["uid"] == str(args.claim_uid), "existing PVC missing or replaced")
    phase = pvc.get("status", {}).get("phase")
    selected = (pvc["metadata"].get("annotations") or {}).get("volume.kubernetes.io/selected-node")
    require(phase in ("Pending", "Bound")
            and (selected == args.node or (phase == "Bound" and selected is None)),
            "PVC is not scheduled on this node")
    # Only the Kubernetes binder sets volumeName. Once present it must point
    # to our deterministic PV, even while the claim status is still Pending.
    if phase == "Pending" and "volumeName" not in pvc["spec"]:
        spec = dict(desired["spec"])
        del spec["volumeName"]
        desired = {**desired, "spec": spec}
    else:
        require(pv, "pre-bound PVC lost its PV")
    return check(pvc, desired)


def workspace_labels(stateful_set, obj, namespace_obj, workspace, installation_id):
    labels = (obj or {}).get("metadata", {}).get("labels") or {}
    namespace_owner = (namespace_obj["metadata"].get("labels") or {}).get(
        OWNER_INSTALLATION_LABEL)
    if obj:
        require(labels.get(WORKSPACE_ID_LABEL) == str(workspace),
                f"StatefulSet {stateful_set} {WORKSPACE_ID_LABEL} does not match --workspace")
        owner = labels.get(OWNER_INSTALLATION_LABEL)
        require(owner, f"StatefulSet {stateful_set} is missing {OWNER_INSTALLATION_LABEL}")
    elif installation_id:
        owner = installation_id
    elif namespace_owner:
        owner = namespace_owner
    else:
        require(False, f"StatefulSet {stateful_set} not found; provide --installation-id")
    if installation_id:
        require(owner == installation_id,
                "--installation-id does not match trusted workspace ownership")
    if namespace_owner:
        require(owner == namespace_owner,
                f"namespace {OWNER_INSTALLATION_LABEL} does not match workspace ownership")
    return {WORKSPACE_ID_LABEL: str(workspace), OWNER_INSTALLATION_LABEL: owner}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--node", required=True)
    parser.add_argument("--namespace", required=True)
    parser.add_argument("--mount", type=Path, required=True)
    parser.add_argument("--filesystem-uuid", type=UUID, required=True)
    parser.add_argument("--filesystem-suffix", action="store_true",
                        help="append .<filesystem UUID hex> to both static names")
    parser.add_argument("--range", nargs=2, type=int, required=True)
    parser.add_argument("--workspace", type=UUID, required=True)
    parser.add_argument("--gib", type=int, required=True)
    parser.add_argument("--inodes", type=int, required=True)
    parser.add_argument("--tenant-userns", action="store_true", required=True)
    parser.add_argument("--installation-id",
                        help="owner installation when no workspace StatefulSet exists")
    parser.add_argument("--existing-claim", help="bind an existing WFFC Home PVC instead of creating one")
    parser.add_argument("--claim-uid", type=UUID, help="expected UID of --existing-claim")
    parser.add_argument("--storage-class", help="expected WFFC StorageClass of --existing-claim")
    a = parser.parse_args()
    binding = (a.existing_claim, a.claim_uid, a.storage_class)
    existing = any(value is not None for value in binding)
    if existing and a.filesystem_suffix:
        parser.error("--filesystem-suffix is only for static provisioning")
    if existing and not all(binding):
        parser.error("--existing-claim, --claim-uid and --storage-class must be supplied together")
    with ThreadPoolExecutor(max_workers=6) as reads:
        provision(a, reads)


def provision(a, reads):
    started = time.monotonic()
    existing = bool(a.existing_claim)
    if existing:
        claim, volume = a.existing_claim, f"pvc-{a.claim_uid}"
    else:
        claim, volume = static_names(a.workspace, a.filesystem_uuid if a.filesystem_suffix else None)
    ns = ["--namespace", a.namespace]

    def submit_pair():
        return (reads.submit(kube, "get", "pvc", claim, *ns, "--ignore-not-found"),
                reads.submit(kube, "get", "pv", volume, "--ignore-not-found"))

    # Only overlap reads within a phase. Never prefetch across allocation or publication.
    stateful_set = f"w-{a.workspace.hex[-16:]}"
    node = reads.submit(check_node, a.node)
    namespace = reads.submit(kube, "get", "namespace", a.namespace)
    sts = reads.submit(kube, "get", "statefulset", stateful_set, *ns, "--ignore-not-found")
    if existing:
        storage = reads.submit(wffc_class_uid, a.storage_class)
    claim_read, volume_read = submit_pair()
    node.result()
    namespace_obj = namespace.result()
    namespace_uid = namespace_obj["metadata"]["uid"]
    ownership = workspace_labels(stateful_set, sts.result(), namespace_obj, a.workspace, a.installation_id)
    if existing:
        class_uid = storage.result()
        ownership[STORAGE_ROLE_LABEL] = "home"
    pvc, pv = claim_read.result(), volume_read.result()
    require(pvc or not pv, "existing PV has no matching PVC")

    def project(action, *extra):
        return json.loads(subprocess.check_output([
            sys.executable, "-I", str(Path(__file__).with_name("project.py")), action,
            "--tenant-userns", "--mount", str(a.mount), "--filesystem-uuid", str(a.filesystem_uuid),
            "--range", *map(str, a.range), "--workspace", str(a.workspace),
            "--kib", str(a.gib * 1024 * 1024), "--inodes", str(a.inodes),
            "--namespace-uid", namespace_uid, *extra], text=True))
    capacity = capacity_gib(a.gib)
    common = {"accessModes": ["ReadWriteOnce"], "volumeMode": "Filesystem",
              "storageClassName": a.storage_class or ""}
    claim_meta = {"name": claim, "namespace": a.namespace}
    wanted_claim = {
        "apiVersion": "v1", "kind": "PersistentVolumeClaim",
        "metadata": {**claim_meta, "labels": ownership},
        "spec": {**common, "resources": {"requests": capacity}, "volumeName": volume},
    }
    preflight = time.monotonic()
    if not existing and not pvc:
        project("apply")
        pvc = kube("create", *ns, "-f", "-", manifest=wanted_claim)
    claim_uid = check_claim(pvc, pv, wanted_claim, a)
    action = "verify" if pv else ("allocate" if existing else "bind")
    record = project(action, "--claim-uid", claim_uid)
    prepared = time.monotonic()
    path = str(a.mount / record["relativePath"])
    wanted_volume = volume_manifest(a.node, volume, a.storage_class, capacity,
                                      {**claim_meta, "uid": claim_uid}, path, record["fsType"])
    if existing and not pv:
        # A claim can be deleted or rescheduled during node-side allocation.
        storage = reads.submit(wffc_class_uid, a.storage_class)
        claim_read, volume_read = submit_pair()
        require(storage.result() == class_uid, "StorageClass replaced")
        pvc, pv = claim_read.result(), volume_read.result()
        check_claim(pvc, pv, wanted_claim, a)
    rechecked = time.monotonic()
    if not pv:
        try:
            pv = kube("create", "-f", "-", manifest=wanted_volume)
        except subprocess.CalledProcessError:
            # A concurrent retry may have won, or create's response was lost.
            # Accept only the exact claim, local path and spec checked below.
            if not existing:
                raise
            pv = kube("get", "pv", volume)
    pv_uid = check(pv, wanted_volume)
    published = time.monotonic()
    deadline = published + 60
    polls = 0
    while True:
        polls += 1
        claim_read, volume_read = submit_pair()
        pvc, pv = claim_read.result(), volume_read.result()
        require(pvc and pv and check_claim(pvc, pv, wanted_claim, a) == claim_uid
                and check(pv, wanted_volume) == pv_uid, "binding replaced during provisioning")
        if all(obj.get("status", {}).get("phase") == "Bound" for obj in (pvc, pv)):
            require(pvc["status"].get("capacity") == capacity, "bound capacity mismatch")
            break
        require(time.monotonic() < deadline, "timed out waiting for PV/PVC binding")
        time.sleep(1)
    bound = time.monotonic()
    print(f"provision claim_uid={claim_uid} action={action} polls={polls} "
          f"preflight_s={preflight - started:.3f} prepare_s={prepared - preflight:.3f} "
          f"recheck_s={rechecked - prepared:.3f} publish_s={published - rechecked:.3f} "
          f"wait_bound_s={bound - published:.3f} total_s={bound - started:.3f}", file=sys.stderr)
    print(json.dumps({"claim_name": claim, "claim_uid": claim_uid,
                      "pv_name": volume, "pv_uid": pv_uid, "path": path}))


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError, TypeError, subprocess.CalledProcessError) as exc:
        sys.exit(f"cannot provision local project: {exc}")
