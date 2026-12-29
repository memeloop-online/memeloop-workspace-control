"""Shared contract for the main CI candidate, Stage and tag promotion (Python 3.11+)."""

import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time
import tomllib


SUFFIXES = ("", "-workspace", "-kali-browser-desktop", "-ssh-jump", "-ttyd", "-storage-shrink")
ASSETS = Path("release-assets")
WORKFLOW = ".github/workflows/ci.yml"


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def output(*args):
    return subprocess.check_output(args, text=True).strip()


def gh_api(endpoint, *, paginate=False):
    flags = ["--paginate", "--slurp"] if paginate else []
    return json.loads(output("gh", "api", *flags, endpoint))


def version(read=Path.read_text):
    cargo = tomllib.loads(read(Path("Cargo.toml")))["package"]
    packages = tomllib.loads(read(Path("Cargo.lock")))["package"]
    web_lock = json.loads(read(Path("web/package-lock.json")))
    chart = read(Path("deploy/helm/memeloop-workspace-control/Chart.yaml"))
    versions = {
        "Cargo.toml": cargo["version"],
        "Cargo.lock": next((p["version"] for p in packages
                            if p["name"] == cargo["name"] and "source" not in p), None),
        "web/package.json": json.loads(read(Path("web/package.json")))["version"],
        "web/package-lock.json": web_lock["version"],
        "web/package-lock.json root": web_lock["packages"][""]["version"],
    }
    for field in ("version", "appVersion"):
        match = re.search(rf"^{field}:[ \t]*([^#\n]+)", chart, re.MULTILINE)
        versions[f"Chart.yaml {field}"] = match[1].strip().strip("\"'") if match else None
    require(len(set(versions.values())) == 1, f"inconsistent versions: {versions}")
    return "v" + cargo["version"]


def archive_name(tag):
    return f"memeloop-workspace-control-{tag}-linux-amd64.tar.gz"


def checksum(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def validate(data, repo, sha, tag, run_id, attempt):
    require((data["sha"], data["version"], data["run_id"], data["attempt"])
            == (sha, tag, run_id, attempt), "candidate SHA/version/run mismatch")
    images = data["images"]
    expected = {f"ghcr.io/{repo.lower()}{suffix}" for suffix in SUFFIXES}
    require(set(images) == expected, f"unexpected or missing images: {set(images) ^ expected}")
    for name, image in images.items():
        require(re.fullmatch(r"sha256:[0-9a-f]{64}", image["digest"])
                and image["provenance"], f"missing digest or provenance: {name}")
    require(re.fullmatch(r"[0-9a-f]{64}", data["binary_sha256"]), "invalid binary hash")


def assemble(repo, sha, tag):
    parts = Path("parts")
    images = {}
    for path in sorted(parts.glob("*.json")):
        part = json.loads(path.read_text())
        name = part.pop("image")
        require(part.pop("sha") == sha and name not in images, f"wrong SHA or duplicate: {path}")
        images[name] = part
    archive = parts / archive_name(tag)
    run_id = int(os.environ["GITHUB_RUN_ID"])
    attempt = int(os.environ["GITHUB_RUN_ATTEMPT"])
    data = dict(sha=sha, version=tag, run_id=run_id, attempt=attempt,
                images=images, binary_sha256=checksum(archive))
    validate(data, repo, sha, tag, run_id, attempt)
    ASSETS.mkdir()
    archive.rename(ASSETS / archive.name)
    (ASSETS / (archive.name + ".sha256")).write_text(f"{data['binary_sha256']}  {archive.name}\n")
    (ASSETS / "manifest.json").write_text(json.dumps(data, indent=2) + "\n")


def candidate(repo, sha, tag, run_id, attempt, directory):
    """Read only a successful push attempt, never PR artifacts or a mutable GHCR tag."""
    endpoint = f"repos/{repo}/actions/runs/{run_id}"
    if attempt:
        endpoint += f"/attempts/{attempt}"
    run = gh_api(endpoint)
    require(run["path"] in (WORKFLOW, WORKFLOW + "@main") and run["event"] == "push"
            and run["head_branch"] == "main" and run["head_sha"] == sha
            and run["conclusion"] == "success", f"expected successful main push CI for {sha}")
    attempt = attempt or run["run_attempt"]
    command = ["gh", "run", "download", str(run_id), "--repo", repo, "--dir", str(directory),
               "--name", f"candidate-{sha}-{attempt}"]
    subprocess.run(command, check=True, stdout=sys.stderr)
    data, digest = read_assets(repo, sha, tag, run_id, attempt, directory)
    return data, digest, run["html_url"]


def read_assets(repo, sha, tag, run_id, attempt, directory):
    """The published release and frozen CI artifact have the same three files."""
    manifest = directory / "manifest.json"
    data = json.loads(manifest.read_text())
    validate(data, repo, sha, tag, run_id, attempt)
    archive = directory / archive_name(tag)
    digest = data["binary_sha256"]
    require(checksum(archive) == digest and
            (directory / (archive.name + ".sha256")).read_text() == f"{digest}  {archive.name}\n",
            "candidate binary checksum mismatch")
    return data, checksum(manifest)


def verify_attestations(repo, sha, directory, images):
    policy = ["--repo", repo, "--signer-workflow", f"{repo}/{WORKFLOW}",
              "--source-ref", "refs/heads/main", "--source-digest", sha,
              "--deny-self-hosted-runners"]
    subjects = [str(directory / "manifest.json")]
    subjects.extend(f"oci://{name}@{image['digest']}" for name, image in images.items())
    for subject in subjects:
        subprocess.run(["gh", "attestation", "verify", subject, *policy],
                       check=True, stdout=sys.stderr)


def registry_digest(ref):
    result = subprocess.run(["docker", "buildx", "imagetools", "inspect", ref],
                            capture_output=True, text=True)
    if result.returncode:
        if f"{ref}: not found" in result.stderr or "MANIFEST_UNKNOWN" in result.stderr:
            return None
        raise RuntimeError(result.stderr)
    match = re.search(r"^Digest:\s+(sha256:[0-9a-f]{64})$", result.stdout, re.MULTILINE)
    require(match, f"cannot read registry digest for {ref}")
    return match[1]


def verify_published_digest(ref, expected):
    # A newly pushed tag may not be visible to inspect immediately.
    actual = registry_digest(ref)
    for delay in (1, 2, 4):
        if actual is not None:
            break
        print(f"{ref} missing after push; retrying inspect in {delay}s", file=sys.stderr)
        time.sleep(delay)
        actual = registry_digest(ref)
    require(actual is not None, f"{ref} still missing after post-push retries; expected {expected}")
    require(actual == expected, f"conflicting digest for {ref}: expected {expected}, got {actual}")


def retag(images, tags, *, immutable=False):
    pending = {}
    for name, image in images.items():
        for tag in tags:
            ref = f"{name}:{tag}"
            if immutable:
                existing = registry_digest(ref)
                require(existing in (None, image["digest"]),
                        f"refusing to replace {ref}: expected {image['digest']}, got {existing}")
                if existing:
                    continue
            pending.setdefault(name, []).append(ref)
    for name, refs in pending.items():
        digest = images[name]["digest"]
        command = ["docker", "buildx", "imagetools", "create", "--prefer-index=false"]
        for ref in refs:
            command.extend(["--tag", ref])
        subprocess.run([*command, f"{name}@{digest}"], check=True)
        for ref in refs:
            verify_published_digest(ref, digest)


def release_pin(tag):
    ref = f"refs/tags/{tag}"
    sha = output("git", "rev-parse", ref + "^{commit}")
    message = output("git", "for-each-ref", "--format=%(if)%(tag)%(then)%(contents)%(end)", ref)
    pin = re.search(r"^MWC-Candidate: (\d+)/(\d+)/([0-9a-f]{64})$", message, re.MULTILINE)
    require(pin and int(pin[2]) > 0, "tag annotation must contain MWC-Candidate from milestone.py")
    return sha, int(pin[1]), int(pin[2]), pin[3]


def promote(repo, sha, tag):
    target, run_id, attempt, expected = release_pin(tag)
    require(target == sha, "tag target changed")
    data, digest, _ = candidate(repo, sha, tag, run_id, attempt, ASSETS)
    require(digest == expected, "manifest differs from Stage candidate")
    verify_attestations(repo, sha, ASSETS, data["images"])
    retag(data["images"], [tag, tag[1:]], immutable=True)


def main():
    action = sys.argv[1]
    tag = version()
    if os.environ.get("GITHUB_REF_TYPE") == "tag":
        require(os.environ["GITHUB_REF_NAME"] == tag, f"expected tag {tag}")
    if action == "version":
        print(tag)
        return
    repo, sha = os.environ["GITHUB_REPOSITORY"], os.environ["GITHUB_SHA"]
    if action == "assemble":
        assemble(repo, sha, tag)
    elif action == "aliases":
        data = json.loads((ASSETS / "manifest.json").read_text())
        validate(data, repo, sha, tag, int(os.environ["GITHUB_RUN_ID"]), int(os.environ["GITHUB_RUN_ATTEMPT"]))
        verify_attestations(repo, sha, ASSETS, data["images"])
        tags = [f"sha-{sha[:7]}"]
        if gh_api(f"repos/{repo}/git/ref/heads/main")["object"]["sha"] == sha:
            tags.append("latest")
        retag(data["images"], tags)
    elif action == "promote":
        promote(repo, sha, tag)


if __name__ == "__main__":
    main()
