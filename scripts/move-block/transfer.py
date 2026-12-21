"""Run one copy pass over two existing, authenticated operator stdio channels."""

import base64
import hashlib
import json
from pathlib import Path
import subprocess
import tempfile
import time

from block_io import LEAF
from thin_ranges import parse_thin_delta

HERE = Path(__file__).resolve().parent


def snapshot(node, action, plan, *extra):
    cmd = [*node, "python3", "-I", "-c", (HERE / "snapshot.py").read_text(),
           action, plan["vg"], plan["lv"], plan["op"], *map(str, extra)]
    return json.loads(subprocess.check_output(cmd, stdin=subprocess.DEVNULL, timeout=150))


def changed_ranges(result, previous, current):
    # Copy whole digest leaves from the newer snapshot. This also reads back
    # released blocks as zeros and covers changes straddling leaf boundaries.
    changes = parse_thin_delta(
        result["xml"], left_id=previous["thin_id"], right_id=current["thin_id"],
        block_size_bytes=result["chunk_bytes"], size_bytes=current["size"])
    ranges = []
    for change in changes:
        start = change["offset"] // LEAF * LEAF
        end = (change["offset"] + change["length"] + LEAF - 1) // LEAF * LEAF
        if ranges and start <= ranges[-1][0] + ranges[-1][1]:
            ranges[-1][1] = end - ranges[-1][0]
        else:
            ranges.append([start, end - start])
    return ranges


def merge_digests(encoded, ranges, previous):
    digests = base64.b64decode(encoded, validate=True)
    if len(digests) != sum(length // LEAF for _, length in ranges) * 32:
        raise ValueError("incomplete block evidence")
    result = bytearray(previous)
    pos = 0
    for offset, length in ranges:
        start = offset // LEAF * 32
        n = length // LEAF * 32
        result[start:start + n] = digests[pos:pos + n]
        pos += n
    return bytes(result)


def copy_ranges(source_node, destination_node, source, destination, ranges, previous=None,
                *, deadline=None, anchor_round=None):
    size = source["size"]
    if size != destination["size"] or size % LEAF or source["op"] != destination["op"]:
        raise ValueError("volume size or operation mismatch")
    if previous is None:
        if ranges != [[0, size]]:
            raise ValueError("initial transfer must cover the entire volume")
        previous = bytes(32 * (size // LEAF))
    elif len(previous) != size // LEAF * 32:
        raise ValueError("incorrect baseline digest count")
    deadline = deadline or int(time.time()) + 7200
    if deadline <= time.time():
        raise TimeoutError("copy window expired")
    script = (HERE / "block_io.py").read_text()

    def header(plan, **options):
        return json.dumps({**{k: plan[k] for k in ("vg", "lv", "uuid", "size", "op")},
                           "ranges": ranges, "deadline": deadline, **options}).encode() + b"\n"

    # No volume content is staged on the operator host. Sender output flows
    # straight into the receiver's stdin after the receiver's local plan.
    with tempfile.TemporaryFile() as report, subprocess.Popen(
        [*destination_node, "python3", "-I", "-c", script, "receive"],
        stdin=subprocess.PIPE, stdout=report,
    ) as receiver:
        try:
            options = {} if anchor_round is None else {"anchor_round": anchor_round}
            receiver.stdin.write(header(destination, **options))
            receiver.stdin.flush()
            sent = subprocess.run([*source_node, "python3", "-I", "-c", script, "send"],
                                  input=header(source), stdout=receiver.stdin,
                                  stderr=subprocess.PIPE, timeout=deadline - time.time() + 5)
            receiver.stdin.close()
            status = receiver.wait(timeout=deadline - time.time() + 10)
        except BaseException:
            receiver.kill()
            raise
        if status or sent.returncode:
            raise RuntimeError(f"copy failed: sender={sent.returncode} receiver={status}")
        report.seek(0)
        result = json.load(report)
        received = merge_digests(result["digests"], ranges, previous)
        exported = merge_digests(json.loads(sent.stderr.splitlines()[-1])["digests"], ranges, previous)
        if received != exported:
            raise ValueError("source and receiver block proofs differ")
        if anchor_round is not None:
            if result["anchor"] != f"mwc-{destination['op'].replace('-', '')}-{anchor_round}":
                raise ValueError("destination snapshot name changed")
            return received, result["anchor_uuid"]
        return received


def proof(leaves):
    return hashlib.sha256(leaves).hexdigest()
