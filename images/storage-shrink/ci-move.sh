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
      for mountpoint in "$temp"/{source,target}-{home,tmp}; do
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
  # Like the production helper, don't give the proof reader access to XFS's
  # trusted aliases for the same POSIX ACLs it reads through system.*.
  sudo setpriv --bounding-set=-sys_admin python3 -B "${fixture%/*}/ci-delta.py" "$temp"
  exit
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
docker run --rm --network none "${caps[@]}" --entrypoint python3 \
  -v "$temp/source-home:/home-volume" -v "$temp/source-tmp:/temporary-volume" \
  -v "$fixture:/ci-move.py:ro" "$image" -I /ci-move.py seed "$mode"
# A new ext4 target may already contain this filesystem-created empty directory.
sudo mkdir -m 0700 -- "$temp/target-home/lost+found"

start_import() {
  docker run -d --name "$run-import" --network "$run" --read-only "${caps[@]}" \
    --tmpfs /tmp:rw,noexec,nosuid,mode=1777 \
    -v "$temp/import:/tls:ro" -v "$temp/import.json:/dev/termination-log" \
    -v "$temp/target-home:/home-volume" -v "$temp/target-tmp:/temporary-volume" \
    --entrypoint python3 "$image" -I "$helper" import "$operation" "$target_home" "$target_tmp" >/dev/null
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
  docker run -d --name "$run-export" --network "$run" --read-only "${caps[@]}" \
    -v "$temp/$role:/tls:ro" -v "$temp/export.json:/dev/termination-log" \
    -v "$temp/source-home:/home-volume:ro" -v "$temp/source-tmp:/temporary-volume:ro" \
    --entrypoint python3 "$image" -I "$helper" export "$operation" "$importer_ip" "$source_home" "$source_tmp" >/dev/null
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
