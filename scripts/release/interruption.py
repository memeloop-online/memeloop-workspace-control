"""CI-only rehearsal in an empty directory on the registry's isolated loopback."""

from contextlib import closing
import hashlib
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import subprocess
from unittest.mock import patch

import artifacts


REGISTRY = "127.0.0.1:5000"
REPO = "fixture/control"
SHA = "a" * 40
TAG = "v0.8.0"
TAGS = [TAG, TAG[1:]]
MANIFEST = "application/vnd.docker.distribution.manifest.v2+json"


def request(method, path, expected, body=b"", media="application/octet-stream"):
    with closing(HTTPConnection(REGISTRY, timeout=10)) as conn:
        conn.request(method, path, body, {"Content-Type": media, "Accept": MANIFEST})
        response = conn.getresponse()
        data = response.read()
        assert response.status == expected, (method, path, response.status, data)
        return response.headers


def image_config(suffix):
    return json.dumps({
        "architecture": "amd64", "os": "linux", "rootfs": {"type": "layers", "diff_ids": []},
        "config": {"Labels": {"fixture": REPO + suffix}},
    }).encode()


def seed(suffix, config, *, omit_blob=False):
    name = REPO + suffix
    base = f"/v2/{name}"
    digest = "sha256:" + hashlib.sha256(config).hexdigest()
    if not omit_blob:
        location = request("POST", base + "/blobs/uploads/", 202)["Location"]
        request("PUT", location + "&digest=" + digest, 201, config)
    manifest = json.dumps({
        "schemaVersion": 2, "mediaType": MANIFEST, "layers": [],
        "config": {"mediaType": "application/vnd.docker.container.image.v1+json",
                   "size": len(config), "digest": digest},
    }).encode()
    headers = request("PUT", base + "/manifests/source", 400 if omit_blob else 201,
                      manifest, MANIFEST)
    if omit_blob:
        request("HEAD", base + "/manifests/source", 404)
        return
    # GHCR names are metadata only: assemble enforces this exact namespace.
    part = dict(image=f"ghcr.io/{name}", sha=SHA, digest=headers["Docker-Content-Digest"],
                provenance="https://fixture.invalid/provenance")
    Path(f"parts/control{suffix}.json").write_text(json.dumps(part))


def reject_incomplete(last):
    assert len(list(Path("parts").glob("*.json"))) == 5
    try:
        artifacts.assemble(REPO, SHA, TAG)
    except RuntimeError as error:
        assert "missing images" in str(error) and last in str(error)
    else:
        raise AssertionError("incomplete candidate accepted")
    assert not artifacts.ASSETS.exists()


def build_sixth_config(last):
    # Export only the scratch filesystem. Its config feeds both registry attempts.
    context = Path("context")
    context.mkdir()
    (context / "Dockerfile").write_text("FROM scratch\nCOPY fixture.json /config.json\n")
    build = ["docker", "buildx", "build", "--network=none", "--progress=plain",
             "--output=type=local,dest=built", str(context)]
    result = subprocess.run(build, capture_output=True, text=True)
    output = Path("built/config.json")
    assert result.returncode != 0 and any(
        "fixture.json" in line and "not found" in line for line in result.stderr.splitlines()
    ), result.stderr
    assert not output.exists()
    reject_incomplete(last)
    print("5/6 images: BuildKit COPY failed on missing fixture.json; no candidate")

    (context / "fixture.json").write_bytes(image_config(last))
    subprocess.run(build, check=True)
    return output.read_bytes()


def assemble():
    os.environ.update(GITHUB_RUN_ID="42", GITHUB_RUN_ATTEMPT="1")
    Path("parts").mkdir()
    Path("parts", artifacts.archive_name(TAG)).write_bytes(b"synthetic archive")
    *first, last = artifacts.SUFFIXES
    assert len(first) == 5
    for suffix in first:
        seed(suffix, image_config(suffix))
    config = build_sixth_config(last)
    seed(last, config, omit_blob=True)
    reject_incomplete(last)
    print("5/6 images: registry rejected missing config; no candidate")

    seed(last, config)
    os.environ["GITHUB_RUN_ATTEMPT"] = "2"
    artifacts.assemble(REPO, SHA, TAG)
    candidate = json.loads((artifacts.ASSETS / "manifest.json").read_text())
    return {f"{REGISTRY}/{name.removeprefix('ghcr.io/')}": image
            for name, image in candidate["images"].items()}


class Interrupted(Exception):
    pass


def promote(images):
    real_run = subprocess.run
    writes = []

    def run(command, **kwargs):
        # Execute every inspect/create unchanged; interrupt only AFTER success.
        assert command[:3] == ["docker", "buildx", "imagetools"]
        assert command[-1].startswith(REGISTRY + "/")
        targets = [command[i + 1] for i, arg in enumerate(command) if arg == "--tag"]
        assert all(ref.startswith(REGISTRY + "/") for ref in targets)
        result = real_run(command, **kwargs)
        if targets:
            writes.extend(targets)
            if len(writes) == 6:
                raise Interrupted
        return result

    expected = {f"{name}:{tag}": image["digest"] for name, image in images.items() for tag in TAGS}
    with patch.object(artifacts.subprocess, "run", run):
        try:
            artifacts.retag(images, TAGS, immutable=True)
        except Interrupted:
            pass
        else:
            raise AssertionError("promotion interruption not reached")
        assert writes == list(expected)[:6]
        for ref, digest in expected.items():
            assert artifacts.registry_digest(ref) == (digest if ref in writes else None), ref
        print("3/6 image repositories committed: six matching tags, six absent")
        artifacts.retag(images, TAGS, immutable=True)
        assert writes == list(expected)
        for ref, digest in expected.items():
            assert artifacts.registry_digest(ref) == digest, ref
        artifacts.retag(images, TAGS, immutable=True)
        assert writes == list(expected)
        print("Retry wrote only six missing tags; 12/12 digests verified; replay wrote none")


if __name__ == "__main__":
    promote(assemble())
