#!/usr/bin/env bash
set -euo pipefail
test "${RUNNER_ENVIRONMENT:-}" = github-hosted
export LC_ALL=C
dir=$(sudo mktemp -d /run/mwc-project.XXXXXXXX)
mount=$dir/parent/disk
sudo mkdir -p "$mount"
sudo truncate -s 512M "$dir/image"
case "${1:-ext4}" in
  ext4) sudo mkfs.ext4 -q -O project,quota -E quotatype=prjquota "$dir/image" ;;
  xfs) sudo mkfs.xfs -q "$dir/image" ;;
  *) exit 2 ;;
esac
sudo mount -o loop "$dir/image" "$mount"
trap 'sudo umount "$mount"' EXIT

a=$(uuidgen)
b=$(uuidgen)
slot=$mount/.mwc-projects/$a
pv=$slot/volume
project() {
  sudo python3 -I project.py "$1" --tenant-userns --mount "$mount" --range 20000 20004 \
    --workspace "$2" --kib "$3" --inodes "$4" "${@:5}"
}
reject() {
  if "$@"; then
    echo "expected refusal" >&2
    exit 1
  fi
}
tenant() {
  sudo python3 -I ci-tenant.py "$mount/.mwc-projects/$1/volume" "${3:-isolated}" "$2"
}

reject project apply "$a" 8192 16
sudo test ! -e "$mount/.mwc-projects"
sudo umount "$mount"
sudo mount -o loop,prjquota "$dir/image" "$mount"
reject sudo python3 -I project.py apply --mount "$mount" --range 20000 20003 \
  --workspace "$a" --kib 8192 --inodes 16
sudo chmod 1777 "$dir/parent"
reject project apply "$a" 8192 16
sudo chmod 755 "$dir/parent"
sudo chown 1000 "$dir/parent"
reject project apply "$a" 8192 16
sudo chown 0 "$dir/parent"
sudo ln -s parent "$dir/alias"
reject project apply "$a" 8192 16 --mount "$dir/alias/disk"
sudo test ! -e "$mount/.mwc-projects"
reject project verify "$a" 8192 16
sudo mkdir "$mount/.mwc-projects"
reject project apply "$a" 8192 16
sudo rmdir "$mount/.mwc-projects"
reject project apply "$a" 8192 16 --mount "$dir"
reject project apply "$a" 8192 16 --workspace ../escape
sudo mkdir "$mount/foreign"
sudo chattr -p 20000 +P "$mount/foreign"
sudo setquota -P 20001 0 1024 0 8 "$mount"
identity=$(project apply "$a" 8192 16)
jq -e --arg a "$a" --arg mount "$mount" --arg fs "${1:-ext4}" '
  .fsType == $fs and
  .projectID == 20002 and .workspaceUUID == $a and
  .requiredPodSpec.hostUsers == false and
  .relativePath == (".mwc-projects/" + $a + "/volume") and
  .capacityKiB == 8192 and .inodeLimit == 16 and
  (.filesystemUUID | length == 36) and (tostring | contains($mount) | not)
' <<<"$identity"
test "$identity" = "$(project apply "$a" 8192 16)"
test "$identity" = "$(project verify "$a" 8192 16)"

test "$(sudo stat -c '%u:%g:%a' "$pv")" = 0:1000:2770
test "$(sudo stat -c '%u:%g' "$pv/home")" = 1000:1000
test "$(sudo stat -c '%u:%g' "$pv/temporary")" = 1000:1000
test "$(sudo stat -c '%u:%g:%a' "$slot")" = 0:0:700
test "$(sudo stat -c '%u:%g:%a' "$mount/.mwc-projects")" = 0:0:700
volume_inode=$(sudo stat -c '%i' "$pv")
home_inode=$(sudo stat -c '%i' "$pv/home")
temporary_inode=$(sudo stat -c '%i' "$pv/temporary")
record=$(sudo jq -c '{workspace,project,limits,inodes}' "$slot/record")
assert_normalized() {
  test "$(sudo stat -c '%u:%g:%a' "$pv")" = 0:1000:2770
  test "$(sudo stat -c '%u:%g' "$pv/home")" = 1000:1000
  test "$(sudo stat -c '%u:%g' "$pv/temporary")" = 1000:1000
  test "$(sudo stat -c '%u:%g:%a' "$slot")" = 0:0:700
  test "$(sudo stat -c '%u:%g:%a' "$mount/.mwc-projects")" = 0:0:700
  test "$(sudo stat -c '%i' "$pv")" = "$volume_inode"
  test "$(sudo stat -c '%i' "$pv/home")" = "$home_inode"
  test "$(sudo stat -c '%i' "$pv/temporary")" = "$temporary_inode"
  test "$(sudo jq -c '{workspace,project,limits,inodes}' "$slot/record")" = "$record"
  test "$(sudo repquota -Pnv -O csv "$mount" |
    awk -F, '$1=="#20002" {print $6 ":" $10}')" = 8192:16
}

# Verify accepts prior provisioned roots read-only; explicit apply normalizes
# them without changing inodes, quotas or the root-only parent directories.
sudo chown 0:0 "$pv"
sudo chmod 00755 "$pv"
test "$identity" = "$(project verify "$a" 8192 16)"
test "$(sudo stat -c '%u:%g:%a' "$pv")" = 0:0:755
test "$identity" = "$(project apply "$a" 8192 16)"
assert_normalized
sudo chown 0:1000 "$pv"
sudo chmod 2775 "$pv"
test "$identity" = "$(project verify "$a" 8192 16)"
test "$(sudo stat -c '%u:%g:%a' "$pv")" = 0:1000:2775
test "$identity" = "$(project apply "$a" 8192 16)"
assert_normalized
sudo chown 0:1000 "$pv"
sudo chmod 00755 "$pv"
test "$identity" = "$(project verify "$a" 8192 16)"
test "$(sudo stat -c '%u:%g:%a' "$pv")" = 0:1000:755
test "$identity" = "$(project apply "$a" 8192 16)"
assert_normalized
volume_ctime=$(sudo stat -c '%z' "$pv")
test "$identity" = "$(project apply "$a" 8192 16)"
test "$(sudo stat -c '%z' "$pv")" = "$volume_ctime"
assert_normalized
sudo chmod 0770 "$mount/.mwc-projects"
reject project apply "$a" 8192 16
sudo chmod 0700 "$mount/.mwc-projects"
assert_normalized
sudo chmod 0770 "$slot"
reject project apply "$a" 8192 16
sudo chmod 0700 "$slot"
assert_normalized

sudo mkdir "$mount/.mwc-projects/$b"
reject project apply "$b" 8192 16
sudo rmdir "$mount/.mwc-projects/$b"
reject project apply "$a" 8192 16 --range 20000 30000
reject project apply "$a" 4096 16
reject project apply "$a" 8192 15

# Simulate interruption after setting quota but before tagging all directories.
pending() {
  local data
  data=$(sudo jq "$1" "$slot/record")
  echo "$data" | sudo tee "$slot/record" >/dev/null
}
pending '.pending = .limits | .limits = null'
sudo chattr -p 0 -P "$pv/temporary"
sudo chown 0:0 "$pv"
sudo chmod 00755 "$pv"
reject project verify "$a" 8192 16
sudo touch "$pv/temporary/keep"
reject project apply "$a" 8192 16
sudo test -f "$pv/temporary/keep"
test "$(sudo stat -c '%u:%g:%a' "$pv")" = 0:0:755
sudo lsattr -pd "$pv/temporary" | awk '$1 != 0 || $2 ~ /P/ {exit 1}'
sudo unlink "$pv/temporary/keep"
sudo chown 0:1000 "$pv/home"
reject project apply "$a" 8192 16
sudo chown 1000:1000 "$pv/home"

# Two retries for one unfinished allocation race two creates for its neighbor.
pids=()
for workspace in "$a" "$b" "$a" "$b"; do
  project apply "$workspace" 8192 16 | jq -e --arg a "$a" --arg w "$workspace" \
    '.workspaceUUID == $w and .projectID == (if $w == $a then 20002 else 20003 end)' &
  pids+=("$!")
done
for pid in "${pids[@]}"; do wait "$pid"; done
test "$identity" = "$(project verify "$a" 8192 16)"
assert_normalized
project verify "$b" 8192 16

# An existing WFFC claim owns its slot even if setup stops mid-allocation.
c=$(uuidgen)
namespace_uid=$(uuidgen)
claim_uid=$(uuidgen)
binding=(--namespace-uid "$namespace_uid" --claim-uid "$claim_uid")
reject project allocate "$c" 8192 16 --namespace-uid "$namespace_uid"
reject project allocate "$a" 8192 16 "${binding[@]}"
allocated=$(project allocate "$c" 8192 16 "${binding[@]}")
claim_slot=$mount/.mwc-projects/$c
sudo jq -e --arg ns "$namespace_uid" --arg uid "$claim_uid" \
  '.namespaceUID == $ns and .claimUID == $uid and .project == 20004' "$claim_slot/record"
unfinished=$(sudo jq '.pending = .limits | .limits = null' "$claim_slot/record")
echo "$unfinished" | sudo tee "$claim_slot/record" >/dev/null
sudo chattr -p 0 -P "$claim_slot/volume/home"
reject project allocate "$c" 8192 16 --namespace-uid "$namespace_uid" --claim-uid "$(uuidgen)"
reject project allocate "$c" 8192 16 --namespace-uid "$(uuidgen)" --claim-uid "$claim_uid"
reject project verify "$c" 8192 16 "${binding[@]}"
test "$allocated" = "$(project allocate "$c" 8192 16 "${binding[@]}")"
reject project allocate "$c" 16384 16 "${binding[@]}"
test "$allocated" = "$(project verify "$c" 8192 16 "${binding[@]}")"
reject project apply "$(uuidgen)" 8192 16

# Never trust chattr's exit code alone. Compare actual IDs and charged blocks
# after writes; the initial-userns control may escape on owner-writable inodes.
for mode in control isolated; do
  tenant "$b" '
    mkdir home/sub
    touch temporary/file
    chattr -P home/sub || echo "inheritance change denied"
    chattr -p 0 temporary/file || echo "project change denied"
    dd if=/dev/zero of=home/sub/new bs=1M count=1 conv=fsync status=none
    dd if=/dev/zero of=temporary/file bs=1M count=1 conv=fsync status=none
  ' "$mode"
  other=$mount/.mwc-projects/$b/volume
  read -r sub flags _ < <(sudo lsattr -pd "$other/home/sub")
  read -r inherited _ < <(sudo lsattr -p "$other/home/sub/new")
  read -r changed _ < <(sudo lsattr -p "$other/temporary/file")
  read -r kib files < <(sudo repquota -Pnv -O csv "$mount" |
    awk -F, '$1=="#20003" {print $4, $8}')
  echo "$mode: flags=$flags new=$inherited file=$changed charged=$kib KiB/$files inodes"
  test "$sub" = 20003
  charged=0
  for id in "$inherited" "$changed"; do
    if [[ $id == 20003 ]]; then ((charged+=1)); else test "$id" = 0; fi
  done
  (( files == 4 + charged && kib >= charged * 1024 && kib < (charged + 1) * 1024 ))
  if [[ $mode == isolated ]]; then
    [[ $flags == *P* && $charged == 2 ]]
  elif [[ $flags != *P* || $charged != 2 ]]; then
    echo 'Initial namespace unsafe: UID 1000 changed inheritance or escaped accounting'
  fi
  tenant "$b" 'rm home/sub/new temporary/file; rmdir home/sub' "$mode"
done

# shellcheck disable=SC2016 # Expand in the tenant shell.
tenant "$a" '
  full="quota exceeded"
  if [[ $(stat -f -c %T home) == xfs ]]; then full="No space left on device"; fi
  chattr -P home || echo "inheritance change denied"
  chattr -p 0 temporary || echo "project change denied"
  dd if=/dev/zero of=home/data bs=1M count=5 conv=fsync status=none
  if err=$(dd if=/dev/zero of=temporary/fill bs=1M count=5 conv=fsync 2>&1); then exit 1; fi
  grep -qi "$full" <<<"$err"
  rm temporary/fill
  touch temporary/{1..12}
  if err=$(touch home/extra 2>&1); then exit 1; fi
  grep -qi "$full" <<<"$err"
'
tenant "$b" 'echo neighbor > temporary/check'
# A migrated Home can inherit the source root's metadata on the original inode.
sudo chown 0:1000 "$pv/home"
sudo chmod 2777 "$pv/home"
project verify "$a" 8192 16
project apply "$a" 8192 16
pending '.pending = [16384, 32]'
sudo setquota -P 20002 0 16384 0 32 "$mount"
reject project verify "$a" 16384 32
project apply "$a" 16384 32 &
retry=$!
project apply "$a" 16384 32
wait "$retry"
project apply "$a" 24576 48
project verify "$a" 24576 48
test "$(sudo stat -c '%i:%u:%g:%a' "$pv/home")" = "$home_inode:0:1000:2777"
# shellcheck disable=SC2016 # Expand in the tenant shell.
tenant "$a" '
  test "$(stat -c %s home/data)" = 5242880
  dd if=/dev/zero of=temporary/grow bs=1M count=14 conv=fsync status=none
  touch home/extra
'
tenant "$b" 'grep -qx neighbor temporary/check'

sudo chattr -P "$pv/home"
reject project apply "$a" 32768 64
sudo chattr +P "$pv/home"
sudo mv "$pv/home" "$pv/saved"
sudo mkdir "$pv/home"
reject project apply "$a" 32768 64
sudo rmdir "$pv/home"
sudo ln -s "$mount/foreign" "$pv/home"
reject project apply "$a" 32768 64
sudo unlink "$pv/home"
sudo mv "$pv/saved" "$pv/home"
project verify "$a" 24576 48
sudo setquota -P 20002 0 32768 0 64 "$mount"
reject project verify "$a" 24576 48
reject project apply "$a" 32768 64
project verify "$b" 8192 16
