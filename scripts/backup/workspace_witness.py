"""Exercise one real workspace across a disposable K3s Helm upgrade and restore."""

import argparse
from contextlib import contextmanager
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import re
import secrets
import select
import subprocess
import time
from uuid import uuid4


PHASES = ("seed", "upgrade", "restart", "restore")
BASELINE = {"job_worker_concurrency": 3, "cpu_overcommit_ratio": 12}
MARKER = {**BASELINE, "job_worker_concurrency": 5}


def check(condition, message):
    if not condition:
        raise SystemExit(message)


def api(path, method="GET", body=None, *, token=None, status=200):
    headers = {"Authorization": "Bearer " + (admin if token is None else token)}
    if method != "GET":
        headers["Idempotency-Key"] = str(uuid4())
    if body is not None:
        headers["Content-Type"] = "application/json"
    conn = HTTPConnection("127.0.0.1", port, timeout=20)
    try:
        conn.request(method, "/api/v1/" + path, None if body is None else json.dumps(body), headers)
        response = conn.getresponse()
        check(response.status == status, f"{method} {path}: expected {status}, got {response.status}")
        if status in (200, 201):
            return json.load(response)
    finally:
        conn.close()


def settings(expected, *, write=False):
    if write:
        api("admin/scaling", "PUT", expected)
    current = api("admin/scaling")
    check(all(current[k] == v for k, v in expected.items()), "Wrong persisted scaling settings")


def injection():
    return f"injections/user/{state['member']}/recovery"


def seed_member():
    owner = api("me")["user_id"]
    org = api("organizations", "POST", {"name": "Recovery", "owner_user_id": owner}, status=201)
    token = secrets.token_hex(32)
    member = api("admin/users", "POST", {
        "display_name": "Recovery Member", "token": token, "organization_id": org["id"],
        "organization_role": "member", "system_admin": False,
    }, status=201)
    key = api("me/api-keys", "POST", {
        "name": "revoke", "scopes": ["read_workspace"], "expires_at": int(time.time()) + 7200,
    }, token=token, status=201)
    check(api("me", token=key["token"])["user_id"] == member["id"], "Test key never worked")
    api("me/api-keys/" + key["id"], "DELETE", token=token, status=204)
    state.update(admin_id=owner, member=member["id"], org=org["id"], token=token,
                 revoked=key["token"], expiry=key["expires_at"], value=secrets.token_hex(24))
    api(injection(), "PUT", {
        "key": "recovery", "kind": "environment_variable", "target": "RECOVERY_WITNESS",
        "value": {"encoding": "utf8", "value": state["value"]},
        "sensitive": False, "locked": False, "version": 0,
    }, token=token)


def verify_member():
    check(api("me")["user_id"] == state["admin_id"], "Bootstrap identity changed")
    me = api("me", token=state["token"])
    check(me["user_id"] == state["member"] and not me["system_admin"] and
          me["memberships"] == [{"organization_id": state["org"], "role": "member"}],
          "Member identity or role changed")
    check(time.time() < state["expiry"], "Revocation witness has expired")
    api("me", token=state["revoked"], status=401)
    value = api(injection() + "/value", token=state["token"])
    check(value == {"encoding": "utf8", "value": state["value"]}, "Injection decryption failed")


def create_workspace():
    api("admin/images", "PUT", {"image": image})
    document = {
        "apiVersion": "workspace.memeloop.dev/v1", "kind": "WorkspaceTemplate",
        "metadata": {"name": "Recovery SSH"},
        "spec": {
            "image": image, "access_mode": "internal", "restricted_ssh": True,
            "workspace_user": "workspace", "workspace_home": "/workspace",
            "resources": {"cpu_millis": 2000, "memory_mib": 4096, "gpu_count": 0, "disk_gib": 2},
            "pod_requests": {"cpu_millis": 1000, "memory_mib": 1024},
            "storage_policy": {"temporary_storage_gib": 0},
        },
    }
    template = api("templates", "POST", {"yaml": json.dumps(document)}, status=201)
    subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", root / "client"],
                   check=True, capture_output=True)
    ssh_key = {
        "key": "recovery-ssh", "kind": "ssh_public_key", "target": "/workspace/.ssh/authorized_keys",
        "value": {"encoding": "utf8", "value": (root / "client.pub").read_text()},
        "sensitive": False, "locked": False, "version": 1,
    }
    ws = api("workspaces", "POST", {
        "name": "recovery", "organization_id": state["org"], "owner_id": state["member"],
        "template_id": template["id"], "inline_workspace_injections": [ssh_key],
        "user_injection_refs": ["recovery"],
    }, token=state["token"], status=201)["workspace"]
    state.update(workspace=ws["id"], template=template["id"], pod=f"w-{ws['short_id']}-0",
                 image=image, content=secrets.token_hex(256))


def workspace_path():
    return "workspaces/" + state["workspace"]


def wait_for(expected):
    deadline = time.monotonic() + 240
    while time.monotonic() < deadline:
        detail = api(workspace_path(), token=state["token"])
        ws = detail["workspace"]
        check(ws["id"] == state["workspace"] and ws["owner_id"] == state["member"]
              and ws["organization_id"] == state["org"] and ws["template_id"] == state["template"]
              and ws["restricted_ssh"] and ws["image"] == state["image"] == image,
              "Workspace identity or profile changed")
        if ws["state"] == expected:
            check(any(item["source"] == "user" and item["key"] == "recovery"
                      for item in detail["injection_sources"]), "Workspace lost the user injection")
            return detail
        check(ws["state"] != "failed", "Workspace failed")
        time.sleep(1)
    raise SystemExit(f"Timed out waiting for workspace {expected}")


def action(name):
    api(workspace_path() + "/actions/" + name, "POST", token=state["token"], status=202)


def resource(kind, name, *, optional=False):
    flags = ["--ignore-not-found"] if optional else []
    raw = subprocess.run([*kubectl, "get", kind, name, "-o", "json", *flags],
                         check=True, capture_output=True, timeout=20).stdout
    return json.loads(raw) if raw else None


def binding():
    claim = "workspace-data-" + state["pod"]
    pvc = resource("pvc", claim)
    volume = pvc["spec"]["volumeName"]
    pv = resource("pv", volume)
    ref = pv["spec"]["claimRef"]
    check(all(obj["status"]["phase"] == "Bound" and not obj["metadata"].get("deletionTimestamp")
              for obj in (pvc, pv)), "Storage is not stably bound")
    check((ref["namespace"], ref["name"], ref["uid"]) == (namespace, claim, pvc["metadata"]["uid"]),
          "PV does not reference the original claim")
    identity = {
        "workspaceId": state["workspace"], "role": "home", "namespace": namespace,
        "pvc": claim, "pvcUid": ref["uid"], "pv": volume, "pvUid": pv["metadata"]["uid"],
        "storageClass": pvc["spec"]["storageClassName"],
    }
    check(identity == state.setdefault("binding", identity), "Workspace PVC/PV changed")
    return claim


def running_pod():
    pod = resource("pod", state["pod"])
    claims = [v["persistentVolumeClaim"]["claimName"] for v in pod["spec"]["volumes"]
              if "persistentVolumeClaim" in v]
    check(claims == [binding()], "Unexpected workspace mount")
    check(not pod["metadata"].get("deletionTimestamp"), "Workspace Pod terminating")
    return pod["metadata"]["uid"], pod["spec"]["nodeName"]


@contextmanager
def forward(remote_port):
    command = [*kubectl, "port-forward", "--address=127.0.0.1", "pod/" + state["pod"], f":{remote_port}"]
    with subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True) as proc:
        try:
            check(select.select([proc.stdout], [], [], 20)[0], "SSH port-forward timeout")
            match = re.fullmatch(r"Forwarding from 127\.0\.0\.1:(\d+) -> \d+", proc.stdout.readline().strip())
            check(match, "SSH port-forward failed")
            yield match[1]
        finally:
            proc.terminate()


def verify_ssh(connection):
    pin = {k: connection[k] for k in ("host_key_alias", "known_hosts_entry", "user", "port")}
    known = root / "known_hosts"
    if phase == "seed":
        state["ssh"] = pin
        known.write_text(pin["known_hosts_entry"] + "\n")
    check(pin == state["ssh"], "SSH identity changed")
    with forward(pin["port"]) as local_port:
        command = [
            "ssh", "-F", "/dev/null", "-T", "-o", "BatchMode=yes", "-o", "ConnectTimeout=4",
            "-o", "IdentitiesOnly=yes", "-o", "IdentityAgent=none", "-o", "StrictHostKeyChecking=yes",
            "-o", f"UserKnownHostsFile={known}", "-o", "GlobalKnownHostsFile=/dev/null",
            "-o", "HostKeyAlias=" + pin["host_key_alias"], "-i", root / "client",
            "-p", local_port, "-l", pin["user"], "127.0.0.1",
        ]
        deadline = time.monotonic() + 35
        while subprocess.run([*command, "true"], capture_output=True, timeout=15).returncode:
            check(time.monotonic() < deadline, "Pinned SSH login failed")
            time.sleep(1)
        # Never rewrite the witness on upgrade, restart or restore.
        content = state["content"].encode()
        if phase == "seed":
            subprocess.run([*command, 'set -C; umask 077; cat > "$HOME/.recovery-witness"'],
                           input=content, check=True, capture_output=True, timeout=15)
        result = subprocess.run([*command, 'test "$(id -u)" = 1000 && cat "$HOME/.recovery-witness"'],
                                check=True, capture_output=True, timeout=15)
        check(result.stdout == content, "Workspace file changed")


def stopped():
    wait_for("stopped")
    check(resource("pod", state["pod"], optional=True) is None, "Stopped workspace still has a Pod")
    binding()


def run():
    if phase == "seed":
        seed_member()
    verify_member()
    settings(MARKER if phase == "restart" else BASELINE, write=phase == "seed")
    if phase == "seed":
        create_workspace()

    if phase in ("upgrade", "restore"):
        stopped()
        action("start")
    detail = wait_for("ready")
    pod_uid, node = running_pod()
    previous = state.setdefault("pods", {})
    if phase in ("upgrade", "restore"):
        check(pod_uid not in previous.values(), "Expected a fresh workspace Pod")
    verify_ssh(detail["ssh_connection"])
    check(running_pod() == (pod_uid, node), "Pod changed during SSH verification")
    previous[phase] = pod_uid

    if phase == "upgrade":
        settings(MARKER, write=True)
    if phase in ("seed", "restart"):
        action("stop")
        stopped()
    state["phase"] = phase
    (root / "state.json").write_text(json.dumps(state))
    print(json.dumps({"phase": phase, "workspace": state["workspace"], "podUid": pod_uid, "node": node,
                      "pvcUid": state["binding"]["pvcUid"], "pvUid": state["binding"]["pvUid"],
                      "stopped": phase in ("seed", "restart")}))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("phase", choices=PHASES)
    parser.add_argument("root", type=Path)
    args = parser.parse_args()
    phase = args.phase
    os.umask(0o077)
    try:
        origin = re.fullmatch(r"http://127\.0\.0\.1:(\d+)", os.environ["MWC_TEST_ORIGIN"])
        check(origin, "Expected loopback MWC_TEST_ORIGIN")
        port = int(origin[1])
        admin = os.environ.pop("MWC_TEST_API_KEY")
        namespace = os.environ["MWC_TEST_NAMESPACE"]
        image = os.environ["MWC_TEST_IMAGE"]
        check(re.fullmatch(r".+@sha256:[0-9a-f]{64}", image), "Expected pinned workspace image")
        kubectl = ["kubectl", "--kubeconfig", os.environ["KUBECONFIG"], "-n", namespace]
        root = args.root.resolve() / "witness"
        if phase == "seed":
            root.mkdir(mode=0o700, exist_ok=True)
            check(not any(root.iterdir()), "Expected an empty witness directory")
            state = {}
        else:
            state = json.loads((root / "state.json").read_text())
            check(state["phase"] == PHASES[PHASES.index(phase) - 1], "Unexpected witness phase order")
        run()
    except Exception as error:
        # Never print response bodies, subprocess output, credentials or fixture data.
        raise SystemExit(f"{phase} witness failed: {type(error).__name__}") from None
