"""Linux node endpoint: python3 -I -c <source> send|receive

stdin starts with one JSON plan line, followed on the receiver by the sender's
binary stdout through EOF. Drain sender stderr concurrently. Only after both
exits succeed, compare the JSON digests (sender stderr, receiver stdout).
They are concatenated SHA-256 leaves in logical order, omitting unplanned gaps.
The caller supplies trusted, independently pinned LV identities at each end.
Optional deadline is Unix time in seconds (default: two hours from startup).
With anchor_round, the receiver also reports anchor (LV name) and anchor_uuid.
"""

import base64
import fcntl
import hashlib
import json
import mmap
import os
import re
import signal
import stat
import struct
import subprocess
import sys
import time
import uuid
from contextlib import contextmanager


LEAF = 1 << 20
ZERO = bytes(LEAF)
ZERO_DIGEST = hashlib.sha256(ZERO).digest()
MAGIC = b"MWCBLK01"
FRAME = struct.Struct("!QB32s")  # byte offset, 0 = zero / 1 = literal, digest
BLKROGET = 0x125E


def require(condition):
    if not condition:
        raise ValueError("invalid block transfer")


def read_plan(stream, sender):
    line = stream.readline()
    require(line.endswith(b"\n"))
    plan = json.loads(line)
    require(plan["vg"] in ("mwc-home-thin", "mwc-scratch-thin"))
    op = uuid.UUID(plan["op"])
    lv = plan["lv"]
    if sender:
        require(re.fullmatch(rf"mwc-{op.hex}-(?:0|[1-9][0-9]?)", lv))
    else:
        require(str(uuid.UUID(lv)) == lv)
    if "anchor_round" in plan:
        number = plan["anchor_round"]
        require(type(number) is int and 0 <= number <= 99)
    require(isinstance(plan["uuid"], str) and plan["uuid"])
    size = plan["size"]
    require(type(size) is int and size > 0 and size % LEAF == 0)
    require(isinstance(plan["ranges"], list))
    end = 0
    for pair in plan["ranges"]:
        require(isinstance(pair, list) and len(pair) == 2)
        offset, length = pair
        require(type(offset) is int and type(length) is int)
        require(offset >= end and length > 0 and offset % LEAF == length % LEAF == 0)
        end = offset + length
        require(end <= size)
    return plan


def expire(signum, frame):
    # Unwind open_lv and any subprocess.run in progress before exiting.
    raise TimeoutError("block transfer deadline")


@contextmanager
def transfer_alarm(plan):
    seconds = 2 * 60 * 60
    if "deadline" in plan:
        require(type(plan["deadline"]) is int)
        # alarm has whole-second precision. Round down, never beyond the deadline.
        seconds = int(plan["deadline"] - time.time())
        require(seconds > 0)
    previous = signal.signal(signal.SIGALRM, expire)
    try:
        signal.alarm(seconds)
        yield
    finally:
        signal.alarm(0)
        signal.signal(signal.SIGALRM, previous)


def header(plan):
    # LV UUIDs/names are local; bind the common operation and entire range
    # schedule before the first write, even for a zero-leaf delta.
    schedule = hashlib.sha256(struct.pack("!Q", plan["size"]))
    for pair in plan["ranges"]:
        schedule.update(struct.pack("!QQ", *pair))
    return MAGIC + uuid.UUID(plan["op"]).bytes + schedule.digest()


def offsets(plan):
    for start, length in plan["ranges"]:
        yield from range(start, start + length, LEAF)


def inspect_thin(vg, lv, size, readonly):
    result = subprocess.run(
        ["lvs", "--reportformat", "json", "--units", "b", "--nosuffix", "-o",
         "vg_name,vg_uuid,lv_name,lv_uuid,lv_path,lv_size,lv_attr,pool_lv,origin_uuid,segtype,"
         "lv_kernel_major,lv_kernel_minor", f"{vg}/{lv}"],
        check=True, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
    )
    report, = json.loads(result.stdout)["report"]
    row, = report["lv"]
    require(row["vg_name"] == vg and row["lv_name"] == lv and row["lv_uuid"].strip())
    require(row["lv_path"] == f"/dev/{vg}/{lv}" and int(row["lv_size"]) == size)
    require(row["pool_lv"] == "pool" and row["segtype"] == "thin")
    attr = row["lv_attr"]
    require(attr[0] == "V" and attr[4] == "a")
    if readonly:
        require(attr[1] == "r" and row["origin_uuid"].strip())
    else:
        require(attr[1] == "w")
    return row


def inspect_lv(plan, sender):
    row = inspect_thin(plan["vg"], plan["lv"], plan["size"], sender)
    require(row["lv_uuid"] == plan["uuid"])
    return row


def verify_dm(row):
    dev = f"{row['lv_kernel_major']}:{row['lv_kernel_minor']}"
    dm_uuid = "LVM-" + (row["vg_uuid"] + row["lv_uuid"]).replace("-", "")
    with open(f"/sys/dev/block/{dev}/dm/uuid", "r", encoding="ascii") as identity:
        require(identity.read().strip() == dm_uuid)
    return dev


def create_anchor(plan):
    vg = plan["vg"]
    name = f"mwc-{uuid.UUID(plan['op']).hex}-{plan['anchor_round']}"
    # Never drop the target claim to retry a failed snapshot.
    subprocess.run(
        ["lvcreate", "-s", "-pr", "-kn", "-ay", "-n", name, f"{vg}/{plan['lv']}"],
        check=True, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    row = inspect_thin(vg, name, plan["size"], True)
    require(row["origin_uuid"] == plan["uuid"] and row["lv_uuid"] != plan["uuid"])
    verify_dm(row)
    return name, row["lv_uuid"]


@contextmanager
def open_lv(plan, sender):
    row = inspect_lv(plan, sender)
    # O_EXCL on a Linux block device excludes mounts across namespaces.
    # Keep this same descriptor for direct writes, fsync and uncached rereads.
    flags = os.O_RDONLY if sender else os.O_RDWR | os.O_EXCL | os.O_DIRECT
    fd = os.open(row["lv_path"], flags)
    try:
        info = os.fstat(fd)
        require(stat.S_ISBLK(info.st_mode))
        dev = f"{os.major(info.st_rdev)}:{os.minor(info.st_rdev)}"
        # A reused dm minor or redirected /dev link must not change the LV.
        require(dev == verify_dm(row))
        require(os.lseek(fd, 0, os.SEEK_END) == plan["size"])
        readonly, = struct.unpack("=i", fcntl.ioctl(fd, BLKROGET, bytes(4)))
        require(readonly == int(sender))
        if not sender:
            with open("/proc/self/mountinfo", "rb") as mounts:
                require(all(line.split()[2] != dev.encode("ascii") for line in mounts))
        yield fd
    finally:
        os.close(fd)


def read_block(fd, block, offset):
    done = 0
    while done < LEAF:
        count = os.preadv(fd, [memoryview(block)[done:]], offset + done)
        require(count > 0)
        done += count
    return hashlib.sha256(block).digest()


def write_block(fd, block, offset):
    done = 0
    while done < LEAF:
        count = os.pwrite(fd, memoryview(block)[done:], offset + done)
        require(count > 0)
        done += count


def read_exact(stream, size):
    data = stream.read(size)
    if len(data) == size:
        return data
    data = bytearray(data)
    while len(data) < size:
        chunk = stream.read(size - len(data))
        require(chunk)
        data.extend(chunk)
    return data


def write_all(stream, data):
    done = 0
    while done < len(data):
        count = stream.write(memoryview(data)[done:])
        require(count > 0)
        done += count


def send(fd, plan, stream):
    digests = bytearray()
    write_all(stream, header(plan))
    with mmap.mmap(-1, LEAF) as block:
        for offset in offsets(plan):
            digest = read_block(fd, block, offset)
            literal = digest != ZERO_DIGEST
            write_all(stream, FRAME.pack(offset, literal, digest))
            if literal:
                write_all(stream, block)
            digests.extend(digest)
    stream.flush()
    return digests


def receive(fd, plan, stream):
    expected = header(plan)
    require(read_exact(stream, len(expected)) == expected)
    digests = bytearray()
    # Anonymous mappings give O_DIRECT page-aligned buffers.
    with mmap.mmap(-1, LEAF) as block:
        for offset in offsets(plan):
            position, kind, digest = FRAME.unpack(read_exact(stream, FRAME.size))
            require(position == offset and kind in (0, 1))
            if kind:
                block[:] = read_exact(stream, LEAF)
                require(hashlib.sha256(block).digest() == digest)
                write_block(fd, block, offset)
            else:
                require(digest == ZERO_DIGEST)
                # Don't allocate thin extents for holes. The probe overwrites
                # the mapping with old target bytes, so refill before writing.
                if read_block(fd, block, offset) != ZERO_DIGEST:
                    block[:] = ZERO
                    write_block(fd, block, offset)
            digests.extend(digest)
        require(stream.read(1) == b"")
        os.fsync(fd)
        for index, offset in enumerate(offsets(plan)):
            digest = read_block(fd, block, offset)
            require(digest == digests[index * 32:(index + 1) * 32])
    return digests


def run(role, stdin, stdout, stderr):
    require(role in ("send", "receive"))
    sender = role == "send"
    plan = read_plan(stdin, sender)
    with transfer_alarm(plan):
        report = {}
        with open_lv(plan, sender) as fd:
            digests = send(fd, plan, stdout) if sender else receive(fd, plan, stdin)
            if not sender and "anchor_round" in plan:
                report["anchor"], report["anchor_uuid"] = create_anchor(plan)
        report["digests"] = base64.b64encode(digests).decode("ascii")
        result = stderr if sender else stdout
        write_all(result, json.dumps(report, separators=(",", ":")).encode("ascii") + b"\n")
        result.flush()


if __name__ == "__main__":
    try:
        role, = sys.argv[1:]
        run(role, sys.stdin.buffer, sys.stdout.buffer, sys.stderr.buffer)
    except TimeoutError:
        # Do not retry a blocked stdout/stderr flush at interpreter shutdown.
        os._exit(124)
    except BrokenPipeError:
        os._exit(1)
    except (Exception, KeyboardInterrupt) as exc:
        # Include the failed check, never its arguments, payload or LVM output.
        import traceback
        frames = traceback.extract_tb(exc.__traceback__)
        frame = next(f for f in reversed(frames)
                     if f.name != "require" and f.filename == send.__code__.co_filename)
        sys.exit(f"block transfer failed: {type(exc).__name__} in {frame.name}:{frame.lineno}")
