#!/usr/bin/env python3
"""Prepare a project on this node and pre-bind a retained local PV and PVC."""
import argparse
import json
from pathlib import Path
import subprocess
import sys
import time
from uuid import UUID


def require(ok, message):
    if not ok:
        sys.exit(message)


def kube(*args, manifest=None):
    result = subprocess.run(
        ["kubectl", "--request-timeout=20s", *args, "-o", "json"],
        input=json.dumps(manifest) if manifest else None,
        text=True, stdout=subprocess.PIPE, check=True)
    return json.loads(result.stdout) if result.stdout.strip() else None


def check(obj, desired):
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
    require(obj.get("status", {}).get("phase") not in ("Lost", "Released", "Failed"),
            f"{kind} is no longer bindable")
    return meta["uid"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--node", required=True)
    parser.add_argument("--namespace", required=True)
    parser.add_argument("--mount", type=Path, required=True)
    parser.add_argument("--filesystem-uuid", type=UUID, required=True)
    parser.add_argument("--range", nargs=2, type=int, required=True)
    parser.add_argument("--workspace", type=UUID, required=True)
    parser.add_argument("--gib", type=int, required=True)
    parser.add_argument("--inodes", type=int, required=True)
    parser.add_argument("--tenant-userns", action="store_true", required=True)
    a = parser.parse_args()
    node = kube("get", "node", a.node)
    addresses = {entry["address"] for entry in node["status"]["addresses"]
                 if entry["type"] == "InternalIP"}
    local = subprocess.check_output(["hostname", "-I"], text=True).split()
    require(node["metadata"]["labels"].get("kubernetes.io/hostname") == a.node
            and addresses.intersection(local), "target node does not match this host")
    namespace_uid = kube("get", "namespace", a.namespace)["metadata"]["uid"]
    claim = f"mwc-project-{a.workspace}"
    volume = f"mwc-project-pv-{a.workspace}"
    ns = ["--namespace", a.namespace]

    def read_pair():
        return (kube("get", "pvc", claim, *ns, "--ignore-not-found"),
                kube("get", "pv", volume, "--ignore-not-found"))

    pvc, pv = read_pair()
    require(pvc or not pv, "existing PV has no matching PVC")

    def project(action, *extra):
        return json.loads(subprocess.check_output([
            sys.executable, "-I", str(Path(__file__).with_name("project.py")), action,
            "--tenant-userns", "--mount", str(a.mount), "--filesystem-uuid", str(a.filesystem_uuid),
            "--range", *map(str, a.range), "--workspace", str(a.workspace),
            "--kib", str(a.gib * 1024 * 1024), "--inodes", str(a.inodes),
            "--namespace-uid", namespace_uid, *extra], text=True))
    size = a.gib
    for suffix in ("Gi", "Ti", "Pi", "Ei"):
        if size % 1024:
            break
        size //= 1024
    capacity = {"storage": f"{size}{suffix}"}
    common = {"accessModes": ["ReadWriteOnce"], "volumeMode": "Filesystem", "storageClassName": ""}
    claim_meta = {"name": claim, "namespace": a.namespace}
    wanted_claim = {
        "apiVersion": "v1", "kind": "PersistentVolumeClaim", "metadata": claim_meta,
        "spec": {**common, "resources": {"requests": capacity}, "volumeName": volume},
    }
    if not pvc:
        project("apply")
        pvc = kube("create", *ns, "-f", "-", manifest=wanted_claim)
    claim_uid = check(pvc, wanted_claim)
    if not pv:
        require(pvc.get("status", {}).get("phase") != "Bound", "bound PVC lost its PV")
    record = project("verify" if pv else "bind", "--claim-uid", claim_uid)
    path = str(a.mount / record["relativePath"])
    selector = {"key": "kubernetes.io/hostname", "operator": "In", "values": [a.node]}
    wanted_volume = {
        "apiVersion": "v1", "kind": "PersistentVolume", "metadata": {"name": volume},
        "spec": {
            **common, "capacity": capacity, "persistentVolumeReclaimPolicy": "Retain",
            "claimRef": {**claim_meta, "uid": claim_uid},
            "local": {"path": path, "fsType": "ext4"},
            "nodeAffinity": {"required": {"nodeSelectorTerms": [{"matchExpressions": [selector]}]}},
        },
    }
    if not pv:
        pv = kube("create", "-f", "-", manifest=wanted_volume)
    pv_uid = check(pv, wanted_volume)
    deadline = time.monotonic() + 60
    while True:
        pvc, pv = read_pair()
        require(pvc and pv and check(pvc, wanted_claim) == claim_uid
                and check(pv, wanted_volume) == pv_uid, "binding replaced during provisioning")
        if all(obj.get("status", {}).get("phase") == "Bound" for obj in (pvc, pv)):
            require(pvc["status"].get("capacity") == capacity, "bound capacity mismatch")
            break
        require(time.monotonic() < deadline, "timed out waiting for PV/PVC binding")
        time.sleep(1)
    print(json.dumps({"claim_name": claim, "claim_uid": claim_uid,
                      "pv_name": volume, "pv_uid": pv_uid, "path": path}))


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError, TypeError, subprocess.CalledProcessError) as exc:
        sys.exit(f"cannot provision local project: {exc}")
