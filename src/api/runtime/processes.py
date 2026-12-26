import hashlib
import heapq
import json
import os
import pwd
import signal
import sys
import time


def read(path, limit=-1):
    with open(path, "rb", buffering=0) as f:
        return f.read(limit)


def stat(pid):
    # comm may itself contain spaces, parentheses or newlines.
    head, fields = read(f"/proc/{pid}/stat").rsplit(b") ", 1)
    return head.split(b"(", 1)[1], int(fields.split()[19])


def drop_privileges():
    account = pwd.getpwnam(os.environ["MWC_WORKSPACE_USER"])
    uid, gid = account.pw_uid, account.pw_gid
    if not uid or not gid:
        raise ValueError("expected non-root workspace account")
    os.setgroups([])
    os.setresgid(gid, gid, gid)
    os.setresuid(uid, uid, uid)
    return uid


def instance():
    # An exec by Pod name can land in a replacement after the API lookup.
    return [read("/proc/sys/kernel/random/boot_id").strip().decode(),
            os.stat("/proc/self/ns/pid").st_ino, stat(1)[1]]


def is_tsc(pid):
    # Only recognize a complete Node executable and script. Never display argv.
    try:
        args = read(f"/proc/{pid}/cmdline", 4096).split(b"\0", 2)
    except OSError:
        return False
    return (len(args) == 3 and os.path.basename(args[0]) in (b"node", b"nodejs")
            and not args[1].startswith(b"-")
            and os.path.basename(args[1]) in (b"tsc", b"tsc.js"))


def inspect(pid, uid, container, cutoff=None):
    fields = dict(line.split(b":", 1) for line in
                  read(f"/proc/{pid}/status").splitlines()
                  if line.startswith((b"Uid:", b"VmRSS:")))
    rss = int(fields.get(b"VmRSS", b"0").split()[0]) * 1024
    comm, start = stat(pid)
    # Display can be lossy; the identity below uses the original bytes.
    name = "".join(c if c.isprintable() else "?" for c in comm.decode("utf-8", "replace"))
    owned = fields.get(b"Uid", b"").split()[:3] == [str(uid).encode()] * 3
    tsc = owned and comm in (b"MainThread", b"node", b"nodejs") and is_tsc(pid)
    row = dict(pid=pid, name="tsc" if tsc else name, rss_bytes=rss)
    # A PID reused during or after the scan cannot predate its first tick.
    if (pid > 1 and pid != os.getpid() and name
            and name not in ("sshd", "sshd-session", "sshd-auth", "mwc-workspace-d",
                             "dbus-daemon", "Xtigervnc", "websockify", "xfce4-session",
                             "xfwm4", "xfdesktop")
            and owned
            and (cutoff is None or start < cutoff)):
        # Keep node boot ID, namespace and raw comm out of the client ticket.
        identity = [uid, comm.hex(), start, container]
        if tsc:
            identity.append("tsc")  # Recheck the classification, not just MainThread.
        digest = hashlib.sha256(json.dumps(identity).encode()).hexdigest()
        row["target"] = dict(pid=pid, identity=digest)
    return row


def can_signal_child():
    # Signal 0 can succeed where policy denies SIGTERM. Set dispositions before
    # fork so an immediate send is safe and the PID stays reserved until reaped.
    signal.signal(signal.SIGCHLD, signal.SIG_DFL)
    signal.signal(signal.SIGTERM, signal.SIG_DFL)
    signal.pthread_sigmask(signal.SIG_UNBLOCK, {signal.SIGTERM})
    pid = os.fork()
    if pid == 0:
        try:
            time.sleep(0.1)  # Also exit if pidfd_open or delivery is denied.
        finally:
            os._exit(0)
    try:
        fd = os.pidfd_open(pid)
        try:
            signal.pidfd_send_signal(fd, signal.SIGTERM)
        finally:
            os.close(fd)
    finally:
        deadline = time.monotonic() + 0.5
        while True:
            reaped, status = os.waitpid(pid, os.WNOHANG)
            if reaped:
                break
            if time.monotonic() >= deadline:
                raise TimeoutError("probe child did not exit")
            time.sleep(0.005)
    return os.WIFSIGNALED(status) and os.WTERMSIG(status) == signal.SIGTERM


def resident_pages():
    # Rank by statm's resident page count; only the finalists need status/stat.
    own = str(os.getpid())
    with os.scandir("/proc") as entries:
        for entry in entries:
            if entry.name == own or not entry.name.isdecimal():
                continue
            try:
                pages = int(read(entry.path + "/statm", 64).split()[1])
            except (OSError, IndexError, ValueError):
                continue
            if pages > 0:
                yield int(entry.name), pages


def sample(uid):
    container = instance()
    cutoff = time.clock_gettime_ns(time.CLOCK_BOOTTIME) * os.sysconf("SC_CLK_TCK") // 10**9
    rows = []
    for pid, _ in heapq.nlargest(5, resident_pages(), key=lambda item: item[1]):
        try:
            row = inspect(pid, uid, container, cutoff)
        except (OSError, IndexError, ValueError):
            continue
        if row["rss_bytes"] and row["name"]:
            rows.append(row)
    rows.sort(key=lambda row: -row["rss_bytes"])
    if any("target" in row for row in rows):
        try:
            if can_signal_child():
                return rows
        except (AttributeError, OSError):
            pass
        for row in rows:
            row.pop("target", None)
    return rows


def terminate(uid, target):
    pid = target["pid"]
    try:
        fd = os.pidfd_open(pid)
    except ProcessLookupError:
        return "stale"
    try:
        try:
            current = inspect(pid, uid, instance())
        except FileNotFoundError:
            return "stale"
        if current.get("target") != target:
            return "stale"
        signal.pidfd_send_signal(fd, signal.SIGTERM)
        return "sent"
    except ProcessLookupError:
        return "stale"
    finally:
        os.close(fd)


if __name__ == "__main__":
    user = drop_privileges()
    if sys.argv[1] == "sample":
        print(json.dumps(sample(user)))
    elif sys.argv[1] == "terminate":
        signal.alarm(5)  # Do not leave an exec waiting for a disconnected client.
        print(terminate(user, json.loads(sys.stdin.readline())))
