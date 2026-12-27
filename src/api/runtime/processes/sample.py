import heapq
import time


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
        except PermissionError:
            return False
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
    # A natural exit is inconclusive. Only an explicitly denied send is False.
    if os.WIFSIGNALED(status) and os.WTERMSIG(status) == signal.SIGTERM:
        return True
    return None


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
    result = dict(rows=rows)
    if any("target" in row for row in rows):
        try:
            supported = can_signal_child()
            if supported:
                return result
            if supported is False:
                result["signal_denied"] = True
        except (AttributeError, OSError):
            pass
        for row in rows:
            row.pop("target", None)
    return result


def print_pressure():
    # The process and the cgroup2 mount must share the same namespace root.
    try:
        if read("/proc/self/cgroup") != b"0::/\n":
            return
        mounted = False
        for line in read("/proc/self/mountinfo").splitlines():
            fields = line.split()
            if fields[4] == b"/sys/fs/cgroup/io.pressure":
                return
            if fields[4] == b"/sys/fs/cgroup":
                if mounted or fields[3] != b"/" or b" - cgroup2 " not in line:
                    return
                mounted = True
        if mounted:
            pressure = read("/sys/fs/cgroup/io.pressure").decode("ascii")
            print("psi\t" + pressure, end="")
    except (OSError, UnicodeError, IndexError):
        pass


if __name__ == "__main__":
    print(json.dumps(sample(drop_privileges())))
    print_pressure()
