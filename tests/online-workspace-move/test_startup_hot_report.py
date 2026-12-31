"""Offline regression cases for the hosted jump-hot fixture."""

import json
import subprocess
import sys
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from threading import Barrier
from unittest.mock import patch

from startup_hot import Failure, Sample, pod_times, psi_snapshot, runner_psi, summarize
from startup_ssh import ssh_error_kind


class JumpHot(unittest.TestCase):
    def setUp(self):
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name)
        folder = root / "wave-1"
        folder.mkdir()
        (folder / "owned").write_text("id\npod\nhome\ntmp\n")
        self.reply = dict(workspace=dict(id="id", generation=1, owner_id="member",
                                         organization_id="org", state="ready"),
                          ssh_connection=dict(alias="alias", config="config", known_hosts_entry="pin"),
                          jump_host_key=dict(public_key="jump"))
        (folder / "status.json").write_text(json.dumps(self.reply))
        view = dict(pod=dict(uid="old", node="move-worker"), claims=[dict(uid="claim", pv="pv")])
        (root / "wave-1.jsonl").write_text(json.dumps(dict(phase="observed_objects", details=view)))
        self.sample = Sample(root, root, "wave", 1, "member", "org")

    def mounted_pod(self):
        pod = dict(metadata=dict(uid="old"), spec=dict(hostUsers=False, nodeName="move-worker",
                   volumes=[dict(persistentVolumeClaim=dict(claimName="home"))]))
        pvc = dict(metadata=dict(uid="claim"), spec=dict(volumeName="pv"), status=dict(phase="Bound"))
        pv = dict(metadata=dict(uid="pv-uid"), spec=dict(claimRef=dict(uid="claim")))
        return {("Pod", "pod"): pod, ("PersistentVolumeClaim", "home"): pvc, ("PersistentVolume", "pv"): pv}

    def test_reject_old_pod_and_recreated_storage(self):
        objs = self.mounted_pod()
        seen = set()
        self.sample.verify(objs, "baseline", seen)
        pod = objs.pop(("Pod", "pod"))
        self.sample.verify(objs, "stop", seen)
        objs["Pod", "pod"] = pod
        with self.assertRaisesRegex(Failure, "pod_identity"):
            self.sample.verify(objs, "start", seen)
        pod["metadata"]["uid"] = "new"
        started = self.sample.verify(objs, "start", seen)
        self.assertEqual(started["pod_uid"], "new")
        self.assertIsNone(started["pod"]["created_at"])
        objs["PersistentVolume", "pv"]["metadata"]["uid"] = "replacement"
        with self.assertRaisesRegex(Failure, "pv_changed"):
            self.sample.verify(objs, "start", seen)
        objs["PersistentVolumeClaim", "home"]["metadata"]["uid"] = "replacement"
        with self.assertRaisesRegex(Failure, "claim_changed"):
            self.sample.verify(objs, "start", seen)

    def test_standard_pins_and_no_init_on_create_and_start(self):
        objs = self.mounted_pod()
        pod = objs["Pod", "pod"]
        self.sample.standard_images = {"workspace": "rust-pin", "ttyd": "ttyd-pin"}
        spec = pod["spec"]
        spec["containers"] = [dict(name="ttyd", image="ttyd-pin"), dict(name="workspace", image="rust-pin")]
        spec["initContainers"] = [dict(name="workspace-scratch-init")]
        seen = set()
        with self.assertRaisesRegex(Failure, "standard_profile"):
            self.sample.verify(objs, "baseline", seen)
        del spec["initContainers"]
        self.sample.verify(objs, "baseline", seen)
        pod["metadata"]["uid"] = "new"
        spec["initContainers"] = []
        for other in (dict(name="ttyd", image="wrong"), dict(name="ssh-gateway", image="rust-pin")):
            spec["containers"][0] = other
            with self.assertRaisesRegex(Failure, "standard_profile"):
                self.sample.verify(objs, "start", seen)
        spec["containers"][0] = dict(name="ttyd", image="ttyd-pin")
        self.assertEqual(self.sample.verify(objs, "start", seen)["pod_uid"], "new")

    def test_hot_pod_times(self):
        created, init, running, ready = [f"2026-01-01T00:00:0{i}Z" for i in range(4)]
        status = dict(
            initContainerStatuses=[dict(name="init", state=dict(terminated=dict(finishedAt=init)))],
            containerStatuses=[dict(name="workspace", state=dict(running=dict(startedAt=running))),
                               dict(name="ssh-gateway", state={}), dict(name="other", imageID="private"),
                               dict(name="ttyd", imageID="ttyd-id", state=dict(running=dict(startedAt=running)))],
            conditions=[dict(type="PodScheduled", status="True", lastTransitionTime=created),
                        dict(type="PodReadyToStartContainers", status="True", lastTransitionTime=init),
                        dict(type="Ready", status="False", lastTransitionTime=created),
                        dict(type="Ready", status="True", lastTransitionTime=ready)],
        )
        self.assertEqual(pod_times(dict(metadata=dict(creationTimestamp=created), status=status)), dict(
            created_at=created, init_finished=[dict(name="init", at=init)],
            container_started=[dict(name="workspace", at=running, image_id=None),
                               dict(name="ssh-gateway", at=None, image_id=None),
                               dict(name="ttyd", at=running, image_id="ttyd-id")],
            conditions=[dict(type="PodScheduled", at=created),
                        dict(type="PodReadyToStartContainers", at=init),
                        dict(type="Ready", at=ready)]))

    def test_start_pressure_windows(self):
        def totals(some, full):
            return f"some avg10=0.00 total={some}\nfull avg10=0.00 total={full}\n"

        readings = [totals(10, 0), totals(20, 5), totals(80, 0), totals(30, 2),
                    totals(500, 0), OSError(), totals(501, 0), totals(70, 9)]
        with patch.object(Path, "read_text", side_effect=readings), \
                patch("startup_hot.time.monotonic_ns", side_effect=[0, 2_000_000, 10_000_000, 13_000_000]):
            first = runner_psi(psi_snapshot(), psi_snapshot())
            second = runner_psi(psi_snapshot(), psi_snapshot())
        self.assertEqual(first["duration_ms"], 2)
        self.assertEqual(first["delta_us"], {"cpu": {"some": 70, "full": 0}, "io": {"some": 10}})
        self.assertEqual(second["duration_ms"], 3)
        self.assertEqual(second["delta_us"], {"cpu": {"some": 1, "full": 0}})

    def test_ssh_error_kinds(self):
        for stderr, kind in [
            (b"ssh: connect to host private port 22: Connection refused", "connection_refused"),
            (b"private@host: Permission denied (publickey).", "auth"),
            (b"Host key verification failed.", "host_pin"),
            (b"Connection timed out during banner exchange", "timeout"),
            (b"\xffprivate: stdio forwarding failed", "other"),
            (b"", "other"),
        ]:
            self.assertEqual(ssh_error_kind(stderr), kind)

    def test_create_ssh_error_projection(self):
        banner = b"debug1: Remote protocol version 2.0, remote software version private-host\r\n"
        for status, stderr, kind in [
            (255, banner + b"\xffprivate", b"other"),
            (255, banner + b"Connection refused", b"connection_refused"),
            (255, banner + b"channel 0: open failed: connect failed: Connection refused\r\n"
                           b"stdio forwarding failed", b"forward_connection_refused"),
            (124, b"", b"timeout"),
        ]:
            result = subprocess.run(
                [sys.executable, Path(__file__).with_name("startup_ssh.py"), str(status)],
                input=stderr, capture_output=True, check=True)
            self.assertEqual((result.stdout, result.stderr), (kind + b"\n", b""))

    def test_no_repin_or_ssh_retry(self):
        for cycle, (workspace, jump, failure, kind) in enumerate([
            ("new", "jump", "pin_changed", None), ("pin", "new", "pin_changed", None),
            ("pin", "jump", "ssh_error", "forward_connection_refused"),
            ("pin", "jump", "TimeoutExpired", "timeout"), ("pin", "jump", None, None),
        ], 1):
            self.reply["workspace"]["generation"] += 1
            self.reply["ssh_connection"]["known_hosts_entry"] = workspace
            self.reply["jump_host_key"]["public_key"] = jump
            with patch("startup_hot.request", return_value=self.reply) as api, \
                    patch("startup_hot.time.time_ns", return_value=123_456_789), \
                    patch("startup_hot.subprocess.run") as ssh:
                stderr = b"channel 0: open failed: connect failed: Connection refused\r\nprivate-host\xff"
                if failure == "TimeoutExpired":
                    ssh.side_effect = subprocess.TimeoutExpired("private-command", 15, stderr=stderr)
                ssh.return_value.returncode = 255 if failure else 0
                ssh.return_value.stderr = stderr
                ssh.return_value.stdout = b"1000\n"
                row = self.sample.measure("localhost", "member", "wave", cycle, "start", Barrier(1))
                self.assertEqual(api.call_count, 2)
                self.assertEqual(row["failure"], failure)
                self.assertEqual(row.get("ssh_error_kind"), kind)
                self.assertNotIn("private", json.dumps(row))
                if failure == "ssh_error":
                    self.assertEqual(row["ssh_exit"], 255)
                self.assertEqual(ssh.call_count, int(failure != "pin_changed"))
                if ssh.called:
                    self.assertIn(self.sample.path / "workspace-ssh-config", ssh.call_args.args[0])
                self.assertEqual("first_strict_ssh" in row["ms"], failure is None)
                self.assertEqual(row["post_wall_ms"], 123)
        with self.assertRaisesRegex(Failure, "duplicate_batch"):
            summarize([row, row], 2)

    def test_hot_commit_cannot_fill_missing_create(self):
        clocks = "id\twave\t1\t0\nid\twave-c1-start\t1\t1000\n"
        log = dict(timestamp="1970-01-01T00:00:01.250Z", fields=dict(
            workspace_id="id", message="workspace observation committed", state="Ready", generation=3))
        result = subprocess.check_output([
            "jq", "-Rc", "--arg", "samples", clocks, "-f",
            Path(__file__).with_name("startup-controller-events.jq"),
        ], input=json.dumps(log), text=True)
        self.assertEqual(json.loads(result), dict(event="ready_committed", wave="wave-c1-start",
                                                sample=1, elapsed_ms=250, generation=3))
