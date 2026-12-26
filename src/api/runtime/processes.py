import json
import os
import pwd
import signal

from hashlib import sha256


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
        digest = sha256(json.dumps(identity).encode()).hexdigest()
        row["target"] = dict(pid=pid, identity=digest)
    return row
