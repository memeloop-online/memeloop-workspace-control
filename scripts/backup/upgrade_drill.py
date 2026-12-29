"""CI only: run actual MWC builds against disposable, private databases."""

import argparse
import base64
from contextlib import contextmanager
import hashlib
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import secrets
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from uuid import uuid4


RECOVERY = Path(__file__).resolve().with_name("recovery.py")
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("mode", choices=("sqlite", "postgresql"))
parser.add_argument("build", type=Path)
parser.add_argument("--release-pair", action="store_true")
args = parser.parse_args()
MODE, BUILD = args.mode, args.build.resolve()
PAIR = json.loads((BUILD / "pair.json").read_bytes()) if args.release_pair else None
OLD_SCHEMA = PAIR["old"]["schema"] if args.release_pair else "34"
NEW_SCHEMA = PAIR["candidate"]["schema"] if args.release_pair else "35"
OLD = BUILD / "old"
CANDIDATE = BUILD / "candidate"
BASE = {"PATH": os.environ["PATH"], "LC_ALL": "C"}
SCHEMA = "SELECT max(version) FROM schema_migrations"
SETTINGS = ("SELECT job_worker_concurrency,cpu_overcommit_ratio "
            "FROM installation_runtime_settings WHERE installation_id='drill'")


def check(condition, message):
    if not condition:
        sys.exit(message)


def run(*cmd, env=BASE, data=None):
    result = subprocess.run(cmd, input=data, env=env, capture_output=True, timeout=90)
    check(result.returncode == 0, f"{Path(cmd[0]).name} failed ({result.returncode})")
    return result.stdout.strip()


@contextmanager
def database(root, fresh=False):
    if MODE == "sqlite":
        path = root / "control-plane.sqlite"
        yield f"sqlite://{path}?mode={'rwc' if fresh else 'rw'}", ("--sqlite", path)
        return

    data = root / "pgdata"
    if fresh:
        run("initdb", "-D", data, "-U", "postgres", "-E", "UTF8",
            "--auth-local=trust", "--auth-host=reject")
        with (data / "postgresql.conf").open("a") as config:
            config.write("\nlisten_addresses = ''\nunix_socket_directories = '.'\n")
    ctl = ("pg_ctl", "-D", data, "-w")
    # Do not leave a long-lived postgres process holding the capture pipes.
    run(*ctl, "start", "-l", "/dev/null")
    try:
        service = root / "service.conf"
        if fresh:
            run("createdb", "-h", data, "-U", "postgres", "mwc")
            service.write_text(f"[mwc]\nhost={data}\nuser=postgres\ndbname=mwc\n")
        # SQLx uses the absolute host parameter as a Unix socket directory.
        yield f"postgresql://postgres@drill.invalid/mwc?host={data}", ("--pg-service", service)
    finally:
        run(*ctl, "stop", "-m", "fast")


def sql(root, statement):
    if MODE == "sqlite":
        cmd = ("sqlite3", "-batch", "-bail", "-init", "/dev/null", root / "control-plane.sqlite")
    else:
        cmd = ("psql", "-XAtq", "-v", "ON_ERROR_STOP=1", "-h", root / "pgdata",
               "-U", "postgres", "-d", "mwc")
    return run(*cmd, data=(statement + ";\n").encode()).decode()


def config(root, url):
    values = json.loads((root / "values.yaml").read_bytes())
    keys = json.loads((root / "secrets.yaml").read_bytes())
    return dict(BASE, MWC_INSTALLATION_ID=values["installationId"], MWC_DATABASE_URL=url,
                MWC_KUBERNETES_ENABLED="false", MWC_ENCRYPTION_KEY=keys["encryption-key"],
                MWC_INTERNAL_AUTH_TOKEN=keys["internal-auth-token"])


@contextmanager
def server(env, binary=OLD):
    with socket.socket() as reservation:
        reservation.bind(("127.0.0.1", 0))
        port = reservation.getsockname()[1]
    proc = subprocess.Popen([binary, "serve"], env=dict(env, MWC_LISTEN_ADDRESS=f"127.0.0.1:{port}"),
                            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        for _ in range(150):
            check(proc.poll() is None, f"{binary.name} exited before readiness")
            try:
                with socket.create_connection(("127.0.0.1", port), timeout=1):
                    break
            except ConnectionRefusedError:
                time.sleep(0.1)
        else:
            sys.exit(f"{binary.name} did not bind")
        request(port, "/readyz")
        info = request(port, "/api/v1/system/info")
        expected_mode = "postgres" if MODE == "postgresql" else "sqlite"
        check(info["installation_id"] == "drill" and info["database_mode"] == expected_mode,
              f"{binary.name} is running with the wrong installation or backend")
        yield port
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=15)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
            sys.exit(f"{binary.name} did not quiesce")


def request(port, path, token=None, method="GET", body=None, status=200):
    headers = {}
    if token:
        headers["Authorization"] = "Bearer " + token
    if body is not None:
        headers.update({"Content-Type": "application/json", "Idempotency-Key": str(uuid4())})
    conn = HTTPConnection("127.0.0.1", port, timeout=10)
    try:
        conn.request(method, path, json.dumps(body) if body is not None else None, headers)
        response = conn.getresponse()
        check(response.status == status, f"{method} {path}: expected {status}, got {response.status}")
        if status in (200, 201):
            return json.loads(response.read())
    finally:
        conn.close()


def read_key(port, member, name):
    return request(port, "/api/v1/me/api-keys", member, "POST",
                   {"name": name, "scopes": ["read_workspace"],
                    "expires_at": int(time.time()) + 3600}, 201)


def seed_users(env):
    admin, member = secrets.token_hex(32), secrets.token_hex(32)
    for name, token, flags in (("Owner", admin, ["--system-admin"]), ("Member", member, [])):
        run(OLD, "admin", "create-user", "--display-name", name, *flags,
            env=dict(env, MWC_ADMIN_TOKEN=token))
    with server(env) as port:
        owner = request(port, "/api/v1/me", admin)["user_id"]
        user = request(port, "/api/v1/me", member)["user_id"]
        org = request(port, "/api/v1/organizations", admin, "POST",
                      {"name": "Drill", "owner_user_id": owner}, 201)["id"]
        request(port, f"/api/v1/organizations/{org}/members/{user}", admin, "PUT",
                {"role": "member"}, 204)
        key = read_key(port, member, "revoke")
        check(request(port, "/api/v1/me", key["token"])["user_id"] == user, "Key never worked")
        request(port, f"/api/v1/me/api-keys/{key['id']}", member, "DELETE", status=204)
        witness = (user, org, member, key)
        verify_login(port, *witness)
        # Readable user configuration still uses MWC's encrypted injection store.
        value = {"encoding": "utf8", "value": secrets.token_hex(24)}
        request(port, f"/api/v1/injections/user/{user}/drill", member, "PUT",
                {"key": "drill", "kind": "environment_variable", "target": "DRILL_WITNESS",
                 "value": value, "sensitive": False, "locked": False, "version": 0})
        return witness, value


def verify_login(port, user, org, member, revoked):
    me = request(port, "/api/v1/me", member)
    check(me["user_id"] == user and not me["system_admin"], "Member identity changed")
    check(me["memberships"] == [{"organization_id": org, "role": "member"}],
          "Organization membership changed")
    request(port, "/api/v1/me", revoked["token"], status=401)


def seed_rows(root, user, org):
    # Only storage witnesses; this drill never provisions a Pod or a volume.
    workspace, job = uuid4(), uuid4()
    home = {"namespace": "memeloop-workspace-control", "claim_name": "drill-home",
            "claim_uid": str(uuid4()), "capacity_gib": 10}
    (root / "volumes.json").write_text(json.dumps([{
        "workspaceId": str(workspace), "role": "home", "pvc": home, "pv": "drill-pv",
        "storageClass": "drill-local", "node": "drill-node", "volumeHandle": "drill-volume",
        "backupId": "synthetic-only", "backupTime": int(time.time()),
    }]))
    snapshot = json.dumps({
        "apiVersion": "workspace.memeloop.dev/v1", "kind": "WorkspaceTemplate",
        "metadata": {"name": "witness"},
        "spec": {"image": "example.invalid/drill:1", "access_mode": "internal",
                 "workspace_user": "workspace", "workspace_home": "/workspace",
                 "resources": {"cpu_millis": 1000, "memory_mib": 1024, "gpu_count": 0, "disk_gib": 10},
                 "pod_requests": {"cpu_millis": 1000, "memory_mib": 1024},
                 "storage_policy": {"temporary_storage_gib": 1, "use_longhorn": False}},
    })
    sql(root, f"""
        INSERT INTO workspaces (id,installation_id,short_id,organization_id,owner_id,name,
            image,access_mode,state,cpu_millis,memory_mib,gpu_count,disk_gib,
            temporary_storage_gib,node_pool,generation,created_at,updated_at,template_snapshot_yaml,
            home_pvc_namespace,home_pvc_name,home_pvc_uid,home_pvc_capacity_gib)
        VALUES ('{workspace}','drill','{workspace.hex[-16:]}','{org}','{user}','witness',
            'example.invalid/drill:1','internal','stopped',1000,1024,0,10,1,'default',1,1,1,'{snapshot}',
            '{home["namespace"]}','{home["claim_name"]}','{home["claim_uid"]}',10);
        INSERT INTO jobs (id,installation_id,kind,workspace_id,payload_json,status,
            available_at,attempts,created_at,updated_at)
        VALUES ('{job}','drill','reconcile_workspace','{workspace}','{{}}','failed',1,3,1,1);
        INSERT INTO installation_runtime_settings
            (installation_id,job_worker_concurrency,updated_at,cpu_overcommit_ratio)
        VALUES ('drill',7,1,12) ON CONFLICT (installation_id)
        DO UPDATE SET job_worker_concurrency=7,cpu_overcommit_ratio=12
    """)
    return workspace, job


def verify_rows(root, user, org, workspace, job):
    row = sql(root, f"""SELECT w.id,w.short_id,w.owner_id,w.organization_id,j.id,j.status,j.attempts
        FROM workspaces w JOIN jobs j ON j.workspace_id=w.id
        WHERE w.installation_id='drill' AND j.installation_id='drill' AND j.id='{job}'""")
    check(row == f"{workspace}|{workspace.hex[-16:]}|{user}|{org}|{job}|failed|3",
          "Workspace identity or failed job changed")
    check(sql(root, SETTINGS) == "7|12", "Original runtime settings lost")


def verify_restored(root, port, login, rows, value):
    user, org, member, revoked = login
    workspace, _ = rows
    verify_login(port, *login)
    check(sql(root, f"SELECT count(*) FROM user_api_keys WHERE id='{revoked['id']}' "
                    "AND revoked_at IS NOT NULL") == "1", "Revocation record missing")
    check(request(port, f"/api/v1/injections/user/{user}/drill/value", member) == value,
          "Original encrypted user configuration did not round-trip")
    verify_rows(root, user, org, *rows)
    volume, = json.loads((root / "volumes.json").read_bytes())
    item = request(port, f"/api/v1/workspaces/{workspace}", member)["workspace"]
    check(item["id"] == str(workspace) == volume["workspaceId"]
          and item["short_id"] == workspace.hex[-16:] and item["state"] == "stopped"
          and item["organization_id"] == org and item["owner_id"] == user
          and item["home_volume_binding"] == volume["pvc"], "Workspace or Home reference changed")


def fail_upgrade(root, env):
    # main() commits migrations before serve() attempts to bind the listener.
    with socket.socket() as blocker:
        blocker.bind(("127.0.0.1", 0))
        blocker.listen()
        address = f"127.0.0.1:{blocker.getsockname()[1]}"
        result = subprocess.run([CANDIDATE, "serve"], capture_output=True,
                                env=dict(env, MWC_LISTEN_ADDRESS=address), timeout=60)
    check(result.returncode != 0 and b"AddrInUse" in result.stderr,
          "Expected candidate failure at listener bind")
    check(sql(root, SCHEMA) == NEW_SCHEMA, f"Expected schema {NEW_SCHEMA} after bind failure")
    # Both values exceed the historical schema 34 CHECK constraints. On same-schema
    # releases this is a divergence witness only, not evidence of a migration.
    sql(root, "UPDATE installation_runtime_settings SET job_worker_concurrency=257,"
              "cpu_overcommit_ratio=1001 WHERE installation_id='drill'")
    check(sql(root, SETTINGS) == "257|1001", "Failed clone did not retain changed settings")


def write_inputs(root):
    if PAIR:
        release = PAIR["old"]
    else:
        release = {"imageDigest": json.loads((BUILD / "old.json").read_bytes())["containerimage.digest"],
                   "version": (BUILD / "old.sha").read_text().strip()}
    with OLD.open("rb") as binary:
        binary_hash = hashlib.file_digest(binary, "sha256").hexdigest()
    (root / "release.json").write_text(json.dumps({
        "installationId": "drill", "mode": MODE, **release,
        "binarySHA256": binary_hash,
    }))
    (root / "values.yaml").write_text(json.dumps({
        "installationId": "drill", "mode": MODE,
        "image": {"repository": release.get("imageRepository", "mwc-drill"), "digest": release["imageDigest"]},
    }))
    (root / "secrets.yaml").write_text(json.dumps({
        "encryption-key": base64.b64encode(secrets.token_bytes(32)).decode(),
        "internal-auth-token": secrets.token_hex(32),
    }))
    if PAIR:
        chart = BUILD / "chart.tgz"
    else:
        chart, = BUILD.glob("*.tgz")
    shutil.copyfile(chart, root / "chart.tgz")


def drill():
    source, failed, recovered = (Path.cwd() / name for name in ("source", "failed", "recovered"))
    source.mkdir()
    write_inputs(source)
    run("age-keygen", "-o", "identity")
    Path("recipients").write_bytes(run("age-keygen", "-y", "identity") + b"\n")
    marker = "SELECT count(*) FROM users WHERE display_name='AfterPoint'"
    with database(source, fresh=True) as (url, args):
        login, value = seed_users(config(source, url))
        user, org, member, _ = login
        rows = seed_rows(source, user, org)
        verify_rows(source, user, org, *rows)
        check(sql(source, SCHEMA) == OLD_SCHEMA, f"Expected original schema {OLD_SCHEMA}")
        print(f"{MODE}: old build ready; schema {OLD_SCHEMA}, member login, working then revoked key", flush=True)
        digest = run(sys.executable, RECOVERY, "backup", "--inputs", source, *args,
                     "--recipients", "recipients", "--output", "point.age").decode()

    def restore(target):
        run(sys.executable, RECOVERY, "restore", "--bundle", "point.age", "--identity", "identity",
            "--sha256", digest, "--target", target)
        for name in ("release.json", "secrets.yaml", "values.yaml", "chart.tgz", "volumes.json"):
            check((target / name).read_bytes() == (source / name).read_bytes(),
                  f"Restored {name} differs")

    restore(failed)
    with database(failed) as (url, _):
        env = config(failed, url)
        run(OLD, "admin", "create-user", "--display-name", "AfterPoint",
            env=dict(env, MWC_ADMIN_TOKEN=secrets.token_hex(32)))
        check(sql(failed, SCHEMA) == OLD_SCHEMA and sql(failed, marker) == "1", "Missing later write")
        fail_upgrade(failed, env)
        check(sql(failed, marker) == "1", "Later write lost during startup")
        transition = (f"unchanged schema {OLD_SCHEMA} (no migration)" if OLD_SCHEMA == NEW_SCHEMA
                      else f"schema {OLD_SCHEMA} -> {NEW_SCHEMA}")
        print(f"{MODE}: clone A {transition}; bind failed; later write present", flush=True)

        restore(recovered)
        with database(recovered) as (old_url, _):
            check(sql(recovered, SCHEMA) == OLD_SCHEMA, "Unexpected recovered schema")
            with server(config(recovered, old_url)) as port:
                verify_restored(recovered, port, login, rows, value)
            check(sql(recovered, SCHEMA) == OLD_SCHEMA and sql(recovered, marker) == "0",
                  "Recovered copy not at original point")
        check(sql(failed, SCHEMA) == NEW_SCHEMA and sql(failed, marker) == "1"
              and sql(failed, SETTINGS) == "257|1001", "Failed copy modified")
    print(f"{MODE}: clone B ready on old build; schema {OLD_SCHEMA}, member, revocation, workspace, "
          f"failed job and config verified; later write absent; clone A still at {NEW_SCHEMA}")

    upgraded = Path.cwd() / "upgraded"
    restore(upgraded)
    with database(upgraded) as (url, _):
        check(sql(upgraded, SCHEMA) == OLD_SCHEMA and sql(upgraded, marker) == "0",
              "Clone C did not start at the original recovery point")
        env = config(upgraded, url)
        with server(env, CANDIDATE) as port:
            check(sql(upgraded, SCHEMA) == NEW_SCHEMA, f"Normal upgrade did not reach schema {NEW_SCHEMA}")
            verify_restored(upgraded, port, login, rows, value)
            created = read_key(port, member, "after-upgrade")
            check(request(port, "/api/v1/me", created["token"])["user_id"] == user,
                  "New member key did not work before restart")
        # Restart only MWC, without restoring or reseeding the upgraded database.
        with server(env, CANDIDATE) as port:
            verify_restored(upgraded, port, login, rows, value)
            item = request(port, f"/api/v1/workspaces/{rows[0]}", created["token"])["workspace"]
            check(item["id"] == str(rows[0]), "New member key failed after restart")
        check(sql(upgraded, SCHEMA) == NEW_SCHEMA and sql(upgraded, marker) == "0",
              "Clone C changed schema or inherited clone A's later write")
    print(f"{MODE}: clone C upgraded and restarted; {transition}; member, revoked key, workspace, "
          "Home reference, encrypted configuration and new read key verified")


if __name__ == "__main__":
    os.umask(0o077)
    with tempfile.TemporaryDirectory(prefix="mwc-drill-", dir="/tmp") as scratch:
        BASE["TMPDIR"] = scratch
        os.chdir(scratch)
        drill()
