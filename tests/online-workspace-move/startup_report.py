"""Private fixture joins; only allowlisted projections go to evidence."""

import json
import re
import sqlite3
import sys
from collections import defaultdict
from datetime import datetime
from pathlib import Path


PUBLISH_PHASES = (
    "get_volume", "get_lv_list", "prepare_target", "detect_filesystem", "check_mount",
    "wipefs", "format_and_mount", "mount", "chmod", "need_resize", "resize",
)


def database(data, mode="ro"):
    return sqlite3.connect(f"file:{data}/ci.sqlite?mode={mode}", uri=True)


def observe(data):
    # Only the disposable fixture DB. jobs.updated_at is overwritten on completion.
    with database(data, "rw") as db:
        db.executescript("""
            BEGIN;
            CREATE TABLE ci_queue (
                workspace TEXT PRIMARY KEY, job TEXT, inserted REAL, claimed REAL
            );
            CREATE TRIGGER ci_enqueue AFTER INSERT ON jobs
            WHEN NEW.kind = 'reconcile_workspace' AND NEW.status = 'pending'
            BEGIN
                INSERT OR IGNORE INTO ci_queue VALUES
                    (NEW.workspace_id, NEW.id, julianday('now'), NULL);
            END;
            CREATE TRIGGER ci_claim AFTER UPDATE OF status ON jobs
            WHEN NEW.kind = 'reconcile_workspace' AND NEW.status = 'running'
            BEGIN
                UPDATE ci_queue SET claimed = julianday('now')
                WHERE workspace = NEW.workspace_id AND job = NEW.id AND claimed IS NULL;
            END;
            COMMIT;
        """)


def recover(data, sample):
    request = json.loads((sample / "request.json").read_text())
    with database(data) as db:
        row = db.execute("""
            SELECT id, short_id FROM workspaces
            WHERE installation_id = 'online-startup-ci' AND organization_id = :organization_id
              AND owner_id = :owner_id AND name = :name AND template_id = :template_id
        """, request).fetchone()
    if not row or (data / "created" / row[0]).exists():
        raise SystemExit(1)
    pod = f"w-{row[1]}-0"
    print(row[0], pod, f"workspace-data-{pod}", f"w-{row[1]}-scratch", sep="\n")


def records(path):
    if not path.exists():
        return []
    return [json.loads(line) for line in path.read_text().splitlines() if line]


def span(start, end):
    if start is not None and end is not None and end >= start:
        return end - start
    return None


def publish_ms(events):
    def times(phase):
        return [datetime.fromisoformat(e["at"]) for e in events if e["phase"] == phase]

    start, end = times("node_publish_started"), times("node_publish_succeeded")
    if len(start) == len(end) == 1 and start[0] <= end[0]:
        return (end[0] - start[0]).total_seconds() * 1000
    return None


def distribution(values):
    values = sorted(v for v in values if v is not None and v >= 0)
    n = len(values)
    result = {"n": n}
    for p in (50, 95, 99):
        result[f"p{p}"] = values[(n * p - 1) // 100] if n else None
    return result


def sample_row(data, evidence, wave, index, cache, queue, storage, controller, seen):
    key = f"{wave}-{index}"
    log = records(evidence / f"{key}.jsonl")
    phases = {r["phase"]: r for r in log}
    posted = "post" in phases
    http = phases.get("post_response", {}).get("details", {}).get("http")
    transport = phases.get("post_transport_failure", {}).get("details") or {}
    post_timeout = transport.get("curl_exit") == 28
    clock = data / key / "observation-clock"
    owned = data / key / "owned"
    identity = clock.read_text().partition("\t")[0] if clock.exists() else None
    if not identity and owned.exists():
        identity = owned.read_text().partition("\n")[0]
    duplicate = "duplicate_workspace" in phases or identity in seen
    # Recovery confirms cleanup ownership only, never a successful POST.
    unique = bool(posted and identity and not duplicate)
    recovered = unique and "post_recovered" in phases
    created = unique and http == 201 and not recovered
    if created or recovered:
        seen.add(identity)
    success = created and "startup_succeeded" in phases
    failure = next((p for p in ("post_transport_failure", "post_rejected", "unexpected_storage")
                    if p in phases), "incomplete")
    if duplicate:
        failure = "duplicate_workspace"
    elif post_timeout:
        failure = "post_timeout"
    elif "startup_failed" in phases:
        failure = phases["startup_failed"]["details"]["reason"]

    def elapsed(phase):
        return phases.get(phase, {}).get("elapsed_ms")

    target = phases.get("post", {}).get("details", {}).get("target_node")
    pod = phases.get("observed_objects", {}).get("details", {}).get("pod", {})
    cleanup = phases.get("cleanup", {})
    return {
        "event": "startup_sample", "wave": wave, "sample": index,
        "posted": posted, "responded": http is not None, "http": http,
        "created": created, "recovered": recovered, "success": success,
        "post_timeout": post_timeout, "startup_timeout": failure == "deadline",
        "failure": None if success else failure,
        "ssh_attempts": sum(r["phase"] == "ssh_attempt" for r in log),
        "cleanup": cleanup.get("status", "missing"),
        "placement": {"pool": "default", "requested": target, "actual": pod.get("node"),
                      "admitted": phases.get("admitted_placement", {}).get("details")},
        "cache": cache.get((wave, target), "unknown"),
        "ms": {
            "post_response": elapsed("post_response"),
            "queue": queue.get(identity),
            "pod_to_scheduled_observed": span(elapsed("pod_created"), elapsed("PodScheduled")),
            "scheduled": elapsed("PodScheduled"),
            "home_bound": elapsed("home_bound"),
            "node_publish": publish_ms(storage),
            "pod_ready": elapsed("Ready"),
            "ready_committed": controller.get((wave, index)),
            "mwc_ready": elapsed("mwc_ready"),
            "first_strict_ssh": elapsed("strict_ssh"),
            "cleanup": cleanup.get("duration_ms"),
        },
    }


def summary(rows):
    return {
        "expected": len(rows),
        "posted": sum(r["posted"] for r in rows),
        "responded": sum(r["responded"] for r in rows),
        "created": sum(r["created"] for r in rows),
        "recovered": sum(r["recovered"] for r in rows),
        "post_timeout": sum(r["post_timeout"] for r in rows),
        "startup_timeout": sum(r["startup_timeout"] for r in rows),
        "succeeded": sum(r["success"] for r in rows),
        "failed": sum(not r["success"] for r in rows),
        "cleanup_unconfirmed": sum(r["cleanup"] != "deleted_pod_claims_and_pvs" for r in rows),
        **{unit: {name: distribution(r[unit][name] for r in rows if r["created"])
                  for name in rows[0][unit]}
           for unit in ("ms", "publish_us") if unit in rows[0]},
    }


def report(data, evidence):
    profile = records(evidence / "profile.jsonl")
    diagnostic = any(r["event"] == "publish_driver" for r in profile)
    cache = {(r["wave"], r["node"]): r["cache"] for r in profile if r["event"] == "image_cache"}
    controller = {}
    for row in records(evidence / "controller-phases.jsonl"):
        if row["event"] == "ready_committed":
            controller.setdefault((row["wave"], row["sample"]), row["elapsed_ms"])
    try:
        with database(data) as db:
            queue = dict(db.execute("""
                SELECT workspace, CAST(round((claimed - inserted) * 86400000) AS INTEGER)
                FROM ci_queue WHERE claimed >= inserted
            """))
    except sqlite3.Error:
        queue = {}

    seen = set()
    groups = defaultdict(list)
    with (evidence / "summary.jsonl").open("w") as output:
        for event in profile:
            if event["event"] != "wave_started":
                continue
            wave = event["wave"]
            storage = defaultdict(list)
            filename = "node-phases.jsonl" if wave == "16" else f"node-phases-{wave}.jsonl"
            for item in records(evidence / filename):
                if item["event"] == "storage_phase" and item["role"] == "home":
                    storage[item["sample"]].append(item)
            rows = []
            for i in range(1, event["expected"] + 1):
                row = sample_row(data, evidence, wave, i, cache, queue, storage[i], controller, seen)
                if diagnostic:
                    # Never combine stages from retries or a truncated log pair.
                    times = {}
                    if row["ms"]["node_publish"] is not None:
                        times = next(e.get("publish_us", {}) for e in storage[i]
                                     if e["phase"] == "node_publish_succeeded")
                    row["publish_us"] = {name: times.get(name) for name in PUBLISH_PHASES}
                print(json.dumps(row), file=output)
                rows.append(row)
                groups[re.sub(r"-r\d+$", "", wave), row["cache"]].append(row)
            print(json.dumps({"event": "wave_summary", "wave": wave, **summary(rows)}), file=output)
        for (scenario, temperature), rows in groups.items():
            print(json.dumps({"event": "scenario_summary", "scenario": scenario,
                              "cache": temperature, **summary(rows)}), file=output)


if __name__ == "__main__":
    {"observe": observe, "recover": recover, "report": report}[sys.argv[1]](*map(Path, sys.argv[2:]))
