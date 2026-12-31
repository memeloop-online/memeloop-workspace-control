"""Hosted timeout projections with synthetic Pod and Event lists; no cluster."""

import json
import subprocess
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory


HERE = Path(__file__).resolve().parent
AT = "2026-12-31T10:00:53Z"
END = "2026-12-31T10:01:17.123456Z"
PRIVATE = "must-not-appear"


def snapshot(items):
    result = subprocess.run(
        ["jq", "-ce", "-L", str(HERE), "--arg", "uid", "original", "--argjson", "ms", "1250",
         "--argjson", "state", '{"pod":{"uid":null},"claims":[]}',
         "-f", str(HERE / "startup-pod-timeout.jq")],
        input=json.dumps({"items": items}), text=True, capture_output=True, check=True,
    )
    return json.loads(result.stdout)


def events(observation, items):
    with TemporaryDirectory() as tmp:
        receipt = {"phase": "observed_objects", "details": observation}
        (Path(tmp) / "warmup-1-1.jsonl").write_text(json.dumps(receipt) + "\n")
        # Exercise the actual UID join and collection failure path with a fake kubectl.
        subprocess.run(
            ["bash", "-euo", "pipefail", "-c", """
                source tests/online-workspace-move/startup-scheduler-phases.sh
                data=$1 evidence=$1 ns=fixture
                k() {
                    if [[ $2 == --raw ]]; then
                        local record
                        IFS= read -r record || return 1
                        printf '%s\\n' "$record"
                    else
                        printf '%s\\n' '{"items":[]}'
                    fi
                }
                startup_scheduler_phase_finish warmup-1 1
            """, "fixture", tmp],
            input=json.dumps({"items": items}) + "\n" if items is not None else "",
            text=True, capture_output=True, check=True, cwd=HERE.parents[1],
        )
        log = Path(tmp) / "scheduler-warmup-1.jsonl"
        return [json.loads(line) for line in log.read_text().splitlines()]


class StartupPodReason(unittest.TestCase):
    def test_waiting_only_for_original_uid(self):
        def pod(uid, reason):
            return {"kind": "Pod", "metadata": {"name": "same", "uid": uid}, "status": {
                "initContainerStatuses": [{"name": "workspace-scratch-init", "restartCount": 2,
                    "state": {"waiting": {"reason": reason, "message": PRIVATE}}}],
                "containerStatuses": [{"name": PRIVATE, "state": {"waiting": {"reason": PRIVATE}}},
                                      {"name": "ttyd", "state": {"waiting": {"reason": "ErrImagePull", "message": PRIVATE}}},
                                      {"name": "workspace", "state": {"running": {}}}],
            }}

        replaced = pod("replacement", "CrashLoopBackOff")
        detail = snapshot([replaced, pod("original", "ImagePullBackOff")])
        self.assertNotIn(PRIVATE, json.dumps(detail))
        self.assertEqual(detail["pod_timeout"], {
            "uid": "original", "observed_ms": 1250,
            "waiting": [
                {"init": True, "container": "workspace-scratch-init",
                 "reason": "ImagePullBackOff", "restart_count": 2},
                {"init": False, "container": "other", "reason": "other", "restart_count": None},
                {"init": False, "container": "ttyd", "reason": "ErrImagePull", "restart_count": None},
            ],
        })
        self.assertIsNone(snapshot([replaced])["pod_timeout"]["waiting"])

    def test_events_join_and_redaction(self):
        base = {"involvedObject": {"kind": "Pod", "uid": "original"}, "type": "Warning",
                "reason": "FailedCreatePodSandBox", "message": "mount sysfs: operation not permitted " + PRIVATE,
                "eventTime": AT + "\n" + PRIVATE, "firstTimestamp": AT,
                "series": {"lastObservedTime": END, "count": 16}}
        rows = events(snapshot([]), [
            dict(base, involvedObject={"kind": "Pod", "uid": "replacement"}),
            dict(base, involvedObject={"kind": "PersistentVolumeClaim", "uid": "original"}),
            base, dict(base, reason="Failed", message="failed to pull image " + PRIVATE),
            dict(base, reason="BackOff", message="CNI network plugin " + PRIVATE),
            dict(base, reason=PRIVATE, message=PRIVATE),
        ])
        self.assertNotIn(PRIVATE, json.dumps(rows))
        self.assertEqual([(r["reason"], r["blocker"]) for r in rows], [
            ("FailedCreatePodSandBox", "sysfs_mount"), ("Failed", "image_pull"),
            ("BackOff", "sandbox_network"), ("Other", "other")])
        first = rows[0]
        self.assertEqual((first["pod_uid"], first["sample"], first["cause"]),
                         ("original", 1, "operation_not_permitted"))
        self.assertEqual((first["at"], first["series_through"], first["count"]), (AT, END, 16))
        self.assertEqual(events({"pod": {"uid": "original"}, "claims": []},
                                [dict(base, reason="Failed")]), [])

    def test_sandbox_specificity(self):
        examples = [
            ("FailedCreatePodSandBox", "unsupported user namespace", "user_namespace"),
            ("FailedCreatePodSandBox", "mount_setattr failed", "idmapped_mount"),
            ("FailedCreatePodSandBox", "OCI runtime create failed", "runtime"),
            ("FailedCreatePodSandBox", "unknown error", "sandbox"),
            ("FailedMount", "disk error", "mount"),
        ]
        rows = events(snapshot([]), [
            {"involvedObject": {"kind": "Pod", "uid": "original"}, "reason": reason,
             "message": message, "firstTimestamp": AT}
            for reason, message, _ in examples
        ])
        self.assertEqual([r["blocker"] for r in rows], [e[2] for e in examples])

    def test_timeout_mount_details_are_fixed_categories_only(self):
        pod = f"/var/lib/kubelet/pods/{PRIVATE}"
        scratch = (f'error mounting "{pod}/volume-subpaths/{PRIVATE}/workspace-scratch-init/0" '
                   'to rootfs at "/var/lib/mwc/workspace-scratch": '
                   f'move_mount src={PRIVATE}, srcType=open_tree, dst=/var/lib/mwc/workspace-scratch: permission denied')
        detail = snapshot([{"kind": "Pod", "metadata": {"uid": "original"}, "status": {
            "initContainerStatuses": [{"name": "workspace-scratch-init", "state": {
                "waiting": {"reason": "RunContainerError", "message": scratch}}}]}}])
        examples = [
            (scratch, "scratch", "volume_subpath", "move_mount"),
            (f'error mounting "{pod}/volumes/kubernetes.io~configmap/{PRIVATE}" to rootfs at '
             '"/etc/workspace-platform": make mountpoint: permission denied',
             "platform_config", "config_map", "create_mountpoint"),
            (f'mount src={pod}/volumes/kubernetes.io~empty-dir/{PRIVATE}, dst=/run/mwc-ssh-peers, '
             'flags=MS_BIND|MS_REC: permission denied', "ssh_peers", "empty_dir", "bind_mount"),
            (f"failed to set MOUNT_ATTR_IDMAP on {pod}/volumes/kubernetes.io~csi/{PRIVATE}/mount: "
             "permission denied", "other", "csi", "mount_setattr"),
            ("error running createContainer hook #0: fork/exec /kind/bin/mount-product-files.sh: "
             "permission denied", "kind_product_hook", "kind", "exec"),
            (f'error mounting "{PRIVATE}" to rootfs at "/{PRIVATE}": permission denied', "other", "other", "mount"),
        ]
        base = {"involvedObject": {"kind": "Pod", "uid": "original"}, "reason": "Failed",
                "firstTimestamp": AT}
        rows = events(detail, [dict(base, message=m) for m, *_ in examples] + [
            dict(base, involvedObject={"kind": "Pod", "uid": "replacement"}, message=scratch)])
        self.assertNotIn(PRIVATE, json.dumps([detail, rows]))
        self.assertEqual([r["mount"] for r in rows], [
            {"target": t, "source": s, "operation": op} for _, t, s, op in examples])
        self.assertEqual(detail["pod_timeout"]["waiting"][0]["mount"], rows[0]["mount"])
        normal = events({"pod": {"uid": "original"}, "claims": []},
                        [dict(base, reason="FailedMount", message=scratch)])
        self.assertNotIn("mount", normal[0])

    def test_missing_event_source_is_best_effort(self):
        self.assertEqual(events(snapshot([]), None),
                         [{"event": "scheduler_events_unavailable", "wave": "warmup-1"}])


if __name__ == "__main__":
    unittest.main()
