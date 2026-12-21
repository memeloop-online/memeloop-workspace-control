"""Run only in the isolated K3s regression with the production helper image."""
import errno
import os
from pathlib import Path
import struct
import subprocess
import sys
from unittest.mock import patch

sys.path[:0] = ["/checks", "/usr/local/lib/mwc"]
from project_ids import check, project, source_max
from storage_delta import OPTIONS
from storage_move import canonical_proof


def project_of(path):
    fd = os.open(path, os.O_RDONLY)
    try:
        return project(fd)
    finally:
        os.close(fd)


roots = ["/home-volume", "/temporary-volume"]
assert check("target", roots) == 262143
source = Path("/fixture/source")
target = Path("/temporary-volume/build-cache")
(source / "state").mkdir(parents=True)
layer = source / "state/layer"
layer.write_bytes(b"retained BuildKit layer")
os.chown(layer, 165535, 231072)
os.link(layer, source / "alias")
os.setxattr(layer, "user.fixture", b"copy")
acl = struct.pack("<I", 2) + b"".join(
    struct.pack("<HHI", tag, perm, ident) for tag, perm, ident in (
        (1, 6, 0xFFFFFFFF), (2, 4, 240001), (4, 0, 0xFFFFFFFF),
        (16, 4, 0xFFFFFFFF), (32, 0, 0xFFFFFFFF)))
os.setxattr(layer, "system.posix_acl_access", acl)
assert source_max(source) == 240001
# Exercise the list/read races deterministically without relaxing offline proof.
with patch("os.getxattr", side_effect=OSError(errno.ENODATA, "ACL removed")):
    assert source_max(source) == 231072
for code in (errno.EACCES, errno.EPERM, errno.EIO):
    with patch("os.getxattr", side_effect=OSError(code, "read failed")):
        try:
            source_max(source)
        except OSError as error:
            assert error.errno == code
        else:
            raise AssertionError("fatal read error suppressed")
real_lstat = os.lstat


def renamed(path):
    if path.endswith("/alias"):
        raise FileNotFoundError(errno.ENOENT, "renamed")
    return real_lstat(path)


with patch("os.lstat", renamed):
    assert source_max(source) == 240001

target.mkdir()
number, inherit = project_of(target)
assert number and inherit and project_of(source)[0] != number
subprocess.run(["rsync", *OPTIONS, "--", f"{source}/", f"{target}/"], check=True)
copied = target / "state/layer"
assert (copied.stat().st_uid, copied.stat().st_gid) == (165535, 231072)
assert project_of(target) == project_of(target / "state") == (number, True)
assert project_of(copied)[0] == number
assert os.getxattr(copied, "user.fixture") == b"copy"
assert os.getxattr(copied, "system.posix_acl_access") == acl
proof = canonical_proof(str(source), "fixture")
assert proof == canonical_proof(str(target), "fixture")
for uid, gid in [(65534, 231072), (165535, 65534)]:
    os.chown(copied, uid, gid)
    assert proof["sha256"] != canonical_proof(str(target), "fixture")["sha256"]
os.chown(copied, 165535, 231072)
overflow_acl = acl.replace(struct.pack("<I", 240001), struct.pack("<I", 65534))
os.setxattr(copied, "system.posix_acl_access", overflow_acl)
assert proof["sha256"] != canonical_proof(str(target), "fixture")["sha256"]
os.setxattr(copied, "system.posix_acl_access", acl)
assert proof == canonical_proof(str(target), "fixture")
