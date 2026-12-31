"""Reduce private OpenSSH stderr to one fixed label for create and hot starts."""

import sys


def ssh_error_kind(stderr):
    # Both hops share stderr. Only the channel open error identifies a forward.
    text = stderr.lower()
    if b"open failed: connect failed: connection refused" in text:
        return "forward_connection_refused"
    if b"connection refused" in text:
        return "connection_refused"
    if b"host key verification failed" in text or b"remote host identification has changed" in text:
        return "host_pin"
    if b"permission denied (" in text or b"too many authentication failures" in text:
        return "auth"
    if b"timed out" in text or b"timeout" in text:
        return "timeout"
    return "other"


if __name__ == "__main__":
    # startup.sh wraps ssh in GNU timeout, which can expire without any stderr.
    print("timeout" if sys.argv[1] == "124" else ssh_error_kind(sys.stdin.buffer.read()))
