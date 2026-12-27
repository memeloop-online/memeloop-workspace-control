set -euo pipefail
failure_step=tools
failure_details=/tmp/verification-failure
: > "$failure_details"
trap 'status=$?; if [ "$status" -ne 0 ]; then if [ -s "$failure_details" ]; then cat "$failure_details" > /dev/termination-log; else printf "{\"stage\":\"verify\",\"step\":\"%s\",\"exit_code\":%s}" "$failure_step" "$status" > /dev/termination-log; fi; fi' EXIT
inventory
test "$TARGET_BYTES" -gt "$used_bytes"
destination=/destination
if [ "${MWC_STORAGE_DESTINATION_LAYOUT:-}" = scratch-data ]; then
    destination=/destination/data
fi
failure_step=verification
python3 -I - "$destination" <<'PYTHON' >/tmp/verification-result 2>/tmp/verification-errors
import hashlib
import json
import os
import stat
import sys

source_links = {}
destination_links = {}
root_mtime_policy = os.environ.get("MOUNT_ROOT_MTIME_POLICY", "strict")
if root_mtime_policy not in ("strict", "longhorn-probe"):
    raise RuntimeError("unsupported mount-root mtime policy")
step = "verification"

def report_failure(error_type, error, traceback):
    with open("/tmp/verification-failure", "w") as output:
        json.dump({"stage": "verify", "step": step, "error": error_type.__name__,
                   "errno": getattr(error, "errno", None)}, output)

sys.excepthook = report_failure

def digest(path):
    checksum = hashlib.sha256()
    with open(path, "rb") as content:
        for block in iter(lambda: content.read(1024 * 1024), b""):
            checksum.update(block)
    return checksum.digest()

def attributes(path):
    names = os.listxattr(path, follow_symlinks=False)
    if any(not name.startswith("user.") and name not in ("system.posix_acl_access", "system.posix_acl_default") for name in names):
        raise RuntimeError("unsupported visible xattr namespace")
    return {name: os.getxattr(path, name, follow_symlinks=False) for name in names}

def verify(source, destination):
    global step
    step = "entry-stat"
    source_stat = os.lstat(source)
    destination_stat = os.lstat(destination)
    step = "metadata"
    assert (source_stat.st_mode, source_stat.st_uid, source_stat.st_gid) == (
            destination_stat.st_mode, destination_stat.st_uid,
            destination_stat.st_gid), "metadata mismatch"
    if source != "/source" or root_mtime_policy != "longhorn-probe":
        assert source_stat.st_mtime_ns == destination_stat.st_mtime_ns, "mtime mismatch"
    step = "xattrs-acl"
    assert attributes(source) == attributes(destination), "xattrs/ACL mismatch"
    if not stat.S_ISDIR(source_stat.st_mode):
        step = "hardlinks"
        assert source_stat.st_nlink == destination_stat.st_nlink, "hardlink count mismatch"
        if source_stat.st_nlink > 1:
            source_inode = (source_stat.st_dev, source_stat.st_ino)
            destination_inode = (destination_stat.st_dev, destination_stat.st_ino)
            assert source_links.setdefault(source_inode, destination_inode) == destination_inode, "split hardlink group"
            assert destination_links.setdefault(destination_inode, source_inode) == source_inode, "merged hardlink group"
    if stat.S_ISREG(source_stat.st_mode):
        step = "size-checksum"
        assert source_stat.st_size == destination_stat.st_size, "file size mismatch"
        assert digest(source) == digest(destination), "SHA-256 mismatch"
    elif stat.S_ISLNK(source_stat.st_mode):
        step = "symlink"
        assert os.readlink(source) == os.readlink(destination), "symlink mismatch"
    elif stat.S_ISDIR(source_stat.st_mode):
        step = "directory-entries"
        source_entries = set(os.listdir(source))
        assert source_entries == set(os.listdir(destination)), "directory entries mismatch"
        for name in sorted(source_entries):
            verify(os.path.join(source, name), os.path.join(destination, name))
    else:
        step = "special-file"
        assert source_stat.st_rdev == destination_stat.st_rdev, "special file mismatch"

verify("/source", sys.argv[1])
PYTHON
report_usage
