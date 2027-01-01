#!/usr/bin/env python3
"""Check one deleted workspace's retained project. Only --execute reclaims it."""
import argparse
from array import array
import fcntl
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
from uuid import UUID

# Run with -I, loading only the administrator-installed sibling modules.
sys.path.insert(0, str(Path(__file__).resolve().parent))
import project
import provision
from project import require


def check_cluster(a, entry, volume):
    home = f"workspace-data-w-{a.workspace.hex[-16:]}-0"
    if a.static:
        claim, name = provision.static_names(a.workspace, a.filesystem_uuid if a.filesystem_suffix else None)
    else:
        claim, name = home, f"pvc-{a.claim_uid}"
    claims = {home, claim}
    ns = ["--namespace", a.namespace]
    require(not provision.kube("get", "statefulset", f"w-{a.workspace.hex[-16:]}",
                               *ns, "--ignore-not-found"), "workspace StatefulSet still exists")
    for pvc in provision.kube("get", "pvc", "--all-namespaces")["items"]:
        meta = pvc["metadata"]
        owner = (meta.get("labels") or {}).get(provision.WORKSPACE_ID_LABEL)
        require(not (meta["namespace"] == a.namespace
                     and (meta["name"] in claims or owner == str(a.workspace)))
                and meta["uid"] != str(a.claim_uid) and pvc["spec"].get("volumeName") != name,
                "original, replacement or referencing PVC still exists")
    for pod in provision.kube("get", "pods", *ns)["items"]:
        labels = pod["metadata"].get("labels") or {}
        require(labels.get(provision.WORKSPACE_ID_LABEL) != str(a.workspace) and not any(
            v.get("persistentVolumeClaim", {}).get("claimName") in claims
            for v in pod["spec"].get("volumes", [])), "workspace or consumer Pod still exists")

    target = None
    for pv in provision.kube("get", "pv")["items"]:
        if pv["metadata"]["name"] == name:
            target = pv
            continue
        spec = pv["spec"]
        require(spec.get("claimRef", {}).get("uid") != str(a.claim_uid),
                "another PV references this claim")
        for source in ("local", "hostPath"):
            if source in spec:
                path = Path(spec[source]["path"]).resolve()
                require(not path.is_relative_to(volume) and not volume.is_relative_to(path),
                        "another PV overlaps this volume")
    if target is None:
        require("reclaimPV" in entry, "expected Released PV is missing")
        return None
    kib = entry["limits"][0]
    require(kib > 0 and kib % 1048576 == 0, "unexpected project capacity")
    desired = provision.volume_manifest(
        a.node, name, a.storage_class, provision.capacity_gib(kib // 1048576),
        {"namespace": a.namespace, "name": claim, "uid": str(a.claim_uid)}, str(volume), a.fs_type)
    require(provision.check(target, desired, released=True) == str(a.pv_uid), "PV UID mismatch")
    return target["metadata"]


def delete_pv(meta):
    # Use server-side preconditions: a replacement or rebind must fail before unlinking data.
    options = {"apiVersion": "v1", "kind": "DeleteOptions",
               "preconditions": {key: meta[key] for key in ("uid", "resourceVersion")}}
    subprocess.run(["kubectl", "--request-timeout=20s", "delete", "--raw",
                    "/api/v1/persistentvolumes/" + meta["name"], "-f", "-"],
                   input=json.dumps(options), text=True, stdout=subprocess.DEVNULL, check=True)
    subprocess.run(["kubectl", "wait", "--for=delete", "--timeout=20s", "pv/" + meta["name"]],
                   stdout=subprocess.DEVNULL, check=True)


def process_inodes(mount, volume):
    # A kubelet bind can survive a Pod, including in another mount namespace.
    host = os.readlink("/proc/1/ns/mnt")
    device = mount.stat().st_dev
    dev = f"{os.major(device)}:{os.minor(device)}".encode()
    maps_dev = f"{os.major(device):02x}:{os.minor(device):02x}".encode()
    root = b"/" + os.fsencode(volume.relative_to(mount))
    opened, mapped = set(), set()
    seen = set()
    for proc in Path("/proc").iterdir():
        if not proc.name.isdecimal():
            continue
        try:
            ns = os.readlink(proc / "ns/mnt")
            if ns not in seen:
                for line in (proc / "mountinfo").read_bytes().splitlines():
                    _, _, source, base, target, _ = line.split(b" ", 5)
                    if source != dev:
                        continue
                    if base == b"/":
                        # Only a host alias can hide another local PV's path.
                        if ns != host:
                            continue
                        target = re.sub(rb"\\([0-7]{3})", lambda m: bytes([int(m[1], 8)]), target)
                        require(target == os.fsencode(mount), "project filesystem has a root alias")
                    else:
                        require(not (base + b"/").startswith(root + b"/")
                                and not (root + b"/").startswith(base + b"/"),
                                "project still mounted")
                seen.add(ns)
            # Paths differ across namespaces. Compare file identities, including
            # mappings that outlive the descriptor that created them.
            with (proc / "maps").open("rb") as mappings:
                for line in mappings:
                    source, inode = line.split(None, 5)[3:5]
                    if source == maps_dev:
                        mapped.add(int(inode))
            for link in (proc / "cwd", proc / "root", proc / "exe", *(proc / "fd").iterdir()):
                try:
                    info = link.stat()
                except FileNotFoundError:
                    continue  # Closed descriptor.
                if info.st_dev == device:
                    opened.add(info.st_ino)
        except (FileNotFoundError, ProcessLookupError):
            continue  # Process exited.
    return opened, mapped


def check_users(inodes, users):
    opened, mapped = users
    require(opened.isdisjoint(inodes), "project still open by a process")
    require(mapped.isdisjoint(inodes), "project still mapped by a process")


def check_inodes(volume, charged):
    # Count a hard-linked inode once, and require every link to be inside this volume.
    root = volume.stat()
    # Keep only the current walk's identities, at 8 bytes per inode.
    inodes = array("Q", [root.st_ino])
    links = {}
    for _, dirs, files, fd in os.fwalk(volume, onerror=lambda _: sys.exit("cannot inspect volume")):
        for name in dirs + files:
            info = os.stat(name, dir_fd=fd, follow_symlinks=False)
            require(info.st_dev == root.st_dev, "nested filesystem in volume")
            if stat.S_ISDIR(info.st_mode) or info.st_nlink == 1:
                inodes.append(info.st_ino)
            else:
                links.setdefault(info.st_ino, info.st_nlink)
                links[info.st_ino] -= 1
    inodes.extend(links)
    require(not any(links.values()), "project hard link outside the volume")
    require(len(inodes) == charged, "project inode usage changed")
    return inodes


def reclaim(a, slot, entry, ns_uid, mount_fd):
    require(entry.get("claimUID") == str(a.claim_uid) and entry.get("namespaceUID") == ns_uid
            and entry.get("limits") and "pending" not in entry, "wrong or unfinished allocation")
    if "reclaimPV" in entry:
        require(entry["reclaimPV"] == str(a.pv_uid), "different reclamation UID")
        # After PV deletion its name and class are unavailable. Older markers are dynamic.
        require(entry.get("reclaimStatic", False) is a.static, "different reclamation mode")
        require(entry.get("reclaimFilesystemSuffix") == (a.filesystem_uuid.hex if a.filesystem_suffix else None),
                "different reclamation filesystem suffix")
    volume, home, temporary = project.volume_paths(slot)
    meta = check_cluster(a, entry, volume)
    users = process_inodes(a.mount, volume)
    number = entry["project"]
    report = project.quotas(a.mount)
    present = os.path.lexists(volume)
    if present:
        project.inspect(slot, entry, report, removing=meta is None)
        require(shutil.rmtree.avoids_symlink_attacks, "need fd-based directory removal")
        require(set(volume.iterdir()) <= {home, temporary}, "unexpected top-level volume entry")
        check_users(check_inodes(volume, report[number][5]), users)
    else:
        require(meta is None and report.get(number, [0] * 6) in
                ([0] * 6, [*entry["limits"], 0, 0, 0, 0]), "missing volume or unexpected quota")
    if not a.execute:
        return "checked"

    if "reclaimPV" not in entry:
        # Never forget the project number. No fresh request can bypass the Released PV check.
        fcntl.flock(mount_fd, fcntl.LOCK_EX)
        require(project.load(slot, os.fstat(mount_fd).st_dev) == entry, "allocation changed")
        entry["reclaimPV"] = str(a.pv_uid)
        if a.static:
            entry["reclaimStatic"] = True
        if a.filesystem_suffix:
            entry["reclaimFilesystemSuffix"] = a.filesystem_uuid.hex
        project.save(slot, entry)
        fcntl.flock(mount_fd, fcntl.LOCK_UN)
    if meta:
        delete_pv(meta)
    if present:
        # Finish cluster requests before sampling references: a rename during
        # those requests can replace an inode without changing the charged count.
        require(check_cluster(a, entry, volume) is None, "PV replaced during removal")
        require(project.quotas(a.mount)[number][5] == report[number][5], "project inode usage changed")
        users = process_inodes(a.mount, volume)
        check_users(check_inodes(volume, report[number][5]), users)
        shutil.rmtree(volume)
        with project.directory_fd(slot) as fd:
            os.fsync(fd)
    usage = project.quotas(a.mount).get(number, [0] * 6)
    if any(usage):
        require(usage == [*entry["limits"], 0, 0, 0, 0], "project still in use or quota changed")
        project.run("setquota", "-P", str(number), "0", "0", "0", "0", a.mount)
        require(not any(project.quotas(a.mount).get(number, ())), "quota not cleared")
    return "reclaimed"


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--deleted-workspace", dest="workspace", type=UUID, required=True)
    parser.add_argument("--claim-uid", type=UUID, required=True)
    parser.add_argument("--pv-uid", type=UUID, required=True)
    parser.add_argument("--node", required=True)
    parser.add_argument("--namespace", required=True)
    parser.add_argument("--installation-id", required=True)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--storage-class", default="mwc-local-project")
    mode.add_argument("--static", action="store_true",
                      help="expect provision.py's pre-bound classless mwc-project PV/PVC")
    parser.add_argument("--mount", type=Path, required=True)
    parser.add_argument("--filesystem-uuid", type=UUID, required=True)
    parser.add_argument("--filesystem-suffix", action="store_true",
                        help="expect static names ending in .<filesystem UUID hex>")
    parser.add_argument("--range", nargs=2, type=int, required=True)
    parser.add_argument("--execute", action="store_true", help="irreversibly remove this PV and data")
    a = parser.parse_args()
    if a.filesystem_suffix and not a.static:
        parser.error("--filesystem-suffix requires --static")
    require(os.geteuid() == 0 and 0 < a.range[0] <= a.range[1] < 2**32,
            "expected node root and a reserved project range")
    project.trusted_mount(a.mount)
    provision.check_node(a.node)
    if a.static:
        a.storage_class = ""
    else:
        provision.wffc_class_uid(a.storage_class)
    ns = provision.kube("get", "namespace", a.namespace)["metadata"]
    require(ns["labels"].get(provision.OWNER_INSTALLATION_LABEL) == a.installation_id,
            "unexpected installation")
    root = a.mount / ".mwc-projects"
    workspace = str(a.workspace)
    with project.directory_fd(a.mount) as fd:
        fcntl.flock(fd, fcntl.LOCK_EX)
        fs, a.fs_type = project.filesystem(a.mount)
        require(fs == str(a.filesystem_uuid), "unexpected filesystem UUID")
        entries, _ = project.allocation_records(root, os.fstat(fd).st_dev,
                                                {"filesystem": fs, "range": a.range},
                                                workspace, a.claim_uid)
        require(workspace in entries, "workspace not allocated")
        entry = entries[workspace]
        slot = root / workspace
        with project.directory_fd(slot) as slot_fd:
            # Serialize this target only; never block unrelated supply on kubectl or a tree walk.
            fcntl.flock(slot_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            fcntl.flock(fd, fcntl.LOCK_UN)
            result = reclaim(a, slot, entry, ns["uid"], fd)
        print(json.dumps({"result": result, "workspaceUUID": workspace,
                          "projectID": entry["project"], "pvUID": str(a.pv_uid)}))


if __name__ == "__main__":
    os.umask(0o077)
    os.environ.update(LC_ALL="C", PATH="/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin")
    try:
        main()
    except (OSError, ValueError, KeyError, TypeError, IndexError, subprocess.CalledProcessError) as exc:
        sys.exit(f"cannot reclaim local project ({type(exc).__name__})")
