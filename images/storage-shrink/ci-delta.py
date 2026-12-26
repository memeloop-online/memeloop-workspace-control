"""Exercise a seeded destination locally; the production transport is not involved."""
import json
import os
from pathlib import Path
import random
import re
import shutil
import socket
import stat
import struct
import subprocess
import sys
import time
import uuid
from types import SimpleNamespace
from unittest.mock import patch

from storage_move import canonical_proof
from storage_delta import changed_since_start, directory_identity, force_delta
from delta_links import linked_names, source_ids, split_stale_links


TIMESTAMP = 1_700_000_000_123_456_789
RSYNC = ["rsync", "-aHAXS", "--numeric-ids", "--protocol=31", "--modify-window=-1"]


def timestamp(path, value=TIMESTAMP):
    os.utime(path, ns=(value, value), follow_symlinks=False)


def seed(root):
    (root / "tree").mkdir()
    for name in ("remove", "rename", "rename-socket", "split", "split-identical"):
        path = root / "tree" / name
        if name == "rename-socket":
            with socket.socket(socket.AF_UNIX) as endpoint:
                endpoint.bind(str(path))
            os.link(path, root / "socket-alias")
        else:
            path.write_bytes(b"before")
            if name.startswith("split"):
                os.link(path, root / (name + "-alias"))
        timestamp(path)
    (root / "swap").mkdir()
    (root / "swap" / "old-child").touch()
    os.mkfifo(root / "fifo", 0o640)
    os.link(root / "fifo", root / "fifo-alias")
    opaque = root / "same-size-and-mtime"
    opaque.write_bytes(random.Random(20261205).randbytes(4 << 20))
    os.chown(opaque, 31017, 31018)
    acl = struct.pack("<I", 2) + b"".join(
        struct.pack("<HHI", tag, permissions, identity)
        for tag, permissions, identity in (
            (1, 6, 0xFFFFFFFF), (2, 4, 31019), (4, 0, 0xFFFFFFFF),
            (16, 4, 0xFFFFFFFF), (32, 0, 0xFFFFFFFF),
        )
    )
    os.setxattr(opaque, "system.posix_acl_access", acl)
    os.setxattr(opaque, "user.mwc-ci", b"before")
    with (root / "sparse").open("wb") as data:
        data.write(b"first")
        data.seek(16 << 20)
        data.write(b"last")
    for alias in ("sparse-a", "sparse-b", "sparse-c"):
        os.link(root / "sparse", root / alias)
    timestamp(opaque)
    timestamp(root / "tree")
    timestamp(root)


def mutate(root):
    tree = root / "tree"
    (tree / "remove").unlink()
    (tree / "rename").rename(tree / "renamed")
    (tree / "rename-socket").rename(tree / "renamed-socket")
    (tree / "split").unlink()
    (tree / "split").write_bytes(b"AFTER!")
    timestamp(tree / "split")
    shutil.rmtree(root / "swap")
    (root / "swap").symlink_to("tree/renamed")
    opaque = root / "same-size-and-mtime"
    os.setxattr(opaque, "user.mwc-ci", b"after")
    timestamp(opaque)
    with (root / "sparse").open("r+b") as data:
        data.seek(8 << 20)
        data.write(b"new middle block")
    # Change only the fractional part of directory timestamps.
    timestamp(tree, TIMESTAMP + 83)
    timestamp(root, TIMESTAMP + 59)


def compare(source, target, role, *, seed=False):
    started = time.monotonic_ns()
    a, b = (canonical_proof(str(root), role, seed=seed) for root in (source, target))
    return a == b, (time.monotonic_ns() - started) / 1e6


def copy(source, target, *, delta=False, quick=False, prepare_links=True):
    options = ["--checksum", "--delete", "--no-whole-file", "--stats"] if delta else []
    if delta and quick:
        options.remove("--checksum")
    started = time.monotonic_ns()
    if delta and prepare_links:
        groups = linked_names(target)
        ids = source_ids(source, (name for names in groups for name in names))
        split_stale_links(target, groups, ids)
    output = subprocess.check_output(
        [*RSYNC, *options, "--", f"{source}/", f"{target}/"], text=True,
        env={**os.environ, "LC_ALL": "C"},
    )
    timings = {"copy_ms": (time.monotonic_ns() - started) / 1e6}
    if delta:
        for label, key in (("Literal data", "literal_bytes"), ("Matched data", "matched_bytes")):
            match = re.search(rf"^{label}: ([0-9,]+) bytes$", output, re.MULTILINE)
            assert match, output
            timings[key] = int(match[1].replace(",", ""))
    return timings


def quick_mode(base):
    source, target = base / "quick-source-home", base / "quick-target-home"
    source.mkdir()
    target.mkdir()
    changed = source / "changed"
    changed.write_bytes(b"payload")
    timestamp(changed)
    copy(source, target)
    changed.write_bytes(b"altered")
    timestamp(changed, TIMESTAMP + 1)
    assert changed.stat().st_size == (target / "changed").stat().st_size
    assert changed.stat().st_mtime_ns != (target / "changed").stat().st_mtime_ns
    quick = copy(source, target, delta=True, quick=True)
    assert (target / "changed").read_bytes() == b"altered"
    assert (target / "changed").stat().st_mtime_ns == changed.stat().st_mtime_ns
    matched, quick["proof_ms"] = compare(source, target, "home")
    assert matched, "quick mode did not copy a nanosecond timestamp change"
    print(json.dumps({"phase": "quick-nanosecond-change", "volume": "home",
                      "canonical_proof_equal": True, **quick}), flush=True)

    changed.write_bytes(b"payload")
    timestamp(changed, TIMESTAMP + 1)
    assert (changed.stat().st_size, changed.stat().st_mtime_ns) == \
        ((target / "changed").stat().st_size, (target / "changed").stat().st_mtime_ns)
    assert changed.read_bytes() != (target / "changed").read_bytes()
    start_ms = time.time_ns() // 1_000_000
    operation = str(uuid.UUID(int=(start_ms << 80) | (7 << 76) | (2 << 62)))
    recent = changed_since_start(operation)
    assert recent("changed", changed.stat())
    force_delta(target, "changed", changed.stat().st_size, changed.stat().st_mtime_ns)
    quick = copy(source, target, delta=True, quick=True)
    assert (target / "changed").read_bytes() == b"payload"
    matched, quick["proof_ms"] = compare(source, target, "home")
    assert matched, "quick mode missed a same-size-and-mtime change"
    print(json.dumps({"phase": "quick-identical-metadata", "volume": "home",
                      "canonical_proof_equal": matched, **quick}), flush=True)

    # Swap an old directory into the same path, including a child with old
    # ctime and unchanged size/mtime. Fake only the times we cannot set on disk.
    (source / "tree").mkdir()
    (source / "tree" / "child").write_bytes(b"before")
    timestamp(source / "tree" / "child")
    copy(source, target)
    (source / "tree").rename(source / "removed")
    (source / "tree").mkdir()
    (source / "tree" / "child").write_bytes(b"edited")
    timestamp(source / "tree" / "child")
    timestamp(source / "tree")
    old = SimpleNamespace(st_ctime_ns=TIMESTAMP, st_mode=stat.S_IFREG)
    assert recent("tree", (source / "tree").stat())
    assert recent("tree/child", old)
    force_delta(target, "tree/child", 6, TIMESTAMP)
    assert not recent("tree2/child", old)
    (source / "tree" / "sibling").touch()
    recent = changed_since_start(operation)
    assert recent("tree", (source / "tree").stat())
    assert recent("tree/child", old)
    copy(source, target, delta=True, quick=True)
    assert (target / "tree" / "child").read_bytes() == b"edited"
    assert compare(source, target, "home")[0]

    # Unknown identities and recycled inode numbers must keep cold children
    # eligible. A stable directory never suppresses a file's own recent ctime.
    meta = (source / "tree").stat()
    current = (meta.st_dev, meta.st_ino, b"new!")
    clone = (meta.st_dev + 1, meta.st_ino, b"new!")
    with patch("os.path.ismount", return_value=True):
        for previous in (clone, current, (*clone[:2], b"old!"), PermissionError()):
            with patch("storage_delta.directory_identity", side_effect=[previous, current]):
                recent = changed_since_start(operation, source, base / "snapshot")
                assert recent("tree", meta)
                assert recent("tree/child", old) == (previous != clone)
                assert recent("tree/sibling", (source / "tree" / "sibling").stat())

    changed.write_bytes(b"altered")
    timestamp(changed, TIMESTAMP + 1)
    checksum = copy(source, target, delta=True)
    assert (target / "changed").read_bytes() == b"altered"
    matched, checksum["proof_ms"] = compare(source, target, "home")
    assert matched, "regular checksum mode did not copy a same-size-and-mtime change"
    print(json.dumps({"phase": "checksum-identical-metadata", "volume": "home",
                      "canonical_proof_equal": True, **checksum}), flush=True)

    (source / "redirect").symlink_to("tree")
    (source / "tree" / "nested").mkdir()
    for unsafe in ("redirect", "redirect/nested", "/tree", "../tree", "tree/./nested"):
        try:
            directory_identity(source, unsafe)
        except (ValueError, OSError):
            continue
        raise AssertionError("snapshot lookup followed an unsafe path")


def exercise(base):
    print(subprocess.check_output(["dpkg-query", "-W", "rsync"], text=True).strip(), flush=True)
    quick_mode(base)
    for role in ("home", "tmp"):
        source, target = (base / f"{side}-{role}" for side in ("source", "target"))
        seed(source)
        seeded = copy(source, target)
        seed_matches, seeded["proof_ms"] = compare(source, target, role, seed=True)
        assert seed_matches, f"{role} seed proof mismatch"
        print(json.dumps({"phase": "seed", "volume": role, **seeded}), flush=True)
        s, t = (root / "same-size-and-mtime" for root in (source, target))
        with s.open("r+b") as data:
            data.seek(1 << 20)
            data.write(b"changed without a size or timestamp change")
        timestamp(s)
        assert (s.stat().st_size, s.stat().st_mtime_ns) == (t.stat().st_size, t.stat().st_mtime_ns)
        assert s.read_bytes() != t.read_bytes()
        assert compare(source, target, role, seed=True)[0]
        assert not compare(source, target, role)[0]
        mutate(source)
        assert (target / "split-alias").samefile(target / "tree" / "split")
        assert not (source / "split-alias").samefile(source / "tree" / "split")
        synced = copy(source, target, delta=True)
        matched, synced["proof_ms"] = compare(source, target, role)
        assert matched, f"{role} final independent canonical proofs differ"
        assert 0 < synced["literal_bytes"] < synced["matched_bytes"], synced
        assert (target / "sparse").stat().st_blocks * 512 < (target / "sparse").stat().st_size
        endpoint = target / "tree" / "renamed-socket"
        assert stat.S_ISSOCK(endpoint.lstat().st_mode) and endpoint.samefile(target / "socket-alias")
        print(json.dumps({"phase": "delta", "volume": role, "canonical_proof_equal": True,
                          "socket_inode_and_alias_preserved": True, **synced}), flush=True)

    # A byte-identical split is distinct from the replaced-file split above.
    source, target = base / "source-home", base / "target-home"
    (source / "split-identical-alias").unlink()
    shutil.copy2(source / "tree" / "split-identical", source / "split-identical-alias")
    assert not (source / "tree" / "split-identical").samefile(source / "split-identical-alias")
    timing = copy(source, target, delta=True, prepare_links=False)
    matched, timing["proof_ms"] = compare(source, target, "home")
    retained_link = (target / "tree" / "split-identical").samefile(target / "split-identical-alias")
    assert matched == (not retained_link), "byte-identical split has an unexpected proof mismatch"
    print(json.dumps({"phase": "plain-rsync-byte-identical-split", "volume": "home",
                      "canonical_proof_equal": matched,
                      "eligible_for_cutover": matched, **timing}), flush=True)

    for role in ("home", "tmp"):
        source, target = (base / f"{side}-{role}" for side in ("source", "target"))
        # One sparse inode becomes two independent pairs. An unrelated inode
        # and the valid links within each pair must not be broken.
        for name in ("sparse-b", "sparse-c", "fifo-alias"):
            (source / name).unlink()
        subprocess.run(["cp", "-p", "--sparse=always", "--", source / "sparse",
                        source / "sparse-b"], check=True)
        os.link(source / "sparse-b", source / "sparse-c")
        os.mkfifo(source / "fifo-alias", 0o640)
        untouched = (target / "same-size-and-mtime").stat().st_ino
        assert (target / "sparse").samefile(target / "sparse-b")
        timing = copy(source, target, delta=True)
        matched, timing["proof_ms"] = compare(source, target, role)
        assert matched, f"{role} split repair differs from complete source proof"
        assert timing["literal_bytes"] == 0, timing
        assert (target / "same-size-and-mtime").stat().st_ino == untouched
        assert not (target / "sparse").samefile(target / "sparse-b")
        assert (target / "sparse-b").samefile(target / "sparse-c")
        assert (target / "sparse-b").stat().st_blocks * 512 < (target / "sparse-b").stat().st_size
        assert not (target / "fifo").samefile(target / "fifo-alias")
        print(json.dumps({"phase": "reconciled-hardlink-splits", "volume": role,
                          "canonical_proof_equal": matched, **timing}), flush=True)

    # ci-move.sh swaps these directories after the authenticated Home seed.
    tree = base / "source-home" / "tree"
    os.link(tree / "split", tree / "cold-alias")
    for name, data in (("replaced", b"before"), ("prepared", b"edited")):
        (tree / name).mkdir()
        child = tree / name / "child"
        child.write_bytes(data)
        timestamp(child)


if __name__ == "__main__":
    exercise(Path(sys.argv[1]))
