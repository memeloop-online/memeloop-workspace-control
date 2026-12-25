"""One fenced source and one exclusive, seeded destination. Not a cutover API."""
import asyncio
import ipaddress
import json
import os
from pathlib import Path
import shlex
import signal
import stat
import struct
import subprocess
import sys
import time
import uuid

# Executed with python -I. Only import sibling modules from the immutable image.
sys.path.insert(0, str(Path(__file__).resolve().parent))
from delta_links import linked_names, split_stale_links
from storage_move import (BLOCK, PORT, READY, ROOTS, TERMINATION, authenticate,
                          canonical_proof, connect_export, encoded, entries, role_name, tls_context)

OPTIONS = ["-aHAXSx", "--numeric-ids", "--protocol=31", "--modify-window=-1",
           "--checksum", "--delete", "--no-whole-file", "--compress"]
QUICK = os.environ.get("MWC_DELTA_QUICK") == "1"
SEED = os.environ.get("MWC_MOVE_SEED") == "1"
RSYNC_OPTIONS = [option for option in OPTIONS if not QUICK or option != "--checksum"]
INODE = struct.Struct("!IQ")


def progress_reporter(operation, role, volume):
    started = time.monotonic()

    def report(stage):
        try:
            os.write(2, encoded({
                "event": "storage_delta_progress",
                "operation_id": operation,
                "role": role,
                "volume": volume,
                "stage": stage,
                "elapsed_ms": int((time.monotonic() - started) * 1000),
            }) + b"\n")
        except OSError:
            pass  # Observability is not a condition for moving data.

    return report


async def send(writer, data):
    if len(data) > BLOCK:
        raise ValueError("oversize frame")
    writer.write(struct.pack("!I", len(data)) + data)
    await writer.drain()


async def receive(reader):
    size, = struct.unpack("!I", await reader.readexactly(4))
    if size > BLOCK:
        raise ValueError("oversize frame")
    return await reader.readexactly(size)


async def prepare_target(reader, writer, root):
    groups = linked_names(root)
    names = sorted((name for group in groups for name in group), key=lambda n: n.split("/"))
    source = {}
    # Even 32 maximally JSON-escaped Linux paths fit within one transfer frame.
    for i in range(0, len(names), 32):
        batch = names[i:i + 32]
        await send(writer, encoded(batch))
        identities = INODE.iter_unpack(await receive(reader))
        for name, identity in zip(batch, identities, strict=True):
            if identity[0]:
                source[name] = identity
    await send(writer, b"")
    split_stale_links(root, groups, source)


def changed_since_start(operation):
    # Operation UUIDv7 is issued before the read-only snapshot. Include a clock
    # skew margin, and include descendants of renamed/replaced directories.
    uid = uuid.UUID(operation)
    cutoff = ((uid.int >> 80) - 300_000) * 1_000_000 if uid.version == 7 else 0
    subtree = None

    def changed(index, name, meta):
        nonlocal subtree
        if subtree and name.startswith(subtree):
            return True
        subtree = None
        if meta.st_ctime_ns < cutoff:
            return False
        if name and stat.S_ISDIR(meta.st_mode):
            subtree = name + "/"
        return True

    return changed


async def describe_source(reader, writer, root, operation):
    # A merge of two component-sorted streams: no peer-supplied path is opened
    # and the source does not retain a volume-sized table of inode identities.
    bitmap = bytearray()

    def marked_entries():
        changed = changed_since_start(operation)
        for i, item in enumerate(entries(root)):
            if QUICK:
                if i % 8 == 0:
                    bitmap.append(0)
                if changed(i, item[0], item[2]):
                    bitmap[-1] |= 1 << (i % 8)
            yield item

    walk = marked_entries()
    item = next(walk)
    while batch := await receive(reader):
        names = json.loads(batch)
        if not isinstance(names, list) or not 1 <= len(names) <= 32:
            raise ValueError("invalid link batch")
        ids = bytearray()
        for name in names:
            key = name.split("/")
            while item and item[0].split("/") < key:
                item = next(walk, None)
            identity = ((stat.S_IFMT(item[2].st_mode), item[2].st_ino)
                        if item and item[0] == name else (0, 0))
            ids.extend(INODE.pack(*identity))
        await send(writer, ids)
    if QUICK:
        # Ordinals in the canonical walk, never paths supplied by the peer.
        for _ in walk:
            pass
        for i in range(0, len(bitmap), BLOCK):
            await send(writer, bitmap[i:i + BLOCK])
        await send(writer, b"")


async def bridge(reader, writer, local_in, local_out, receiver=None):
    received = 0

    async def outgoing():
        while data := await local_in.read(BLOCK):
            await send(writer, data)
        if receiver is not None and await receiver.wait() != 0:
            raise ValueError("receiver failed")
        await send(writer, b"")

    async def incoming():
        nonlocal received
        while data := await receive(reader):
            local_out.write(data)
            await local_out.drain()
            received += len(data)
        local_out.close()

    # TLS cannot half-close. The receiver's zero frame is sent only after its
    # rsync exits successfully. Do not wait for the sender's remote-shell stdin
    # to close: rsync can wait for that shell to exit first.
    async with asyncio.TaskGroup() as tasks:
        if receiver is None:
            sending = tasks.create_task(outgoing())
            await incoming()
            sending.cancel()
        else:
            reading = tasks.create_task(incoming())
            await outgoing()
            reading.cancel()
    return received


async def wire(peer, identity, root, operation):
    # This rsync transport process has no concurrent tasks until the bridge starts.
    connection = connect_export(str(ipaddress.ip_address(peer)))
    try:
        connection.setblocking(False)
        reader, writer = await asyncio.open_connection(
            sock=connection, ssl=tls_context("export"),
            server_hostname=role_name("import"), ssl_handshake_timeout=30)
    except BaseException:
        connection.close()
        raise
    try:
        authenticate(writer.get_extra_info("ssl_object"), "import")
        await send(writer, identity)
        await describe_source(reader, writer, root, operation)
        loop = asyncio.get_running_loop()
        local_in = asyncio.StreamReader()
        await loop.connect_read_pipe(lambda: asyncio.StreamReaderProtocol(local_in), sys.stdin.buffer)
        transport, protocol = await loop.connect_write_pipe(asyncio.streams.FlowControlMixin,
                                                            sys.stdout.buffer)
        local_out = asyncio.StreamWriter(transport, protocol, None, loop)
        await bridge(reader, writer, local_in, local_out)
    finally:
        writer.close()
        await writer.wait_closed()


async def import_volume(identity, root, progress, bitmap):
    progress("connect")
    accepted = asyncio.get_running_loop().create_future()

    def accept(reader, writer):
        try:
            authenticate(writer.get_extra_info("ssl_object"), "export")
            if not accepted.done():
                accepted.set_result((reader, writer))
                return
        except ValueError:
            pass
        writer.close()

    address = str(ipaddress.ip_address(os.environ.get("POD_IP", "0.0.0.0")))
    server = await asyncio.start_server(accept, address, PORT, ssl=tls_context("import"),
                                        ssl_handshake_timeout=30)
    try:
        READY.touch()
        reader, writer = await accepted
    finally:
        server.close()
    try:
        if await receive(reader) != identity:
            raise ValueError("unexpected transfer identity")
        progress("hardlinks")
        await prepare_target(reader, writer, root)
        if QUICK:
            while block := await receive(reader):
                bitmap.extend(block)
        # No module, shell, remotely provided argv, or remotely chosen root.
        progress("rsync")
        receiver = await asyncio.create_subprocess_exec(
            "rsync", "--server", *RSYNC_OPTIONS, ".", root + "/", stdin=subprocess.PIPE,
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, start_new_session=True)
        try:
            return await bridge(reader, writer, receiver.stdout, receiver.stdin, receiver)
        except BaseException:
            try:
                os.killpg(receiver.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            await receiver.communicate()
            raise
    finally:
        writer.close()
        await writer.wait_closed()


def main():
    role, operation, volume, source_uid, target_uid, *extra = sys.argv[1:]
    ids = [str(uuid.UUID(value)) for value in (operation, source_uid, target_uid)]
    if SEED and QUICK:
        raise ValueError("a seed must use checksum rsync")
    protocol = "MWC-DELTA-QUICK-2" if QUICK else "MWC-DELTA-1"
    identity = encoded(["MWC-DELTA-SEED-1" if SEED else protocol, volume, *ids])
    root = ROOTS[volume]
    if role == "wire":
        # rsync appends its suggested remote command/arguments. Nothing from
        # those arguments is executed or sent to the peer.
        asyncio.run(wire(extra[0], identity, root, operation))
        return
    progress = progress_reporter(ids[0], role, volume)
    evidence = {}
    bitmap = bytearray()
    if role == "import" and not extra:
        evidence["rsync_received_bytes"] = asyncio.run(import_volume(identity, root, progress, bitmap))
        progress("sync")
        subprocess.run(["sync", "-f", root], check=True, stderr=subprocess.DEVNULL)
    elif role == "export" and len(extra) == 1:
        peer = str(ipaddress.ip_address(extra[0]))
        shell = shlex.join([sys.executable, "-I", __file__, "wire", ids[0], volume, *ids[1:], peer])
        progress("rsync")
        subprocess.run(["rsync", *RSYNC_OPTIONS, "-e", shell, "--", root + "/", "paired:."],
                       check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    else:
        raise ValueError("unexpected helper arguments")
    progress("proof")
    selected = None
    if SEED:
        # The clone is immutable. Rely on checksum rsync for payloads, then
        # independently compare the complete tree's metadata after sync.
        evidence["proof_kind"] = "seed_metadata"
    elif QUICK:
        def marked(index, name, meta):
            return bitmap[index // 8] & (1 << (index % 8))
        selected = changed_since_start(operation) if role == "export" else marked
        evidence["proof_kind"] = "seeded_delta"
    proof = canonical_proof(root, ids[1 if role == "export" else 2], seed=SEED, selected=selected)
    # Intentionally not the offline controller's cutover evidence schema.
    TERMINATION.write_bytes(encoded({**evidence, "kind": "delta-volume", "operation_id": ids[0],
                                     "role": role, "volume": volume,
                                     "proof": proof}))
    progress("completed")


if __name__ == "__main__":
    try:
        main()
    except Exception:
        # The isolated transport child's stdout is the rsync protocol; no paths
        # or raw file-list/subprocess errors belong in logs or status.
        sys.exit("storage delta failed")
