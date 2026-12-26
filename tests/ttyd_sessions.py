"""Exercise the image's actual ttyd protocol from the Docker CI runner."""
import base64
import http.client
import os
import socket
import ssl
import sys
import time
from contextlib import contextmanager


port = int(sys.argv[1])
tls = None
if len(sys.argv) == 3:
    certs = sys.argv[2]
    tls = ssl.create_default_context(cafile=f"{certs}/server-ca.crt")
    tls.load_cert_chain(f"{certs}/client.crt", f"{certs}/client.key")


def send(sock, data):
    # Short, masked binary WebSocket frame.
    mask = os.urandom(4)
    payload = bytes(b ^ mask[i % 4] for i, b in enumerate(data))
    sock.sendall(bytes((0x82, 0x80 | len(data))) + mask + payload)


@contextmanager
def terminal():
    sock = socket.create_connection(("127.0.0.1", port), timeout=10)
    if tls:
        sock = tls.wrap_socket(sock, server_hostname="localhost")
    with sock:
        key = base64.b64encode(os.urandom(16)).decode()
        sock.sendall((
            f"GET /shell/test/ws?ticket=test HTTP/1.1\r\nHost: localhost:{port}\r\n"
            "Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\n"
            f"Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Protocol: tty\r\n\r\n"
        ).encode())
        with http.client.HTTPResponse(sock) as response:
            response.begin()
            assert response.status == 101, response.status
        send(sock, b'{"AuthToken":"","columns":80,"rows":24}')
        yield sock


def check_shell(sock, marker):
    # The command echo itself must not satisfy the assertion.
    send(sock, b"0printf 'mwc-%s-ok\\n' " + marker + b"\r")
    received = b""
    while b"mwc-" + marker + b"-ok" not in received:
        data = sock.recv(4096)
        assert data, "terminal disconnected before returning command output"
        received += data


started = time.monotonic()
with terminal() as first:
    check_shell(first, b"first")
    print(f"Cold {'mTLS' if tls else 'plain'} WebSocket to first shell output: {(time.monotonic() - started) * 1000:.1f} ms")
    with terminal() as second:
        check_shell(second, b"second")
    time.sleep(3)  # Longer than the worker's idle grace period.
    check_shell(first, b"still-open")
