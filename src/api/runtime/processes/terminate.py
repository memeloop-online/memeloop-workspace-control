import sys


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
    signal.alarm(5)  # Do not leave an exec waiting for a disconnected client.
    print(terminate(user, json.loads(sys.stdin.readline())))
