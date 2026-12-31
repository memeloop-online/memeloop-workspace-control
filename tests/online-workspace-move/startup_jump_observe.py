"""Passive, per-wave evidence for the disposable K3s IPv4 ProxyJump fixture."""

import json
import os
import re
import shlex
import subprocess
import sys
import time
from ipaddress import IPv4Address
from pathlib import Path


def now():
    # Same clock as startup.sh's /proc/uptime (the shell truncates to 10 ms).
    return time.clock_gettime_ns(time.CLOCK_BOOTTIME) // 1_000_000


def listening(tcp, tcp6, ip):
    def bindings(table):
        return {fields[1].split(":")[0] for line in table.splitlines()[1:]
                if len(fields := line.split()) >= 4 and fields[3] == "0A" and fields[1].endswith(":08AE")}

    if "local_address" not in tcp:
        return None
    v4 = bindings(tcp)
    if "00000000" in v4 or (ip and IPv4Address(ip).packed[::-1].hex().upper() in v4):
        return True
    # A wildcard IPv6 socket does not tell us whether IPV6_V6ONLY is set.
    if "local_address" not in tcp6 or bindings(tcp6) or (not ip and v4):
        return None
    return False


def pod_listener(uid, ip):
    # Both fixture templates are Burstable. Match only the admitted Pod cgroup;
    # its sandbox and containers share one network namespace, even before Ready.
    if not re.fullmatch(r"[0-9a-f-]{36}", uid):
        return None
    systemd = uid.replace("-", "_")
    paths = (f"kubepods.slice/kubepods-burstable.slice/kubepods-burstable-pod{systemd}.slice",
             f"kubepods/burstable/pod{uid}")
    for path in paths:
        for procs in (Path("/sys/fs/cgroup") / path).glob("*/cgroup.procs"):
            try:
                pid = procs.read_text().split()[0]
                proc = Path("/proc") / pid
                group = (proc / "cgroup").read_text()
                if path + "/" not in group or (proc / "ns/net").samefile("/proc/self/ns/net"):
                    continue
                result = listening((proc / "net/tcp").read_text(), (proc / "net/tcp6").read_text(), ip)
                if (proc / "cgroup").read_text() == group:
                    return result
            except (OSError, IndexError, ValueError):
                continue
    return None


def route(lines, service, ip):
    """Only an explicit no-endpoints REJECT is negative. Missing evidence is unknown."""
    entry = reject = None
    links, dnat = {}, {}
    for line in lines:
        if service not in line:
            continue
        fields = shlex.split(line)
        args = dict(zip(fields, fields[1:]))
        chain, jump = args.get("-A", ""), args.get("-j", "")
        comment = args.get("--comment")
        match = re.match(r"\[(\d+):\d+\]", line)
        packets = int(match[1]) if match else None
        if chain == "KUBE-SERVICES" and args.get("-p") == "tcp" and args.get("--dport") == "2222":
            if comment == service + " has no endpoints" and jump == "REJECT":
                reject = (False, packets, None)
            if comment == service + " cluster IP" and jump.startswith("KUBE-SVC-"):
                entry = jump
        elif (chain.startswith("KUBE-SVC-") and jump.startswith("KUBE-SEP-")
              and comment == f"{service} -> {ip}:2222"):
            links[chain] = jump
        elif jump == "DNAT" and comment == service and args.get("--to-destination") == f"{ip}:2222":
            dnat[chain] = packets
    if entry is None and reject:
        return reject
    if not reject and links.get(entry) in dnat:
        return True, None, dnat[links[entry]]
    return None, None, None


def read_rules(lab):
    # Mirror the fixture's --prefer-bundled-bin. Never persist the dump.
    tools = lab / "k3s-data/data/current/bin"
    path = f"{tools}:{tools}/aux:{os.environ['PATH']}"
    try:
        return subprocess.check_output(
            ["iptables-save", "-c"], env={"PATH": path}, timeout=0.3,
            stderr=subprocess.DEVNULL, text=True).splitlines()
    except (OSError, subprocess.SubprocessError, UnicodeError):
        return []


def target(data, evidence, key, pods, barrier):
    try:
        name = (data / key / "owned").read_text().splitlines()[1]
        events = {r["phase"]: r for r in map(json.loads, (evidence / f"{key}.jsonl").read_text().splitlines())}
        start = barrier + events["post"]["details"]["wave_offset_ms"]
    except (OSError, IndexError, KeyError, ValueError):
        return None  # Waiting for POST or an in-flight append.
    uid, ip = pods.get(name, ("", None))
    # At most four shared rule reads per sample: Pod observed, Ready, mid-SSH, end.
    phase = 1 if uid else 0
    if "mwc_ready" in events:
        phase = 2 + int(now() - start >= events["mwc_ready"]["elapsed_ms"] + 150)
    if "ssh_attempt" in events or "startup_failed" in events:
        phase = 4
    return start, name.removesuffix("-0"), uid, ip, phase


def observe(lab, namespace, wave, count, snapshot_pid):
    data, evidence = lab / "startup", lab / "evidence/startup"
    snapshot, gate = data / f"{wave}.snapshot", data / f"{wave}.go"
    producer = Path("/proc") / snapshot_pid
    phases = {i: 0 for i in range(1, count + 1)}
    began, reads, dumps = now(), 0, 0
    barrier = version = None
    pods = {}

    def emit(event, **fields):
        print(json.dumps(dict(event=event, wave=wave, **fields)), flush=True)

    while True:
        finished = not producer.exists()
        if barrier is None and gate.exists():
            barrier = int(gate.read_text())
        if barrier is not None and snapshot.stat().st_ino != version:
            with snapshot.open() as stream:
                version = os.fstat(stream.fileno()).st_ino
                pods = {p["metadata"]["name"]: (p["metadata"]["uid"], p.get("status", {}).get("podIP"))
                        for p in json.load(stream)["items"]
                        if p["kind"] == "Pod" and p["metadata"]["namespace"] == namespace}

        pending = {}
        for i, previous in phases.items():
            if previous == 4 or barrier is None:
                continue
            state = target(data, evidence, f"{wave}-{i}", pods, barrier)
            if not state:
                continue
            start, service, uid, ip, phase = state
            if phase:
                before = now()
                listening_now = pod_listener(uid, ip)
                reads += 1
                emit("jump_listener", sample=i, elapsed_ms=before - start, end_ms=now() - start,
                     listening=listening_now)
            if phase > previous:
                phases[i] = phase
                pending[i] = start, service, ip
        if pending:
            before = now()
            lines = read_rules(lab)
            end = now()
            dumps += 1
            for i, (start, service, ip) in pending.items():
                ready, rejects, forwards = route(lines, f"{namespace}/{service}:ssh", ip)
                emit("jump_rules", sample=i, elapsed_ms=before - start, end_ms=end - start,
                     route_ready=ready, reject_packets=rejects, dnat_packets=forwards)
        if finished or all(p == 4 for p in phases.values()):
            break
        time.sleep(0.05)
    cpu = os.times()
    emit("jump_observer", duration_ms=now() - began, listener_samples=reads, rule_reads=dumps,
         cpu_ms=round(1000 * (cpu.user + cpu.system + cpu.children_user + cpu.children_system)))


if __name__ == "__main__":
    _, root, ns, batch, size, pid = sys.argv
    observe(Path(root), ns, batch, int(size), pid)
