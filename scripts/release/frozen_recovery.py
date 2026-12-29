"""Prepare verified release binaries for the disposable upgrade drill. Never build or publish."""

import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile

import artifacts as a


def published(repo, tag, directory):
    a.require(re.fullmatch(r"v\d+\.\d+\.\d+", tag), "Expected a published vX.Y.Z tag")
    sha, run_id, attempt, expected = a.release_pin(tag)
    release = a.gh_api(f"repos/{repo}/releases/tags/{tag}")
    a.require(not release["draft"] and not release["prerelease"], "Expected a stable GitHub Release")
    name = a.archive_name(tag)
    subprocess.run(["gh", "release", "download", tag, "--repo", repo, "--dir", directory,
                    "-p", "manifest.json", "-p", name, "-p", name + ".sha256"], check=True)
    data, digest = a.read_assets(repo, sha, tag, run_id, attempt, directory)
    a.require(digest == expected, "Published manifest differs from the annotated tag")
    return data, digest, release["html_url"]


def frozen(repo, directory):
    sha = os.environ["CANDIDATE_SHA"]
    run_id, attempt = int(os.environ["CI_RUN_ID"]), int(os.environ["CI_ATTEMPT"])
    a.require(re.fullmatch(r"[0-9a-f]{40}", sha) and run_id > 0 and attempt > 0,
              "Expected full candidate SHA, positive CI run ID and explicit attempt")
    tag = a.version(lambda path: a.output("git", "show", f"{sha}:{path}"))
    data, digest, url = a.candidate(repo, sha, tag, run_id, attempt, directory)
    a.require(digest == os.environ["MANIFEST_SHA256"], "Candidate differs from frozen Stage manifest")
    return data, digest, url


def prepare(repo, root, role):
    assets = root / f"{role}-assets"
    if role == "old":
        data, digest, url = published(repo, os.environ["PREVIOUS_TAG"], assets)
    else:
        data, digest, url = frozen(repo, assets)
    sha, tag = data["sha"], data["version"]
    a.verify_attestations(repo, sha, assets, data["images"])
    # Compare each database with its own release's schema, not the dispatch checkout.
    source = a.output("git", "show", f"{sha}:src/storage/schema.rs")
    schema = re.search(r"\bconst SCHEMA_VERSION: i64 = (\d+);", source)
    a.require(schema, f"Cannot identify the expected schema at {sha}")
    with tarfile.open(assets / a.archive_name(tag), "r:gz") as archive:
        member = archive.getmember("bin/memeloop-workspace-control")
        a.require(member.isfile(), "Expected regular MWC executable")
        with archive.extractfile(member) as src, (root / role).open("xb") as dst:
            shutil.copyfileobj(src, dst)
    (root / role).chmod(0o700)
    repository = f"ghcr.io/{repo.lower()}"
    image = data["images"][repository]["digest"]
    workspace = repository + "-workspace"
    # Releases carry image identities; the matching chart lives at the attested SHA.
    chart = "chart.tgz" if role == "old" else "candidate-chart.tgz"
    subprocess.run(["git", "archive", "--format=tar.gz", "--prefix=memeloop-workspace-control/",
                    "-o", root / chart, f"{sha}:deploy/helm/memeloop-workspace-control"], check=True)
    print(f"{role}: {tag} {sha} CI {data['run_id']}/{data['attempt']} {url}\n"
          f"manifest={digest} archive={data['binary_sha256']} control={image} schema={schema[1]}")
    return {"version": tag, "sha": sha, "imageRepository": repository,
            "imageDigest": image, "workspaceImage": f"{workspace}@{data['images'][workspace]['digest']}",
            "schema": schema[1], "manifestSHA256": digest}


def main(root):
    repo = os.environ["GITHUB_REPOSITORY"]
    root.mkdir(mode=0o700)
    previous = prepare(repo, root, "old")
    candidate = prepare(repo, root, "candidate")
    a.require(tuple(map(int, previous["version"][1:].split("."))) <
              tuple(map(int, candidate["version"][1:].split("."))), "Expected an older release")
    (root / "pair.json").write_text(json.dumps({"old": previous, "candidate": candidate}))


if __name__ == "__main__":
    main(Path(sys.argv[1]))
