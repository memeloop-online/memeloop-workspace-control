import importlib.util
from io import BytesIO
import json
import os
from pathlib import Path
import random
import socket
import stat
import struct
import subprocess
import sys
import tempfile

HOME = Path("/home-volume")
TEMPORARY = Path("/temporary-volume")
TIMESTAMP = 1700000000123456789
FUTURE_XFS_MTIME = 2_200_000_000_123_456_789
BUILD_CACHE_DB = Path("build-cache/state/metadata_v2.db")
TMP_SOCKET_DIR = TEMPORARY / "build-cache" / "runtime" / ("long-name-" * 14)
TMP_SOCKET = TMP_SOCKET_DIR / ("socket-node-" * 15)
SGID_ACL_FILE = HOME / "sgid-acl-file"
SGID_ACL_DIR = HOME / "sgid-acl-dir"


def fixture_times():
    paths = [
        path for volume in (HOME, TEMPORARY) for path in [volume, *sorted(volume.rglob("*"))]
    ]
    timestamps = {path: TIMESTAMP + i * 1_000_000_019 for i, path in enumerate(paths)}
    # Hard-linked paths are two names for one inode, whose mtime must agree.
    timestamps[HOME / "hardlink"] = timestamps[HOME / "data"]
    timestamps[HOME / "project" / "absolute-link-alias"] = timestamps[HOME / "project" / "absolute-link"]
    timestamps[TEMPORARY / "socket-link"] = timestamps[TMP_SOCKET]
    return timestamps


def seed(time32_tmp):
    data = HOME / "data"
    data.write_bytes(b"home-data")
    # A compressible file and a deterministic high-entropy file exercise the
    # real encoder/decoder beyond the helper's frame size.
    (HOME / "build-log").write_bytes(b"compiled workspace dependency\n" * 300_000)
    (HOME / "compiled-data").write_bytes(random.Random(20261205).randbytes(2 << 20))
    os.chown(data, 31017, 31018)
    os.link(data, HOME / "hardlink")
    (HOME / "symlink").symlink_to("data")
    os.setxattr(data, "user.mwc-ci", b"preserved")
    acl = struct.pack("<I", 2) + b"".join(
        struct.pack("<HHI", tag, permissions, identity)
        for tag, permissions, identity in (
            (1, 6, 0xFFFFFFFF), (2, 4, 31019), (4, 0, 0xFFFFFFFF),
            (16, 4, 0xFFFFFFFF), (32, 0, 0xFFFFFFFF),
        )
    )
    os.setxattr(data, "system.posix_acl_access", acl)
    os.setxattr(HOME, "system.posix_acl_default", acl)
    # Exercise SGID together with extended access/default ACLs on both a
    # regular file and a directory, using a group different from the helper's.
    SGID_ACL_FILE.write_bytes(b"sgid-with-access-acl")
    os.chown(SGID_ACL_FILE, 31017, 31018)
    os.setxattr(SGID_ACL_FILE, "system.posix_acl_access", acl)
    SGID_ACL_FILE.chmod(0o2750)
    SGID_ACL_DIR.mkdir()
    os.chown(SGID_ACL_DIR, 31017, 31018)
    os.setxattr(SGID_ACL_DIR, "system.posix_acl_access", acl)
    SGID_ACL_DIR.chmod(0o2770)
    os.setxattr(SGID_ACL_DIR, "system.posix_acl_default", acl)
    assert SGID_ACL_FILE.stat().st_mode & stat.S_ISGID
    assert "system.posix_acl_access" in os.listxattr(SGID_ACL_FILE)
    assert SGID_ACL_DIR.stat().st_mode & stat.S_ISGID
    assert {"system.posix_acl_access", "system.posix_acl_default"} <= set(
        os.listxattr(SGID_ACL_DIR))
    with (HOME / "sparse").open("wb") as sparse:
        sparse.write(b"first")
        sparse.seek(16 * 1024 * 1024)
        sparse.write(b"last")
    os.mkfifo(HOME / "fifo")
    os.chown(HOME, 1000, 1000)
    HOME.chmod(0o2750)
    os.setxattr(HOME, "user.mwc-root", b"root-owned-metadata-fixture")
    project = HOME / "project"
    project.mkdir()
    os.chown(project, 1000, 1000)
    project.chmod(0o2750)
    (project / "absolute-link").symlink_to("/home-volume/data")
    (project / "parent-link").symlink_to("../data")
    os.link(project / "absolute-link", project / "absolute-link-alias", follow_symlinks=False)
    with (project / "database").open("wb") as database:
        # Unlike the simple sparse file, this has leading/trailing holes and
        # preallocated but unwritten blocks between two populated byte ranges.
        os.posix_fallocate(database.fileno(), 4 << 20, 1 << 20)
        database.seek((3 << 20) + 19)
        database.write(b"before")
        database.seek((7 << 20) + 31)
        database.write(b"after")
        database.truncate(12 << 20)
    # The Rust workspace mounts these as separate subpaths of the same TMP volume.
    workspace_tmp = TEMPORARY / "workspace-cache" / "tmp" / ".mwc-move-canary"
    workspace_tmp.mkdir(parents=True)
    marker = workspace_tmp / "marker"
    marker.write_bytes(b"temporary-data")
    os.chown(marker, 1000, 1000)
    marker.chmod(0o640)
    (workspace_tmp / "symlink").symlink_to("marker")

    buildkit = TEMPORARY / "build-cache"
    (buildkit / "state").mkdir(parents=True)
    (buildkit / "runtime").mkdir(mode=0o700)
    (TEMPORARY / "codex-session-scratch").mkdir(mode=0o700)
    database = TEMPORARY / BUILD_CACHE_DB
    database.write_bytes(b"synthetic rootless build cache")
    os.chown(database, 100000, 100000)
    # GNU tar skips this inode: exercise the supplemental transfer and link group
    # inside the same nested TMP volume that holds the workspace marker.
    TMP_SOCKET_DIR.mkdir()
    os.chdir(TMP_SOCKET_DIR)
    with socket.socket(socket.AF_UNIX) as server:
        server.bind("s")
    os.rename("s", TMP_SOCKET)
    os.link(TMP_SOCKET, TEMPORARY / "socket-link")
    os.chmod(TMP_SOCKET_DIR, 0o2750)
    for path, timestamp in fixture_times().items():
        os.utime(path, ns=(timestamp, timestamp), follow_symlinks=False)
    if time32_tmp:
        os.utime(database, ns=(database.stat().st_atime_ns, FUTURE_XFS_MTIME))
        assert database.stat().st_mtime_ns == FUTURE_XFS_MTIME


def synthetic_proof_differences(move, before, after):
    def collect(root):
        records = {}
        links = {}
        for path, absolute, meta in move.entries(str(root)):
            kind = stat.S_IFMT(meta.st_mode)
            link = links.setdefault((meta.st_dev, meta.st_ino), path) if not stat.S_ISDIR(kind) else None
            data = (meta.st_size, move.file_digest(absolute)) if stat.S_ISREG(kind) else None
            records[path] = {
                "kind-and-mode": meta.st_mode,
                "owner": (meta.st_uid, meta.st_gid),
                "mtime": meta.st_mtime_ns,
                "acl-and-xattrs": move.attributes(absolute),
                "link-group": (meta.st_nlink, link) if link is not None else None,
                "regular-bytes": data,
                "symlink-target": os.readlink(absolute) if stat.S_ISLNK(kind) else None,
            }
        return records

    a, b = collect(before), collect(after)
    diffs = {"path-set"} if a.keys() != b.keys() else set()
    for path in a.keys() & b.keys():
        diffs.update(k for k in a[path] if a[path][k] != b[path][k])
    return sorted(diffs)


def verify_encoding(move):
    values = (
        0, 1, -1, 31017, TIMESTAMP, FUTURE_XFS_MTIME,
        True, False, None, 1.5, "", 'quote"backslash\\tab\t-\u96ea', "line\nfeed",
        {}, [], {"user.mwc-ci": "707265736572766564"}, {"quote\"key": "value\\\t"},
        [1], [2, "hardlink", "target"],
        [stat.S_IFREG, 31017, 31018, TIMESTAMP,
         {"user.mwc-ci": "707265736572766564"}, 2, "relative/path"],
        ["", stat.S_IFDIR, 1000, 1000, TIMESTAMP, {}, []],
    )
    for value in values:
        expected = json.dumps(value, separators=(",", ":"), ensure_ascii=True).encode("ascii")
        assert move.encoded(value) == expected, value


def verify_time32_tmp_mismatch(move, before, after, original, copy):
    assert original["entries"] == copy["entries"]
    assert original["sha256"] != copy["sha256"]
    assert original["proof_categories"]["paths"] == copy["proof_categories"]["paths"]
    assert original["proof_categories"]["content"] == copy["proof_categories"]["content"]
    assert original["proof_categories"]["metadata"] != copy["proof_categories"]["metadata"]
    assert {key for key in original["proof_categories"] if
            original["proof_categories"][key] != copy["proof_categories"][key]} == {"metadata", "mtime"}
    assert (before / BUILD_CACHE_DB).stat().st_mtime_ns == FUTURE_XFS_MTIME
    assert (after / BUILD_CACHE_DB).stat().st_mtime_ns // 1_000_000_000 == (1 << 31) - 1
    assert synthetic_proof_differences(move, before, after) == ["mtime"]


def verify(operation, source_home, source_tmp, target_home, target_tmp, *, time32_tmp):
    source = json.loads(Path("/proof/export").read_bytes())
    target = json.loads(Path("/proof/import").read_bytes())
    for role, result in (("export", source), ("import", target)):
        assert result["operation_id"] == operation and result["role"] == role, result
        assert result["volumes"].keys() == {"home", "temporary"}, result
    spec = importlib.util.spec_from_file_location("move", "/usr/local/lib/mwc/storage_move.py")
    move = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(move)
    verify_encoding(move)
    for volume, source_uid, target_uid, before, after in (
        ("home", source_home, target_home, Path("/proof/source-home"), HOME),
        ("temporary", source_tmp, target_tmp, Path("/proof/source-tmp"), TEMPORARY),
    ):
        original = source["volumes"][volume]
        copy = target["volumes"][volume]
        assert original["claim_uid"] == source_uid and copy["claim_uid"] == target_uid
        if time32_tmp and volume == "temporary":
            verify_time32_tmp_mismatch(move, before, after, original, copy)
            continue
        assert original["sha256"] == copy["sha256"] and original["entries"] == copy["entries"], (
            volume, original["entries"], copy["entries"], synthetic_proof_differences(move, before, after)
        )
        assert original["proof_categories"] == copy["proof_categories"]
        assert set(copy["proof_categories"]) == {
            "paths", "metadata", "content", "mode", "ownership", "mtime", "xattrs", "links", "root"
        }
    if time32_tmp:
        return
    for path, expected in fixture_times().items():
        actual = path.lstat().st_mtime_ns
        assert actual == expected, (path, expected, actual)
    metadata = (HOME / "data").stat()
    assert (metadata.st_uid, metadata.st_gid) == (31017, 31018)
    assert metadata.st_ino == (HOME / "hardlink").stat().st_ino
    assert os.readlink(HOME / "symlink") == "data"
    assert os.getxattr(HOME / "data", "user.mwc-ci") == b"preserved"
    assert "system.posix_acl_access" in os.listxattr(HOME / "data")
    assert "system.posix_acl_default" in os.listxattr(HOME)
    sparse = (HOME / "sparse").stat()
    assert sparse.st_blocks * 512 < sparse.st_size
    db = (HOME / "project" / "database").stat()
    assert db.st_blocks * 512 < db.st_size
    assert (HOME / "project" / "absolute-link").lstat().st_ino == (
        HOME / "project" / "absolute-link-alias"
    ).lstat().st_ino
    assert stat.S_ISFIFO((HOME / "fifo").stat().st_mode)
    socket_link = (TEMPORARY / "socket-link").stat()
    assert stat.S_ISSOCK(socket_link.st_mode) and socket_link.st_nlink == 2
    sgid_file = SGID_ACL_FILE.stat()
    assert (sgid_file.st_uid, sgid_file.st_gid, stat.S_IMODE(sgid_file.st_mode)) == (
        31017, 31018, 0o2750)
    assert "system.posix_acl_access" in os.listxattr(SGID_ACL_FILE)
    sgid_dir = SGID_ACL_DIR.stat()
    assert (sgid_dir.st_uid, sgid_dir.st_gid, stat.S_IMODE(sgid_dir.st_mode)) == (
        31017, 31018, 0o2770)
    assert {"system.posix_acl_access", "system.posix_acl_default"} <= set(
        os.listxattr(SGID_ACL_DIR))

    workspace_tmp = TEMPORARY / "workspace-cache" / "tmp" / ".mwc-move-canary"
    copied = workspace_tmp / "marker"
    tmp_stat = copied.stat()
    assert (tmp_stat.st_uid, tmp_stat.st_gid, stat.S_IMODE(tmp_stat.st_mode)) == (1000, 1000, 0o640)
    assert os.readlink(workspace_tmp / "symlink") == "marker"
    cache = (TEMPORARY / BUILD_CACHE_DB).stat()
    assert (cache.st_uid, cache.st_gid) == (100000, 100000)

    original = target["volumes"]["temporary"]

    def changed_categories():
        changed = move.canonical_proof(str(TEMPORARY), target_tmp)
        assert changed["entries"] == original["entries"] and changed["sha256"] != original["sha256"]
        assert move.canonical_proof(str(HOME), target_home) == target["volumes"]["home"]
        return {
            k for k, value in original["proof_categories"].items()
            if value != changed["proof_categories"][k]
        }

    copied.write_bytes(b"Temporary-data")
    os.utime(copied, ns=(tmp_stat.st_atime_ns, tmp_stat.st_mtime_ns))
    assert changed_categories() == {"content"}
    copied.write_bytes(b"temporary-data")
    os.utime(copied, ns=(tmp_stat.st_atime_ns, tmp_stat.st_mtime_ns))
    assert move.canonical_proof(str(TEMPORARY), target_tmp) == original
    copied.chmod(0o600)
    assert changed_categories() == {"metadata", "mode"}


def mode_transfer_regression(move):
    class Stream(BytesIO):
        recv_into = BytesIO.readinto
        sendall = BytesIO.write

    def transfer(source, target):
        stream = Stream()
        move.send_sockets(stream, str(source))
        stream.seek(0)
        move.receive_sockets(stream, str(target))

    def expect_rejected(source, target, message):
        stream = Stream()
        move.send_sockets(stream, str(source))
        stream.seek(0)
        try:
            move.receive_sockets(stream, str(target))
        except ValueError as error:
            assert "mode" in str(error).lower(), error
        else:
            raise AssertionError(message)

    def mode(path):
        return stat.S_IMODE(path.lstat().st_mode)

    # Regular files, directories, hard links, and symlinks keep their identities
    # while only the source permissions are restored onto the destination.
    with tempfile.TemporaryDirectory() as source_dir, tempfile.TemporaryDirectory() as target_dir, tempfile.TemporaryDirectory() as outside_dir:
        source, target = Path(source_dir), Path(target_dir)
        outside = Path(outside_dir) / "decoy"
        outside.write_bytes(b"outside")
        outside.chmod(0o604)
        for root in (source, target):
            (root / "folder").mkdir()
            (root / "folder" / "regular").write_bytes(b"regular")
            (root / "folder" / "hard-a").write_bytes(b"hard")
            os.link(root / "folder" / "hard-a", root / "folder" / "hard-b")
            (root / "folder" / "link").symlink_to(outside)
        source.chmod(0o751)
        target.chmod(0o700)
        (source / "folder").chmod(0o3750)
        (target / "folder").chmod(0o700)
        (source / "folder" / "regular").chmod(0o640)
        (target / "folder" / "regular").chmod(0o600)
        (source / "folder" / "hard-a").chmod(0o6750)
        (target / "folder" / "hard-a").chmod(0o600)

        transfer(source, target)

        assert mode(source) == mode(target) == 0o751
        assert mode(source / "folder") == mode(target / "folder") == 0o3750
        assert mode(target / "folder" / "regular") == 0o640
        assert mode(target / "folder" / "hard-a") == 0o6750
        assert mode(target / "folder" / "hard-b") == 0o6750
        assert (target / "folder" / "hard-a").stat().st_ino == (target / "folder" / "hard-b").stat().st_ino
        assert (target / "folder" / "link").is_symlink()
        assert mode(outside) == 0o604

    # A destination path that differs from the source identity is rejected
    # before any destination mode is changed.
    with tempfile.TemporaryDirectory() as source_dir, tempfile.TemporaryDirectory() as target_dir:
        source, target = Path(source_dir), Path(target_dir)
        source.chmod(0o751)
        target.chmod(0o700)
        (source / "from-source").write_bytes(b"source")
        (source / "from-source").chmod(0o640)
        (target / "from-target").write_bytes(b"target")
        (target / "from-target").chmod(0o600)
        expect_rejected(source, target, "a different destination path was not rejected")
        assert mode(target) == 0o700
        assert mode(target / "from-target") == 0o600

    # A mismatched destination owner is also rejected without changing modes.
    with tempfile.TemporaryDirectory() as source_dir, tempfile.TemporaryDirectory() as target_dir:
        source, target = Path(source_dir), Path(target_dir)
        source.chmod(0o751)
        target.chmod(0o700)
        for root in (source, target):
            (root / "owned").write_bytes(b"owned")
        (source / "owned").chmod(0o640)
        (target / "owned").chmod(0o600)
        os.chown(target / "owned", 31017, 31018)
        expect_rejected(source, target, "a different destination owner was not rejected")
        assert mode(target) == 0o700
        assert mode(target / "owned") == 0o600
        assert (target / "owned").lstat().st_uid == 31017
        assert (target / "owned").lstat().st_gid == 31018

    # A symlink at a destination regular-file path is never followed.
    with tempfile.TemporaryDirectory() as source_dir, tempfile.TemporaryDirectory() as target_dir:
        source, target = Path(source_dir), Path(target_dir)
        (source / "expected").write_bytes(b"source")
        (source / "expected").chmod(0o640)
        (target / "decoy").write_bytes(b"decoy")
        (target / "decoy").chmod(0o600)
        (target / "expected").symlink_to("decoy")
        expect_rejected(source, target, "a destination symlink was followed")
        assert mode(target) == 0o700
        assert mode(target / "decoy") == 0o600
        assert (target / "expected").is_symlink()

    # More than 1024 mode entries exercise the second wire batch.
    with tempfile.TemporaryDirectory() as source_dir, tempfile.TemporaryDirectory() as target_dir:
        source, target = Path(source_dir), Path(target_dir)
        source.chmod(0o750)
        target.chmod(0o700)
        expected = {}
        for index in range(1025):
            name = f"file-{index:04d}"
            (source / name).write_bytes(b"")
            (target / name).write_bytes(b"")
            expected[name] = 0o640 if index % 2 == 0 else 0o600
            (source / name).chmod(expected[name])
            (target / name).chmod(0o660)
        transfer(source, target)
        assert mode(target) == 0o750
        for name in ("file-0000", "file-1022", "file-1023", "file-1024"):
            assert mode(target / name) == expected[name], name
        assert all(mode(target / name) == expected[name] for name in expected)


def archive_error():
    spec = importlib.util.spec_from_file_location(
        "storage_move", "/usr/local/lib/mwc/storage_move.py"
    )
    move = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(move)
    archive = subprocess.check_output(["tar", "--create", "--zstd", "--file=-",
                                       f"--directory={HOME}",
                                       "--transform=s,^compiled-data$,readonly/compiled-data,",
                                       "compiled-data"])
    mode_transfer_regression(move)

    class Frames(BytesIO):
        recv_into = BytesIO.readinto

    wire = bytearray()
    for offset in range(0, len(archive), move.BLOCK):
        chunk = archive[offset:offset + move.BLOCK]
        wire += struct.pack("!I", len(chunk)) + chunk
    wire += struct.pack("!I", 0)
    try:
        move.receive_archive(Frames(wire), str(TEMPORARY), lambda _: None)
    except move.ArchiveExtractionError as error:
        assert move.failure_reason(error) == "archive-read-only", error.reason
        assert error.details["archive_exit_code"] != 0
        assert set(error.details) == {"archive_exit_code", "available_bytes", "available_inodes"}
    else:
        raise AssertionError("tar unexpectedly wrote to the read-only destination")

    # One frame reaches tar, then the transport ends partway through the next.
    with tempfile.TemporaryDirectory() as target:
        truncated = (struct.pack("!I", move.BLOCK) + archive[:move.BLOCK]
                     + struct.pack("!I", move.BLOCK) + archive[move.BLOCK:move.BLOCK + 10])
        try:
            move.receive_archive(Frames(truncated), target, lambda _: None)
        except EOFError:
            pass
        else:
            raise AssertionError("an interrupted transfer unexpectedly succeeded")


if sys.argv[1] == "archive-error":
    archive_error()
elif sys.argv[1] == "seed":
    seed(sys.argv[2] == "--xfs-time32-tmp")
else:
    verify(*sys.argv[3:], time32_tmp=sys.argv[2] == "--xfs-time32-tmp")
