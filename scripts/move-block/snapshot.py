"""Operator-side node entry point. One origin LV, one read-only snapshot per round."""

import argparse
import fcntl
import json
import os
import re
import signal
import stat
import subprocess
import sys
import uuid
from contextlib import contextmanager


def run(*cmd):
    return subprocess.check_output(cmd, text=True, timeout=90).strip()


def identity(vg, name):
    payload = run("lvs", "--reportformat", "json", "--units", "b", "--nosuffix",
                  "-o", "vg_name,lv_name,lv_uuid,lv_attr,lv_size,pool_lv,thin_id,origin_uuid,segtype",
                  f"{vg}/{name}")
    lv, = json.loads(payload)["report"][0]["lv"]
    if (lv["vg_name"], lv["lv_name"], lv["pool_lv"], lv["segtype"]) != (vg, name, "pool", "thin"):
        raise ValueError("unexpected LV identity")
    return {"vg": vg, "lv": name, "uuid": lv["lv_uuid"], "size": int(lv["lv_size"]),
            "thin_id": int(lv["thin_id"]), "origin": lv["origin_uuid"], "flags": lv["lv_attr"]}


def check_snapshot(args, origin, suffix):
    snap = identity(args.vg, f"mwc-{args.op.hex}-{suffix}")
    if (snap["origin"] != origin["uuid"] or snap["size"] != origin["size"]
            or snap["flags"][1] != "r" or snap["flags"][4] != "a"):
        raise ValueError("snapshot origin, size or read-only flag changed")
    return snap


def pool_fields(pool, command):
    line, = run("dmsetup", command, pool).splitlines()
    fields = line.split()
    if len(fields) < (12 if command == "status" else 7) or fields[2] != "thin-pool":
        raise ValueError("unexpected thin-pool table or status")
    return fields


def check_pool(vg, pool):
    payload = run("lvs", "--reportformat", "json", "-o",
                  "lv_attr,data_percent,metadata_percent", f"{vg}/pool")
    lv, = json.loads(payload)["report"][0]["lv"]
    flags = lv["lv_attr"]
    status = pool_fields(pool, "status")
    if (flags[:2] != "tw" or flags[4] != "a" or flags[8] != "-"
            or status[7] != "rw" or status[10] != "-"):
        raise ValueError("thin pool is not healthy and writable")

    # Snapshots share existing blocks. Leave headroom for COW and metadata,
    # not an entire origin LV's worth of free extents in the VG.
    table = pool_fields(pool, "table")
    for field, usage, low in (("data_percent", status[5], table[6]),
                              ("metadata_percent", status[4], status[11])):
        used, total = map(int, usage.split("/"))
        if not 0 <= float(lv[field]) < 95 or total - used <= int(low):
            raise ValueError(f"thin pool has insufficient space: {field}={lv[field]}")


def held_root(pool):
    root = pool_fields(pool, "status")[6]
    if root != "-" and not re.fullmatch(r"[1-9]\d*", root):
        raise ValueError("invalid held metadata root")
    return root


@contextmanager
def reserved_metadata(pool):
    with open(f"/run/mwc-{pool}.lock", "a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        table = pool_fields(pool, "table")
        if not re.fullmatch(r"\d+:\d+", table[3]):
            raise ValueError("unexpected pool device")
        device = "/dev/block/" + table[3]
        if not stat.S_ISBLK(os.stat(device).st_mode):
            raise ValueError("metadata device is missing")
        chunk_bytes = int(table[5]) * 512
        if held_root(pool) != "-":
            raise RuntimeError("pool metadata snapshot already reserved")
        # Defer TERM until reserve succeeds and cleanup is armed. A failed
        # reserve (including a race with another tool) never owns the root.
        previous_mask = signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGTERM})
        try:
            run("dmsetup", "message", pool, "0", "reserve_metadata_snap")
            root = None
            try:
                root = held_root(pool)
                if root == "-":
                    raise RuntimeError("reserved metadata snapshot is missing")
                signal.pthread_sigmask(signal.SIG_SETMASK, previous_mask)
                yield device, chunk_bytes
            finally:
                signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGTERM})
                if root in (None, "-") or held_root(pool) != root:
                    raise RuntimeError(f"{pool}: cannot verify metadata root; refusing to release")
                run("dmsetup", "message", pool, "0", "release_metadata_snap")
        finally:
            signal.pthread_sigmask(signal.SIG_SETMASK, previous_mask)


def thin_diff(pool, left, right):
    with reserved_metadata(pool) as (device, chunk_bytes):
        xml = run("thin_delta", "-m", "--thin1", str(left["thin_id"]), "--thin2",
                  str(right["thin_id"]), device)
    return {"chunk_bytes": chunk_bytes, "xml": xml}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("action", choices=["inspect", "create", "check", "diff", "release"])
    parser.add_argument("vg", choices=["mwc-home-thin", "mwc-scratch-thin"])
    parser.add_argument("lv", type=uuid.UUID)
    parser.add_argument("op", type=uuid.UUID)
    parser.add_argument("--origin")
    parser.add_argument("--round", type=int, choices=range(100))
    parser.add_argument("--snapshot")
    parser.add_argument("--previous")
    args = parser.parse_args()
    origin = identity(args.vg, str(args.lv))
    if args.action == "inspect":
        return origin
    if args.origin != origin["uuid"] or args.round is None:
        raise ValueError("operation has no matching origin")
    pool = args.vg.replace("-", "--") + "-pool-tpool"
    name = f"mwc-{args.op.hex}-{args.round}"
    if args.action == "create":
        check_pool(args.vg, pool)
        run("lvcreate", "-s", "-pr", "-kn", "-ay", "-n", name, f"{args.vg}/{args.lv}")
        return check_snapshot(args, origin, args.round)
    current = check_snapshot(args, origin, args.round)
    if args.action == "check":
        return current
    if current["uuid"] != args.snapshot:
        raise ValueError("snapshot identity changed")
    if args.action == "release":
        if current["flags"][5] == "o":
            raise ValueError("snapshot in use")
        run("lvremove", "-y", f"{args.vg}/{name}")
        return {"released": args.snapshot}
    previous = check_snapshot(args, origin, args.round - 1)
    if previous["uuid"] != args.previous:
        raise ValueError("previous snapshot identity changed")
    return thin_diff(pool, previous, current)


def terminate(signum, frame):
    raise SystemExit(128 + signum)


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, terminate)
    json.dump(main(), sys.stdout)
