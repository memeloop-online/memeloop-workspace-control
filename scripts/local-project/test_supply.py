"""Offline tests: mock both kubectl and the one-shot provisioning command."""
from copy import deepcopy
from io import StringIO
import json
from pathlib import Path
import subprocess
from threading import Barrier
from types import SimpleNamespace
import unittest
from unittest.mock import patch
from urllib.parse import parse_qs, urlsplit
from uuid import UUID

import project
import provision
import reclaim
import supply


class QuotaCommandTest(unittest.TestCase):
    def test_mount_warning_does_not_replace_the_target_report(self):
        warning = "Unable to get a filedescriptor from mountpoint: /var/lib/kubelet/pods/other"
        report = "Project,BlockStatus,FileStatus,\n#0,ok,ok,10,0,0,,2,0,0,\n"
        with patch.object(subprocess, "run") as run:
            run.return_value = subprocess.CompletedProcess([], 0, report, warning)
            self.assertEqual(project.quotas("/srv/mwc-projects"), {0: [0, 0, 0, 0, 10, 2]})
            run.return_value = subprocess.CompletedProcess([], 1, report, warning)
            with self.assertRaises(SystemExit):
                project.quotas("/srv/mwc-projects")
            run.return_value = subprocess.CompletedProcess([], 0, "invalid\n", warning)
            with self.assertRaises(SystemExit):
                project.quotas("/srv/mwc-projects")


class ReclaimTest(unittest.TestCase):
    def test_static_names_preserve_both_uuids(self):
        workspace = UUID(int=1)
        default = (f"mwc-project-{workspace}", f"mwc-project-pv-{workspace}")
        self.assertEqual(provision.static_names(workspace), default)
        for fs in (UUID(int=2), UUID(int=3)):
            names = provision.static_names(workspace, fs)
            self.assertEqual(names, tuple(f"{name}.{fs.hex}" for name in default))
            for name in names:
                self.assertLessEqual(len(name), 253)
                for label in name.split("."):
                    self.assertLessEqual(len(label), 63)

    def test_retry_cannot_change_static_suffix_after_pv_deletion(self):
        args = SimpleNamespace(static=True, claim_uid=UUID(int=1), pv_uid=UUID(int=2),
                               filesystem_uuid=UUID(int=3), filesystem_suffix=True)
        entry = {"claimUID": str(args.claim_uid), "namespaceUID": "ns", "limits": [1048576, 10000],
                 "reclaimPV": str(args.pv_uid), "reclaimStatic": True}
        with self.assertRaisesRegex(SystemExit, "different reclamation filesystem suffix"):
            reclaim.reclaim(args, None, entry, "ns", None)
        entry["reclaimFilesystemSuffix"] = args.filesystem_uuid.hex
        args.filesystem_suffix = False
        with self.assertRaisesRegex(SystemExit, "different reclamation filesystem suffix"):
            reclaim.reclaim(args, None, entry, "ns", None)

    def test_static_requires_original_classless_binding(self):
        for fs in ("ext4", "xfs"):
            for suffixed in (False, True):
                with self.subTest(fs=fs, suffixed=suffixed):
                    self.check_static_binding(fs, suffixed)

    def check_static_binding(self, fs, suffixed):
        workspace = UUID("4975e189-4555-4732-b765-8c57324a9a8b")
        args = SimpleNamespace(workspace=workspace, static=True, storage_class="", node="worker", fs_type=fs,
                               filesystem_suffix=suffixed, filesystem_uuid=UUID(int=10),
                               namespace="mwc", claim_uid=UUID(int=1), pv_uid=UUID(int=2))
        volume = Path("/srv/projects/.mwc-projects") / str(workspace) / "volume"
        suffix = f".{args.filesystem_uuid.hex}" if suffixed else ""
        ref = {"name": f"mwc-project-{workspace}{suffix}", "namespace": "mwc", "uid": str(args.claim_uid)}
        pv = reclaim.provision.volume_manifest(
            "worker", f"mwc-project-pv-{workspace}{suffix}", "", {"storage": "1Gi"}, ref, str(volume), fs)
        pv["metadata"]["uid"] = str(args.pv_uid)
        pv["status"] = {"phase": "Released"}
        del pv["spec"]["storageClassName"]  # Kubernetes can omit the empty class.
        objects = {"statefulset": None, "pvc": {"items": []}, "pods": {"items": []},
                   "pv": {"items": [pv]}}
        entry = {"limits": [1048576, 10000]}
        with patch.object(reclaim.provision, "kube", lambda verb, kind, *rest: objects[kind]):
            self.assertEqual(reclaim.check_cluster(args, entry, volume), pv["metadata"])
            for obj, key, value in ((ref, "name", "workspace-data-w-b7658c57324a9a8b-0"),
                                    (ref, "name", f"mwc-project-{workspace}.{UUID(int=11).hex}"),
                                    (pv["spec"]["local"], "fsType", "ext4" if fs == "xfs" else "xfs"),
                                    (ref, "namespace", "other"), (ref, "uid", str(UUID(int=3))),
                                    (pv["spec"], "storageClassName", "mwc-local-project")):
                with self.subTest(key=key), patch.dict(obj, {key: value}):
                    with self.assertRaisesRegex(SystemExit, "does not match the requested binding"):
                        reclaim.check_cluster(args, entry, volume)


class SupplyTest(unittest.TestCase):
    def setUp(self):
        self.args = SimpleNamespace(
            namespace="mwc", installation_id="dev", node="worker", storage_class="local",
            mount="/srv/projects", filesystem_uuid="e1e19867-1dd7-4900-8038-11001ff7e38d",
            range=(20000, 29999), inodes_per_gib=65536, kubeconfig=Path(__file__).resolve())
        self.env = {"KUBECONFIG": "/run/credentials/node"}
        base = {supply.INSTALLATION: "dev", supply.MANAGER: "memeloop-workspace-control"}
        labels = {**base, supply.WORKSPACE: "4975e189-4555-4732-b765-8c57324a9a8b"}
        name = "w-b7658c57324a9a8b"
        claim = f"workspace-data-{name}-0"
        template = {
            "metadata": {"name": "workspace-data", "labels": {**labels, supply.ROLE: "home"}},
            "spec": {"storageClassName": "local", "resources": {"requests": {"storage": "2Ti"}}},
        }
        self.pvc = deepcopy(template)
        self.pvc["metadata"].update(name=claim, namespace="mwc", annotations={supply.SELECTED: "worker"},
                                    uid="42564fec-7ac1-4498-99e6-6e39893093fa")
        self.pvc["status"] = {"phase": "Pending"}
        pod_template = {"metadata": {"labels": {**labels, supply.COMPONENT: "workspace"}},
                        "spec": {"hostUsers": False}}
        self.sts = {
            "metadata": {"namespace": "mwc", "name": name, "uid": "current", "labels": labels},
            "spec": {"replicas": 1, "template": pod_template, "volumeClaimTemplates": [template]},
        }
        self.pod = deepcopy(pod_template)
        self.pod["metadata"].update(namespace="mwc", name=name + "-0", ownerReferences=[
            {"apiVersion": "apps/v1", "kind": "StatefulSet", "name": name,
             "uid": "current", "controller": True}])
        self.pod["status"] = {"phase": "Pending"}
        self.pod["spec"]["volumes"] = [
            {"name": "workspace-data", "persistentVolumeClaim": {"claimName": claim}}]
        self.objects = {"pvc": {"items": [self.pvc]}, "namespace": {"metadata": {"labels": base}},
                        "pods": {"items": [self.pod]}, "statefulset": self.sts}
        self.objects["pvc"]["metadata"] = {"resourceVersion": "123"}

    def test_idle_scan_watches_from_same_snapshot_and_wakes_on_node_selection(self):
        self.objects["pvc"]["items"] = []
        with patch.object(subprocess, "check_output", return_value=json.dumps(self.objects["pvc"])) as get, \
                patch.object(subprocess, "Popen") as popen, patch.object(supply.time, "sleep") as sleep:
            watch = popen.return_value.__enter__.return_value
            watch.stdout.readline.return_value = b'{"type":"MODIFIED"}\n'
            supply.wait_for_claim(self.env, *supply.scan(self.args, self.env))
            self.assertEqual(get.call_args.args[0][-2], "--raw")
            url = urlsplit(popen.call_args.args[0][-1])
            self.assertEqual(url.path, "/api/v1/namespaces/mwc/persistentvolumeclaims")
            query = parse_qs(url.query)
            self.assertEqual(query["resourceVersion"], ["123"])
            snapshot = urlsplit(get.call_args.args[0][-1])
            self.assertEqual(snapshot.path, url.path)
            self.assertEqual(query["labelSelector"], parse_qs(snapshot.query)["labelSelector"])
            self.assertIs(popen.call_args.kwargs["env"], self.env)
            watch.terminate.assert_called_once()
            sleep.assert_not_called()

    def test_failed_watch_keeps_poll_interval(self):
        with patch.object(subprocess, "Popen") as popen, patch.object(supply.time, "sleep") as sleep, \
                patch.object(supply.time, "monotonic", side_effect=[10, 12]):
            popen.return_value.__enter__.return_value.stdout.readline.return_value = b''
            supply.wait_for_claim(self.env, "/claims?labelSelector=home", "123")
            sleep.assert_called_once_with(13)

    def scan(self, failure=None):
        def get(env, verb, kind, *args):
            self.assertIs(env, self.env)
            self.assertEqual(verb, "get")
            return self.objects[kind]

        with patch.object(supply, "kube", get), patch.object(subprocess, "run") as run, \
                patch.object(subprocess, "check_output", return_value=json.dumps(self.objects["pvc"])):
            run.side_effect = failure
            supply.scan(self.args, self.env)
            return run

    def test_selected_claim_uses_real_uid_and_scales_both_quotas(self):
        run = self.scan()
        run.assert_called_once()
        cmd = run.call_args.args[0]
        self.assertEqual(Path(cmd[2]).name, "provision.py")
        self.assertEqual(run.call_args.kwargs, {"env": self.env, "check": True})
        self.assertIn("--tenant-userns", cmd)
        for flag, value in (("--existing-claim", self.pvc["metadata"]["name"]),
                            ("--claim-uid", self.pvc["metadata"]["uid"]),
                            ("--storage-class", "local"), ("--gib", "2048"),
                            ("--inodes", str(2048 * self.args.inodes_per_gib))):
            self.assertEqual(cmd[cmd.index(flag) + 1], value)

    def test_retry_rechecks_authorization_and_reuses_claim_uid(self):
        failed = self.scan(subprocess.CalledProcessError(1, ["provision.py"]))
        failed.assert_called_once()
        self.assertEqual(self.scan().call_args, failed.call_args)
        self.sts["metadata"]["uid"] = "replacement"
        self.scan().assert_not_called()

    def test_provision_parallel_reads_and_fresh_binding_checks(self):
        for fs in ("ext4", "xfs"):
            with self.subTest(fs=fs):
                self.check_provision(fs)

    def check_provision(self, fs):
        meta = self.pvc["metadata"]
        args = ["provision.py", "--node", "worker", "--namespace", "mwc",
                "--mount", self.args.mount, "--filesystem-uuid", self.args.filesystem_uuid,
                "--range", "20000", "29999", "--workspace", meta["labels"][supply.WORKSPACE],
                "--gib", "30", "--inodes", "1966080", "--tenant-userns", "--installation-id", "dev",
                "--existing-claim", meta["name"], "--claim-uid", meta["uid"], "--storage-class", "local"]
        self.pvc["spec"].update(accessModes=["ReadWriteOnce"], volumeMode="Filesystem",
                                resources={"requests": {"storage": "30Gi"}})
        self.objects["namespace"]["metadata"]["uid"] = str(UUID(int=1))
        storage = {"metadata": {"uid": "original"}, "provisioner": provision.PROVISIONER,
                   "volumeBindingMode": "WaitForFirstConsumer", "reclaimPolicy": "Retain"}
        node = {"metadata": {"labels": {"kubernetes.io/hostname": "worker"}},
                "status": {"addresses": [{"type": "InternalIP", "address": "10.1.1.1"}]}}
        initial = dict(self.objects, node=node, storageclass=storage, pvc=self.pvc, pv=None)

        def output(cmd, **kwargs):
            nonlocal phase
            if cmd == ["ip", "-j", "address", "show"]:
                return json.dumps([{"addr_info": [{"local": "127.0.0.1", "scope": "host"}]},
                                   {"addr_info": [{"local": "10.1.1.1", "scope": "global"}]}])
            self.assertEqual((phase, cmd[3]), (0, "allocate"))
            phase = 1
            return json.dumps({"relativePath": "slot/volume", "fsType": fs})

        def kube(verb, kind, *rest, manifest=None):
            nonlocal phase
            if verb == "get":
                # All reads in this phase must overlap, independent of scheduling order.
                snapshot = snapshots[phase]
                barriers[phase].wait(timeout=5)
                return snapshot[kind]
            self.assertEqual((verb, phase, change), ("create", 1, None))
            phase = 2
            pv = deepcopy(manifest)
            self.assertEqual(pv["spec"]["local"]["fsType"], fs)
            pv["metadata"]["uid"] = "bound-pv"
            pv["status"] = {"phase": "Bound"}
            pvc = deepcopy(self.pvc)
            pvc["spec"]["volumeName"] = pv["metadata"]["name"]
            pvc["status"] = {"phase": "Bound", "capacity": {"storage": "30Gi"}}
            snapshots.append({"pvc": pvc, "pv": pv})
            return pv

        for change, error in ((None, None), ("class", "StorageClass replaced"),
                              ("claim", "missing or replaced"), ("node", "not scheduled")):
            phase = 0
            barriers = [Barrier(n) for n in (6, 3, 2)]
            fresh = deepcopy({"storageclass": storage, "pvc": self.pvc, "pv": None})
            if change == "class":
                fresh["storageclass"]["metadata"]["uid"] = "replacement"
            elif change == "claim":
                fresh["pvc"]["metadata"]["uid"] = "replacement"
            elif change == "node":
                fresh["pvc"]["metadata"]["annotations"][supply.SELECTED] = "other"
            snapshots = [initial, fresh]
            with self.subTest(change=change), patch("sys.argv", args), \
                    patch.object(provision, "kube", kube), patch.object(subprocess, "check_output", output), \
                    patch("sys.stdout", new_callable=StringIO) as stdout, \
                    patch("sys.stderr", new_callable=StringIO) as stderr:
                if error:
                    with self.assertRaisesRegex(SystemExit, error):
                        provision.main()
                    self.assertEqual(phase, 1)
                    continue
                provision.main()
                self.assertEqual(json.loads(stdout.getvalue())["pv_uid"], "bound-pv")
                self.assertIn("action=allocate polls=1", stderr.getvalue())
                for stage in ("preflight", "prepare", "recheck", "publish", "wait_bound", "total"):
                    self.assertIn(f"{stage}_s=", stderr.getvalue())

    def test_scope(self):
        meta = self.pvc["metadata"]
        for obj, key, value in ((meta["annotations"], supply.SELECTED, None),
                                (meta["annotations"], supply.SELECTED, "other"),
                                (meta["labels"], supply.INSTALLATION, "other"),
                                (meta, "namespace", "other"), (meta, "deletionTimestamp", "now"),
                                (self.pvc["spec"], "storageClassName", "other"),
                                (self.pvc["status"], "phase", "Bound")):
            with self.subTest(key=key, value=value), patch.dict(obj, {key: value}):
                self.scan().assert_not_called()

    def test_requires_live_controller_and_private_single_consumer(self):
        spec = self.sts["spec"]
        for obj, key, value in ((self.sts["metadata"], "uid", "replacement"),
                                (self.pod["spec"], "hostUsers", True),
                                (spec["template"]["spec"], "hostUsers", None),
                                (self.pod["spec"], "volumes", []),
                                (self.objects["pods"], "items", [self.pod, self.pod]),
                                (self.pvc["spec"]["resources"]["requests"], "storage", "3Ti")):
            with self.subTest(key=key), patch.dict(obj, {key: value}):
                self.scan().assert_not_called()

    def test_rejects_admin_even_with_expected_username(self):
        user = {"username": "mwc-supply:dev:mwc:worker"}
        with patch.object(supply, "kube", return_value={"status": {"userInfo": user}}), \
                patch.object(subprocess, "run") as run:
            run.return_value = subprocess.CompletedProcess([], 0, "yes\n")
            with self.assertRaises(ValueError):
                supply.node_identity(self.args)
            for denial in ("no\n", "no - access denied\n"):
                run.return_value = subprocess.CompletedProcess([], 1, denial)
                self.assertEqual(supply.node_identity(self.args)["KUBECONFIG"], str(self.args.kubeconfig))
            user["username"] = "operator"
            with self.assertRaises(ValueError):
                supply.node_identity(self.args)


if __name__ == "__main__":
    unittest.main()
