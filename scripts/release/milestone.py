#!/usr/bin/env python3
"""Generate a verified staging manifest for a closed milestone (requires gh and GHCR access)."""

import argparse
import json
from pathlib import Path
import re
import subprocess
import sys
import tempfile

from artifacts import candidate, gh_api, output, require, verify_attestations, version as source_version


SHA_RE = re.compile(r"[0-9a-fA-F]{40}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("milestone", type=int, metavar="MILESTONE")
    parser.add_argument("sha", metavar="SHA")
    parser.add_argument("run_id", type=int, metavar="RUN_ID")
    parser.add_argument("--attempt", type=int, help="select a previously accepted CI attempt")
    args = parser.parse_args()

    sha = args.sha.lower()
    require(args.milestone > 0, "milestone number must be positive")
    require(args.run_id > 0, "CI run id must be positive")
    require(args.attempt is None or args.attempt > 0, "CI attempt must be positive")
    require(SHA_RE.fullmatch(sha), "SHA must be a full 40-character commit SHA")

    name = output("gh", "repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner")
    repo = f"repos/{name}"
    milestone = gh_api(f"{repo}/milestones/{args.milestone}")
    require(milestone.get("state") == "closed", "milestone is not closed")
    require(milestone.get("open_issues") == 0, "milestone has open items")

    version = milestone["title"].split(" · ", 1)[0].strip()
    require(re.fullmatch(r"v[0-9]+\.[0-9]+\.[0-9]+", version), "expected vX.Y.Z milestone")

    def read_target(path):
        return output("gh", "api", "-H", "Accept: application/vnd.github.raw+json",
                      f"{repo}/contents/{path}?ref={sha}")

    actual = source_version(read_target)
    require(actual == version, f"target {sha} is {actual}, expected {version}")

    pages = gh_api(
        f"{repo}/issues?milestone={args.milestone}&state=all&per_page=100",
        paginate=True,
    )
    items = [item for page in pages for item in page]
    require(
        all(item.get("state") == "closed" for item in items),
        "milestone still has an open item",
    )

    pull_requests = []
    for item in sorted(
        (item for item in items if item.get("pull_request")),
        key=lambda item: item["number"],
    ):
        number = item["number"]
        pull = gh_api(f"{repo}/pulls/{number}")
        require(pull.get("merged") is True, f"PR #{number} is not merged")
        merge_sha = (pull.get("merge_commit_sha") or "").lower()
        require(SHA_RE.fullmatch(merge_sha), f"PR #{number} has no merge commit SHA")
        comparison = gh_api(f"{repo}/compare/{merge_sha}...{sha}")
        require(
            comparison.get("status") in ("ahead", "identical"),
            f"PR #{number} merge commit is not in the requested SHA history",
        )
        pull_requests.append(
            {"number": number, "title": pull["title"], "merge_sha": merge_sha}
        )

    require(pull_requests, "milestone has no merged pull requests")
    require(
        any(pr["merge_sha"] == sha for pr in pull_requests),
        "requested SHA must be the final milestone merge",
    )
    with tempfile.TemporaryDirectory() as tmp:
        directory = Path(tmp)
        data, digest, ci_url = candidate(name, sha, version, args.run_id, args.attempt, directory)
        verify_attestations(name, sha, directory, data["images"])
    manifest = {
        **data,
        "pull_requests": pull_requests,
        "ci_url": ci_url,
        "manifest_sha256": digest,
        "tag_message": f"MWC-Candidate: {args.run_id}/{data['attempt']}/{digest}",
    }
    print(json.dumps(manifest, ensure_ascii=False))


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError, KeyError, ValueError, subprocess.CalledProcessError) as exc:
        sys.exit(f"milestone manifest: {exc}")
