import json
import unittest
from contextlib import redirect_stderr, redirect_stdout
from io import StringIO

from acceptance_report import main, report, timing


def batch(waves=1, samples=2, cycles=1, scenario="lifecycle", route="proxyjump"):
    rows = [dict(event="plan", waves=waves, samples=samples, cycles=cycles,
                 scenario=scenario, route=route)]
    for wave in range(1, waves + 1):
        for sample in range(1, samples + 1):
            for cycle in range(cycles + 1):
                row = dict(event="round", wave=wave, sample=sample, cycle=cycle, route=route,
                           attempts=1, ssh_ok=True, ack_ms=10, ready_ms=50,
                           command_ms=sample * 100 + cycle * 10)
                if cycle:
                    row["stop_ms"] = 20
                rows.append(row)
            rows.append(dict(event="cleanup", wave=wave, sample=sample, objects=True, volumes=True))
        rows.append(dict(event="wave_end", wave=wave, complete=True, credentials=True, baseline=True))
    return rows


class AcceptanceReport(unittest.TestCase):
    def test_hot_pair_counts_cleanup_once_and_separates_first_create(self):
        result = report(batch(cycles=5, scenario="hot"))
        self.assertTrue(result["ok"])
        self.assertEqual(result["expected"], {"round": 12, "cleanup": 2, "wave_end": 1})
        self.assertEqual(result["actual"], result["expected"])
        self.assertEqual([r["first_ssh"] for r in result["rounds"]], [2] * 6)
        self.assertEqual(result["timings"]["create"]["command_ms"],
                         {"n": 2, "median": 150, "p95": 200})
        self.assertEqual(result["timings"]["start"]["ready_to_command_ms"]["n"], 10)
        self.assertEqual(timing(range(1, 21)), {"n": 20, "median": 10.5, "p95": 19})

    def test_four_waves_of_five_are_not_twenty_concurrent(self):
        result = report(batch(waves=4, samples=5, route="pod_forward"))
        self.assertTrue(result["ok"])
        self.assertEqual((result["scenario"], result["route"]), ("lifecycle", "pod_forward"))
        self.assertEqual(result["actual"], {"round": 40, "cleanup": 20, "wave_end": 4})
        self.assertEqual([r["first_ssh"] for r in result["rounds"]], [5] * 8)

    def test_missing_and_duplicate_cancel_in_totals_but_not_in_report(self):
        rows = batch(waves=2)
        rows[1] = rows[2]
        result = report(rows)
        self.assertEqual(result["actual"], result["expected"])
        self.assertFalse(result["ok"])
        self.assertIn(["round", 1, 1, 0, "missing"], result["problems"])
        self.assertIn(["round", 1, 1, 1, "duplicate"], result["problems"])
        self.assertEqual(result["timings"]["start"]["command_ms"]["n"], 3)
        self.assertFalse(report(rows[:1] + rows[8:])["ok"])

    def test_failure_retry_missing_stop_and_route_fallback_are_not_first_successes(self):
        for change, reason in (({"ssh_ok": False}, "ssh_failed"), ({"ssh_ok": "false"}, "ssh_failed"),
                               ({"attempts": 2}, "not_first_attempt"), ({"stop_ms": None}, "invalid_stop"),
                               ({"command_ms": 1}, "invalid_timing"), ({"route": "proxyjump"}, "wrong_route")):
            with self.subTest(change=change):
                rows = batch(samples=1, route="pod_forward")
                rows[2].update(change)
                result = report(rows)
                self.assertEqual(result["route"], "pod_forward")
                self.assertFalse(result["ok"])
                self.assertIn(["round", 1, 1, 1, reason], result["problems"])
                self.assertTrue(result["cleanup_verified"])
                self.assertEqual(result["rounds"][1]["first_ssh"], 0)
                self.assertIsNone(result["timings"]["start"]["command_ms"]["median"])

    def test_perfect_connections_cannot_cover_missing_cleanup_evidence(self):
        for index, field in ((-2, "objects"), (-2, "volumes"), (-1, "credentials"), (-1, "baseline")):
            for value in (False, None, "true", 1):
                with self.subTest(field=field, value=value):
                    rows = batch()
                    rows[index][field] = value
                    result = report(rows)
                    self.assertFalse(result["ok"])
                    self.assertFalse(result["cleanup_verified"])
                    self.assertEqual([r["first_ssh"] for r in result["rounds"]], [2, 2])
                    self.assertEqual(result["cleanup_unconfirmed"][0][-1], field)

    def test_missing_duplicate_unplanned_and_interrupted(self):
        rows = batch()
        for broken in (rows[:-1], rows[:-2] + rows[-1:], rows + [rows[-1]],
                       rows + [rows[-2]], rows + [dict(rows[1], sample=3)],
                       rows[:-1] + [dict(rows[-1], complete=False)]):
            self.assertFalse(report(broken)["ok"])

    def test_only_final_cleanup_can_confirm_reclamation(self):
        plan, create, start, cleanup, end = batch(samples=1)
        for rows, reason in (([plan, create, cleanup, start, end], "after_cleanup"),
                             ([plan, create, start, end, cleanup], "after_wave_end")):
            result = report(rows)
            self.assertFalse(result["ok"])
            self.assertFalse(result["cleanup_verified"])
            self.assertEqual(result["cleanup_unconfirmed"][0][-1], reason)

    def test_cli_status_and_no_raw_fields(self):
        rows = batch(cycles=0)
        rows[1]["private"] = "not-for-output"
        for events, status in ((rows, 0), (rows[:-1], 1), ([], 2),
                               ([dict(rows[0], waves=0)], 2), (rows + [rows[0]], 2),
                               ([{"event": "not-for-output"}], 2)):
            out, err = StringIO(), StringIO()
            with redirect_stdout(out), redirect_stderr(err):
                self.assertEqual(main(map(json.dumps, events)), status)
            self.assertNotIn("not-for-output", out.getvalue() + err.getvalue())


if __name__ == "__main__":
    unittest.main()
