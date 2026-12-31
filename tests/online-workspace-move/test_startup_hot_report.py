"""Offline regression cases for the hosted jump-hot fixture."""

import json
import subprocess
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from threading import Barrier
from unittest.mock import patch

from startup_hot import Failure, Sample, summarize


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

    def test_reject_old_pod_and_recreated_storage(self):
        pod = dict(metadata=dict(uid="old"), spec=dict(hostUsers=False, nodeName="move-worker",
                   volumes=[dict(persistentVolumeClaim=dict(claimName="home"))]))
        pvc = dict(metadata=dict(uid="claim"), spec=dict(volumeName="pv"), status=dict(phase="Bound"))
        pv = dict(metadata=dict(uid="pv-uid"), spec=dict(claimRef=dict(uid="claim")))
        objs = {("PersistentVolumeClaim", "home"): pvc, ("PersistentVolume", "pv"): pv}
        seen = set()
        self.sample.verify({**objs, ("Pod", "pod"): pod}, "baseline", seen)
        self.sample.verify(objs, "stop", seen)
        objs["Pod", "pod"] = pod
        with self.assertRaisesRegex(Failure, "pod_identity"):
            self.sample.verify(objs, "start", seen)
        pod["metadata"]["uid"] = "new"
        self.assertEqual(self.sample.verify(objs, "start", seen)["pod_uid"], "new")
        pv["metadata"]["uid"] = "replacement"
        with self.assertRaisesRegex(Failure, "pv_changed"):
            self.sample.verify(objs, "start", seen)
        pvc["metadata"]["uid"] = "replacement"
        with self.assertRaisesRegex(Failure, "claim_changed"):
            self.sample.verify(objs, "start", seen)

    def test_no_repin_or_ssh_retry(self):
        for cycle, (workspace, jump, failure) in enumerate([
            ("new", "jump", "pin_changed"), ("pin", "new", "pin_changed"),
            ("pin", "jump", "ssh_error"), ("pin", "jump", None),
        ], 1):
            self.reply["workspace"]["generation"] += 1
            self.reply["ssh_connection"]["known_hosts_entry"] = workspace
            self.reply["jump_host_key"]["public_key"] = jump
            with patch("startup_hot.request", return_value=self.reply) as api, \
                    patch("startup_hot.subprocess.run") as ssh:
                ssh.return_value.returncode = 255 if failure else 0
                ssh.return_value.stdout = b"1000\n"
                row = self.sample.measure("localhost", "member", "wave", cycle, "start", Barrier(1))
                self.assertEqual(api.call_count, 2)
                self.assertEqual(row["failure"], failure)
                self.assertEqual(ssh.call_count, int(failure != "pin_changed"))
                if ssh.called:
                    self.assertIn(self.sample.path / "workspace-ssh-config", ssh.call_args.args[0])
                self.assertEqual("first_strict_ssh" in row["ms"], failure is None)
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
