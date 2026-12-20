#!/usr/bin/env python3
"""Move an offline TMP filesystem into data/ without copying its contents."""

import ctypes
import errno
import os
import re
import stat
import sys


DIRECTORY = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
RENAME_NOREPLACE = 1
ACL = ("system.posix_acl_access", "system.posix_acl_default")
renameat2 = ctypes.CDLL(None, use_errno=True).renameat2
renameat2.argtypes = (
    ctypes.c_int, ctypes.c_char_p, ctypes.c_int, ctypes.c_char_p, ctypes.c_uint
)
renameat2.restype = ctypes.c_int


def move(src, name, dst, target):
    if renameat2(src, os.fsencode(name), dst, os.fsencode(target), RENAME_NOREPLACE):
        code = ctypes.get_errno()
        raise OSError(code, os.strerror(code))


def entry(directory, name):
    try:
        return os.stat(name, dir_fd=directory, follow_symlinks=False)
    except FileNotFoundError:
        return None


def clear_acl(directory, attribute):
    try:
        os.removexattr(directory, attribute)
    except OSError as error:
        if error.errno not in (errno.ENODATA, errno.EOPNOTSUPP):
            raise


def copy_directory_metadata(root, managed, original, times):
    os.fchown(managed, original.st_uid, original.st_gid)
    os.fchmod(managed, stat.S_IMODE(original.st_mode))
    attributes = (*ACL, *(name for name in os.listxattr(root) if name.startswith("user.")))
    for attribute in attributes:
        try:
            value = os.getxattr(root, attribute)
        except OSError as error:
            if error.errno not in (errno.ENODATA, errno.EOPNOTSUPP):
                raise
            clear_acl(managed, attribute)
        else:
            os.setxattr(managed, attribute, value)
    os.utime(managed, ns=times)
    os.fsync(managed)


def apply_layout(path, action, token):
    if action not in ("prepare", "restore") or not re.fullmatch(r"[0-9a-f]{32}", token):
        raise ValueError("invalid scratch migration request")

    root = os.open(path, DIRECTORY)
    try:
        original = os.fstat(root)
        prefix = ".mwc-layout-" + token
        names = [name for name in os.listdir(root) if name.startswith(prefix)]
        if len(names) > 1:
            raise ValueError("conflicting scratch migration markers")
        if not names:
            if action == "restore":
                return
            times = original.st_atime_ns, original.st_mtime_ns
            name = f"{prefix}.{times[0]}.{times[1]}.p"
            os.mkdir(name, 0o700, dir_fd=root)
            os.fsync(root)
        else:
            name = names[0]
            match = re.fullmatch(re.escape(prefix) + r"\.(-?[0-9]+)\.(-?[0-9]+)\.[psr]", name)
            if not match:
                raise ValueError("invalid scratch migration marker")
            times = tuple(map(int, match.groups()))

        stage = os.open(name, DIRECTORY, dir_fd=root)
        try:
            info = os.fstat(stage)
            if (stat.S_IMODE(info.st_mode) not in (0o700, 0o2700) or info.st_uid != os.geteuid()
                    or set(os.listdir(stage)) - {"entries"}):
                raise ValueError("invalid scratch migration directory")
            try:
                migrate(root, stage, name, action, original, times)
            finally:
                os.utime(root, ns=times)
                os.fsync(root)
        finally:
            os.close(stage)
    finally:
        os.close(root)


def migrate(root, stage, stage_name, action, original, times):
    phase = stage_name[-1]

    def journal(next_phase):
        # A rollback must not need a free inode to record its phase.
        move(root, stage_name, root, stage_name[:-1] + next_phase)
        os.fsync(root)

    entries = entry(stage, "entries")
    if entries is not None and not stat.S_ISDIR(entries.st_mode):
        raise ValueError("invalid scratch migration entries")

    if action == "prepare":
        if phase == "r":
            raise ValueError("scratch migration has entered restore")
        if phase == "p":
            if entries is None:
                os.mkdir("entries", 0o700, dir_fd=stage)
                os.fsync(stage)
            managed = os.open("entries", DIRECTORY, dir_fd=stage)
            try:
                for name in os.listdir(root):
                    if name != stage_name:
                        move(root, name, managed, name)
                copy_directory_metadata(root, managed, original, times)
                # Flush the batch before advertising that the user layout is complete.
                os.fsync(root)
                journal("s")
            finally:
                os.close(managed)
        if phase == "p" or entries is not None:
            move(stage, "entries", root, "data")
            os.fsync(stage)
            os.fsync(root)
        else:
            os.close(os.open("data", DIRECTORY, dir_fd=root))
        # The runtime trusts a root-owned physical mount. The user-facing
        # directory keeps the old ownership, permissions and ACLs.
        os.fchown(root, 0, 0)
        for attribute in ACL:
            clear_acl(root, attribute)
        os.fchmod(root, 0o755)
        return

    if phase == "s":
        if entries is None:
            os.close(os.open("data", DIRECTORY, dir_fd=root))
            move(root, "data", stage, "entries")
            os.fsync(stage)
            os.fsync(root)
        managed = os.open("entries", DIRECTORY, dir_fd=stage)
        try:
            copy_directory_metadata(managed, root, os.fstat(managed), times)
        finally:
            os.close(managed)
    if phase != "r":
        # From here on a root entry named data is an original user entry.
        journal("r")
    if entry(stage, "entries") is not None:
        managed = os.open("entries", DIRECTORY, dir_fd=stage)
        try:
            for name in os.listdir(managed):
                move(managed, name, root, name)
            os.fsync(managed)
            os.fsync(root)
        finally:
            os.close(managed)
        os.rmdir("entries", dir_fd=stage)
        os.fsync(stage)
    # Keep the private restoring marker so a retry can recover the original
    # timestamps even if the process stops before the final root fsync.


if __name__ == "__main__":
    try:
        apply_layout("/source", *sys.argv[1:])
    except OSError as error:
        # Report the failure class without disclosing the token or filenames.
        reason = errno.errorcode.get(error.errno, "unknown filesystem error")
        sys.exit(f"scratch layout migration failed ({reason}); volume retained for recovery")
    except (TypeError, ValueError, OverflowError):
        # The private operation token and user filenames must not reach logs.
        sys.exit("scratch layout migration failed; volume retained for recovery")
