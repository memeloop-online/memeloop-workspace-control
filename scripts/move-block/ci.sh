#!/usr/bin/env bash
# Disposable GitHub-hosted runner only. Exercise dm-thin and cross-process I/O, including a discard.
set -euo pipefail
if [[ ${RUNNER_ENVIRONMENT:-} != github-hosted ]]; then
    echo "CI requires a GitHub-hosted runner" >&2
    exit 1
fi
cd "$(dirname "$0")"
vg=mwc-home-thin
if vgs "$vg" >/dev/null 2>&1; then
    echo "CI volume group already exists" >&2
    exit 1
fi
work=$(mktemp -d)
disk="$work/disk"
truncate -s 4G "$disk"
device=$(losetup --find --show "$disk")
disk_inode=$(stat -Lc %i "$disk")
mkdir "$work/lvm"
cat > "$work/lvm/lvm.conf" <<EOF
devices {
    use_devicesfile = 0
    filter = [ "a|^${device}\$|", "r|.*|" ]
}
EOF
export LVM_SYSTEM_DIR="$work/lvm"
vg_uuid=
cleanup() {
    local status=$? loop_inode current_uuid pv_report
    loop_inode=$(losetup --list --noheadings --output BACK-INO "$device" 2>/dev/null | xargs || true)
    if [[ $loop_inode == "$disk_inode" ]]; then
        if [[ -n $vg_uuid ]]; then
            current_uuid=$(vgs --noheadings --options vg_uuid "$vg" 2>/dev/null | xargs || true)
            pv_report=$(pvs --noheadings --options pv_name,vg_name 2>/dev/null | xargs || true)
            if [[ $current_uuid == "$vg_uuid" && $pv_report == "$device $vg" ]]; then
                vgremove -fy "$vg"
            fi
        fi
        losetup -d "$device"
    fi
    unlink "$disk"
    rm -rf "$work"
    exit "$status"
}
trap cleanup EXIT
vgcreate "$vg" "$device"
vg_uuid=$(vgs --noheadings --options vg_uuid "$vg" | xargs)
lvcreate --type thin-pool -L 3G --chunksize 64K -n pool "$vg"
src=$(cat /proc/sys/kernel/random/uuid)
dst=$(cat /proc/sys/kernel/random/uuid)
for lv in "$src" "$dst"; do
    lvcreate -V 1G -T "$vg/pool" -n "$lv"
done
python3 - "$src" "$dst" <<'PY'
import os
import subprocess
import sys
import uuid
from transfer import LEAF, changed_ranges, copy_ranges, snapshot

common = {"op": str(uuid.uuid4()), "vg": "mwc-home-thin"}
src, dst = ({**common, **snapshot([], "inspect", {**common, "lv": lv})} for lv in sys.argv[1:])
path = f"/dev/{src['vg']}/{src['lv']}"

def create(i):
    return {**common, **snapshot([], "create", src, "--origin", src["uuid"], "--round", i)}

def check(i, a, b, leaves):
    diff = snapshot([], "diff", src, "--origin", src["uuid"], "--round", i,
                    "--previous", a["uuid"], "--snapshot", b["uuid"])
    ranges = changed_ranges(diff, a, b)
    if i == 1:
        assert ranges == [[0, LEAF], [3 * LEAF, LEAF], [7 * LEAF, LEAF]], ranges
    else:
        assert not ranges
    updated = copy_ranges([], [], b, dst, ranges, leaves)
    subprocess.run(["cmp", path, f"/dev/{dst['vg']}/{dst['lv']}"], check=True)
    return updated

with open(path, "r+b", buffering=0) as volume:
    volume.write(os.urandom(LEAF))
    volume.seek(3 * LEAF)
    volume.write(os.urandom(LEAF))
    os.fsync(volume.fileno())
a = create(0)
leaves, guard = copy_ranges([], [], a, dst, [[0, src["size"]]], anchor_round=50)
snapshot([], "release", dst, "--origin", dst["uuid"], "--round", 50, "--snapshot", guard)
subprocess.run(["blkdiscard", "--offset", str(3 * LEAF), "--length", str(LEAF), path], check=True)
with open(path, "r+b", buffering=0) as volume:
    volume.write(b"changed")
    volume.seek(7 * LEAF)
    volume.write(os.urandom(4096))
    os.fsync(volume.fileno())
b = create(1)
leaves = check(1, a, b, leaves)
c = create(2)
assert check(2, b, c, leaves) == leaves
for i, snap in enumerate([a, b, c]):
    snapshot([], "release", src, "--origin", src["uuid"], "--round", i, "--snapshot", snap["uuid"])
print("Baseline, overwrite, discard, new allocation and empty delta matched the full device.")
PY
