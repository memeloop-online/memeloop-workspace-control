import importlib.util
import json
import os
from pathlib import Path
import socket
import stat
import struct
import sys

HOME = Path("/home-volume")
TEMPORARY = Path("/temporary-volume")
TIMESTAMP = 1700000000123456789


def seed():
    data = HOME / "data"
    data.write_bytes(b"home-data")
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
    with (HOME / "sparse").open("wb") as sparse:
        sparse.write(b"first")
        sparse.seek(16 * 1024 * 1024)
        sparse.write(b"last")
    os.mkfifo(HOME / "fifo")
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
    database = buildkit / "state" / "metadata_v2.db"
    database.write_bytes(b"synthetic rootless build cache")
    os.chown(database, 100000, 100000)
    # GNU tar skips this inode: exercise the supplemental transfer and link group
    # inside the same nested TMP volume that holds the workspace marker.
    directory = buildkit / "runtime" / ("long-name-" * 14)
    directory.mkdir()
    os.chdir(directory)
    with socket.socket(socket.AF_UNIX) as server:
        server.bind("s")
    os.rename("s", "socket-node-" * 15)
    os.link("socket-node-" * 15, TEMPORARY / "socket-link")
    os.chmod(directory, 0o2750)
    for volume in (HOME, TEMPORARY):
        for path in [*volume.rglob("*"), volume]:
            os.utime(path, ns=(TIMESTAMP, TIMESTAMP), follow_symlinks=False)


def verify(operation, source_home, source_tmp, target_home, target_tmp):
    source = json.loads(Path("/proof/export").read_bytes())
    target = json.loads(Path("/proof/import").read_bytes())
    for role, result in (("export", source), ("import", target)):
        assert result["operation_id"] == operation and result["role"] == role, result
        assert result["volumes"].keys() == {"home", "temporary"}, result
    for volume, source_uid, target_uid in (
        ("home", source_home, target_home), ("temporary", source_tmp, target_tmp),
    ):
        original = source["volumes"][volume]
        copy = target["volumes"][volume]
        assert original["claim_uid"] == source_uid and copy["claim_uid"] == target_uid
        assert original["sha256"] == copy["sha256"] and original["entries"] == copy["entries"], volume
    metadata = (HOME / "data").stat()
    assert (metadata.st_uid, metadata.st_gid, metadata.st_mtime_ns) == (31017, 31018, TIMESTAMP)
    assert metadata.st_ino == (HOME / "hardlink").stat().st_ino
    assert os.readlink(HOME / "symlink") == "data"
    assert os.getxattr(HOME / "data", "user.mwc-ci") == b"preserved"
    assert "system.posix_acl_access" in os.listxattr(HOME / "data")
    assert "system.posix_acl_default" in os.listxattr(HOME)
    sparse = (HOME / "sparse").stat()
    assert sparse.st_blocks * 512 < sparse.st_size
    assert stat.S_ISFIFO((HOME / "fifo").stat().st_mode)
    socket_link = (TEMPORARY / "socket-link").stat()
    assert stat.S_ISSOCK(socket_link.st_mode) and socket_link.st_nlink == 2

    workspace_tmp = TEMPORARY / "workspace-cache" / "tmp" / ".mwc-move-canary"
    copied = workspace_tmp / "marker"
    tmp_stat = copied.stat()
    assert (tmp_stat.st_uid, tmp_stat.st_gid, tmp_stat.st_mtime_ns, stat.S_IMODE(tmp_stat.st_mode)) == (
        1000, 1000, TIMESTAMP, 0o640
    )
    assert os.readlink(workspace_tmp / "symlink") == "marker"
    assert (workspace_tmp / "symlink").lstat().st_mtime_ns == TIMESTAMP
    cache = (TEMPORARY / "build-cache" / "state" / "metadata_v2.db").stat()
    assert (cache.st_uid, cache.st_gid) == (100000, 100000)

    copied.write_bytes(b"Temporary-data")
    os.utime(copied, ns=(TIMESTAMP, TIMESTAMP))
    spec = importlib.util.spec_from_file_location("move", "/usr/local/lib/mwc/storage_move.py")
    move = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(move)
    altered = move.canonical_proof(str(TEMPORARY), target_tmp)
    assert altered["entries"] == target["volumes"]["temporary"]["entries"]
    assert altered["sha256"] != source["volumes"]["temporary"]["sha256"]
    assert move.canonical_proof(str(HOME), target_home) == target["volumes"]["home"]


if sys.argv[1] == "seed":
    seed()
else:
    verify(*sys.argv[2:])
