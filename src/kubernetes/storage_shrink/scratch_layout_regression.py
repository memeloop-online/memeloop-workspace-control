#!/usr/bin/env python3
import errno
import os
from pathlib import Path
import stat
import struct
import tempfile
import unittest
from unittest.mock import patch

import scratch_layout


TOKEN = "a" * 32
TIMES = 1_730_000_000_123_456_789, 1_730_000_001_234_567_890


class ScratchLayoutTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(dir=os.environ.get("MWC_SCRATCH_LAYOUT_TEST_DIR"))
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        os.chown(self.root, 65533, 65533)
        self.root.chmod(0o3770)
        (self.root / "data").mkdir()
        (self.root / "data" / "nested").write_bytes(b"nested")
        (self.root / "runtime-private").write_bytes(b"keep")
        os.link(self.root / "runtime-private", self.root / "hard\nlink")
        (self.root / "symlink").symlink_to("/nonexistent/mwc-fixture")
        self.original_file = (self.root / "runtime-private").stat()
        os.utime(self.root, ns=TIMES)
        self.metadata = self.root.stat()

    def run_action(self, action):
        scratch_layout.apply_layout(self.root, action, TOKEN)

    def assert_data(self, path):
        self.assertEqual((path / "data" / "nested").read_bytes(), b"nested")
        original = path / "runtime-private"
        self.assertEqual(original.read_bytes(), b"keep")
        self.assertEqual(original.stat().st_ino, (path / "hard\nlink").stat().st_ino)
        self.assertEqual(
            (original.stat().st_dev, original.stat().st_ino),
            (self.original_file.st_dev, self.original_file.st_ino),
        )
        self.assertEqual(os.readlink(path / "symlink"), "/nonexistent/mwc-fixture")

    def assert_metadata(self, path):
        actual = path.stat()
        self.assertEqual(stat.S_IMODE(actual.st_mode), stat.S_IMODE(self.metadata.st_mode))
        self.assertEqual((actual.st_uid, actual.st_gid), (self.metadata.st_uid, self.metadata.st_gid))
        self.assertEqual(actual.st_mtime_ns, self.metadata.st_mtime_ns)

    def test_prepare_and_restore(self):
        self.run_action("prepare")
        self.run_action("prepare")
        physical = self.root.stat()
        self.assertEqual((physical.st_uid, physical.st_gid, stat.S_IMODE(physical.st_mode)),
                         (0, 0, 0o755))
        self.assert_metadata(self.root / "data")
        self.assert_data(self.root / "data")
        self.run_action("restore")
        self.run_action("restore")
        self.assert_metadata(self.root)
        self.assert_data(self.root)

    def test_preserves_access_and_default_acl(self):
        # Linux POSIX ACL xattr: owner, a named user, group, mask, other.
        acl = struct.pack("<I", 2) + b"".join(
            struct.pack("<HHI", tag, perms, uid)
            for tag, perms, uid in (
                (1, 7, 0xffffffff), (2, 5, os.getuid() + 1),
                (4, 7, 0xffffffff), (16, 7, 0xffffffff), (32, 0, 0xffffffff),
            )
        )
        attributes = ("system.posix_acl_access", "system.posix_acl_default")
        for attribute in attributes:
            try:
                os.setxattr(self.root, attribute, acl)
            except OSError as error:
                if error.errno == errno.EOPNOTSUPP:
                    self.skipTest("fixture filesystem does not support POSIX ACLs")
                raise
        os.setxattr(self.root, "user.mwc.layout-test", b"keep root metadata")
        self.run_action("prepare")
        for attribute in attributes:
            self.assertEqual(os.getxattr(self.root / "data", attribute), acl)
            with self.assertRaises(OSError) as missing:
                os.getxattr(self.root, attribute)
            self.assertEqual(missing.exception.errno, errno.ENODATA)
        self.assertEqual(
            os.getxattr(self.root / "data", "user.mwc.layout-test"), b"keep root metadata"
        )
        self.run_action("restore")
        for attribute in attributes:
            self.assertEqual(os.getxattr(self.root, attribute), acl)

    def interrupt_move(self, action, stop_at):
        real_move = scratch_layout.move
        calls = 0

        def interrupt_after_rename(*args):
            nonlocal calls
            real_move(*args)
            calls += 1
            if calls == stop_at:
                raise InterruptedError("simulated interruption")

        with patch.object(scratch_layout, "move", interrupt_after_rename):
            with self.assertRaises(InterruptedError):
                self.run_action(action)

    def test_resumes_partial_prepare_and_restore(self):
        self.interrupt_move("prepare", 1)
        self.run_action("prepare")
        self.assert_data(self.root / "data")
        # First move takes back published data; second returns one user entry.
        self.interrupt_move("restore", 2)
        self.run_action("restore")
        self.assert_metadata(self.root)
        self.assert_data(self.root)

    def test_rolls_back_partial_prepare(self):
        self.interrupt_move("prepare", 1)
        self.run_action("restore")
        self.assert_metadata(self.root)
        self.assert_data(self.root)

    def test_restore_with_no_inode_available_after_journal_creation(self):
        real_mkdir = os.mkdir

        def without_entries(path, *args, **kwargs):
            if path == "entries":
                raise OSError(errno.ENOSPC, "simulated last inode")
            return real_mkdir(path, *args, **kwargs)

        with patch.object(os, "mkdir", side_effect=without_entries):
            with self.assertRaises(OSError) as full:
                self.run_action("prepare")
            self.assertEqual(full.exception.errno, errno.ENOSPC)
        with patch.object(os, "mkdir", side_effect=AssertionError("restore allocated an inode")):
            self.run_action("restore")
        self.assert_metadata(self.root)
        self.assert_data(self.root)

    def test_marker_conflict_does_not_follow_symlink(self):
        marker = self.root / f".mwc-layout-{TOKEN}.{TIMES[0]}.{TIMES[1]}.p"
        marker.symlink_to(self.root / "data", target_is_directory=True)
        with self.assertRaises(OSError):
            self.run_action("prepare")
        self.assert_data(self.root)


if __name__ == "__main__":
    unittest.main()
