#!/usr/bin/env python3
"""Prepare or verify one shared filesystem project for a local PV."""

import argparse
from contextlib import contextmanager
import fcntl
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
from uuid import UUID


def require(ok, message):
    if not ok:
        sys.exit(message)


def run(*args):
    result = subprocess.run(args, capture_output=True, text=True)
    # quota-tools can warn about unrelated kubelet submounts even on success.
    # quotas() parses the target report and inspect() checks the applied limits.
    require(result.returncode == 0, f"{args[0]} failed")
    return result.stdout.strip()


def attributes(path):
    project, flags, _ = run("lsattr", "-pd", path).split(maxsplit=2)
    return int(project), "P" in flags


def directory_info(path, device):
    info = path.lstat()
    require(stat.S_ISDIR(info.st_mode) and info.st_dev == device,
            "unexpected directory or filesystem")
    return info


def directory(path, device, owners=(0,)):
    info = directory_info(path, device)
    require(info.st_uid == info.st_gid and info.st_uid in owners
            and (info.st_uid or not info.st_mode & 0o022),
            "unexpected directory permissions")
    return info.st_ino


def volume_root(path, device):
    info = directory_info(path, device)
    mode = stat.S_IMODE(info.st_mode)
    owner_writable_only = info.st_uid == 0 and info.st_gid in (0, 1000) and not mode & 0o022
    # Kubelet accepts 0:1000 02770 for fsGroup 1000 without recursing, and
    # older 0:0 0755 roots may already have been changed to 0:1000 02775.
    # The safe 0:1000 pre-chmod state remains retryable after an interrupted apply.
    fs_group = info.st_uid == 0 and info.st_gid == 1000 and mode in (0o2770, 0o2775)
    require(owner_writable_only or fs_group, "unexpected project volume root permissions")
    return info.st_ino


def normalize_volume_root(path):
    info = path.lstat()
    if (info.st_uid, info.st_gid, stat.S_IMODE(info.st_mode)) == (0, 1000, 0o2770):
        return
    if (info.st_uid, info.st_gid) != (0, 1000):
        os.chown(path, 0, 1000)
    path.chmod(0o2770)


def trusted_mount(mount):
    require(mount.anchor == "/" and mount != Path("/") and ".." not in mount.parts,
            "use a canonical non-root mount point")
    # Check from / down before opening, locking or resolving anything below it.
    for path in (*reversed(mount.parents), mount):
        info = path.lstat()
        require(stat.S_ISDIR(info.st_mode) and info.st_uid == 0 and not info.st_mode & 0o022,
                "mount and ancestors must be root-owned directories without group/other write")


def filesystem(mount):
    info = json.loads(run("findmnt", "-JR", "-M", mount, "-o",
                          "TARGET,FSTYPE,FSROOT,SOURCE,OPTIONS"))["filesystems"]
    require(len(info) == 1 and info[0]["fstype"] in ("ext4", "xfs") and info[0]["fsroot"] == "/",
            "expected an ext4 or XFS filesystem root")
    options = set(info[0]["options"].split(","))
    require("rw" in options and options.intersection({"prjquota", "pquota"}),
            "expected a writable mount with project quota enforcement")
    require(not any(Path(child["target"]).is_relative_to(mount / ".mwc-projects")
                    for child in info[0].get("children", [])), "nested mount in project store")
    source = Path(info[0]["source"])
    require(source.is_block_device() and source.stat().st_rdev == mount.stat().st_dev,
            "mount device mismatch")
    return str(UUID(run("blkid", "-p", "-s", "UUID", "-o", "value", source))), info[0]["fstype"]


def quotas(mount):
    # Numeric CSV includes projects with limits but no usage (-v).
    header, *rows = run("repquota", "-Pnv", "-O", "csv", mount).splitlines()
    require(header.startswith("Project,BlockStatus,FileStatus,"), "no project report")
    result = {}
    for row in rows:
        name, _, _, blocks, soft, hard, _, files, isoft, ihard, _ = row.split(",")
        require(name.startswith("#"), "unexpected project report")
        result[int(name[1:])] = [int(v) for v in (hard, ihard, soft, isoft, blocks, files)]
    require(0 in result, "incomplete project report")
    return result


def save(parent, data):
    with tempfile.NamedTemporaryFile(dir=parent, delete=False) as out:
        out.write(json.dumps(data).encode())
        out.flush()
        os.fsync(out)
    os.replace(out.name, parent / "record")
    with directory_fd(parent) as fd:
        os.fsync(fd)


@contextmanager
def directory_fd(path):
    fd = os.open(path, os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        yield fd
    finally:
        os.close(fd)


def load(parent, device):
    directory(parent, device)
    record = parent / "record"
    info = record.lstat()
    require(stat.S_ISREG(info.st_mode) and info.st_uid == 0 and not info.st_mode & 0o077,
            "unsafe allocation record")
    return json.loads(record.read_text())


def allocation_records(root, device, policy, workspace, claim_uid=None):
    require(load(root, device) == policy and attributes(root) == (0, False),
            "filesystem, range or store attributes changed")
    first, last = policy["range"]
    entries = {}
    reserved = set()
    for child in root.iterdir():
        if child.name == "record" or child.name.startswith(".stage-"):
            continue
        item = load(child, device)
        project = item["project"]
        require(item["workspace"] == child.name and first <= project <= last
                and project not in reserved, "conflicting allocation records")
        if claim_uid and item.get("claimUID") == str(claim_uid):
            require(child.name == workspace, "PVC already allocated to a different workspace")
        reserved.add(project)
        entries[child.name] = item
    return entries, reserved


def create(parent, name, data, volume=False):
    # Publish the record and exact directory identities together. An interrupted
    # staging directory has neither a project nor a quota and is never adopted.
    stage = Path(tempfile.mkdtemp(dir=parent, prefix=".stage-"))
    if volume:
        paths = volume_paths(stage)
        for path in paths:
            path.mkdir()
        data["inodes"] = [p.stat().st_ino for p in paths]
    save(stage, data)
    stage.rename(parent / name)
    with directory_fd(parent) as fd:
        os.fsync(fd)


def volume_paths(slot):
    pv = slot / "volume"
    return pv, pv / "home", pv / "temporary"


def inspect(slot, entry, report, *, removing=False):
    project = entry["project"]
    paths = volume_paths(slot)
    device = slot.stat().st_dev
    fresh = entry["limits"] is None
    expected = entry["inodes"]
    require(len(expected) == len(paths) and volume_root(paths[0], device) == expected[0],
            "volume directory replaced")
    checked = [paths[0]]
    for path, inode in zip(paths[1:], expected[1:]):
        # A prior removal may already have unlinked one of the two subdirectories.
        if removing and not os.path.lexists(path):
            continue
        # Published subpaths preserve source ownership and modes across migrations.
        actual = directory(path, device, (0, 1000)) if fresh else directory_info(path, device).st_ino
        require(actual == inode, "volume directory replaced")
        checked.append(path)

    hard, ihard, soft, isoft, blocks, files = report.get(project, [0] * 6)
    require(not soft and not isoft, "unexpected soft limits")
    current = [hard, ihard]
    require(current == (entry["limits"] or [0, 0]) or current == entry.get("pending"),
            "quota drift")
    if fresh:
        pv, home, temporary = paths
        require(set(pv.iterdir()) == {home, temporary} and not any(home.iterdir())
                and not any(temporary.iterdir()), "unpublished volume is not empty")
        attrs = [attributes(p) for p in paths]
        require(all(pid in (0, project) for pid, _ in attrs)
                and files == sum(pid == project for pid, _ in attrs)
                and (files or not blocks), "project already in use")
    else:
        require(all(attributes(p) == (project, True) for p in checked),
                "project or inheritance drift")
        require(files >= len(checked), "missing project accounting")
    return current


def reconcile(slot, entry, mount, limits, apply, report):
    current = inspect(slot, entry, report)
    if "pending" not in entry and entry["limits"] == limits:
        if apply:
            normalize_volume_root(volume_paths(slot)[0])
        return
    require(apply, "allocation incomplete or limits differ")
    require(entry.get("pending", limits) == limits, "retry the original pending apply")
    require(all(new >= old for new, old in zip(limits, current)), "cannot shrink quotas")
    if "pending" not in entry:
        entry["pending"] = limits
        save(slot, entry)
    project = entry["project"]
    if current != limits:
        run("setquota", "-P", str(project), "0", str(limits[0]), "0", str(limits[1]), mount)
    if entry["limits"] is None:
        paths = volume_paths(slot)
        for path in paths:
            run("chattr", "-p", str(project), "+P", path)
        for path in paths[1:]:
            os.chown(path, 1000, 1000)
    normalize_volume_root(volume_paths(slot)[0])
    entry["limits"] = entry.pop("pending")
    inspect(slot, entry, quotas(mount))
    save(slot, entry)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=["apply", "verify", "bind", "allocate"])
    parser.add_argument("--namespace-uid", type=UUID)
    parser.add_argument("--claim-uid", type=UUID)
    parser.add_argument("--mount", type=Path, required=True)
    parser.add_argument("--filesystem-uuid", type=UUID)
    parser.add_argument("--range", nargs=2, type=int, metavar=("FIRST", "LAST"), required=True)
    parser.add_argument("--workspace", type=UUID, required=True)
    parser.add_argument("--kib", type=int, required=True)
    parser.add_argument("--inodes", type=int, required=True)
    parser.add_argument("--tenant-userns", action="store_true", required=True,
                        help="confirm all tenant writers run in non-initial user namespaces")
    args = parser.parse_args()
    first, last = args.range
    mount, workspace = args.mount, str(args.workspace)
    limits = [args.kib, args.inodes]
    require(os.geteuid() == 0, "run as root")
    trusted_mount(mount)
    require(0 < first <= last < 2**32 - 1 and args.workspace.int
            and 3 <= args.inodes < 2**63 and 3 * mount.stat().st_blksize // 1024 <= args.kib < 2**53,
            "invalid range, UUID or limits (allow for three directories)")
    allocate = args.action == "allocate"
    apply = args.action == "apply" or allocate
    if args.action == "bind" or allocate:
        require(args.namespace_uid and args.claim_uid, "binding needs namespace and PVC UIDs")
    root = mount / ".mwc-projects"
    slot = root / workspace
    with directory_fd(mount) as fd:
        fcntl.flock(fd, fcntl.LOCK_EX)
        fs, fs_type = filesystem(mount)
        if args.filesystem_uuid:
            require(fs == str(args.filesystem_uuid), "unexpected filesystem UUID")
        device = mount.stat().st_dev
        require(attributes(mount) == (0, False), "mount root inherits a project")
        policy = {"filesystem": fs, "range": args.range}
        report = quotas(mount)
        if apply and not root.exists():
            create(mount, root.name, policy)
        entries, reserved = allocation_records(root, device, policy, workspace,
                                                args.claim_uid if allocate else None)
        if workspace not in entries:
            require(apply, "workspace not allocated")
            project = next((p for p in range(first, last + 1)
                            if p not in reserved and not any(report.get(p, ()))), None)
            require(project is not None, "project range exhausted")
            item = {"workspace": workspace, "project": project, "limits": None, "pending": limits}
            if args.namespace_uid:
                item["namespaceUID"] = str(args.namespace_uid)
            if allocate:
                # An existing claim must own even the first pending record:
                # a crash during setquota/chattr must not leave a reusable slot.
                item["claimUID"] = str(args.claim_uid)
            create(root, workspace, item, volume=True)
            entries[workspace] = item
        entry = entries[workspace]
        require("reclaimPV" not in entry, "project retired for reclamation")
        if args.namespace_uid:
            require(entry.get("namespaceUID") == str(args.namespace_uid),
                    "project was not allocated for this namespace")
            require("claimUID" not in entry or entry["claimUID"] == str(args.claim_uid),
                    "retained project belongs to a different PVC")
            if allocate or (args.action == "verify" and args.claim_uid):
                require("claimUID" in entry, "project has no recorded PVC binding")
        if allocate:
            # Retry unfinished setup only. A replay is not a resize or repair.
            apply = entry["limits"] is None
        reconcile(slot, entry, mount, limits, apply, report)
        # Persist before publishing the PV. A replacement PVC cannot inherit retained data.
        if args.action == "bind" and "claimUID" not in entry:
            entry["claimUID"] = str(args.claim_uid)
            save(slot, entry)
        print(json.dumps({"filesystemUUID": fs, "fsType": fs_type, "workspaceUUID": workspace,
                          "requiredPodSpec": {"hostUsers": False},
                          "projectID": entry["project"], "capacityKiB": args.kib,
                          "inodeLimit": args.inodes,
                          "relativePath": str((slot / "volume").relative_to(mount))}))


if __name__ == "__main__":
    os.umask(0o077)
    os.environ.update(LC_ALL="C", PATH="/usr/sbin:/usr/bin:/sbin:/bin")
    try:
        main()
    except (OSError, ValueError, KeyError, TypeError, IndexError) as error:
        sys.exit(f"cannot verify filesystem or project records ({type(error).__name__})")
