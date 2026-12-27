import unittest
from unittest.mock import patch

import artifacts


class CandidateTests(unittest.TestCase):
    def setUp(self):
        self.repo = "owner/control"
        self.sha = "a" * 40
        self.tag = "v0.4.0"
        self.digest = "sha256:" + "b" * 64
        self.images = {
            f"ghcr.io/{self.repo}{suffix}": {"digest": self.digest, "provenance": "url"}
            for suffix in artifacts.SUFFIXES
        }
        self.data = dict(sha=self.sha, version=self.tag, run_id=42, attempt=2,
                         images=self.images, binary_sha256="c" * 64)

    def validate(self):
        artifacts.validate(self.data, self.repo, self.sha, self.tag, 42, 2)

    def test_incomplete_or_unsigned_set(self):
        self.validate()
        image = self.images.pop("ghcr.io/owner/control-ttyd")
        with self.assertRaisesRegex(RuntimeError, "missing images"):
            self.validate()
        image["provenance"] = ""
        self.images["ghcr.io/owner/control-ttyd"] = image
        with self.assertRaisesRegex(RuntimeError, "provenance"):
            self.validate()

    def test_wrong_attempt(self):
        self.data["attempt"] = 1
        with self.assertRaisesRegex(RuntimeError, "mismatch"):
            self.validate()

    @patch("artifacts.output")
    @patch("artifacts.candidate")
    @patch("artifacts.subprocess.run")
    @patch("artifacts.retag")
    def test_last_attestation_failure_prevents_all_tags(self, retag, run, candidate, output):
        output.side_effect = [self.sha, "MWC-Candidate: 42/2/" + "c" * 64]
        candidate.return_value = self.data, "c" * 64, "url"
        run.side_effect = [None] * 6 + [RuntimeError("verification failed")]
        with self.assertRaisesRegex(RuntimeError, "verification failed"):
            artifacts.promote(self.repo, self.sha, self.tag)
        retag.assert_not_called()

    @patch("artifacts.subprocess.run")
    @patch("artifacts.registry_digest")
    def test_conflict_checked_before_writes_and_retry_only_fills_gaps(self, lookup, run):
        lookup.side_effect = [None] * 5 + ["sha256:" + "d" * 64]
        with self.assertRaisesRegex(RuntimeError, "refusing to replace"):
            artifacts.retag(self.images, [self.tag], immutable=True)
        run.assert_not_called()
        lookup.side_effect = [self.digest] * 5 + [None, self.digest]
        artifacts.retag(self.images, [self.tag], immutable=True)
        run.assert_called_once()
        self.assertIn(f"ghcr.io/owner/control-storage-shrink@{self.digest}", run.call_args.args[0])

    def test_target_metadata_including_nested_web_lock_and_chart(self):
        files = {
            "Cargo.toml": '[package]\nname="mwc"\nversion="0.4.0"',
            "Cargo.lock": '[[package]]\nname="mwc"\nversion="0.4.0"',
            "web/package.json": '{"version":"0.4.0"}',
            "web/package-lock.json": '{"version":"0.4.0","packages":{"":{"version":"0.4.0"}}}',
            "deploy/helm/memeloop-workspace-control/Chart.yaml": 'version: 0.4.0\nappVersion: "0.4.0"',
        }
        self.assertEqual(artifacts.version(lambda path: files[str(path)]), self.tag)
        for name, text in files.items():
            with self.subTest(name=name), self.assertRaisesRegex(RuntimeError, "inconsistent"):
                changed = "0.5.0".join(text.rsplit("0.4.0", 1))
                artifacts.version(lambda path: changed if str(path) == name else files[str(path)])
