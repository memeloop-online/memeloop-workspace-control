#!/bin/bash
set -euo pipefail

image=${1:?provide the built helper image}
mode=${2:-}
case $mode in
  "") ;;
  --xfs|--xfs-time32-tmp|--xfs-delta)
    test "${RUNNER_ENVIRONMENT:-}" = github-hosted
    ;;
  *) echo 'usage: ci-move.sh IMAGE [--xfs|--xfs-time32-tmp|--xfs-delta]' >&2; exit 2 ;;
esac
fixture="$(cd "$(dirname "$0")" && pwd)/ci-move.py"
temp="$(mktemp -d)"
run="mwc-storage-move-$$"
operation=10000000-0000-7000-8000-000000000010
source_home=10000000-0000-7000-8000-000000000011
source_tmp=10000000-0000-7000-8000-000000000012
target_home=10000000-0000-7000-8000-000000000013
target_tmp=10000000-0000-7000-8000-000000000014
caps=(--cap-drop ALL --cap-add CHOWN --cap-add DAC_OVERRIDE --cap-add FOWNER --cap-add FSETID)
helper=/usr/local/lib/mwc/storage_move.py
cleanup() {
  local status=$? mountpoint probe live released=true
  docker rm -f "$run-import" "$run-export" >/dev/null 2>&1 || true
  docker network rm "$run" >/dev/null 2>&1 || true
  if [[ -n $mode ]]; then
    if live="$(docker container ls -aq --filter "name=^/?${run}-(import|export)$")" && [[ -z $live ]]; then
      for mountpoint in "$temp"/{source,target}-{home,tmp} "$temp/seed-home"; do
        if [[ ! -d $mountpoint ]]; then
          continue
        fi
        if mountpoint -q -- "$mountpoint"; then
          sudo umount -- "$mountpoint" || released=false
        else
          probe=$?
          # 32 means the directory exists and is not a mountpoint.
          [[ $probe == 32 ]] || released=false
        fi
      done
    else
      released=false
    fi
  fi
  if [[ $released == true ]]; then
    sudo rm -rf --one-file-system -- "$temp" || status=1
  else
    echo 'Could not release the fixture mounts; preserving their isolated directory.' >&2
    status=1
  fi
  exit "$status"
}
trap cleanup EXIT

umask 077
mkdir "$temp"/{source,target}-{home,tmp}
if [[ -n $mode ]]; then
  for volume in source-home source-tmp target-home target-tmp; do
    disk="$temp/$volume.xfs"
    mountpoint="$temp/$volume"
    truncate -s 512M "$disk"
    format_options=()
    case "$mode:$volume" in
      --xfs-time32-tmp:source-tmp) format_options=(-m bigtime=1) ;;
      --xfs-time32-tmp:target-tmp) format_options=(-m bigtime=0) ;;
    esac
    mkfs.xfs -q "${format_options[@]}" "$disk"
    sudo mount -t xfs -o loop -- "$disk" "$mountpoint"
    test "$(findmnt -nro FSTYPE --mountpoint "$mountpoint")" = xfs
  done
  test "$(stat -c %d "$temp"/{source,target}-{home,tmp} | sort -u | wc -l)" -eq 4
  echo 'Source and replacement Home and TMP use four distinct XFS devices.'
fi
if [[ $mode == --xfs-delta ]]; then
  layout="$(dirname "$fixture")/../../src/kubernetes/storage_shrink"
  docker run --rm --entrypoint /usr/bin/python3 "${caps[@]}" --network none \
    -v "$layout:/test:ro" -v "$temp/source-tmp:/xfs" \
    -e MWC_SCRATCH_LAYOUT_TEST_DIR=/xfs \
    "$image" -B /test/scratch_layout_regression.py
  # Like the production helper, don't give the proof reader access to XFS's
  # trusted aliases for the same POSIX ACLs it reads through system.*.
  sudo setpriv --bounding-set=-sys_admin python3 -B "${fixture%/*}/ci-delta.py" "$temp"
fi

openssl req -new -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -noenc -days 1 -subj /CN=mwc-ci-move-ca \
  -addext 'basicConstraints=critical,CA:TRUE,pathlen:0' -addext 'keyUsage=critical,keyCertSign' \
  -out "$temp/ca.crt" -keyout "$temp/ca.key" 2>/dev/null
for role in import export wrong-role; do
  mkdir "$temp/$role"
  cp "$temp/ca.crt" "$temp/$role/ca.crt"
  usage=clientAuth
  if [[ $role == import ]]; then usage=serverAuth; fi
  openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -noenc -subj "/CN=mwc-storage-move-$role" \
    -out "$temp/$role.csr" -keyout "$temp/$role/tls.key" 2>/dev/null
  printf 'basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=%s\nsubjectAltName=DNS:mwc-storage-move-%s\n' \
    "$usage" "$role" > "$temp/$role.extensions"
  openssl x509 -req -in "$temp/$role.csr" -CA "$temp/ca.crt" -CAkey "$temp/ca.key" \
    -CAcreateserial -days 1 -extfile "$temp/$role.extensions" -out "$temp/$role/tls.crt" 2>/dev/null
done
touch "$temp"/{import,export}.json
docker network create --internal "$run" >/dev/null
if [[ $mode != --xfs-delta ]]; then
  docker run --rm --network none "${caps[@]}" --entrypoint python3 \
    -v "$temp/source-home:/home-volume" -v "$temp/source-tmp:/temporary-volume" \
    -v "$fixture:/ci-move.py:ro" "$image" -I /ci-move.py seed "$mode"
  if [[ -z $mode ]]; then
    docker run --rm --network none --entrypoint python3 "$image" -I -c '
import sys
from unittest.mock import patch
sys.path.insert(0, "/usr/local/lib/mwc")
from storage_move import connect_export
connected = object()
with patch("socket.create_connection", side_effect=[ConnectionRefusedError(), connected]) as dial:
    assert connect_export("127.0.0.1") is connected
    assert dial.call_count == 2
'
    timeout 30s docker run --rm --network none "${caps[@]}" --entrypoint python3 \
      -v "$temp/source-home:/home-volume:ro" -v "$temp/target-tmp:/temporary-volume/readonly:ro" \
      -v "$fixture:/ci-move.py:ro" "$image" -I /ci-move.py archive-error
  fi
  # A new ext4 target may already contain this filesystem-created empty directory.
  sudo mkdir -m 0700 -- "$temp/target-home/lost+found"
fi

start_import() {
  if [[ $# == 0 ]]; then set -- "$helper" import "$operation" "$target_home" "$target_tmp"; fi
  local mounts=()
  if [[ $mode != --xfs-delta || $4 == home ]]; then mounts+=(-v "$temp/target-home:/home-volume"); fi
  if [[ $mode != --xfs-delta ]]; then
    mounts+=(-v "$temp/target-tmp:/temporary-volume")
  elif [[ $4 == temporary ]]; then
    mounts+=(-v "$destination:/temporary-volume")
  fi
  docker run -d --name "$run-import" --network "$run" --read-only "${caps[@]}" \
    -e "MWC_DELTA_QUICK=${quick_delta:-0}" \
    -e "MWC_MOVE_SEED=${seed_delta:-0}" \
    --tmpfs /tmp:rw,noexec,nosuid,mode=1777 \
    -v "$temp/import:/tls:ro" -v "$temp/import.json:/dev/termination-log" \
    "${mounts[@]}" \
    --entrypoint python3 "$image" -I "$@" >/dev/null
  for attempt in {1..100}; do
    if docker exec "$run-import" /usr/bin/test -f /tmp/mwc-move-ready; then
      docker inspect --format '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "$run-import"
      return
    fi
    sleep 0.1
  done
  echo 'import helper did not become ready' >&2
  return 1
}

start_export() {
  local role=$1
  local importer_ip=$2
  shift 2
  if [[ $# == 0 ]]; then set -- "$helper" export "$operation" "$importer_ip" "$source_home" "$source_tmp"; fi
  local mounts=()
  if [[ $mode != --xfs-delta || $4 == home ]]; then mounts+=(-v "$temp/source-home:/home-volume:ro"); fi
  if [[ $mode != --xfs-delta || $4 == temporary ]]; then mounts+=(-v "$temp/source-tmp:/temporary-volume:ro"); fi
  if [[ $mode == --xfs-delta && $4 == home && ${quick_delta:-0} == 1 ]]; then
    mounts+=(-v "$temp/seed-home:/seed-volume:ro")
  fi
  docker run -d --name "$run-export" --network "$run" --read-only "${caps[@]}" \
    -e "MWC_DELTA_QUICK=${quick_delta:-0}" \
    -e "MWC_MOVE_SEED=${seed_delta:-0}" \
    -v "$temp/$role:/tls:ro" -v "$temp/export.json:/dev/termination-log" \
    "${mounts[@]}" \
    --entrypoint python3 "$image" -I "$@" >/dev/null
}

wait_role() {
  local role=$1
  local expected=$2
  local exit_code
  exit_code="$(timeout 90 docker wait "$run-$role")"
  if [[ "$exit_code" != "$expected" ]]; then
    cat "$temp/$role.json" >&2
    docker logs "$run-$role" >&2
    return 1
  fi
}

if [[ $mode == --xfs-delta ]]; then
  delta=/usr/local/lib/mwc/storage_delta.py
  docker run --rm -i --network none --entrypoint python3 "$image" - <<'PY'
import os, sys, tempfile
from pathlib import Path
from unittest.mock import patch
sys.path.insert(0, "/usr/local/lib/mwc")
import storage_move as move
import storage_delta as delta

with tempfile.TemporaryDirectory() as directory:
    assert delta.rsync_options(delta.seed_mode(directory)) == [
        opt for opt in delta.OPTIONS if opt != "--checksum"]
    hidden = Path(directory) / ".partial"
    hidden.symlink_to("missing")
    assert "--checksum" in delta.rsync_options(delta.seed_mode(directory))
    hidden.unlink()
    path = Path(directory) / "file"
    path.write_bytes(b"before")
    nested = Path(directory) / "renamed"
    nested.mkdir()
    os.link(path, nested / "alias")
    with patch.object(move, "file_digest", side_effect=AssertionError("read seed payload")):
        seed = move.canonical_proof(directory, "home", seed=True)
        assert "seed_metadata_sha256" in seed and "sha256" not in seed
PY
  # Put the QUICK cutoff just after fixture creation without waiting out the
  # five-minute skew allowance. Only later mutations have recent ctime.
  operation="$(python3 -c 'import time, uuid; print(uuid.UUID(int=((time.time_ns() // 1000000 + 300001) << 80) | (7 << 76) | (2 << 62)))')"
  for volume in home temporary; do
    source=$source_home target=$target_home directory=$temp/source-home destination=$temp/target-home
    if [[ $volume == temporary ]]; then
      source=$source_tmp target=$target_tmp directory=$temp/source-tmp destination=$temp/target-tmp
    fi
    # Split a byte-identical sparse link. The importer never sees the source mount.
    sudo python3 - "$directory" <<'PY'
import subprocess, sys
from pathlib import Path
root = Path(sys.argv[1])
(root / "sparse-a").unlink()
subprocess.run(["cp", "-p", "--reflink=auto", "--", root / "sparse", root / "sparse-a"], check=True)
(root / "tree" / "renamed").unlink()
PY
    attempts=(full seed quick)
    if [[ $volume == temporary ]]; then attempts=(full empty seed quick); fi
    for attempt in "${attempts[@]}"; do
      quick_delta=0 seed_delta=0
      if [[ $attempt == quick ]]; then quick_delta=1; fi
      if [[ $attempt == seed || $attempt == empty ]]; then seed_delta=1; fi
      if [[ $attempt == empty ]]; then
        # Keep the original full-delta fixture, then seed and retry on the
        # same fresh XFS directory, just like a new local project.
        destination=$temp/target-tmp/fresh-project
        sudo mkdir -- "$destination"
      fi
      # Each pass has a fresh change invisible to rsync's size/mtime check.
      sudo python3 - "$directory/same-size-and-mtime" "$attempt" <<'PY'
import os, sys
from pathlib import Path
path = Path(sys.argv[1])
meta = path.stat()
with path.open("r+b") as file:
    file.seek(2 << 20)
    file.write(sys.argv[2].encode())
os.utime(path, ns=(meta.st_atime_ns, meta.st_mtime_ns))
if sys.argv[2] == "seed":
    (path.parent / "removed-after-seed").touch()
elif sys.argv[2] == "quick":
    (path.parent / "removed-after-seed").unlink()
PY
      args=("$operation" "$volume" "$source" "$target")
      ip="$(start_import "$delta" import "${args[@]}")"
      if [[ $attempt == empty ]]; then
        # Valid credentials and claim IDs are not enough to change the mode
        # between the probe and the rsync connection.
        docker run --rm -i --network "$run" --read-only "${caps[@]}" \
          -v "$temp/export:/tls:ro" --entrypoint python3 "$image" -I - "$ip" "${args[@]}" <<'PY'
import asyncio, sys
sys.path.insert(0, "/usr/local/lib/mwc")
from storage_delta import export_session, negotiate_seed

async def mismatch(peer, operation, volume, source, target):
    identity = ["MWC-DELTA-SEED-2", volume, operation, source, target]
    assert await negotiate_seed(peer, identity) == "empty"
    async with export_session(peer, [*identity, "checksum"]) as (reader, _):
        assert not await reader.read(1), "importer started hard-link exchange"

asyncio.run(asyncio.wait_for(mismatch(*sys.argv[1:]), 30))
PY
        wait_role import 1
        docker rm "$run-import" >/dev/null
        ip="$(start_import "$delta" import "${args[@]}")"
      fi
      if [[ $volume:$attempt == home:full ]]; then
        start_export wrong-role "$ip" "$delta" export "${args[@]}" "$ip"
        wait_role export 1
        test ! -s "$temp/import.json"
        docker rm "$run-export" >/dev/null
        # Even a genuine exporter cannot apply a delta for a different target.
        start_export export "$ip" "$delta" export "$operation" "$volume" "$source" "$target_tmp" "$ip"
        wait_role export 1
        wait_role import 1
        test ! -s "$temp/import.json"
        sudo test -e "$temp/target-home/tree/renamed"
        docker rm "$run-import" "$run-export" >/dev/null
        ip="$(start_import "$delta" import "${args[@]}")"
      fi
      start_export export "$ip" "$delta" export "${args[@]}" "$ip"
      wait_role export 0
      wait_role import 0
      sudo cmp -- "$directory/same-size-and-mtime" "$destination/same-size-and-mtime"
      if [[ $attempt != full ]]; then
        # Independent full comparison in CI only, after the helpers exit.
        sudo setpriv --bounding-set=-sys_admin python3 -B - "${fixture%/*}" "$directory" "$destination" <<'PY'
import sys
sys.path.insert(0, sys.argv[1])
from storage_move import canonical_proof
assert canonical_proof(sys.argv[2], "ci") == canonical_proof(sys.argv[3], "ci")
PY
      fi
      python3 - "$temp" "${args[@]}" "$attempt" "$run" <<'PY'
import json, subprocess, sys
from pathlib import Path
directory, op, volume, source, target, attempt, run = sys.argv[1:]
seed = attempt in ("empty", "seed")
proofs = []
for role, uid in (("import", target), ("export", source)):
    receipt = json.loads((Path(directory) / f"{role}.json").read_bytes())
    assert (receipt["kind"], receipt["operation_id"], receipt["role"], receipt["volume"]) == (
        "delta-volume", op, role, volume)
    proof = receipt["proof"]
    expected_kind = "seed_metadata" if seed else ("seeded_transfer" if attempt == "quick" else None)
    assert receipt.get("proof_kind") == expected_kind
    assert ("seed_metadata_sha256" in proof) == seed
    assert ("sha256" in proof) == (attempt == "full")
    assert ("transfer_sha256" in proof) == (attempt == "quick")
    if attempt == "quick":
        assert set(proof) == {"claim_uid", "transfer_sha256"}
        assert len(bytes.fromhex(proof["transfer_sha256"])) == 32
    assert proof.pop("claim_uid") == uid
    proofs.append(proof)
    logs = subprocess.run(["docker", "logs", f"{run}-{role}"], check=True,
                          stdout=subprocess.PIPE, stderr=subprocess.STDOUT).stdout
    records = [json.loads(line) for line in logs.decode().splitlines()]
    assert records
    for record in records:
        assert {"event", "operation_id", "role", "volume", "transfer", "stage",
                "elapsed_ms"} <= set(record) <= {
                    "event", "operation_id", "role", "volume", "transfer", "stage",
                    "elapsed_ms", "transferred_bytes", "bytes_per_second", "scanned_entries"}
        assert (record["event"], record["operation_id"], record["role"], record["volume"]) == (
            "storage_delta_progress", op, role, volume)
        assert record["transfer"] == ("seed" if seed else "switch")
        assert type(record["elapsed_ms"]) is int
        assert "bytes_per_second" not in record or record.get("transferred_bytes")
    elapsed = [record["elapsed_ms"] for record in records]
    assert elapsed[0] >= 0 and elapsed == sorted(elapsed)
    stages = [record["stage"] for record in records]
    assert stages[-2:] == ["proof", "completed"], stages
    if role == "import":
        wire_bytes = receipt["rsync_received_bytes"]
        if attempt == "empty":
            assert wire_bytes > 3 << 20, wire_bytes  # first copy of 4 MiB incompressible data
        else:
            assert 0 < wire_bytes < 1 << 20, wire_bytes
        transferred = [record["transferred_bytes"] for record in records
                       if "transferred_bytes" in record]
        assert transferred == sorted(transferred) and transferred[-1] == wire_bytes
        scanned = [record["scanned_entries"] for record in records
                   if "scanned_entries" in record]
        assert scanned and scanned == sorted(scanned)
    else:
        assert all("transferred_bytes" not in record and "scanned_entries" not in record
                   for record in records)
assert proofs[0] == proofs[1]
print(f"Authenticated {volume} delta {attempt}: matching proofs, {wire_bytes} rsync bytes.")
PY
      docker rm "$run-import" "$run-export" >/dev/null
      if [[ $volume:$attempt == home:seed ]]; then
        # Clone the unmounted XFS image, not its files. As with a TopoLVM thin
        # clone, the read-only mount has distinct st_dev but preserves inodes.
        cold_inode="$(sudo stat -c %i "$destination/tree/split")"
        sudo umount -- "$directory"
        cp --reflink=auto --sparse=always -- "$temp/source-home.xfs" "$temp/seed-home.xfs"
        mkdir "$temp/seed-home"
        sudo mount -t xfs -o loop -- "$temp/source-home.xfs" "$directory"
        sudo mount -t xfs -o loop,ro,nouuid -- "$temp/seed-home.xfs" "$temp/seed-home"
        sudo mv -- "$directory/tree/replaced" "$directory/tree/former"
        sudo mv -- "$directory/tree/prepared" "$directory/tree/replaced"
        sudo touch "$directory/tree/replaced/new-sibling"
      elif [[ $volume:$attempt == home:quick ]]; then
        test "$(sudo stat -c %i "$destination/tree/split")" = "$cold_inode"
        sudo cmp "$directory/tree/replaced/child" "$destination/tree/replaced/child"
      fi
    done
  done
  exit
fi

docker run -d --name "$run-import" --network "$run" --read-only --cap-drop ALL \
  --entrypoint /usr/bin/sleep "$image" 90 >/dev/null
ip="$(docker inspect --format '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "$run-import")"
start_export export "$ip"
wait_role export 1
python3 - "$temp/export.json" <<'PY'
import json
import sys

with open(sys.argv[1]) as evidence:
    result = json.load(evidence)
assert result == {"role": "export", "stage": "tcp-connect", "reason": "ECONNREFUSED"}, result
PY
docker rm -f "$run-import" "$run-export" >/dev/null
: > "$temp/export.json"

ip="$(start_import)"
docker run --rm --network "$run" --read-only --cap-drop ALL --entrypoint python3 "$image" -c '
import socket
import sys

with socket.create_connection((sys.argv[1], 7443), timeout=5) as connection:
    connection.sendall(b"not a TLS handshake")
' "$ip"
start_export wrong-role "$ip"
wait_role export 1
test ! -s "$temp/import.json"
import_logs="$(docker logs "$run-import" 2>&1)"
test -z "$import_logs"
tmp_entries="$(ls -A "$temp/target-tmp")"
home_entries="$(ls -A "$temp/target-home")"
test -z "$tmp_entries"
test "$home_entries" = lost+found
docker rm "$run-export" >/dev/null
: > "$temp/export.json"

start_export export "$ip"
wait_role export 0
wait_role import 0
for role in import export; do
  docker logs "$run-$role" > "$temp/$role-progress.jsonl" 2>&1
done
python3 - "$operation" "$temp/import-progress.jsonl" "$temp/export-progress.jsonl" <<'PY'
from itertools import groupby
import json
from pathlib import Path
import sys

expected = ["home-archive", "home-sockets", "temporary-archive", "temporary-sockets",
            "close", "home-verify", "temporary-verify", "complete"]
milestones = []
for role, logs in zip(("import", "export"), sys.argv[2:]):
    records = [json.loads(line) for line in Path(logs).read_text().splitlines()]
    for record in records:
        assert record == {"event": "storage_move_progress", "operation_id": sys.argv[1],
                          "role": role, "stage": record["stage"], "archive_bytes": record["archive_bytes"]}
    counts = [record["archive_bytes"] for record in records]
    assert counts == sorted(counts) and counts[0] == 0
    transitions = [(stage, next(group)["archive_bytes"]) for stage, group in groupby(records, lambda r: r["stage"])]
    assert [stage for stage, _ in transitions] == expected
    groups = dict(transitions)
    home, both = groups["home-sockets"], groups["temporary-sockets"]
    assert 0 < home == groups["temporary-archive"] < both == counts[-1]
    milestones.append((home, both))
assert milestones[0] == milestones[1], milestones
home, both = milestones[0]
# More than 10 MiB of regular file data in Home; compression must change the
# real transferred bytes even with 2 MiB of seeded incompressible data.
assert home < 4 * 1024**2, home
print(f"Compressed archive bytes over mTLS: Home {home}, Home+TMP {both}.")
PY

docker run --rm --network none "${caps[@]}" --entrypoint python3 \
  -v "$temp/target-home:/home-volume" -v "$temp/target-tmp:/temporary-volume" \
  -v "$temp/source-home:/proof/source-home:ro" -v "$temp/source-tmp:/proof/source-tmp:ro" \
  -v "$temp/import.json:/proof/import:ro" -v "$temp/export.json:/proof/export:ro" \
  -v "$fixture:/ci-move.py:ro" "$image" -I /ci-move.py verify "$mode" \
    "$operation" "$source_home" "$source_tmp" "$target_home" "$target_tmp"
