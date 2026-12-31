"""Summarize one anonymized acceptance batch from JSONL on stdin. No live probes."""

import json
import math
import sys
from collections import Counter, defaultdict
from statistics import median

from startup_report import distribution

INDICES = {"round": ("wave", "sample", "cycle"), "cleanup": ("wave", "sample"),
           "wave_end": ("wave",)}


def timing(values):
    values = list(values)
    return {"n": len(values), "median": median(values) if values else None,
            "p95": distribution(values)["p95"]}


def duration(value):
    return type(value) in (int, float) and math.isfinite(value) and value >= 0


def round_issue(row, route, cycle):
    if row.get("route") != route:
        return "wrong_route"
    if row.get("ssh_ok") is not True:
        return "ssh_failed"
    if type(row.get("attempts")) is not int or row["attempts"] != 1:
        return "not_first_attempt"
    times = [row.get(k) for k in ("ack_ms", "ready_ms", "command_ms")]
    if not all(map(duration, times)) or not times[0] <= times[1] <= times[2]:
        return "invalid_timing"
    if cycle and not duration(row.get("stop_ms")):
        return "invalid_stop"
    return None


def report(events):
    events = iter(events)
    plan = next(events, None)
    if not isinstance(plan, dict) or plan.get("event") != "plan":
        raise ValueError("expected plan first")
    scenario, route = plan["scenario"], plan["route"]
    waves, samples, cycles = plan["waves"], plan["samples"], plan["cycles"]
    if (scenario not in ("lifecycle", "hot") or route not in ("proxyjump", "pod_forward")
            or not all(type(n) is int and n > 0 for n in (waves, samples))
            or type(cycles) is not int or cycles < (1 if scenario == "hot" else 0)):
        raise ValueError("invalid batch plan")

    slots = defaultdict(list)
    counts = Counter()
    problems, cleanup = [], []
    for row in events:
        kind = row["event"]
        # A cycle belongs to a connection, never to a cleanup receipt.
        fields = INDICES[kind]
        if any(type(row.get(k)) is not int for k in fields) or any(
                k in row for k in INDICES["round"] if k not in fields):
            raise ValueError("invalid receipt index")
        slot = (kind, *(row[k] for k in fields))
        if kind != "wave_end" and ("wave_end", row["wave"]) in slots:
            cleanup.append([*slot, "after_wave_end"])
        elif kind == "round" and ("cleanup", row["wave"], row["sample"]) in slots:
            cleanup.append([*slot, "after_cleanup"])
        slots[slot].append(row)
        counts[kind] += 1

    def one(kind, *indices):
        rows = slots.pop((kind, *indices), [])
        if len(rows) == 1:
            return rows[0]
        issues = problems if kind == "round" else cleanup
        issues.append([kind, *indices, "missing" if not rows else "duplicate"])
        return None

    rounds = []
    groups = {"create": [], "start": []}
    for wave in range(1, waves + 1):
        for cycle in range(cycles + 1):
            phase = "start" if cycle else "create"
            received = passed = 0
            for sample in range(1, samples + 1):
                row = one("round", wave, sample, cycle)
                if row is None:
                    continue
                received += 1
                reason = round_issue(row, route, cycle)
                if reason:
                    problems.append(["round", wave, sample, cycle, reason])
                    continue
                passed += 1
                groups[phase].append(row)
            rounds.append({"wave": wave, "cycle": cycle, "phase": phase, "expected": samples,
                           "unique": received, "first_ssh": passed})

        # A retained workspace can have many successful starts but only one final cleanup.
        for sample in range(1, samples + 1):
            row = one("cleanup", wave, sample)
            if row is not None:
                for field in ("objects", "volumes"):
                    if row.get(field) is not True:
                        cleanup.append(["cleanup", wave, sample, field])
        end = one("wave_end", wave)
        if end is None:
            continue
        if end.get("complete") is not True:
            problems.append(["wave_end", wave, "incomplete"])
        for field in ("credentials", "baseline"):
            if end.get(field) is not True:
                cleanup.append(["wave_end", wave, field])

    for slot in slots:
        # Extra samples may represent additional objects outside the cleanup plan.
        cleanup.append([*slot, "unplanned"])
    metrics = {}
    for phase, rows in groups.items():
        stages = ["ack_ms", "ready_ms", "command_ms"]
        if phase == "start":
            stages.append("stop_ms")
        metrics[phase] = {k: timing(r[k] for r in rows) for k in stages}
        metrics[phase]["ready_to_command_ms"] = timing(r["command_ms"] - r["ready_ms"] for r in rows)

    return {
        "scenario": scenario, "route": route, "waves": waves, "samples": samples, "cycles": cycles,
        "expected": {"round": waves * samples * (cycles + 1), "cleanup": waves * samples,
                     "wave_end": waves},
        "actual": {kind: counts[kind] for kind in INDICES},
        "rounds": rounds, "timings": metrics, "problems": problems,
        "cleanup_unconfirmed": cleanup, "cleanup_verified": not cleanup,
        "ok": not problems and not cleanup,
    }


def main(source):
    try:
        result = report(json.loads(line) for line in source if line.strip())
        output = json.dumps(result, allow_nan=False)
    except (ValueError, KeyError, TypeError, OverflowError):
        # Do not echo raw input or arbitrary exception text.
        print("Invalid acceptance plan or receipt; expected JSONL on stdin.", file=sys.stderr)
        return 2
    print(output)
    return 0 if result["ok"] else 1


if __name__ == "__main__":
    sys.exit(main(sys.stdin))
