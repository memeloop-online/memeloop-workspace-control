"""Standalone CI regression cases. No cluster or controller required."""

import json
import sqlite3
import unittest
from contextlib import redirect_stdout
from io import StringIO
from pathlib import Path
from tempfile import TemporaryDirectory

from startup_report import distribution, observe, publish_ms, records, recover, report


class StartupReport(unittest.TestCase):
    def test_nearest_rank(self):
        self.assertEqual(distribution(range(1, 101)), {"n": 100, "p50": 50, "p95": 95, "p99": 99})
        self.assertEqual(distribution([None, -1, 0, 20])["p50"], 0)
        self.assertIsNone(distribution([])["p99"])

    def test_mount_requires_one_ordered_pair(self):
        begin = {"phase": "node_publish_started", "at": "2026-01-01T00:00:00.100Z"}
        end = {"phase": "node_publish_succeeded", "at": "2026-01-01T00:00:00.125Z"}
        self.assertEqual(publish_ms([begin, end]), 25)
        self.assertIsNone(publish_ms([begin]))
        self.assertIsNone(publish_ms([begin, begin, end]))
        self.assertIsNone(publish_ms([begin, dict(end, at="2026-01-01T00:00:00Z")]))

    def test_first_job_only(self):
        with TemporaryDirectory() as tmp:
            data = Path(tmp)
            with sqlite3.connect(data / "ci.sqlite") as db:
                db.execute("CREATE TABLE jobs (id, workspace_id, kind, status)")
                observe(data)
                for job in ("create", "delete"):
                    db.execute("INSERT INTO jobs VALUES (?, 'w', 'reconcile_workspace', 'pending')", (job,))
                    db.execute("UPDATE jobs SET status='running' WHERE id=?", (job,))
                self.assertEqual(db.execute("SELECT job, claimed IS NOT NULL FROM ci_queue").fetchall(),
                                 [("create", 1)])

    def test_recover_lost_response_only_for_exact_request(self):
        with TemporaryDirectory() as tmp:
            data = Path(tmp)
            request = dict(organization_id="org", owner_id="owner", name="unique", template_id="t")
            with sqlite3.connect(data / "ci.sqlite") as db:
                db.execute("CREATE TABLE workspaces (installation_id, organization_id, owner_id, "
                           "name, template_id, id, short_id)")
                db.execute("INSERT INTO workspaces VALUES ('online-startup-ci','org','owner',"
                           "'unique','t','workspace','short')")
            path = data / "request.json"
            path.write_text(json.dumps(dict(request, owner_id="someone-else")))
            with self.assertRaises(SystemExit):
                recover(data, data)
            path.write_text(json.dumps(request))
            output = StringIO()
            with redirect_stdout(output):
                recover(data, data)
            self.assertEqual(output.getvalue().splitlines(),
                             ["workspace", "w-short-0", "workspace-data-w-short-0", "w-short-scratch"])
            (data / "created" / "workspace").mkdir(parents=True)
            with self.assertRaises(SystemExit):
                recover(data, data)

    def test_attempt_response_timeout_and_recovery_are_distinct(self):
        with TemporaryDirectory() as tmp:
            data = Path(tmp)
            evidence = data / "evidence"
            evidence.mkdir()
            post = {"phase": "post", "details": {"target_node": "worker"}}
            response = {"phase": "post_response", "details": {"http": 201}, "elapsed_ms": 50}
            timeout = {"phase": "post_transport_failure", "details": {"curl_exit": 28}}
            recovered = {"phase": "post_recovered"}
            cases = [
                (None, []),  # interrupted before POST
                (None, [post]),  # interrupted during curl, not evidence of timeout
                ("private-a", [post, response, {"phase": "startup_succeeded"}]),
                ("private-b", [post, timeout, recovered]),
                ("private-b", [post, response]),  # same ID cannot count again
                (None, [post, timeout]),
                (None, [post, {"phase": "post_transport_failure", "details": None}]),
                (None, [post, {"phase": "post_response", "details": {"http": 409}},
                        {"phase": "post_rejected"}]),
            ]
            (evidence / "profile.jsonl").write_text(json.dumps(
                {"event": "wave_started", "wave": "8", "expected": len(cases)}))
            for index, (identity, events) in enumerate(cases, 1):
                key = f"8-{index}"
                if identity:
                    (data / key).mkdir()
                    (data / key / "owned").write_text(f"{identity}\npod\nhome\ntmp\n")
                (evidence / f"{key}.jsonl").write_text("\n".join(map(json.dumps, events)))
            report(data, evidence)
            output = evidence / "summary.jsonl"
            self.assertNotIn("private-", output.read_text())
            *samples, wave, scenario = records(output)
            self.assertFalse(samples[0]["posted"])
            self.assertTrue(samples[1]["posted"])
            self.assertFalse(samples[1]["post_timeout"])
            self.assertIsNone(samples[1]["ms"]["post_response"])
            self.assertTrue(samples[3]["recovered"])
            self.assertEqual(samples[3]["failure"], "post_timeout")
            self.assertEqual(samples[4]["failure"], "duplicate_workspace")
            self.assertEqual(samples[6]["failure"], "post_transport_failure")
            for group in (wave, scenario):
                self.assertEqual((group["posted"], group["responded"]), (7, 3))
                self.assertEqual((group["created"], group["recovered"], group["succeeded"]), (1, 1, 1))
                self.assertEqual((group["post_timeout"], group["startup_timeout"]), (2, 0))
                self.assertEqual(group["ms"]["post_response"]["n"], 1)

    def test_rounds_duplicate_and_partial_failure(self):
        with TemporaryDirectory() as tmp:
            data = Path(tmp)
            evidence = data / "evidence"
            evidence.mkdir()
            profile = []
            for wave, identity, temperature in (
                ("1", "private-a", "cold"), ("1-r2", "private-b", "warm"),
                ("1-r3", "private-b", "warm"), ("1-r4", "private-c", "warm"),
            ):
                profile.extend([
                    {"event": "image_cache", "wave": wave, "node": "worker", "cache": temperature},
                    {"event": "wave_started", "wave": wave, "expected": 1},
                ])
                sample = data / f"{wave}-1"
                sample.mkdir()
                (sample / "observation-clock").write_text(f"{identity}\t{wave}\t1\t0\n")
                log = [{"phase": "post", "details": {"target_node": "worker"}},
                       {"phase": "post_response", "details": {"http": 201}},
                       {"phase": "home_bound", "elapsed_ms": 20}]
                if wave == "1-r4":
                    log.append({"phase": "startup_failed", "details": {"reason": "deadline"}})
                else:
                    log.extend([{"phase": "strict_ssh", "elapsed_ms": 80},
                                {"phase": "startup_succeeded"}])
                log.append({"phase": "cleanup", "status": "deleted_pod_claims_and_pvs"})
                (evidence / f"{wave}-1.jsonl").write_text("\n".join(map(json.dumps, log)))
            (evidence / "profile.jsonl").write_text("\n".join(map(json.dumps, profile)))
            report(data, evidence)
            output = evidence / "summary.jsonl"
            self.assertNotIn("private-", output.read_text())
            cold, warm = [r for r in records(output) if r["event"] == "scenario_summary"]
            self.assertEqual(cold["created"], 1)
            self.assertEqual((warm["created"], warm["failed"], warm["cleanup_unconfirmed"]), (2, 2, 0))
            self.assertEqual((warm["post_timeout"], warm["startup_timeout"]), (0, 1))
            self.assertEqual(warm["ms"]["home_bound"]["n"], 2)
            self.assertEqual(warm["ms"]["first_strict_ssh"]["n"], 1)
            self.assertEqual(warm["ms"]["node_publish"]["n"], 0)


if __name__ == "__main__":
    unittest.main()
