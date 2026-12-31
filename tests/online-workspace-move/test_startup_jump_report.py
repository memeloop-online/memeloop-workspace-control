"""Offline checks only: no host sockets, iptables or cluster required."""

import io
import json
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

from startup_jump_observe import listening, observe, route


class JumpObservation(unittest.TestCase):
    def test_only_target_listeners(self):
        table = "sl local_address rem_address st\n"
        for addr, state, expected in [
            ("00000000:08AE", "0A", True), ("02002A0A:08AE", "0A", True),
            ("0100007F:08AE", "0A", False), ("00000000:08AF", "0A", False),
            ("02002A0A:08AE", "01", False),
        ]:
            tcp = table + f"0: {addr} 00000000:0000 {state}\n"
            self.assertIs(listening(tcp, table, "10.42.0.2"), expected)
        self.assertIsNone(listening("", "", None))
        self.assertIsNone(listening(table, table + "0: " + "0" * 32 + ":08AE 0:0 0A\n", None))

    def test_target_chain_and_counter_visibility(self):
        service, ip = "ci/w-one:ssh", "10.42.0.2"
        entry = '[0:0] -A KUBE-SERVICES -d 10.43.1.2/32 -p tcp --dport 2222 --comment "ci/w-one:ssh '
        reject = entry + 'has no endpoints" -j REJECT'
        rules = [
            entry + 'cluster IP" -j KUBE-SVC-A',
            '[2:120] -A KUBE-SVC-A --comment "ci/w-one:ssh -> 10.42.0.2:2222" -j KUBE-SEP-B',
            '[1:60] -A KUBE-SEP-B --comment "ci/w-one:ssh" -p tcp -j DNAT --to-destination 10.42.0.2:2222',
        ]
        self.assertEqual(route([reject], service, ip), (False, 0, None))
        self.assertEqual(route(rules, service, ip), (True, None, 1))
        for missing in ([], rules[1:], rules[::2], rules + [reject]):
            self.assertEqual(route(missing, service, ip), (None, None, None))
        self.assertIsNone(route(rules, service, "10.42.0.3")[0])
        self.assertIsNone(route(rules, service, None)[0])
        self.assertIsNone(route([reject], "ci/w-other:ssh", ip)[0])

    def test_shared_final_read_uses_each_post_clock(self):
        with TemporaryDirectory() as root:
            lab = Path(root)
            data, logs = lab / "startup", lab / "evidence/startup"
            data.mkdir()
            logs.mkdir(parents=True)
            (data / "wave.go").write_text("1000\n")
            (data / "wave.snapshot").write_text('{"items":[]}')
            for i in (1, 2):
                key = f"wave-{i}"
                (data / key).mkdir()
                (data / key / "owned").write_text(f"private\nw-private{i}-0\nhome\ntmp\n")
                post = dict(phase="post", details=dict(wave_offset_ms=i * 10))
                (logs / f"{key}.jsonl").write_text(json.dumps(post) + '\n{"phase":"ssh_attempt"}\n')
            with patch("startup_jump_observe.now", return_value=1200), \
                    patch("startup_jump_observe.read_rules", return_value=[]) as dump, \
                    redirect_stdout(io.StringIO()) as output:
                observe(lab, "ci", "wave", 2, "gone")
            dump.assert_called_once()
            self.assertNotIn("private", output.getvalue())
            rows = list(map(json.loads, output.getvalue().splitlines()))
            self.assertEqual([(r["sample"], r["elapsed_ms"], r["route_ready"])
                              for r in rows if r["event"] == "jump_rules"], [(1, 190, None), (2, 180, None)])
            self.assertEqual(rows[-1]["rule_reads"], 1)
