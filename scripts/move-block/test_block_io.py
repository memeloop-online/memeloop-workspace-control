"""CI: python3 -m unittest discover -s scripts/move-block -p test_block_io.py"""

import base64
import hashlib
import io
import json
import os
import signal
import stat
import subprocess
import sys
import tempfile
import unittest
from contextlib import contextmanager, nullcontext
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

import block_io as block


M = block.LEAF
OP = "10000000-1111-4222-8333-444444444444"
SOURCE = dict(vg="mwc-home-thin", lv="mwc-" + OP.replace("-", "") + "-0",
              uuid="aaaaaa-1111-2222-3333-4444-5555-666666", op=OP, size=4 * M,
              ranges=[[0, 4 * M]])
TARGET = dict(SOURCE, lv="20000000-1111-4222-8333-444444444444",
              uuid="bbbbbb-1111-2222-3333-4444-5555-666666")
ANCHOR = "mwc-" + OP.replace("-", "") + "-7"
ANCHOR_UUID = "dddddd-1111-2222-3333-4444-5555-666666"
A = bytes(range(256)) * (M // 256)
B = b"x" * M
OLD = b"!" * M


def line(plan):
    return json.dumps(plan).encode() + b"\n"


def evidence(*leaves):
    raw = b"".join(hashlib.sha256(data).digest() for data in leaves)
    return b'{"digests":"' + base64.b64encode(raw) + b'"}\n'


class Fragmented(io.BytesIO):
    def read(self, n=-1):
        return super().read(min(8191, n))

    def write(self, data):
        return super().write(data[:8191])


class TransferTest(unittest.TestCase):
    def setUp(self):
        self.source = tempfile.TemporaryFile(buffering=0)
        self.target = tempfile.TemporaryFile(buffering=0)
        self.addCleanup(self.source.close)
        self.addCleanup(self.target.close)
        self.source.write(A)
        self.source.seek(3 * M)
        self.source.write(B)
        self.target.write(OLD * 4)

    def endpoint(self, role, plan, payload=b"", stream=io.BytesIO):
        source = role == "send"
        fd = (self.source if source else self.target).fileno()
        output, errors = stream(), stream()
        with patch.object(block, "open_lv", return_value=nullcontext(fd)) as opened:
            block.run(role, stream(line(plan) + payload), output, errors)
        opened.assert_called_once_with(plan, source)
        return output.getvalue(), errors.getvalue()

    def test_full_copy_binary_and_zero_frames_and_json_channels(self):
        wire, sent = self.endpoint("send", SOURCE)
        self.assertEqual(sent, evidence(A, bytes(M), bytes(M), B))
        self.assertEqual(len(wire), len(block.header(SOURCE)) + 4 * block.FRAME.size + 2 * M)
        self.assertEqual(self.endpoint("receive", TARGET, wire), (sent, b""))
        self.target.seek(0)
        self.assertEqual(self.target.read(), A + bytes(2 * M) + B)

    def test_empty_delta_checks_both_endpoints_and_can_anchor(self):
        wire, sent = self.endpoint("send", dict(SOURCE, ranges=[]))
        plan = dict(TARGET, ranges=[], anchor_round=7)
        self.assertEqual(sent, evidence())
        self.assertEqual(wire, block.header(plan))
        with patch.object(block, "create_anchor", return_value=(ANCHOR, ANCHOR_UUID)) as anchor:
            with self.assertRaises(ValueError):
                self.endpoint("receive", dict(plan, op=TARGET["lv"]), wire)
            anchor.assert_not_called()
            with patch.object(os, "fsync", wraps=os.fsync) as sync:
                report, errors = self.endpoint("receive", plan, wire)
            sync.assert_called_once_with(self.target.fileno())
            anchor.assert_called_once_with(plan)
        self.assertEqual(errors, b"")
        self.assertEqual(json.loads(report), dict(digests="", anchor=ANCHOR, anchor_uuid=ANCHOR_UUID))

    def test_anchor_after_last_readback_before_exclusive_close(self):
        ranges = [[0, M], [3 * M, M]]
        wire, sent = self.endpoint("send", dict(SOURCE, ranges=ranges))
        plan = dict(TARGET, ranges=ranges, anchor_round=7)
        output = io.BytesIO()
        events = []
        read = block.read_block

        @contextmanager
        def claimed(*args):
            with os.fdopen(os.dup(self.target.fileno()), "r+b") as device:
                yield device.fileno()
            events.append("closed")
            self.assertEqual(output.getvalue(), b"")

        def probe(fd, buf, offset):
            events.append(offset)
            return read(fd, buf, offset)

        def create(current):
            self.assertEqual(current, plan)
            events.append("anchor")
            return ANCHOR, ANCHOR_UUID

        with patch.object(block, "open_lv", claimed), patch.object(block, "read_block", probe), \
                patch.object(block, "create_anchor", create):
            block.run("receive", io.BytesIO(line(plan) + wire), output, io.BytesIO())
        self.assertEqual(events, [0, 3 * M, "anchor", "closed"])
        self.assertEqual(json.loads(output.getvalue())["digests"], json.loads(sent)["digests"])

    def test_anchor_failure_no_retry_or_success_report(self):
        plan = dict(TARGET, ranges=[], anchor_round=0)
        output = io.BytesIO()
        with patch.object(block, "open_lv", return_value=nullcontext(self.target.fileno())), \
                patch.object(block, "create_anchor", side_effect=OSError) as anchor, \
                self.assertRaises(OSError):
            block.run("receive", io.BytesIO(line(plan) + block.header(plan)), output, io.BytesIO())
        anchor.assert_called_once_with(plan)
        self.assertEqual(output.getvalue(), b"")

    def test_disjoint_ranges_clear_old_bytes_preserve_gaps_and_order_digests(self):
        ranges = [[M, M], [3 * M, M]]
        wire, sent = self.endpoint("send", dict(SOURCE, ranges=ranges))
        self.assertEqual(sent, evidence(bytes(M), B))
        received = self.endpoint("receive", dict(TARGET, ranges=ranges), wire)
        self.assertEqual(received, (sent, b""))
        self.target.seek(0)
        self.assertEqual(self.target.read(), OLD + bytes(M) + OLD + B)

    def test_zero_probe_skips_hole_refills_dirty_mapping_and_verifies_both(self):
        ranges = [[M, 2 * M]]
        wire, sent = self.endpoint("send", dict(SOURCE, ranges=ranges))
        self.target.truncate(0)
        self.target.truncate(4 * M)
        os.pwrite(self.target.fileno(), OLD, 2 * M)
        events = []
        read, write, sync = block.read_block, block.write_block, os.fsync

        def probe(fd, buf, offset):
            events.append(("read", offset))
            return read(fd, buf, offset)

        def clear(fd, buf, offset):
            events.append(("write", offset))
            self.assertEqual(buf[:], bytes(M))
            write(fd, buf, offset)

        def flush(fd):
            events.append(("fsync",))
            sync(fd)

        with patch.object(block, "read_block", probe), patch.object(block, "write_block", clear), \
                patch.object(os, "fsync", flush):
            received = self.endpoint("receive", dict(TARGET, ranges=ranges), wire)
        self.assertEqual(events, [
            ("read", M), ("read", 2 * M), ("write", 2 * M), ("fsync",),
            ("read", M), ("read", 2 * M),
        ])
        self.assertEqual(os.pread(self.target.fileno(), 2 * M, M), bytes(2 * M))
        self.assertEqual(sent, evidence(bytes(M), bytes(M)))
        self.assertEqual(received, (sent, b""))

    def test_skipped_zero_leaf_corrupted_after_fsync_fails_readback(self):
        ranges = [[M, M]]
        wire, _ = self.endpoint("send", dict(SOURCE, ranges=ranges))
        os.pwrite(self.target.fileno(), bytes(M), M)
        fsync = os.fsync

        def corrupt_after_flush(fd):
            fsync(fd)
            os.pwrite(fd, b"x", M + 7)

        with patch.object(os, "fsync", corrupt_after_flush), \
                patch.object(block, "create_anchor") as anchor, self.assertRaises(ValueError):
            self.endpoint("receive", dict(TARGET, ranges=ranges, anchor_round=0), wire)
        anchor.assert_not_called()

    def test_partial_device_and_stream_io(self):
        preadv, pwrite = os.preadv, os.pwrite

        def short_read(fd, buffers, offset):
            return preadv(fd, [buffers[0][:65536]], offset)

        def short_write(fd, data, offset):
            return pwrite(fd, data[:65536], offset)

        with patch.object(os, "preadv", short_read), patch.object(os, "pwrite", short_write):
            wire, sent = self.endpoint("send", SOURCE, stream=Fragmented)
            self.assertEqual(self.endpoint("receive", TARGET, wire, Fragmented), (sent, b""))
        self.assertEqual(sent, evidence(A, bytes(M), bytes(M), B))
        self.target.seek(0)
        self.assertEqual(self.target.read(), A + bytes(2 * M) + B)

    def test_zero_progress_or_short_device_is_failure(self):
        wire, _ = self.endpoint("send", SOURCE)
        self.source.truncate(M - 1)
        with self.assertRaises(ValueError):
            self.endpoint("send", SOURCE)
        with patch.object(os, "pwrite", lambda *args: 0), self.assertRaises(ValueError):
            self.endpoint("receive", TARGET, wire)

    def test_different_operation_size_or_ranges_fail_before_write(self):
        wire, _ = self.endpoint("send", SOURCE)
        for change in (dict(op=TARGET["lv"]), dict(size=5 * M), dict(ranges=[[0, 2 * M]])):
            with self.subTest(change=change), self.assertRaises(ValueError):
                self.endpoint("receive", dict(TARGET, **change), wire)
        self.target.seek(0)
        self.assertEqual(self.target.read(), OLD * 4)

    def test_reordered_corrupt_truncated_or_trailing_frames_fail(self):
        wire, _ = self.endpoint("send", SOURCE)
        first = len(block.header(SOURCE))
        data = first + block.FRAME.size
        second = data + M
        third = second + block.FRAME.size
        swapped = wire[:first] + wire[second:third] + wire[first:second] + wire[third:]
        corrupt = wire[:data] + b"!" + wire[data + 1:]
        for bad in (swapped, corrupt, wire[:first - 1], wire[:third - 1], wire[:-1], wire + b"!"):
            with self.assertRaises(ValueError):
                self.endpoint("receive", TARGET, bad)

    def test_fsync_failure_does_not_report_success(self):
        wire, _ = self.endpoint("send", SOURCE)
        result = io.BytesIO()
        with patch.object(block, "open_lv", return_value=nullcontext(self.target.fileno())), \
                patch.object(os, "fsync", side_effect=OSError), self.assertRaises(OSError):
            block.run("receive", io.BytesIO(line(TARGET) + wire), result, io.BytesIO())
        self.assertEqual(result.getvalue(), b"")


class PlanTest(unittest.TestCase):
    def test_default_and_epoch_deadline_arm_and_cancel_alarm(self):
        for options, seconds in (({}, 7200), ({"deadline": 1060}, 60)):
            with patch.object(block.time, "time", return_value=1000), \
                    patch.object(signal, "alarm") as alarm:
                with block.transfer_alarm(options):
                    alarm.assert_called_once_with(seconds)
                alarm.assert_called_with(0)

    def test_expired_or_malformed_options_rejected_before_open(self):
        with patch.object(block, "open_lv") as opened, patch.object(block.time, "time", return_value=1000):
            for options in (dict(deadline=1000), dict(deadline=True), dict(deadline=1234.5),
                            dict(anchor_round=False), dict(anchor_round=-1), dict(anchor_round=100)):
                with self.subTest(options=options), self.assertRaises(ValueError):
                    block.run("receive", io.BytesIO(line(dict(TARGET, **options))), io.BytesIO(), io.BytesIO())
            opened.assert_not_called()

    def test_alarm_or_interrupted_stream_closes_device_and_skips_anchor(self):
        class Interrupted(io.BytesIO):
            def read(self, size=-1):
                if timeout:
                    signal.raise_signal(signal.SIGALRM)
                raise ConnectionResetError()

        plan = dict(TARGET, anchor_round=0)
        previous = signal.getsignal(signal.SIGALRM)
        for timeout in (True, False):
            output = io.BytesIO()
            device = tempfile.TemporaryFile()
            self.addCleanup(device.close)
            with patch.object(block, "open_lv", return_value=device), \
                    patch.object(block, "create_anchor") as anchor, \
                    self.assertRaises(TimeoutError if timeout else ConnectionResetError):
                block.run("receive", Interrupted(line(plan)), output, io.BytesIO())
            self.assertTrue(device.closed)
            anchor.assert_not_called()
            self.assertEqual(output.getvalue(), b"")
            self.assertEqual(signal.getsignal(signal.SIGALRM), previous)

    def test_reject_invalid_names_and_ranges_before_device_access(self):
        for plan in (
            dict(SOURCE, vg="another-vg"), dict(SOURCE, lv=TARGET["lv"]),
            dict(SOURCE, op=TARGET["lv"]), dict(SOURCE, lv=SOURCE["lv"][:-1] + "100"),
            dict(SOURCE, ranges=[[M, M], [0, M]]), dict(SOURCE, ranges=[[0, 2 * M], [M, M]]),
            dict(SOURCE, ranges=[[0, 0]]), dict(SOURCE, ranges=[[0, M - 1]]),
            dict(SOURCE, ranges=[[1, M]]), dict(SOURCE, ranges=[[4 * M, M]]),
            dict(SOURCE, ranges=[[False, M]]), dict(SOURCE, size=4 * M + 1),
        ):
            with self.subTest(plan=plan), self.assertRaises(ValueError):
                block.read_plan(io.BytesIO(line(plan)), True)
        with self.assertRaises(ValueError):
            block.read_plan(io.BytesIO(line(SOURCE)), False)

    def test_large_plan_leaves_binary_on_same_stream(self):
        plan = dict(SOURCE, lv=SOURCE["lv"][:-1] + "99", size=32768 * M,
                    ranges=[[i * M, M] for i in range(0, 32768, 2)])
        stream = io.BytesIO(line(plan) + b"\xff\x00")
        self.assertEqual(block.read_plan(stream, True), plan)
        self.assertEqual(stream.read(), b"\xff\x00")

    def test_isolated_entrypoint_error_does_not_echo_input(self):
        script = Path(block.__file__).read_text(encoding="utf-8")
        for role in ("send", "receive"):
            result = subprocess.run(
                [sys.executable, "-I", "-c", script, role],
                input=b'{"vg":"private-plan"}\nprivate-payload', capture_output=True,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(result.stdout, b"")
            self.assertRegex(result.stderr, rb"\Ablock transfer failed: ValueError in read_plan:\d+\n\Z")


class DeviceTest(unittest.TestCase):
    def row(self, plan):
        return dict(
            vg_name=plan["vg"], vg_uuid="cccccc-1111-2222-3333-4444-5555-666666",
            lv_name=plan["lv"], lv_uuid=plan["uuid"], lv_size=str(plan["size"]),
            lv_path=f"/dev/{plan['vg']}/{plan['lv']}", pool_lv="pool", segtype="thin",
            lv_kernel_major="253", lv_kernel_minor="7", lv_attr="Vwi-a-tz--",
            origin_uuid="",
        )

    def inspect(self, plan, **changes):
        row = {**self.row(plan), **changes}
        result = SimpleNamespace(stdout=json.dumps({"report": [{"lv": [row]}]}))
        with patch.object(subprocess, "run", return_value=result):
            return block.inspect_lv(plan, plan == SOURCE)

    def test_only_active_readonly_thin_snapshot_as_source(self):
        self.inspect(SOURCE, lv_attr="Vri-a-tz--", origin_uuid=TARGET["uuid"])
        for attr, origin in (("Vwi-a-tz--", TARGET["uuid"]), ("Vri-a-tz--", ""),
                             ("Vri---tz--", TARGET["uuid"])):
            with self.assertRaises(ValueError):
                self.inspect(SOURCE, lv_attr=attr, origin_uuid=origin)

    def test_pinned_target_metadata(self):
        self.inspect(TARGET)
        for field, value in dict(
            lv_uuid=SOURCE["uuid"], vg_name="mwc-scratch-thin", lv_name="other",
            lv_path="/dev/other", lv_size=str(5 * M), pool_lv="another-pool",
            segtype="linear", lv_attr="Vri-a-tz--",
        ).items():
            with self.subTest(field=field), self.assertRaises(ValueError):
                self.inspect(TARGET, **{field: value})

    def test_create_and_pin_readonly_anchor_on_target(self):
        plan = dict(TARGET, anchor_round=7)
        row = self.row(dict(plan, lv=ANCHOR, uuid=ANCHOR_UUID))
        row.update(origin_uuid=TARGET["uuid"], lv_attr="Vri-a-tz--")
        identity = "LVM-" + (row["vg_uuid"] + ANCHOR_UUID).replace("-", "")

        def create(dm=identity, **changes):
            result = SimpleNamespace(stdout=json.dumps({"report": [{"lv": [{**row, **changes}]}]}))
            with patch.object(subprocess, "run", side_effect=[None, result]) as command, \
                    patch.object(block, "open", return_value=io.StringIO(dm), create=True):
                anchor = block.create_anchor(plan)
            lvcreate, lvs = command.call_args_list
            self.assertEqual(lvcreate.args[0], [
                "lvcreate", "-s", "-pr", "-kn", "-ay", "-n", ANCHOR, f"{plan['vg']}/{plan['lv']}",
            ])
            self.assertTrue(lvcreate.kwargs["check"])
            self.assertEqual(lvs.args[0][-1], f"{plan['vg']}/{ANCHOR}")
            return anchor

        self.assertEqual(create(), (ANCHOR, ANCHOR_UUID))
        for change in (dict(origin_uuid=SOURCE["uuid"]), dict(lv_uuid=TARGET["uuid"]),
                       dict(lv_uuid=""), dict(dm="LVM-other"), dict(lv_attr="Vwi-a-tz--")):
            with self.subTest(change=change), self.assertRaises(ValueError):
                create(**change)

    def check_target(self, *, minor=7, size=4 * M, readonly=0, mounted=False, dm=None):
        row = self.row(TARGET)
        identity = "LVM-" + (row["vg_uuid"] + row["lv_uuid"]).replace("-", "")
        files = {
            "/sys/dev/block/253:7/dm/uuid": io.StringIO(dm or identity),
            "/proc/self/mountinfo": io.BytesIO(b"1 2 253:7 / /mnt rw\n" if mounted else b""),
        }
        info = SimpleNamespace(st_mode=stat.S_IFBLK, st_rdev=os.makedev(253, minor))
        with patch.object(block, "inspect_lv", return_value=row), \
                patch.object(block, "open", lambda path, *a, **kw: files[path], create=True), \
                patch.object(os, "open", return_value=42) as opened, \
                patch.object(os, "close") as closed, \
                patch.object(os, "fstat", return_value=info), \
                patch.object(os, "lseek", return_value=size), \
                patch.object(block.fcntl, "ioctl", return_value=readonly.to_bytes(4, sys.byteorder)):
            try:
                with block.open_lv(TARGET, False) as fd:
                    self.assertEqual(fd, 42)
                    opened.assert_called_once_with(row["lv_path"], os.O_RDWR | os.O_EXCL | os.O_DIRECT)
            finally:
                closed.assert_called_once_with(42)

    def test_exclusive_target_checks_open_device_and_mounts(self):
        self.check_target()
        for change in (dict(minor=8), dict(size=3 * M), dict(readonly=1),
                       dict(mounted=True), dict(dm="LVM-another-device")):
            with self.subTest(change=change), self.assertRaises(ValueError):
                self.check_target(**change)


if __name__ == "__main__":
    unittest.main()
