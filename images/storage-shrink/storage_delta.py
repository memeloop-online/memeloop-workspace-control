"""One fenced source and one exclusive, seeded destination. Not a cutover API."""
import asyncio
from contextlib import asynccontextmanager
import fcntl
import hashlib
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
                          canonical_proof, connect_export, encoded, entries, open_parent,
                          role_name, tls_context)

OPTIONS = ["-aHAXSx", "--numeric-ids", "--protocol=31", "--modify-window=-1",
           "--checksum", "--delete", "--no-whole-file", "--compress"]
QUICK = os.environ.get("MWC_DELTA_QUICK") == "1"
SEED = os.environ.get("MWC_MOVE_SEED") == "1"
INODE = struct.Struct("!IQ")
PROGRESS_INTERVAL = 10
FS_IOC_GETVERSION = 0x80087601  # Linux _IOR('v', 1, long), amd64/arm64


def seed_mode(root):
    # The importer owns the exclusive target. Even one hidden or partial
    # entry means a retry may have a same-size, same-mtime stale basis.
    with os.scandir(root) as items:
        return "empty" if next(items, None) is None else "checksum"


def rsync_options(mode):
    if QUICK or mode == "empty":
        return [option for option in OPTIONS if option != "--checksum"]
    return OPTIONS


def progress_reporter(operation, role, volume):
    started = time.monotonic()
    current = [None, started]  # A stage change restarts the rate window.

    def report(stage, transferred_bytes=None, scanned_entries=None):
        now = time.monotonic()
        if stage != current[0]:
            current[0] = stage
            current[1] = now
        record = {
            "event": "storage_delta_progress",
            "operation_id": operation,
            "role": role,
            "volume": volume,
            # Seeds and the cutover switch reuse helper names. Keep their
            # log records apart for anyone reading a live transfer.
            "transfer": "seed" if SEED else "switch",
            "stage": stage,
            "elapsed_ms": int((now - started) * 1000),
        }
        if transferred_bytes is not None:
            record["transferred_bytes"] = transferred_bytes
            elapsed = now - current[1]
            if transferred_bytes and elapsed:
                record["bytes_per_second"] = int(transferred_bytes / elapsed)
        if scanned_entries is not None:
            record["scanned_entries"] = scanned_entries
        try:
            os.write(2, encoded(record) + b"\n")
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


async def prepare_target(reader, writer, root, progress, mode):
    scanned_total = [0]
    next_report = [time.monotonic() + PROGRESS_INTERVAL]

    def scanned(count):
        # The existing hard-link walk counts the root first. Never use an
        # empty-seed handshake for a target populated between sessions.
        if mode == "empty" and count > 1:
            raise ValueError("seed target no longer empty")
        scanned_total[0] = count
        now = time.monotonic()
        if now >= next_report[0]:
            next_report[0] = now + PROGRESS_INTERVAL
            progress("hardlinks", scanned_entries=count)

    groups = linked_names(root, scanned)
    names = sorted((name for group in groups for name in group), key=lambda n: n.split("/"))
    source = {}
    aliases = set(names) if QUICK else set()
    deferred = []

    async def changes():
        while block := await receive(reader):
            for candidate in json.loads(block):
                if candidate[0] in aliases:
                    deferred.append(candidate)
                else:
                    force_delta(root, *candidate)

    # Even 32 maximally JSON-escaped Linux paths fit within one transfer frame.
    for i in range(0, len(names), 32):
        batch = names[i:i + 32]
        await send(writer, encoded(batch))
        if QUICK:
            await changes()
        identities = INODE.iter_unpack(await receive(reader))
        for name, identity in zip(batch, identities, strict=True):
            if identity[0]:
                source[name] = identity
    await send(writer, b"")
    split_stale_links(root, groups, source)
    if QUICK:
        # Invalidate each alias only after it has its own correct basis.
        for candidate in deferred:
            force_delta(root, *candidate)
        aliases.clear()
        await changes()
    progress("hardlinks", scanned_entries=scanned_total[0])


def directory_identity(root, name):
    # Neither the clone nor the stopped source may redirect a lookup through
    # a symlink. open_parent rejects absolute paths and dot components.
    parent, leaf = open_parent(root, name)
    try:
        directory = os.open(leaf, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=parent)
    finally:
        os.close(parent)
    try:
        meta = os.fstat(directory)
        generation = fcntl.ioctl(directory, FS_IOC_GETVERSION, bytes(4))
        return meta.st_dev, meta.st_ino, generation
    finally:
        os.close(directory)


def changed_since_start(operation, root=None, snapshot="/seed-volume"):
    # Operation UUIDv7 predates the snapshot. Allow five minutes of clock skew.
    uid = uuid.UUID(operation)
    cutoff = ((uid.int >> 80) - 300_000) * 1_000_000 if uid.version == 7 else 0
    subtree = None
    have_snapshot = root is not None and os.path.ismount(snapshot)

    def same_directory(name, meta):
        if not have_snapshot:
            return False
        try:
            # TopoLVM thin clones preserve inode numbers and generations on a
            # distinct device. Inode numbers alone can be recycled after unlink.
            device, inode, generation = directory_identity(snapshot, name)
            return (device != meta.st_dev and inode == meta.st_ino
                    and directory_identity(root, name) == (meta.st_dev, inode, generation))
        except (OSError, ValueError):
            return False  # Missing, unsafe, or unsupported: keep the whole subtree.

    def changed(name, meta):
        nonlocal subtree
        if subtree and name.startswith(subtree):
            return True
        subtree = None
        if meta.st_ctime_ns < cutoff:
            return False
        # A replaced subtree can have old children even if a later sibling
        # edit also advanced the directory's mtime.
        if name and stat.S_ISDIR(meta.st_mode) and not same_directory(name, meta):
            subtree = name + "/"
        return True

    return changed


def force_delta(root, name, size, mtime):
    # Only invalidate a quick-check match on the exclusive destination. Keep
    # the basis for rsync's block delta and let -a restore the exact timestamp.
    # A missing path or a replaced symlink ancestor is already a normal delta.
    try:
        parent, leaf = open_parent(root, name)
        try:
            meta = os.stat(leaf, dir_fd=parent, follow_symlinks=False)
            if stat.S_ISREG(meta.st_mode) and (meta.st_size, meta.st_mtime_ns) == (size, mtime):
                os.utime(leaf, ns=(meta.st_atime_ns, 0 if mtime else 1_000_000_000),
                         dir_fd=parent, follow_symlinks=False)
        finally:
            os.close(parent)
    except (FileNotFoundError, NotADirectoryError):
        pass


async def describe_source(reader, writer, root, operation):
    # A merge of two component-sorted streams: no peer-supplied path is opened
    # and the source does not retain a volume-sized table of inode identities.
    async def marked_entries():
        recent = []
        changed = changed_since_start(operation, root) if QUICK else None
        for name, path, meta in entries(root):
            if changed and changed(name, meta) and stat.S_ISREG(meta.st_mode):
                recent.append((name, meta.st_size, meta.st_mtime_ns))
                if len(recent) == 32:
                    await send(writer, encoded(recent))
                    recent.clear()
            yield name, path, meta
        if recent:
            await send(writer, encoded(recent))

    walk = marked_entries()
    item = await anext(walk)
    while batch := await receive(reader):
        names = json.loads(batch)
        if not isinstance(names, list) or not 1 <= len(names) <= 32:
            raise ValueError("invalid link batch")
        ids = bytearray()
        for name in names:
            key = name.split("/")
            while item and item[0].split("/") < key:
                item = await anext(walk, None)
            identity = ((stat.S_IFMT(item[2].st_mode), item[2].st_ino)
                        if item and item[0] == name else (0, 0))
            ids.extend(INODE.pack(*identity))
        if QUICK:
            await send(writer, b"")
        await send(writer, ids)
    if QUICK:
        async for _ in walk:
            pass
        await send(writer, b"")


async def bridge(reader, writer, local_in, local_out, receiver=None, digest=None,
                 progress=None):
    received = 0
    next_report = time.monotonic() + PROGRESS_INTERVAL

    async def outgoing():
        while data := await local_in.read(BLOCK):
            if digest is not None and receiver is None:
                digest.update(data)
            await send(writer, data)
        if receiver is not None and await receiver.wait() != 0:
            raise ValueError("receiver failed")
        await send(writer, b"")

    async def incoming():
        nonlocal received, next_report
        while data := await receive(reader):
            if digest is not None and receiver is not None:
                digest.update(data)
            local_out.write(data)
            await local_out.drain()
            received += len(data)
            if progress is not None and time.monotonic() >= next_report:
                next_report = time.monotonic() + PROGRESS_INTERVAL
                progress(received)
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


@asynccontextmanager
async def export_session(peer, identity):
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
        await send(writer, encoded(identity))
        yield reader, writer
    finally:
        writer.close()
        await writer.wait_closed()


async def negotiate_seed(peer, identity):
    # rsync chooses its file-list format before invoking the remote shell.
    # Negotiate first; the wire session must echo the choice in its identity.
    async with export_session(peer, identity) as (reader, _):
        mode = await receive(reader)
        if mode not in (b"empty", b"checksum"):
            raise ValueError("unexpected seed mode")
        return mode.decode("ascii")


async def wire(peer, identity, root, operation):
    async with export_session(peer, identity) as (reader, writer):
        await describe_source(reader, writer, root, operation)
        loop = asyncio.get_running_loop()
        local_in = asyncio.StreamReader()
        await loop.connect_read_pipe(lambda: asyncio.StreamReaderProtocol(local_in), sys.stdin.buffer)
        transport, protocol = await loop.connect_write_pipe(asyncio.streams.FlowControlMixin,
                                                            sys.stdout.buffer)
        local_out = asyncio.StreamWriter(transport, protocol, None, loop)
        digest = hashlib.sha256() if QUICK else None
        await bridge(reader, writer, local_in, local_out, digest=digest)
        if QUICK:
            # The parent publishes a valid receipt only after its rsync succeeds.
            TERMINATION.write_text(digest.hexdigest())


async def import_volume(identity, root, progress, proof):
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
    mode = None
    try:
        READY.touch()
        reader, writer = await accepted
        if SEED:
            try:
                if await receive(reader) != encoded(identity):
                    raise ValueError("unexpected seed identity")
                mode = seed_mode(root)
                identity = [*identity, mode]
                accepted = asyncio.get_running_loop().create_future()
                await send(writer, mode.encode("ascii"))
            finally:
                writer.close()
                await writer.wait_closed()
            reader, writer = await accepted
    finally:
        server.close()
    try:
        if await receive(reader) != encoded(identity):
            raise ValueError("unexpected transfer identity")
        progress("hardlinks")
        await prepare_target(reader, writer, root, progress, mode)
        # No module, shell, remotely provided argv, or remotely chosen root.
        progress("rsync")
        receiver = await asyncio.create_subprocess_exec(
            "rsync", "--server", *rsync_options(mode), ".", root + "/", stdin=subprocess.PIPE,
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, start_new_session=True)
        try:
            digest = hashlib.sha256() if QUICK else None
            received = await bridge(reader, writer, receiver.stdout, receiver.stdin, receiver,
                                    digest, lambda size: progress("rsync", transferred_bytes=size))
            progress("rsync", transferred_bytes=received)
            if QUICK:
                proof["transfer_sha256"] = digest.hexdigest()
            return received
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
        raise ValueError("a seed cannot use quick cutover")
    protocol = "MWC-DELTA-QUICK-3" if QUICK else "MWC-DELTA-1"
    identity = ["MWC-DELTA-SEED-2" if SEED else protocol, volume, *ids]
    root = ROOTS[volume]
    if role == "wire":
        # rsync appends its suggested remote command/arguments. Nothing from
        # those arguments is executed or sent to the peer.
        if SEED:
            identity.append(extra[1])
        asyncio.run(wire(extra[0], identity, root, operation))
        return
    progress = progress_reporter(ids[0], role, volume)
    evidence = {}
    proof = {}
    if role == "import" and not extra:
        evidence["rsync_received_bytes"] = asyncio.run(import_volume(identity, root, progress, proof))
        progress("sync")
        subprocess.run(["sync", "-f", root], check=True, stderr=subprocess.DEVNULL)
    elif role == "export" and len(extra) == 1:
        peer = str(ipaddress.ip_address(extra[0]))
        mode = asyncio.run(negotiate_seed(peer, identity)) if SEED else None
        command = [sys.executable, "-I", __file__, "wire", ids[0], volume, *ids[1:], peer]
        if SEED:
            command.append(mode)
        shell = shlex.join(command)
        progress("rsync")
        subprocess.run(["rsync", *rsync_options(mode), "-e", shell, "--", root + "/", "paired:."],
                       check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    else:
        raise ValueError("unexpected helper arguments")
    progress("proof")
    if SEED:
        # The clone is immutable. Rely on rsync transfer checksums for payloads, then
        # independently compare the complete tree's metadata after sync.
        evidence["proof_kind"] = "seed_metadata"
    claim_uid = ids[1 if role == "export" else 2]
    if QUICK:
        # This proves a paired transfer, not a post-copy filesystem comparison.
        if role == "export":
            proof["transfer_sha256"] = TERMINATION.read_text()
        proof["claim_uid"] = claim_uid
        evidence["proof_kind"] = "seeded_transfer"
    else:
        proof = canonical_proof(root, claim_uid, seed=SEED)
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
