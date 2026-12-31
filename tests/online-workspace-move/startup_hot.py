"""Stop/start the successful native jump wave in place, before startup.sh cleans it up."""

import json
import re
import subprocess
import sys
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from http.client import HTTPConnection
from pathlib import Path
from threading import Barrier

from startup_report import distribution, publish_ms, records, span


class Failure(Exception):
    """Only fixed reason codes may leave the private fixture."""


def check(ok, reason):
    if not ok:
        raise Failure(reason)


def reason(exc):
    return str(exc) if isinstance(exc, Failure) else type(exc).__name__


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


def request(conn, auth, path, key=None):
    headers = {"Authorization": auth}
    if key:
        headers["Idempotency-Key"] = key
    conn.request("POST" if key else "GET", "/api/v1/" + path, headers=headers)
    response = conn.getresponse()
    body = response.read()
    check(response.status == (202 if key else 200), f"http_{response.status}")
    return json.loads(body)


def pins(reply):
    ssh = reply["ssh_connection"]
    return ssh["alias"], ssh["config"], ssh["known_hosts_entry"], reply["jump_host_key"]["public_key"]


def snapshot(address, auth, ns, owner, org):
    with closing(HTTPConnection(address, timeout=10)) as conn:
        me = request(conn, auth, "me")
    check(me["user_id"] == owner and me["system_admin"] is False and any(
        m["organization_id"] == org and m["role"] == "member" for m in me["memberships"]
    ), "member_changed")
    raw = subprocess.check_output(
        ["kubectl", "--request-timeout=6s", "-n", ns, "get", "pods,pvc,pv", "-o", "json"],
        stderr=subprocess.DEVNULL, timeout=25)
    return {(r["kind"], r["metadata"]["name"]): r for r in json.loads(raw)["items"]}


def pod_times(pod):
    # Match observed_objects.details.pod without converting second-resolution UTC to durations.
    status = pod.get("status") or {}

    def timestamp(container, state, field):
        current = (container.get("state") or {}).get(state) or {}
        return dict(name=container.get("name"), at=current.get(field))

    return dict(
        created_at=pod["metadata"].get("creationTimestamp"),
        init_finished=[timestamp(c, "terminated", "finishedAt")
                       for c in status.get("initContainerStatuses") or []],
        container_started=[dict(timestamp(c, "running", "startedAt"), image_id=c.get("imageID"))
                           for c in status.get("containerStatuses") or []
                           if c.get("name") in ("workspace", "ssh-gateway", "ttyd")],
        conditions=[dict(type=c.get("type"), at=c.get("lastTransitionTime"))
                    for c in status.get("conditions") or []
                    if c.get("status") == "True"],
    )


class Sample:
    def __init__(self, data, evidence, wave, index, owner, org, standard_images=None):
        self.index = index
        self.standard_images = standard_images
        self.path = data / f"{wave}-{index}"
        self.id, self.pod, self.home, self.tmp = (self.path / "owned").read_text().splitlines()
        self.identity = self.id, owner, org
        original = json.loads((self.path / "status.json").read_text())
        self.pins = pins(original)
        self.generation = original["workspace"]["generation"]
        view, = [r["details"] for r in records(evidence / f"{self.path.name}.jsonl")
                 if r["phase"] == "observed_objects"]
        self.uid = view["pod"]["uid"]
        self.node = view["pod"]["node"]
        self.claim = view["claims"][0]["uid"]
        self.volume = view["claims"][0]["pv"]
        self.volume_uid = None

    def verify(self, objects, action, seen):
        pvc = objects["PersistentVolumeClaim", self.home]
        pv = objects["PersistentVolume", self.volume]
        check(pvc["metadata"]["uid"] == self.claim == pv["spec"]["claimRef"]["uid"]
              and pvc["spec"]["volumeName"] == self.volume and pvc["status"]["phase"] == "Bound"
              and ("PersistentVolumeClaim", self.tmp) not in objects, "claim_changed")
        if action == "baseline":
            self.volume_uid = pv["metadata"]["uid"]
        check(pv["metadata"]["uid"] == self.volume_uid, "pv_changed")
        pod = objects.get(("Pod", self.pod))
        if action == "stop":
            check(pod is None, "pod_not_removed")
        else:
            check(pod is not None, "pod_missing")
            uid = pod["metadata"]["uid"]
            check(uid not in seen and (action != "baseline" or uid == self.uid), "pod_identity")
            spec = pod["spec"]
            check(spec["hostUsers"] is False and spec["nodeName"] == self.node and
                  [v["persistentVolumeClaim"]["claimName"] for v in spec["volumes"]
                   if "persistentVolumeClaim" in v] == [self.home], "pod_storage")
            if self.standard_images:
                check(not spec.get("initContainers") and
                      {c["name"]: c["image"] for c in spec["containers"]} == self.standard_images,
                      "standard_profile")
            seen.add(uid)
            self.uid = uid
        result = {"pod_uid": self.uid if pod else None, "pvc_uid": self.claim, "pv_uid": self.volume_uid}
        if action == "start":
            result["pod"] = pod_times(pod)
        return result

    def measure(self, address, auth, wave, cycle, action, barrier):
        ms = {}
        row = dict(event="hot_sample", wave=wave, sample=self.index, cycle=cycle, action=action,
                   prior_uid=self.uid, ms=ms, ssh_attempts=0, failure=None)
        path = f"workspaces/{self.id}"
        target = "stopped" if action == "stop" else "ready"
        key = f"hot-{wave}-{self.index}-{cycle}-{action}"
        wall = None
        try:
            with closing(HTTPConnection(address, timeout=10)) as conn:
                barrier.wait(timeout=15)
                start = time.monotonic_ns()
                wall = time.time_ns() // 1_000_000

                def elapsed():
                    return (time.monotonic_ns() - start) // 1_000_000

                accepted = request(conn, auth, f"{path}/actions/{action}", key)["workspace"]
                ms["post_response"] = elapsed()
                check(accepted["id"] == self.id and accepted["generation"] > self.generation,
                      "action_generation")
                self.generation = row["generation"] = accepted["generation"]
                while elapsed() < 150_000:
                    reply = request(conn, auth, path)
                    workspace = reply["workspace"]
                    if workspace["state"] == target:
                        break
                    check(workspace["state"] != "failed", "workspace_failed")
                    time.sleep(0.5)
                else:
                    raise Failure("deadline")
                ms[target] = elapsed()
                check((workspace["id"], workspace["owner_id"], workspace["organization_id"]) == self.identity
                      and workspace["generation"] == self.generation, "workspace_changed")
                if action == "start":
                    check(pins(reply) == self.pins, "pin_changed")
                    row["ssh_attempts"] = 1
                    result = subprocess.run(
                        ["ssh", "-T", "-F", self.path / "workspace-ssh-config", self.pins[0], "id -u"],
                        capture_output=True, timeout=15)
                    finished = elapsed()
                    row["ssh_exit"] = result.returncode
                    if result.returncode != 0:
                        row["ssh_error_kind"] = ssh_error_kind(result.stderr)
                        raise Failure("ssh_error")
                    check(result.stdout.strip() == b"1000", "wrong_uid")
                    ms["first_strict_ssh"] = finished
                    ms["ready_to_ssh"] = finished - ms["ready"]
        except Exception as exc:
            row["failure"] = reason(exc)
            if isinstance(exc, subprocess.TimeoutExpired):
                row["ssh_error_kind"] = "timeout"
        if wall is not None:
            if action == "start":
                row["post_wall_ms"] = wall
            with (self.path / "observation-clock").open("a") as clock:
                print(self.id, f"{wave}-c{cycle}-{action}", self.index, wall, sep="\t", file=clock)
        return row


def publish(samples, objects, since):
    # Native K3s has one node. Join the existing allowlisted CSI projection by
    # handle AND new Pod UID, never by volume alone across restarts.
    volumes = [dict(sample=s.index, node=s.node, pod_uid=s.uid, role="home", pv=s.volume,
                    handle=objects["PersistentVolume", s.volume]["spec"]["csi"]["volumeHandle"])
               for s in samples]
    logs = subprocess.check_output(
        ["kubectl", "-n", "topolvm-system", "logs", "daemonset/topolvm-node", "-c", "topolvm-node",
         "--timestamps", "--since-time", since, "--limit-bytes=4000000"],
        stderr=subprocess.DEVNULL, timeout=10)
    projected = subprocess.check_output(
        ["jq", "-Rc", "--arg", "node", samples[0].node, "--arg", "wave", "hot",
         "--argjson", "diagnostic", "false", "--argjson", "volumes", json.dumps(volumes),
         "-f", Path(__file__).with_name("startup-node-events.jq")],
        input=logs, stderr=subprocess.DEVNULL, timeout=10)
    events = list(map(json.loads, projected.splitlines()))
    return {s.index: publish_ms([e for e in events if e["sample"] == s.index]) for s in samples}


def summarize(rows, count):
    check(len(rows) == count and {r["sample"] for r in rows} == set(range(1, count + 1)),
          "incomplete_or_duplicate_batch")
    metrics = sorted({k for r in rows for k in r["ms"]})
    successful = [r for r in rows if r["failure"] is None]
    return dict(expected=count, succeeded=len(successful), failed=count - len(successful),
                ms={k: distribution(r["ms"].get(k) for r in successful) for k in metrics})


def psi_snapshot():
    ms = time.monotonic_ns() // 1_000_000
    wall = time.time()
    totals = {}
    for resource in ("cpu", "io"):
        try:
            text = Path("/proc/pressure", resource).read_text()
            totals[resource] = {mode: int(total) for mode, total in
                                re.findall(r"^(some|full) .* total=([0-9]+)$", text, re.MULTILINE)}
        except (OSError, ValueError):
            continue
    return dict(ms=ms, wall=wall, totals=totals)


def runner_psi(start, end):
    # Match the cold runner_psi projection; missing or reset counters have no delta.
    delta = {}
    for resource, modes in end["totals"].items():
        for mode, total in modes.items():
            change = span(start["totals"].get(resource, {}).get(mode), total)
            if change is not None:
                delta.setdefault(resource, {})[mode] = change
    return dict(event="runner_psi", scope="runner_vm", start_monotonic_ms=start["ms"],
                end_monotonic_ms=end["ms"], duration_ms=end["ms"] - start["ms"],
                start_wall_epoch_s=start["wall"], end_wall_epoch_s=end["wall"],
                before_total_us=start["totals"], after_total_us=end["totals"], delta_us=delta)


def run(data, evidence, address, ns, wave, count, cycles, owner, org):
    print(json.dumps(dict(event="hot_plan", wave=wave, expected=count, cycles=cycles)), flush=True)
    auth = (data / "member.header").read_text().strip().removeprefix("Authorization: ")
    profile = next(r for r in records(evidence / "profile.jsonl") if r["event"] == "profile")
    standard_images = None if profile["restricted_ssh"] else {
        "workspace": profile["image"], "ttyd": profile["ttyd_image"]}
    samples = [Sample(data, evidence, wave, i, owner, org, standard_images) for i in range(1, count + 1)]
    check(len({s.id for s in samples}) == count, "duplicate_workspace")
    seen = set()
    objects = snapshot(address, auth, ns, owner, org)
    for sample in samples:
        sample.verify(objects, "baseline", seen)
    with ThreadPoolExecutor(max_workers=count) as pool:
        for cycle in range(1, cycles + 1):
            for action in ("stop", "start"):
                batch = dict(wave=wave, cycle=cycle, action=action)
                print(json.dumps(dict(event="hot_begin", expected=count, **batch)), flush=True)
                before = {}
                on_release = (lambda: before.update(psi_snapshot())) if action == "start" else None
                barrier = Barrier(count, action=on_release)
                since = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
                tasks = [pool.submit(s.measure, address, auth, wave, cycle, action, barrier)
                         for s in samples]
                rows = [task.result() for task in tasks]
                if before:
                    print(json.dumps(dict(**batch, **runner_psi(before, psi_snapshot()))))
                try:
                    objects = snapshot(address, auth, ns, owner, org)
                    for s, row in zip(samples, rows):
                        if not row["failure"]:
                            try:
                                row.update(s.verify(objects, action, seen))
                            except (Failure, KeyError) as exc:
                                row["failure"] = str(exc) if isinstance(exc, Failure) else "missing_object"
                except Exception as exc:
                    for row in rows:
                        row["failure"] = row["failure"] or reason(exc)
                if action == "start" and not any(r["failure"] for r in rows):
                    try:
                        durations = publish(samples, objects, since)
                    except (OSError, subprocess.SubprocessError, ValueError, KeyError):
                        durations = {}
                    for row in rows:
                        row["ms"]["node_publish"] = durations.get(row["sample"])
                for row in rows:
                    print(json.dumps(row))
                summary = summarize(rows, count)
                print(json.dumps(dict(event="hot_summary", **batch, **summary)), flush=True)
                if summary["failed"]:
                    return 1
    return 0


if __name__ == "__main__":
    _, data, evidence, address, ns, wave, count, cycles, owner, org = sys.argv
    try:
        sys.exit(run(Path(data), Path(evidence), address, ns, wave, int(count), int(cycles), owner, org))
    except Exception as exc:
        print(json.dumps(dict(event="hot_failed", wave=wave, failure=reason(exc))))
        sys.exit(1)
