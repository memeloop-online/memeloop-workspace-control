"""Offline tests: mock both kubectl and the one-shot provisioning command."""
from copy import deepcopy
from pathlib import Path
import subprocess
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import supply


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

    def scan(self, failure=None):
        def get(env, verb, kind, *args):
            self.assertIs(env, self.env)
            self.assertEqual(verb, "get")
            return self.objects[kind]

        with patch.object(supply, "kube", get), patch.object(subprocess, "run") as run:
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
