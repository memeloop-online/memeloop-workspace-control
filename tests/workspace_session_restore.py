"""Run inside the workspace image with an offline, standalone codex binary."""

import json
import os
from pathlib import Path
import signal
import subprocess
import tempfile
from uuid import uuid4


TOOL = "/usr/local/bin/mwc-session-restore"
CODEX = "/usr/local/bin/codex"
MARKER = "synthetic-" + uuid4().hex


def fixture(folder, uid, message=MARKER, hour="12"):
    # Based on Codex app-server/tests/common/rollout.rs, not a captured session.
    ts = f"2025-01-05T{hour}:00:00Z"
    path = folder / f"rollout-2025-01-05T{hour}-00-00-{uid}.jsonl"
    rows = [
        ("session_meta", {"id": uid, "session_id": uid, "timestamp": ts,
                          "cwd": "/", "originator": "codex", "cli_version": "0.0.0",
                          "source": "cli", "model_provider": "openai"}),
        ("response_item", {"type": "message", "role": "user",
                           "content": [{"type": "input_text", "text": message}]}),
        ("event_msg", {"type": "user_message", "message": message,
                       "text_elements": [], "local_images": []}),
    ]
    path.write_text("".join(json.dumps({"timestamp": ts, "type": kind, "payload": data})
                            + "\n" for kind, data in rows))
    return path


def invoke(env, expected, *args):
    run = subprocess.run([TOOL, *args], cwd=env["HOME"], env=env,
                         capture_output=True, timeout=15)
    assert not run.stderr and MARKER.encode() not in run.stdout
    result = json.loads(run.stdout)
    assert set(result) <= {"status", "operation", "uuid"}
    assert result["status"] == expected, f"{args[0]}: expected {expected}"
    assert run.returncode == (expected not in {"ready", "imported", "already_present",
                                               "rolled_back"})
    return result.get("operation")


def native_thread(env, uid, method):
    # Each connection starts a new server; only the disposable Home survives.
    server = subprocess.Popen([CODEX, "app-server"], cwd=env["HOME"], env=env,
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              stderr=subprocess.DEVNULL, text=True)

    def send(message):
        server.stdin.write(json.dumps(message) + "\n")
        server.stdin.flush()

    def request(number, method, params):
        send({"id": number, "method": method, "params": params})
        for line in server.stdout:
            reply = json.loads(line)
            if reply.get("id") == number and "method" not in reply:
                assert "result" in reply, f"{method} failed"
                return reply["result"]
        raise AssertionError(f"app-server exited during {method}")

    try:
        request(1, "initialize", {"clientInfo": {"name": "mwc_ci", "version": "1.0.0"}})
        send({"method": "initialized", "params": {}})
        params = {"threadId": uid}
        if method == "thread/read":
            params["includeTurns"] = True
        thread = request(2, method, params)["thread"]
        assert thread["id"] == uid and not thread["ephemeral"], f"{method}: wrong thread"
        assert any(item["type"] == "userMessage" and
                   any(part.get("text") == MARKER for part in item["content"])
                   for turn in thread["turns"] for item in turn["items"]), f"{method}: missing marker"
    finally:
        # Close stdio and drain notifications before reopening the same Home.
        try:
            server.communicate(timeout=5)
        except subprocess.TimeoutExpired:
            server.kill()
            server.communicate()


def exercise(root):
    archive = root / "archive"
    archive.mkdir()
    home = root / ".codex"
    env = {"HOME": str(root), "CODEX_HOME": str(home), "PATH": "/usr/local/bin:/usr/bin:/bin"}
    uid, other = str(uuid4()), str(uuid4())
    source = fixture(archive, uid)
    saved = source.read_bytes()
    source.with_suffix(".jsonl.bak").write_bytes(saved)
    duplicate = fixture(archive, uid, hour="13")
    invoke(env, "ambiguous_source", "inspect", archive, uid)
    duplicate.unlink()
    second = fixture(archive, other)
    invoke(env, "ready", "inspect", archive, uid)
    assert not home.exists()
    invoke(env, "missing_record", "inspect", archive, str(uuid4()))
    second.write_bytes(b"".join(second.read_bytes().splitlines(keepends=True)[1:]))
    invoke(env, "missing_metadata", "inspect", archive, other)
    second.write_bytes(saved)
    invoke(env, "id_mismatch", "import", archive, other)
    second.write_bytes(saved.splitlines(keepends=True)[0].replace(uid.encode(), other.encode()))
    invoke(env, "missing_history", "inspect", archive, other)
    second.write_bytes(second.read_bytes() + b'{"private":"' + MARKER.encode())
    invoke(env, "invalid_record", "import", archive, other)
    second.unlink()
    second.symlink_to(source)
    invoke(env, "unsafe_path", "import", archive, other)
    second.unlink()
    fixture(archive, other, "unselected")

    operation = invoke(env, "imported", "import", archive, uid)
    target = home / "sessions/2025/01/05" / source.name
    assert target.read_bytes() == saved and target.stat().st_mode & 0o777 == 0o600
    assert list(home.rglob("*.jsonl")) == [target]
    invoke(env, "already_present", "import", archive, uid)
    alternate = root / "alternate"
    alternate.mkdir()
    fixture(alternate, uid, "different", hour="11")
    invoke(env, "conflict", "import", alternate, uid)
    assert target.read_bytes() == saved
    invoke(env, "rolled_back", "rollback", operation)
    assert not target.exists() and source.read_bytes() == saved
    assert not (home / ".mwc-restores" / operation).exists()
    invoke(env, "not_found", "rollback", operation)
    backup = target.with_suffix(".jsonl.bak")
    backup.write_bytes(b"unrelated backup")
    lookalike = target.with_suffix(".jsonl.backup.jsonl")
    lookalike.write_bytes(saved)
    invoke(env, "ready", "inspect", archive, uid)
    assert backup.read_bytes() == b"unrelated backup" and lookalike.read_bytes() == saved
    backup.unlink()
    lookalike.unlink()

    archived = home / "archived_sessions"
    archived.mkdir()
    archived_file = fixture(archived, uid, "archived version", hour="09")
    invoke(env, "conflict", "inspect", archive, uid)
    archived_file.write_bytes(saved)
    invoke(env, "already_present", "import", archive, uid)
    archived_file.unlink()

    changed = invoke(env, "imported", "import", archive, other)
    modified = target.with_name(second.name)
    with modified.open("ab") as stream:
        stream.write(b"\n")
    invoke(env, "changed", "rollback", changed)
    assert modified.read_bytes() == second.read_bytes() + b"\n"
    replacement = modified.with_suffix(".new")
    replacement.write_bytes(second.read_bytes())
    replacement.replace(modified)
    invoke(env, "changed", "rollback", changed)
    assert modified.exists()

    invoke(env, "imported", "import", archive, uid)
    assert target.read_bytes() == saved
    version = subprocess.run([CODEX, "--version"], cwd=env["HOME"], env=env,
                             capture_output=True, timeout=10, check=True)
    assert version.stdout.strip() == b"codex-cli 0.180.0"
    native_thread(env, uid, "thread/read")
    native_thread(env, uid, "thread/resume")
    native_thread(env, uid, "thread/read")
    assert source.read_bytes() == saved


if __name__ == "__main__":
    signal.alarm(90)
    with tempfile.TemporaryDirectory(dir="/tmp") as temp:
        exercise(Path(temp))
    print("Synthetic rollout: original UUID and marker verified across read, resume and reconnect")
