"""Ubuntu 24.04 CI only: run a command as UID 1000 with or without userns."""

import os
from pathlib import Path
import socket
import sys


def isolate():
    # A privileged parent installs only the tenant's mapping. This avoids
    # changing the runner's AppArmor policy for unprivileged user namespaces.
    parent, child = socket.socketpair()
    pid = os.fork()
    if pid:
        child.close()
        if parent.recv(1) == b"1":
            for kind in ("uid", "gid"):
                Path(f"/proc/{pid}/{kind}_map").write_text("1000 1000 1\n")
            parent.sendall(b"1")
        sys.exit(os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1]))
    parent.close()
    os.unshare(os.CLONE_NEWUSER)
    child.sendall(b"1")
    if child.recv(1) != b"1":
        sys.exit("failed to map tenant")


volume, mode, command = sys.argv[1:]
os.chdir(volume)
os.setgroups([])
if mode == "isolated":
    isolate()
elif mode != "control":
    sys.exit("unknown tenant mode")
os.setgid(1000)
os.setuid(1000)
os.execl("/bin/bash", "bash", "-euc", """
test "$(id -u):$(id -g)" = 1000:1000
grep -Eq '^CapEff:[[:space:]]+0+$' /proc/self/status
""" + command)
