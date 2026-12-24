"""Offline transfer between two private, operation-owned helper Pods."""
import errno
import hashlib
import ipaddress
import json
import os
from pathlib import Path
import socket
import ssl
import stat
import struct
import subprocess
import sys
from threading import Thread
import time
import uuid
from contextlib import ExitStack

PORT = 7443
BLOCK = 1024 * 1024
PROGRESS_INTERVAL = 60
MAGIC = b"MWCMOVE\x03"
MODE_BATCH = 1024
READY = Path("/tmp/mwc-move-ready")
TERMINATION = Path("/dev/termination-log")
ROOTS = {"home": "/home-volume", "temporary": "/temporary-volume"}
TAR_METADATA = ("--sparse", "--xattrs", "--xattrs-include=*", "--acls", "--numeric-owner")
ACL_ATTRIBUTES = {"system.posix_acl_access", "system.posix_acl_default"}


def connect_export(address):
    # The receiver is listening, but cross-node policies can still be converging.
    # Retry only a refused TCP open, never a TLS handshake or a partial transfer.
    deadline = time.monotonic() + 10
    while True:
        try:
            return socket.create_connection((address, PORT), timeout=30)
        except ConnectionRefusedError:
            if time.monotonic() >= deadline:
                raise
            time.sleep(0.5)


def role_name(role):
    return f"mwc-storage-move-{role}"


def tls_context(role):
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER if role == "import" else ssl.PROTOCOL_TLS_CLIENT)
    context.minimum_version = ssl.TLSVersion.TLSv1_3
    context.verify_mode = ssl.CERT_REQUIRED
    context.load_verify_locations("/tls/ca.crt")
    context.load_cert_chain("/tls/tls.crt", "/tls/tls.key")
    return context


def authenticate(stream, peer):
    if stream.getpeercert().get("subjectAltName") != (("DNS", role_name(peer)),):
        raise ValueError("unexpected TLS peer role")


def receive(stream, size):
    result = bytearray(size)
    remaining = memoryview(result)
    while remaining:
        count = stream.recv_into(remaining)
        if count == 0:
            raise EOFError("incomplete transfer")
        remaining = remaining[count:]
    return result


def send_frame(stream, payload):
    stream.sendall(struct.pack("!I", len(payload)))
    if payload:
        stream.sendall(payload)


def frames(stream):
    while True:
        size, = struct.unpack("!I", receive(stream, 4))
        if size > BLOCK:
            raise ValueError("invalid frame length")
        if not size:
            return
        yield receive(stream, size)


EMPTY_DICT = b"{}"
EMPTY_LIST = b"[]"
ENCODE = json.JSONEncoder(separators=(",", ":"), ensure_ascii=True).encode


def encoded(value):
    kind = type(value)
    if kind is int:
        return str(value).encode("ascii")
    if kind is dict and not value:
        return EMPTY_DICT
    if kind is list and not value:
        return EMPTY_LIST
    return ENCODE(value).encode("ascii")


def entries(root):
    device = os.lstat(root).st_dev
    pending = [("", root)]
    while pending:
        relative, path = pending.pop()
        metadata = os.lstat(path)
        if metadata.st_dev != device:
            raise ValueError("nested filesystem")
        yield relative, path, metadata
        if stat.S_ISDIR(metadata.st_mode):
            pending.extend(
                (os.path.join(relative, name), os.path.join(path, name))
                for name in sorted(os.listdir(path), reverse=True)
            )


def attributes(path):
    result = {}
    for name in sorted(os.listxattr(path, follow_symlinks=False)):
        if not (name.startswith("user.") or name in ACL_ATTRIBUTES):
            raise ValueError("unsupported visible xattr namespace")
        result[name] = os.getxattr(path, name, follow_symlinks=False).hex()
    return result


def file_digest(path):
    digest = hashlib.sha256()
    with open(path, "rb") as data:
        for block in iter(lambda: data.read(BLOCK), b""):
            digest.update(block)
    return digest.hexdigest()


def canonical_proof(root, claim_uid, *, seed=False, selected=None):
    digest = hashlib.sha256()
    fields = ("mode", "ownership", "mtime", "xattrs", "links")
    categories = {name: hashlib.sha256() for name in ("paths", "metadata", "content", "root", *fields)}
    if seed:
        del categories["content"]
        categories["sizes"] = hashlib.sha256()
    links = {}
    count = 0
    for relative, path, meta in entries(root):
        mode = meta.st_mode
        read = selected is None or selected(count, relative, meta)
        xattrs = attributes(path)
        special = []
        first_link = relative
        if not stat.S_ISDIR(mode):
            special.append(meta.st_nlink)
            if meta.st_nlink > 1:
                first_link = links.setdefault((meta.st_dev, meta.st_ino), relative)
                special.append(first_link)
        if stat.S_ISLNK(mode):
            special.append(os.readlink(path))
        elif stat.S_ISCHR(mode) or stat.S_ISBLK(mode):
            special.append(meta.st_rdev)
        row = [relative, mode, meta.st_uid, meta.st_gid, meta.st_mtime_ns, xattrs, *special]
        categories["paths"].update(encoded([relative, stat.S_IFMT(mode)]) + b"\n")
        metadata_record = encoded(row[1:]) + b"\n"
        categories["metadata"].update(metadata_record)
        if not relative:
            categories["root"].update(metadata_record)
        for field, value in zip(fields, (mode, [meta.st_uid, meta.st_gid], meta.st_mtime_ns, xattrs, special)):
            categories[field].update(encoded(value) + b"\n")
        if stat.S_ISREG(mode) and first_link == relative:
            if seed:
                row.append(meta.st_size)
                categories["sizes"].update(encoded(meta.st_size) + b"\n")
            else:
                # A skipped payload is distinct from every file digest, including
                # that of an empty file. Always compare names, sizes and metadata.
                # A later alias may be in a renamed subtree even if the first
                # path is cold. Hash the inode once at its first occurrence.
                content = [meta.st_size, file_digest(path) if read or meta.st_nlink > 1 else None]
                row.extend(content)
                categories["content"].update(encoded(content) + b"\n")
        digest.update(encoded(row) + b"\n")
        count += 1
    digest_field = "seed_metadata_sha256" if seed else "sha256"
    return {
        "claim_uid": claim_uid, digest_field: digest.hexdigest(), "entries": count,
        "proof_categories": {name: value.hexdigest() for name, value in categories.items()},
    }


def tar_process(arguments, **streams):
    streams.setdefault("stderr", subprocess.DEVNULL)
    return subprocess.Popen(["tar", *arguments], **streams)


def send_archive(stream, root, progress):
    with tar_process(
        ["--create", "--zstd", "--file=-", "--format=pax", f"--directory={root}",
         "--one-file-system", *TAR_METADATA, "."], stdout=subprocess.PIPE,
    ) as archiver:
        try:
            for block in iter(lambda: archiver.stdout.read(BLOCK), b""):
                send_frame(stream, block)
                progress(len(block))
            if archiver.wait() != 0:
                raise ValueError("archive creation failed")
        finally:
            if archiver.poll() is None:
                archiver.kill()
    send_frame(stream, b"")


class ArchiveExtractionError(Exception):
    def __init__(self, root, code, reason):
        usage = os.statvfs(root)
        self.details = {
            "archive_exit_code": code,
            "available_bytes": usage.f_bavail * usage.f_frsize,
            "available_inodes": usage.f_favail,
        }
        self.reason = reason


def tar_failure(pipe, category):
    # Keep only a fixed category. Tar diagnostics contain workspace file names.
    reasons = {
        b"No space left on device": "archive-no-space",
        b"Disk quota exceeded": "archive-quota",
        b"Read-only file system": "archive-read-only",
        b"Operation not permitted": "archive-permission",
        b"Permission denied": "archive-permission",
    }
    for line in iter(lambda: pipe.readline(4096), b""):
        message = line.rstrip(b"\n").rsplit(b": ", 1)[-1]
        reason = reasons.get(message)
        if reason and category[0] == "archive-extraction":
            category[0] = reason


def receive_archive(stream, root, progress):
    # A fresh ext4 volume can have an empty lost+found directory before the copy.
    try:
        os.rmdir(os.path.join(root, "lost+found"))
    except FileNotFoundError:
        pass
    with tar_process(
        ["--extract", "--zstd", "--file=-", f"--directory={root}", *TAR_METADATA, "--same-owner",
         "--same-permissions", "--delay-directory-restore"], stdin=subprocess.PIPE,
        stderr=subprocess.PIPE, env={**os.environ, "LC_ALL": "C"},
    ) as archiver:
        category = ["archive-extraction"]
        diagnostics = Thread(target=tar_failure, args=(archiver.stderr, category))
        diagnostics.start()

        def close_input():
            try:
                archiver.stdin.close()
            except BrokenPipeError:
                pass

        def finish():
            close_input()
            code = archiver.wait()
            diagnostics.join()
            if code:
                raise ArchiveExtractionError(root, code, category[0])

        try:
            for block in frames(stream):
                progress(len(block))
                if archiver.stdin.closed:
                    continue
                # GNU tar may exit at the zero end-of-archive records before the
                # decoder passes through the remaining end-of-archive padding.
                try:
                    archiver.stdin.write(block)
                except BrokenPipeError:
                    # Only clean tar completion allows draining end padding.
                    finish()
            finish()
        finally:
            if archiver.poll() is None:
                archiver.kill()
            # zstd may still hold stderr open until its input reaches EOF.
            close_input()
            diagnostics.join()


def mode_entries(root, socket_record=None):
    # Both ends walk in canonical order. A hard link shares its inode's mode.
    links = {}
    for relative, path, meta in entries(root):
        if stat.S_ISSOCK(meta.st_mode) and socket_record:
            first = links.setdefault((meta.st_dev, meta.st_ino), relative)
            socket_record(encoded([
                relative, first, stat.S_IMODE(meta.st_mode), meta.st_uid, meta.st_gid,
                meta.st_atime_ns, meta.st_mtime_ns, attributes(path),
            ]))
        elif stat.S_ISDIR(meta.st_mode) or stat.S_ISREG(meta.st_mode):
            if stat.S_ISREG(meta.st_mode) and meta.st_nlink > 1:
                if links.setdefault((meta.st_dev, meta.st_ino), relative) != relative:
                    continue
            yield relative, path, meta


def mode_identity(batch):
    return hashlib.sha256(encoded([
        (relative, stat.S_IFMT(meta.st_mode), meta.st_uid, meta.st_gid)
        for relative, _, meta in batch
    ])).digest()


def send_sockets(stream, root):
    # Piggyback compact mode records on the existing socket walk, not a second
    # source scan. Tar can lose special bits during ownership/ACL restoration.
    from itertools import islice
    items = mode_entries(root, lambda record: send_frame(stream, record))
    while batch := list(islice(items, MODE_BATCH)):
        modes = [stat.S_IMODE(meta.st_mode) for _, _, meta in batch]
        send_frame(stream, b"M" + mode_identity(batch) + struct.pack(f"!{len(batch)}H", *modes))
    send_frame(stream, b"")


def restore_modes(items, frame):
    from itertools import islice
    size = len(frame) - 33
    if size <= 0 or size % 2 or size > 2 * MODE_BATCH:
        raise ValueError("invalid mode record")
    count = size // 2
    batch = list(islice(items, count))
    if len(batch) != count or mode_identity(batch) != frame[1:33]:
        raise ValueError("mode identity mismatch")
    changed = 0
    for (_, path, meta), (mode,) in zip(batch, struct.iter_unpack("!H", frame[33:])):
        if mode > 0o7777:
            raise ValueError("invalid permission bits")
        if stat.S_IMODE(meta.st_mode) != mode:
            # Only use local paths on the private destination. Refuse symlinks
            # and verify the opened inode before changing its permissions.
            fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
            try:
                if not os.path.samestat(meta, os.fstat(fd)):
                    raise ValueError("mode target changed")
                os.fchmod(fd, mode)
                changed += 1
            finally:
                os.close(fd)
    return changed


def open_parent(root, relative):
    parts = relative.split("/")
    if any(name in ("", ".", "..") for name in parts):
        raise ValueError("invalid socket path")
    directory = os.open(root, os.O_RDONLY | os.O_DIRECTORY)
    try:
        for name in parts[:-1]:
            child = os.open(name, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=directory)
            os.close(directory)
            directory = child
        return directory, parts[-1]
    except BaseException:
        os.close(directory)
        raise


def create_socket(directory, name):
    # Use a short path, including when the final name exceeds the AF_UNIX limit.
    temporary = ".mwc-move-" + uuid.uuid4().hex
    original = os.open(".", os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fchdir(directory)
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as offline:
            offline.bind(temporary)
        try:
            os.link(temporary, name, dst_dir_fd=directory, follow_symlinks=False)
        finally:
            os.unlink(temporary, dir_fd=directory)
    finally:
        os.fchdir(original)
        os.close(original)


def receive_sockets(stream, root):
    items = mode_entries(root)
    changed = 0
    for frame in frames(stream):
        if frame[:1] == b"M":
            changed += restore_modes(items, frame)
            continue
        relative, representative, mode, uid, gid, atime, mtime, expected = json.loads(frame)
        directory, name = open_parent(root, relative)
        try:
            parent = os.fstat(directory)
            if representative == relative:
                create_socket(directory, name)
                target = os.path.join(root, relative)
                os.chown(name, uid, gid, dir_fd=directory, follow_symlinks=False)
                os.chmod(name, mode, dir_fd=directory)
                for attribute in attributes(target).keys() - expected.keys():
                    os.removexattr(target, attribute, follow_symlinks=False)
                for attribute, value in expected.items():
                    if attribute not in ACL_ATTRIBUTES and not attribute.startswith("user."):
                        raise ValueError("unsupported visible xattr namespace")
                    os.setxattr(target, attribute, bytes.fromhex(value), follow_symlinks=False)
                os.utime(name, ns=(atime, mtime), dir_fd=directory, follow_symlinks=False)
            else:
                source_dir, source_name = open_parent(root, representative)
                try:
                    source = os.stat(source_name, dir_fd=source_dir, follow_symlinks=False)
                    if not stat.S_ISSOCK(source.st_mode):
                        raise ValueError("invalid socket representative")
                    os.link(source_name, name, src_dir_fd=source_dir,
                            dst_dir_fd=directory, follow_symlinks=False)
                finally:
                    os.close(source_dir)
            os.utime(directory, ns=(parent.st_atime_ns, parent.st_mtime_ns))
        finally:
            os.close(directory)
    if next(items, None) is not None:
        raise ValueError("missing mode records")
    if changed:
        print(json.dumps({"event": "storage_move_modes_restored", "count": changed}), file=sys.stderr)


class Move:
    def __init__(self, role, operation, claims, *, seed=False):
        self.role = role
        self.operation = operation
        self.claims = dict(zip(ROOTS, claims))
        self.seed = seed
        magic = b"MWCSEED\x02" if seed else MAGIC
        self.handshake = magic + uuid.UUID(operation).bytes + bytes([len(claims)])
        self.stage = "tls-setup"
        self.archive_bytes = 0
        self.next_report = 0

    def report_progress(self, stage):
        self.next_report = time.monotonic() + PROGRESS_INTERVAL
        try:
            os.write(2, encoded({
                "event": "storage_move_progress",
                "operation_id": self.operation,
                "role": self.role,
                "stage": stage,
                "archive_bytes": self.archive_bytes,
            }) + b"\n")
        except OSError:
            pass  # Observability is not a condition for moving data.

    def start_stage(self, stage):
        self.stage = stage
        self.report_progress(stage)

    def archive_progress(self, size):
        # Count compressed archive payload on the wire, excluding TLS and frame headers.
        self.archive_bytes += size
        if time.monotonic() >= self.next_report:
            self.report_progress(self.stage)

    def exchange(self, stream):
        self.stage = "protocol"
        if self.role == "export":
            stream.sendall(self.handshake)
        elif receive(stream, len(self.handshake)) != self.handshake:
            raise ValueError("unexpected operation or storage roles")
        for volume in self.claims:
            root = ROOTS[volume]
            self.start_stage(volume + "-archive")
            if self.role == "export":
                send_archive(stream, root, self.archive_progress)
                self.start_stage(volume + "-sockets")
                send_sockets(stream, root)
                if receive(stream, 1) != b"\x01":
                    raise ValueError("unexpected volume receipt")
            else:
                receive_archive(stream, root, self.archive_progress)
                self.start_stage(volume + "-sockets")
                receive_sockets(stream, root)
                stream.sendall(b"\x01")
        self.start_stage("close")
        stream.unwrap().close()

    def transfer(self, peer_ip=None):
        context = tls_context(self.role)
        if self.role == "export":
            address = str(ipaddress.ip_address(peer_ip))
            self.stage = "tcp-connect"
            with connect_export(address) as connection:
                self.stage = "tls-handshake"
                with context.wrap_socket(connection, server_hostname=role_name("import")) as stream:
                    authenticate(stream, "import")
                    stream.settimeout(None)
                    self.exchange(stream)
        else:
            address = ipaddress.ip_address(os.environ.get("POD_IP", "0.0.0.0"))
            family = socket.AF_INET6 if address.version == 6 else socket.AF_INET
            self.stage = "tcp-listen"
            with socket.create_server((str(address), PORT), family=family) as listener:
                READY.touch()
                while True:
                    self.stage = "tcp-listen"
                    connection, _ = listener.accept()
                    with connection, ExitStack() as session:
                        connection.settimeout(30)
                        self.stage = "tls-handshake"
                        try:
                            stream = session.enter_context(
                                context.wrap_socket(connection, server_side=True),
                            )
                            authenticate(stream, "export")
                        except (ssl.SSLError, TimeoutError, ConnectionError, ValueError):
                            # A connection without the exporter identity must not end the move.
                            continue
                        except OSError as error:
                            if error.errno != errno.ENOTCONN:
                                raise
                            continue
                        stream.settimeout(None)
                        self.exchange(stream)
                        break

    def proof(self):
        result = {}
        for volume, claim_uid in self.claims.items():
            self.start_stage(volume + "-verify")
            root = ROOTS[volume]
            if self.role == "import":
                subprocess.run(["sync", "-f", root], check=True, stderr=subprocess.DEVNULL)
            result[volume] = canonical_proof(root, claim_uid, seed=self.seed)
        proof = {"operation_id": self.operation, "role": self.role, "volumes": result}
        if self.seed:
            proof["proof_kind"] = "seed_metadata"
        return proof


def failure_reason(error):
    if isinstance(error, ArchiveExtractionError):
        return error.reason
    if isinstance(error, ssl.SSLCertVerificationError):
        return "certificate-rejected"
    if isinstance(error, ssl.SSLError):
        return "tls-error"
    if isinstance(error, TimeoutError):
        return "timeout"
    if isinstance(error, OSError) and error.errno in {
        errno.EADDRINUSE, errno.EADDRNOTAVAIL, errno.ECONNREFUSED, errno.ECONNRESET,
        errno.EHOSTUNREACH, errno.ENETUNREACH,
    }:
        return errno.errorcode[error.errno]
    if isinstance(error, ValueError):
        return "invalid-value"
    return None


def main():
    move = None
    role = None
    try:
        role, operation, *arguments = sys.argv[1:]
        take_peer = role == "export"
        if role not in ("import", "export") or len(arguments) not in (1 + take_peer, 2 + take_peer):
            raise ValueError("invalid helper arguments")
        peer_ip = arguments.pop(0) if take_peer else None
        move = Move(role, str(uuid.UUID(operation)), arguments,
                    seed=os.environ.get("MWC_MOVE_SEED") == "1")
        move.transfer(peer_ip)
        TERMINATION.write_bytes(encoded(move.proof()))
        move.report_progress("complete")
    except Exception as error:
        # Diagnostics may identify the phase, never a file path or payload.
        evidence = encoded({
            "role": role if role in ("import", "export") else "unknown",
            "stage": move.stage if move else "configuration",
            "reason": failure_reason(error),
            **(error.details if isinstance(error, ArchiveExtractionError) else {}),
        })
        TERMINATION.write_bytes(evidence)
        print(evidence.decode("ascii"), file=sys.stderr, flush=True)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
