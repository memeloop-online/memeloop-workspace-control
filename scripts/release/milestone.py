#!/usr/bin/env python3
"""Generate a staging manifest for a closed GitHub milestone."""

import argparse
import json
import re
import subprocess
import sys


SHA_RE = re.compile(r"[0-9a-fA-F]{40}")


def gh_api(endpoint, *, paginate=False):
    command = ["gh", "api"]
    if paginate:
        command.extend(("--paginate", "--slurp"))
    command.append(endpoint)
    result = subprocess.run(
        command, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE
    )
    if result.returncode:
        raise RuntimeError(result.stderr.strip() or f"gh api failed: {endpoint}")
    return json.loads(result.stdout)


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("milestone", type=int, metavar="MILESTONE")
    parser.add_argument("sha", metavar="SHA")
    parser.add_argument("run_id", type=int, metavar="RUN_ID")
    args = parser.parse_args()

    sha = args.sha.lower()
    require(args.milestone > 0, "milestone number must be positive")
    require(args.run_id > 0, "CI run id must be positive")
    require(SHA_RE.fullmatch(sha), "SHA must be a full 40-character commit SHA")

    repo = "repos/{owner}/{repo}"
    milestone = gh_api(f"{repo}/milestones/{args.milestone}")
    require(milestone.get("state") == "closed", "milestone is not closed")
    require(milestone.get("open_issues") == 0, "milestone has open items")

    run = gh_api(f"{repo}/actions/runs/{args.run_id}")
    require(
        run.get("path") == ".github/workflows/ci.yml"
        and run.get("event") == "push"
        and run.get("head_branch") == "main",
        "expected the main branch push CI workflow",
    )
    require(run.get("conclusion") == "success", "CI run did not succeed")
    require(
        (run.get("head_sha") or "").lower() == sha,
        "CI run head SHA does not match the requested SHA",
    )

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

    version = milestone["title"].split(" · ", 1)[0].strip()
    require(re.fullmatch(r"v[0-9]+\.[0-9]+\.[0-9]+", version), "expected vX.Y.Z milestone")
    require(pull_requests, "milestone has no merged pull requests")
    require(
        any(pr["merge_sha"] == sha for pr in pull_requests),
        "requested SHA must be the final milestone merge",
    )
    manifest = {
        "version": version,
        "pull_requests": pull_requests,
        "sha": sha,
        "ci_url": run["html_url"],
    }
    print(json.dumps(manifest, ensure_ascii=False))


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError, KeyError, ValueError) as exc:
        sys.exit(f"milestone manifest: {exc}")
