import json
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import call, patch

import artifacts
import frozen_recovery
import milestone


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

    def test_release_and_ci_check_archive_bytes_and_checksum_companion(self):
        with TemporaryDirectory() as tmp:
            directory = Path(tmp)
            archive = directory / artifacts.archive_name(self.tag)
            archive.write_bytes(b"original")
            digest = artifacts.checksum(archive)
            manifest = directory / "manifest.json"
            manifest.write_text(json.dumps(dict(self.data, binary_sha256=digest)))
            companion = directory / (archive.name + ".sha256")
            companion.write_text(f"{digest}  {archive.name}\n")
            args = (self.repo, self.sha, self.tag, 42, 2, directory)
            self.assertEqual(artifacts.read_assets(*args)[1], artifacts.checksum(manifest))
            archive.write_bytes(b"changed")
            with self.assertRaisesRegex(RuntimeError, "checksum mismatch"):
                artifacts.read_assets(*args)
            archive.write_bytes(b"original")
            companion.write_text(f"{digest}  other.tar.gz\n")
            with self.assertRaisesRegex(RuntimeError, "checksum mismatch"):
                artifacts.read_assets(*args)

    @patch("artifacts.version", return_value="v0.8.0")
    @patch("artifacts.candidate")
    def test_frozen_pair_rejects_another_manifest_before_extraction(self, candidate, version):
        candidate.return_value = self.data, "d" * 64, "url"
        with patch.dict("os.environ", CANDIDATE_SHA=self.sha, CI_RUN_ID="42", CI_ATTEMPT="2",
                        MANIFEST_SHA256="c" * 64), self.assertRaisesRegex(RuntimeError, "frozen Stage"):
            frozen_recovery.frozen(self.repo, Path("candidate-assets"))
        candidate.assert_called_once_with(self.repo, self.sha, version.return_value,
                                          42, 2, Path("candidate-assets"))

    @patch("artifacts.release_pin")
    @patch("artifacts.gh_api", return_value={"draft": False, "prerelease": False})
    @patch("artifacts.subprocess.run")
    @patch("artifacts.read_assets")
    def test_previous_release_must_match_annotated_tag(self, read, download, api, pin):
        pin.return_value = self.sha, 42, 2, "c" * 64
        read.return_value = self.data, "d" * 64
        with self.assertRaisesRegex(RuntimeError, "annotated tag"):
            frozen_recovery.published(self.repo, self.tag, Path("old-assets"))
        read.assert_called_once_with(self.repo, self.sha, self.tag, 42, 2, Path("old-assets"))

    @patch("milestone.gh_api")
    @patch("milestone.candidate")
    @patch("artifacts.subprocess.run")
    @patch("builtins.print")
    def test_stage_verifies_downloaded_manifest_and_all_images_before_output(self, emit, run, candidate, api):
        api.side_effect = [
            {"state": "closed", "open_issues": 0, "title": self.tag},
            [[{"state": "closed", "number": 1, "pull_request": {"url": "https://fixture.invalid/pulls/1"}}]],
            {"merged": True, "merge_commit_sha": self.sha, "title": "Freeze the candidate"},
            {"status": "identical"},
        ]
        candidate.return_value = self.data, "c" * 64, "url"
        run.side_effect = [None] * 6 + [RuntimeError("verification failed")]
        with patch("sys.argv", ["milestone.py", "1", self.sha, "42"]), \
                patch("milestone.output", return_value=self.repo), \
                patch("milestone.source_version", return_value=self.tag), \
                self.assertRaisesRegex(RuntimeError, "verification failed"):
            milestone.main()
        emit.assert_not_called()
        directory = candidate.call_args.args[-1]
        subjects = [str(directory / "manifest.json")]
        subjects.extend(f"oci://{name}@{self.digest}" for name in self.images)
        policy = ["--repo", self.repo, "--signer-workflow", f"{self.repo}/.github/workflows/ci.yml",
                  "--source-ref", "refs/heads/main", "--source-digest", self.sha,
                  "--deny-self-hosted-runners"]
        self.assertEqual(run.call_args_list, [
            call(["gh", "attestation", "verify", subject, *policy], check=True, stdout=sys.stderr)
            for subject in subjects
        ])

    @patch("artifacts.retag")
    @patch("artifacts.subprocess.run")
    def test_last_attestation_failure_prevents_aliases(self, run, retag):
        env = {"GITHUB_REPOSITORY": self.repo, "GITHUB_SHA": self.sha,
               "GITHUB_RUN_ID": "42", "GITHUB_RUN_ATTEMPT": "2"}
        run.side_effect = [None] * 6 + [RuntimeError("verification failed")]
        with patch.dict("os.environ", env, clear=True), patch("sys.argv", ["artifacts.py", "aliases"]), \
                patch("artifacts.version", return_value=self.tag), \
                patch("artifacts.Path.read_text", return_value=json.dumps(self.data)), \
                self.assertRaisesRegex(RuntimeError, "verification failed"):
            artifacts.main()
        retag.assert_not_called()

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

    @patch("artifacts.time.sleep")
    @patch("artifacts.subprocess.run")
    @patch("artifacts.registry_digest")
    def test_post_push_retries_only_missing_reads(self, lookup, run, sleep):
        name = "ghcr.io/owner/control"
        images = {name: self.images[name]}
        other = "sha256:" + "d" * 64
        for reads, delays, error in [
            ([None, self.digest], [1], None),
            ([None] * 4, [1, 2, 4], f"{name}:{self.tag} still missing.*{self.digest}"),
            ([other], [], f"conflicting digest for {name}:{self.tag}.*{self.digest}.*{other}"),
            ([RuntimeError("denied")], [], "denied"),
        ]:
            with self.subTest(reads=reads):
                lookup.reset_mock()
                run.reset_mock()
                sleep.reset_mock()
                lookup.side_effect = [None, *reads]  # Immutable preflight, then post-push reads.
                if error:
                    with self.assertRaisesRegex(RuntimeError, error):
                        artifacts.retag(images, [self.tag], immutable=True)
                else:
                    artifacts.retag(images, [self.tag], immutable=True)
                run.assert_called_once()
                self.assertEqual(lookup.call_args_list, [call(f"{name}:{self.tag}")] * (1 + len(reads)))
                self.assertEqual(sleep.call_args_list, [call(delay) for delay in delays])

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
