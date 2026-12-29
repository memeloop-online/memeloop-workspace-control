"""Offline MWC recovery bundles. See README.md for the operator contract."""

import argparse
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
from tempfile import TemporaryDirectory


INPUTS = ("release.json", "chart.tgz", "values.yaml", "secrets.yaml", "volumes.json")
DATABASE = {"sqlite": "control-plane.sqlite", "postgresql": "database.dump"}
VERSION = "SELECT max(version) FROM schema_migrations;"
IDENTITY = "SELECT installation_id FROM installation_metadata WHERE singleton = 1;"
SQLITE = ("sqlite3", "-batch", "-bail", "-init", "/dev/null", "-readonly")


def run(*args, env=None, cwd=None, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL):
    # Never forward native diagnostics: these can quote connection data or SQL.
    return subprocess.run(args, check=True, env=env, cwd=cwd, stdin=stdin,
                          stdout=stdout, stderr=subprocess.DEVNULL).stdout


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def release(root):
    data = json.loads((root / "release.json").read_bytes())
    for field in ("installationId", "version", "imageDigest", "mode"):
        if not data.get(field):
            raise ValueError
    return data


def verify_identity(rows, expected):
    if rows != [expected]:
        sys.exit("Database installation ID missing or inconsistent with release.json")


def sqlite_identity(path):
    return run(*SQLITE, path, IDENTITY, stdout=subprocess.PIPE).decode().splitlines()


def dump_identity(path):
    # Inspect the actual pg_dump snapshot, not a second connection to the source.
    # Default COPY columns are singleton, installation_id (a DNS label).
    sql = run("pg_restore", "--data-only", "--table=installation_metadata",
              "--file=-", path, stdout=subprocess.PIPE)
    return [line[2:].decode() for line in sql.splitlines() if line.startswith(b"1\t")]


def backup(args, work):
    for name in INPUTS:
        shutil.copyfile(args.inputs / name, work / name)
        if not (work / name).stat().st_size:
            raise ValueError

    mode = "sqlite" if args.sqlite else "postgresql"
    info = release(work)
    if info["mode"] != mode:
        raise ValueError
    db = DATABASE[mode]
    started = datetime.now(timezone.utc).isoformat()
    if args.sqlite:
        run(*SQLITE, args.sqlite.resolve(strict=True), f".backup {db}", cwd=work)
        verify_identity(sqlite_identity(work / db), info["installationId"])
    else:
        env = {"PATH": os.environ["PATH"], "PGSERVICE": "mwc",
               "PGSERVICEFILE": str(args.pg_service.resolve(strict=True))}
        run("pg_dump", "--no-password", "--format=custom", "--file", work / db, env=env)
        verify_identity(dump_identity(work / db), info["installationId"])

    manifest = {"format": 1, "started": started,
                "finished": datetime.now(timezone.utc).isoformat(),
                "sha256": {name: digest(work / name) for name in (*INPUTS, db)}}
    (work / "manifest.json").write_text(json.dumps(manifest, indent=2))
    with tarfile.open(work / "bundle.tar", "w") as archive:
        for name in ("manifest.json", *INPUTS, db):
            archive.add(work / name, arcname=name)
    with (work / "bundle.tar").open("rb") as src, (work / "bundle.age").open("xb") as dst:
        run("age", "-R", args.recipients, stdin=src, stdout=dst)
    with (work / "bundle.age").open("rb") as src, args.output.open("xb") as dst:
        shutil.copyfileobj(src, dst)
    print(digest(work / "bundle.age"))


def restore_postgres(target, expected_id):
    # No target DSN, inherited libpq configuration, shared socket or TCP listener.
    data = target / "pgdata"
    env = {"PATH": os.environ["PATH"], "LC_ALL": "C", "PGUSER": "postgres"}
    run("initdb", "-D", data, "-U", "postgres", "--encoding=UTF8", "--auth-host=reject",
        "--auth-local=trust", env=env)
    with (data / "postgresql.conf").open("a") as config:
        config.write("\nlisten_addresses = ''\nunix_socket_directories = '.'\n")
    env["PGHOST"] = str(data)
    ctl = ("pg_ctl", "-D", data, "-w")
    run(*ctl, "start", env=env)
    try:
        run("createdb", "mwc", env=env)
        run("pg_restore", "--single-transaction", "--no-owner", "--no-privileges",
            "--no-tablespaces", "--dbname=mwc", target / DATABASE["postgresql"], env=env)
        query = ("psql", "-XAt", "-d", "mwc", "-c")
        rows = run(*query, IDENTITY, env=env, stdout=subprocess.PIPE).decode().splitlines()
        verify_identity(rows, expected_id)
        return int(run(*query, VERSION, env=env, stdout=subprocess.PIPE))
    finally:
        run(*ctl, "stop", "-m", "fast", env=env)


def restore(args, work):
    # Pin a private copy before decryption: age recipients alone don't attest origin.
    ciphertext = work / "bundle.age"
    shutil.copyfile(args.bundle, ciphertext)
    if digest(ciphertext) != args.sha256:
        sys.exit("Ciphertext does not match the approved SHA-256")
    run("age", "-d", "-i", args.identity, "-o", work / "bundle.tar", ciphertext)
    with tarfile.open(work / "bundle.tar", "r:") as archive:
        for member in archive:
            if member.name not in (*INPUTS, *DATABASE.values(), "manifest.json") or not member.isfile():
                raise ValueError
            with (work / member.name).open("xb") as dst:
                shutil.copyfileobj(archive.extractfile(member), dst)

    manifest = json.loads((work / "manifest.json").read_bytes())
    info = release(work)
    mode = info["mode"]
    db = DATABASE[mode]
    if manifest["format"] != 1 or manifest["sha256"] != {
        name: digest(work / name) for name in (*INPUTS, db)
    }:
        raise ValueError

    target = args.target.absolute()
    target.mkdir(mode=0o700)
    for name in ("manifest.json", *INPUTS, db):
        shutil.copyfile(work / name, target / name)
    if mode == "sqlite":
        verify_identity(sqlite_identity(target / db), info["installationId"])
        rows = run(*SQLITE, target / db, "PRAGMA integrity_check; " + VERSION,
                   stdout=subprocess.PIPE).splitlines()
        if rows[:-1] != [b"ok"]:
            raise ValueError
        schema = int(rows[-1])
    else:
        schema = restore_postgres(target, info["installationId"])
    (target / "RESTORED").write_text(f"{mode} schema={schema}\n")
    print(f"Restored offline: {mode} schema={schema}")


def main():
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(required=True)
    save = commands.add_parser("backup")
    save.set_defaults(action=backup)
    source = save.add_mutually_exclusive_group(required=True)
    source.add_argument("--sqlite", type=Path)
    source.add_argument("--pg-service", type=Path)
    save.add_argument("--inputs", required=True, type=Path)
    save.add_argument("--recipients", required=True, type=Path)
    save.add_argument("--output", required=True, type=Path)
    load = commands.add_parser("restore")
    load.set_defaults(action=restore)
    load.add_argument("--bundle", required=True, type=Path)
    load.add_argument("--sha256", required=True)
    load.add_argument("--identity", required=True, type=Path)
    load.add_argument("--target", required=True, type=Path)
    args = parser.parse_args()
    try:
        if args.action is restore:
            scratch = args.target.absolute().parent
        else:
            scratch = os.environ.get("TMPDIR")
            if not scratch:
                sys.exit("Set TMPDIR to a private directory on encrypted storage for backup")
        with TemporaryDirectory(prefix="mwc-", dir=scratch) as work:
            args.action(args, Path(work).absolute())
    except FileExistsError:
        sys.exit("Refusing to overwrite an existing destination or duplicate file")
    except subprocess.CalledProcessError as error:
        sys.exit(f"{error.cmd[0]} failed (exit {error.returncode}); check private inputs and tool versions")
    except (OSError, ValueError, KeyError, TypeError, AttributeError, tarfile.TarError):
        sys.exit("Check input files, bundle integrity, free space and unused destination")


if __name__ == "__main__":
    main()
