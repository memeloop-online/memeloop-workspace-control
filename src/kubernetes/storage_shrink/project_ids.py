"""Controller-embedded guard. Only the read-only source sees unshifted IDs."""
import errno
import fcntl
import os
from pathlib import Path
import struct
import sys


def mapping(kind):
    return [tuple(map(int, line.split())) for line in
            Path(f"/proc/self/{kind}_map").read_text().splitlines()]


def acl_max(path, key):
    try:
        data = os.getxattr(path, key, follow_symlinks=False)
    except OSError as error:
        if error.errno == errno.ENODATA:  # ACL removed since listxattr
            return 0
        raise
    if data[:4] != b"\x02\x00\x00\x00":
        raise ValueError("unknown ACL version")
    return max((ident for tag, _, ident in struct.iter_unpack("<HHI", data[4:])
                if tag in (2, 8)), default=0)


def source_max(root):
    # Advisory live scan only. An entry can vanish or change type after readdir.
    def ignore_churn(error):
        if error.errno not in (errno.ENOENT, errno.ENOTDIR, errno.ESTALE):
            raise error

    result = -1
    for _, dirs, files, fd in os.fwalk(root, onerror=ignore_churn, follow_symlinks=False):
        for name in [".", *dirs, *files]:
            path = f"/proc/self/fd/{fd}/{name}"
            try:
                info = os.lstat(path)
                result = max(result, info.st_uid, info.st_gid)
                for key in os.listxattr(path, follow_symlinks=False):
                    if key in ("system.posix_acl_access", "system.posix_acl_default"):
                        result = max(result, acl_max(path, key))
            except OSError as error:
                ignore_churn(error)
    if result < 0:
        raise ValueError("missing source root")
    return result


def project(fd):
    # FS_IOC_FSGETXATTR (struct fsxattr), not a listxattr(2) name.
    fields = struct.unpack("=5I8x", fcntl.ioctl(fd, 0x801c581f, bytes(28)))
    return fields[3], bool(fields[0] & 0x200)


def probe(root, ceiling):
    directory = os.open(root, os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        number, inherit = project(directory)
        if not number or not inherit:
            raise ValueError("project inheritance missing")
        fd = os.open(".", os.O_TMPFILE | os.O_RDWR, 0o600, dir_fd=directory)
        try:
            os.fchown(fd, ceiling, ceiling)
            info = os.fstat(fd)
            if (info.st_uid, info.st_gid, project(fd)[0]) != (ceiling, ceiling, number):
                raise ValueError("ownership or project readback failed")
        finally:
            os.close(fd)
        return number
    finally:
        os.close(directory)


def require_native_ids():
    if any(mapping(kind) != [(0, 0, 4294967295)] for kind in ("uid", "gid")):
        raise ValueError("source IDs may be masked")


def check(side, roots):
    if side == "source":
        require_native_ids()
        return max(source_max(root) for root in roots)
    maps = [mapping(kind) for kind in ("uid", "gid")]
    if side != "target" or any(len(rows) != 1 or rows[0][0] or not rows[0][1] for rows in maps):
        raise ValueError("expected a shifted contiguous user namespace")
    ceiling = min(rows[0][2] for rows in maps) - 1
    if len({probe(root, ceiling) for root in roots}) != 1:
        raise ValueError("different projects")
    return ceiling


def main():
    mode, *args = sys.argv[1:]
    roots = {"home": "/home-volume", "temporary": "/temporary-volume"}
    if mode == "source-home" and not args:
        mode = "source"
        del roots["temporary"]
    if mode == "target-empty" and not args:
        with os.scandir(roots["temporary"]) as entries:
            if next(entries, None) is not None:
                raise ValueError("expected an empty temporary directory")
        mode = "target"
    if mode in ("source", "target") and not args:
        Path("/dev/termination-log").write_text(str(check(mode, roots.values())))
        return
    side, _, role, *_ = args
    if side == "export":
        # The stopped delta's canonical proof includes native uid/gid and raw
        # ACLs. Overflow on import must never be masked on the source as well.
        require_native_ids()
    elif side == "import":
        if check("target", [roots[role]]) < int(mode):
            raise ValueError("importer ID mapping shrank")
    else:
        raise ValueError("unknown role")
    os.execv("/usr/bin/python3", ["/usr/bin/python3", "-I",
             "/usr/local/lib/mwc/storage_delta.py", *args])


if __name__ == "__main__":
    try:
        main()
    except PermissionError:
        print("permission denied checking project numeric ownership", file=sys.stderr)
        sys.exit(os.EX_NOPERM)
    except Exception:
        sys.exit("project numeric ownership check failed")
