#!/usr/bin/env bash
# Disposable GitHub-hosted VM; test real systemd ordering across OS reboots.
set -euo pipefail
test "${GITHUB_ACTIONS:-}" = true
test "${RUNNER_ENVIRONMENT:-}" = github-hosted
umask 077
dir=$1
mode=${2:-ordinary}
runtime=${3:-mwc-native}
case "$runtime" in mwc-native|mwc-runsc) ;; *) exit 2 ;; esac
mkdir -p "$dir"
src=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
fetch() {
  curl -fsSL --retry 2 -o "$dir/$1" "$2"
  printf '%s  %s\n' "$3" "$dir/$1" | sha256sum -c
}
fetch noble.img 'https://cloud-images.ubuntu.com/releases/24.04/release-20261017/ubuntu-24.04-server-cloudimg-amd64.img' \
  04e8f2461a16a44e78a370284471f29616cdd9baf1893df25807b71f985b6c94
fetch k3s 'https://github.com/k3s-io/k3s/releases/download/v1.36.2%2Bk3s1/k3s' \
  65a55ec56c24eab44383086166ec620a491952b7e23941a49ddca6e8a4c4b4de
disk_args=()
case "$mode" in
  ordinary|agent) disk_size=16G; cpus=2; memory=4096 ;;
  workspace|integrated-online|integrated-haixia-kernel|integrated-haixia-installer)
    disk_size=24G; cpus=3; memory=5120
    truncate -s 14G "$dir/home.raw"
    truncate -s 7G "$dir/scratch.raw"
    disk_args=(-drive "file=$dir/home.raw,format=raw,if=none,id=home,cache=none"
      -device virtio-blk-pci,drive=home,serial=mwc-ci-home
      -drive "file=$dir/scratch.raw,format=raw,if=none,id=scratch,cache=none"
      -device virtio-blk-pci,drive=scratch,serial=mwc-ci-scratch)
    ;;
  *) exit 2 ;;
esac
qemu-img resize "$dir/noble.img" "$disk_size"
ssh-keygen -q -t ed25519 -N '' -f "$dir/client"
ssh-keygen -q -t ed25519 -N '' -f "$dir/guest"
printf 'mwc-ci-guest %s\n' "$(cat "$dir/guest.pub")" > "$dir/known-hosts"
{
  printf '%s\n' '#cloud-config' 'ssh_pwauth: false' 'ssh_authorized_keys:'
  printf '  - %s\n' "$(cat "$dir/client.pub")"
  printf '%s\n' 'ssh_keys:' '  ed25519_private: |'
  sed 's/^/    /' "$dir/guest"
  printf '  ed25519_public: %s\n' "$(cat "$dir/guest.pub")"
} > "$dir/user-data"
printf '%s\n' 'instance-id: mwc-runtime-boot' 'local-hostname: mwc-runtime-boot' > "$dir/meta-data"
cloud-localds "$dir/seed.img" "$dir/user-data" "$dir/meta-data"
if [[ -c /dev/kvm && ! -w /dev/kvm ]]; then
  sudo chgrp "$(id -g)" /dev/kvm
  sudo chmod g+rw /dev/kvm
fi
if [[ -r /dev/kvm && -w /dev/kvm ]]; then
  acceleration=(-accel kvm -cpu host)
else
  acceleration=(-accel tcg,thread=multi -cpu max)
fi
printf 'Starting %s guest with %s, %s vCPUs, %s MiB RAM\n' "$mode" "${acceleration[1]}" "$cpus" "$memory"
# Explicit devices can be enumerated ahead of implicit virtio drives. Always
# boot the OS disk rather than a newly attached empty CSI disk or the seed.
launch_guest() {
  local log=$1
  shift
  qemu-system-x86_64 "${acceleration[@]}" -display none -smp "$cpus" -m "$memory" \
    -drive "file=$dir/noble.img,format=qcow2,if=none,id=os" -device virtio-blk-pci,drive=os,bootindex=1 \
    -drive "file=$dir/seed.img,format=raw,if=virtio,readonly=on" \
    "${disk_args[@]}" \
    -nic user,model=virtio,hostfwd=tcp:127.0.0.1:22345-:22 -serial "file:$dir/$log" "$@" &
  vm_pid=$!
}
if [[ $mode == integrated-haixia-* ]]; then
  bash "$src/ci/haixia-kernel.sh" fetch "$dir"
  launch_guest k3s-bootstrap-guest.log
else
  launch_guest k3s-guest.log
fi
cleanup() {
  local status=$?
  if [[ $status != 0 ]]; then
    if [[ $mode == workspace ]]; then
      timeout 20s ssh "${options[@]}" -p 22345 ubuntu@127.0.0.1 \
        sudo bash /home/ubuntu/mwc-ci/workspace-reboot-guest.sh "$runtime" diagnostics || true
    elif [[ $mode == integrated-* ]]; then
      timeout 30s ssh "${options[@]}" -p 22345 ubuntu@127.0.0.1 \
        sudo bash /home/ubuntu/mwc-ci/integrated-bundle-guest.sh diagnostics \
        > "$dir/integrated-diagnostics.log" 2>&1 || true
    elif [[ $mode == agent ]]; then
      timeout 20s ssh "${options[@]}" -p 22345 ubuntu@127.0.0.1 \
        sudo env MWC_BOOT_MODE=agent bash /home/ubuntu/mwc-ci/guest.sh diagnostics \
        > "$dir/agent-diagnostics.log" 2>&1 || true
    fi
  fi
  if [[ -n $vm_pid ]]; then
    kill "$vm_pid" 2>/dev/null || true
    wait "$vm_pid" 2>/dev/null || true
  fi
}
trap cleanup EXIT

options=(-o BatchMode=yes -o StrictHostKeyChecking=yes -o "UserKnownHostsFile=$dir/known-hosts"
  -o GlobalKnownHostsFile=/dev/null -o HostKeyAlias=mwc-ci-guest -o ConnectTimeout=2 -o ServerAliveInterval=5
  -o IdentitiesOnly=yes -i "$dir/client")
guest() { ssh "${options[@]}" -p 22345 ubuntu@127.0.0.1 "$@"; }
boot_id() {
  local prior=${1:-} id
  for _ in {1..120}; do
    if id=$(guest cat /proc/sys/kernel/random/boot_id 2>/dev/null) && [[ -n $id && $id != "$prior" ]]; then
      printf '%s\n' "$id"
      return
    fi
    kill -0 "$vm_pid"
    sleep 2
  done
  return 1
}
step() { guest sudo env "MWC_BOOT_MODE=$mode" bash /home/ubuntu/mwc-ci/guest.sh "$@"; }
workspace_step() { guest sudo bash /home/ubuntu/mwc-ci/workspace-reboot-guest.sh "$runtime" "$@"; }
reboot_guest() {
  guest sudo systemd-run --quiet --on-active=2s /usr/bin/systemctl reboot --no-wall
  boot_id "$1"
}

first=$(boot_id)
guest 'cloud-init status --wait && mkdir -m 0755 ~/mwc-ci'
if [[ $mode == integrated-haixia-* ]]; then
  scp -q "${options[@]}" -P 22345 "$src/ci/haixia-kernel.sh" "$dir/haixia-kernel.pkg.tar.zst" ubuntu@127.0.0.1:mwc-ci/
  guest sudo bash /home/ubuntu/mwc-ci/haixia-kernel.sh guest 2>&1 | tee "$dir/haixia-prepare.log"
  scp -q "${options[@]}" -P 22345 'ubuntu@127.0.0.1:mwc-ci/haixia-vmlinuz' 'ubuntu@127.0.0.1:mwc-ci/haixia-initrd' "$dir/"
  guest sudo systemd-run --quiet --on-active=2s /usr/bin/systemctl poweroff
  timeout 45s tail --pid="$vm_pid" -f /dev/null
  wait "$vm_pid"
  vm_pid=''
  launch_guest k3s-guest.log -kernel "$dir/haixia-vmlinuz" -initrd "$dir/haixia-initrd" \
    -append 'root=LABEL=cloudimg-rootfs ro console=tty1 console=ttyS0'
  boot_id "$first" > "$dir/haixia-boot-id.txt"
  guest sudo bash /home/ubuntu/mwc-ci/haixia-kernel.sh verify > "$dir/haixia-kernel-readback.txt"
fi
scp -q "${options[@]}" -P 22345 "$dir/k3s" "$src"/{mwc-scratch-mounts.sh,mwc-scratch-mounts.service,30-mwc-scratch-mounts.conf} \
  "$src/ci/guest.sh" ubuntu@127.0.0.1:mwc-ci/
if [[ $mode == integrated-* ]]; then
  (cd "$MWC_PRODUCT_STORAGE_INPUTS" && sha256sum -c SHA256SUMS)
  cp "$MWC_PRODUCT_STORAGE_INPUTS/SHA256SUMS" "$dir/public-input-sha256sums"
  bzip2 -dc "$MWC_PRODUCT_STORAGE_INPUTS/gvisor.tar.bz2" | gzip -n > "$dir/gvisor.tar.gz"
  scp -q "${options[@]}" -P 22345 "$src/ci/"{integrated-bundle-guest.sh,online-bundle-proof.sh} \
    "$GITHUB_WORKSPACE/tests/runtime-product-vm/topolvm-values.yaml" "$RUNNER_TEMP/product-storage-fixtures/"mwc-{native-buildkit-true,native-buildkit-false,runsc-buildkit-false}.json \
    "$RUNNER_TEMP/product-storage-bin/"{k3s-integrated-bundle-proof,containerd-private-bundle-proof,mwc-runtime-wrapper,mwc-runsc-wrapper,mwc-budget-probe,integrated-packaging.json} \
    "$MWC_PRODUCT_STORAGE_INPUTS/"{helm.tgz,topolvm.tgz,workspace-image.tar} \
    "$MWC_PRODUCT_STORAGE_INPUTS/registry/public-input-identity.json" "$dir/"{gvisor.tar.gz,public-input-sha256sums} ubuntu@127.0.0.1:mwc-ci/
  if [[ $mode == integrated-haixia-installer ]]; then
    jq_release='https://github.com/jqlang/jq/releases/download/jq-1.8.2'
    jq_commit=34f7186b86743a083a589741b6cea95293524108
    jq_sha=b1c22172dd303f3be49e935aa56aa48a8b7a46e0bc838b4997d3bb451495870f
    jq_source_sha=71b8d6e8f5fe81f6c6d0d110e3892251f6ce76ed095abd315e26e6e1193af3af
    fetch jq-linux-amd64 "$jq_release/jq-linux-amd64" "$jq_sha"
    fetch jq-1.8.2.tar.gz "$jq_release/jq-1.8.2.tar.gz" "$jq_source_sha"
    fetch jq-attestation.json "$jq_release/jq-attestation.json" \
      01e9619236573939473c0f2eb2c5c38dc0f066fbdc89a5357a6f3f2954e00eed
    for asset in jq-linux-amd64 jq-1.8.2.tar.gz; do
      gh attestation verify "$dir/$asset" --bundle "$dir/jq-attestation.json" --repo jqlang/jq \
        --signer-workflow jqlang/jq/.github/workflows/ci.yml --source-digest "$jq_commit" --deny-self-hosted-runners
    done
    tar -xOzf "$dir/jq-1.8.2.tar.gz" jq-1.8.2/COPYING > "$dir/jq-COPYING"
    tar -xOzf "$dir/jq-1.8.2.tar.gz" jq-1.8.2/vendor/oniguruma/COPYING > "$dir/oniguruma-COPYING"
    jq -n --arg release "$jq_release" --arg commit "$jq_commit" --arg bin "$jq_sha" --arg source "$jq_source_sha" \
      '{source_commit:$commit,binary_url:($release+"/jq-linux-amd64"),binary_sha256:$bin,
        source_url:($release+"/jq-1.8.2.tar.gz"),source_sha256:$source}' > "$dir/jq-origin.json"
    scp -q "${options[@]}" -P 22345 "$src/online/haixia-k3s.sh" "$MWC_PRODUCT_STORAGE_INPUTS/gvisor.tar.bz2" \
      "$dir/jq-linux-amd64" ubuntu@127.0.0.1:mwc-ci/
  fi
  status=0
  guest sudo bash /home/ubuntu/mwc-ci/integrated-bundle-guest.sh "$mode" 2>&1 | tee "$dir/integrated-proof.log" || status=$?
  guest sudo tar -C /var/lib/mwc-ci-integrated -cf - evidence > "$dir/integrated-evidence.tar" || status=1
  exit "$status"
fi
if [[ $mode == workspace ]]; then
  fixture="$RUNNER_TEMP/product-storage-fixtures/$runtime-buildkit-true.json"
  vm_tests="$GITHUB_WORKSPACE/tests/runtime-product-vm"
  (cd "$MWC_PRODUCT_STORAGE_INPUTS" && sha256sum -c SHA256SUMS)
  extra=()
  if [[ $runtime == mwc-runsc ]]; then
    # Preserve the complete release, including the sidecars next to runsc.
    # The guest has gzip but not bzip2.
    bzip2 -dc "$MWC_PRODUCT_STORAGE_INPUTS/gvisor.tar.bz2" | gzip -n > "$dir/gvisor.tar.gz"
    extra=("$RUNNER_TEMP/product-storage-bin/mwc-runsc-wrapper" "$dir/gvisor.tar.gz")
  fi
  scp -q "${options[@]}" -P 22345 "$vm_tests/"{workspace-reboot-guest.sh,topolvm-values.yaml} "$fixture" \
    "$GITHUB_WORKSPACE/src/kubernetes/storage_shrink/"{copy.sh,verify.sh} \
    "$RUNNER_TEMP/product-storage-bin/"{mwc-runtime-wrapper,containerd-shim-cleanup,mwc-budget-probe} \
    "$MWC_PRODUCT_STORAGE_INPUTS/"{helm.tgz,topolvm.tgz,workspace-image.tar} \
    "$MWC_PRODUCT_STORAGE_INPUTS/registry/public-input-identity.json" "${extra[@]}" ubuntu@127.0.0.1:mwc-ci/
  workspace_step install
fi
step install
step mounted ordinary-before-reboot | tee "$dir/boot-evidence.jsonl"
first_container=$(jq -er '.container_id' "$dir/boot-evidence.jsonl")
if [[ $mode == workspace ]]; then
  workspace_step seed >&2
  workspace_step observe > "$dir/workspace-before.json"
  workspace_step expand > "$dir/workspace-grow.json"
fi
second=$(reboot_guest "$first")
step mounted ordinary-before-reboot "$first_container" | tee -a "$dir/boot-evidence.jsonl"
if [[ $mode == workspace ]]; then
  workspace_step observe "$(jq -er .container_id "$dir/workspace-before.json")" > "$dir/workspace-after.json"
  jq -es --arg first "$first" --arg second "$second" --arg runtime "$runtime" '
    length == 2 and map(.boot_id) == [$first,$second] and .[0].pod_uid == .[1].pod_uid and
    .[0].container_id != .[1].container_id and .[0].volumes == .[1].volumes and
    all(.[]; .strict_ssh and .converted_scratch_marker_over_ssh and .buildkit and
      .runtime==$runtime and (.volumes|length)==2 and
      (.cri_version | test("^v?2[.]3[.]2-k3s2-shim-cleanup$")))
  ' "$dir/workspace-before.json" "$dir/workspace-after.json"
  workspace_step reclaim > "$dir/workspace-reclaimed.json"
  workspace_step restore-daemon
fi
step rollback
third=$(reboot_guest "$second")
step unmounted ordinary-after-rollback | tee -a "$dir/boot-evidence.jsonl"
if [[ $mode == workspace ]]; then
  guest sudo k3s crictl version > "$dir/containerd-after-rollback.txt"
  grep -Eq '^RuntimeVersion:[[:space:]]+v?2\.3\.2-k3s2$' "$dir/containerd-after-rollback.txt"
  guest sudo k3s crictl info | jq -e '.config.containerd.runtimes | has("runc") and (has("mwc-native") or has("mwc-runsc") | not)'
fi
jq -es --arg first "$first" --arg second "$second" --arg third "$third" --arg mode "$mode" '
  length == 3 and map(.boot_id) == [$first,$second,$third] and
  (map(.boot_id) | unique | length) == 3 and map(.mount_state) == ["mounted","mounted","unmounted"] and
  .[0].pod_uid == .[1].pod_uid and .[0].container_id != .[1].container_id and .[1].pod_uid != .[2].pod_uid and
  all(.[]; .ordinary_log_and_exec and .original_log_inode_retained) and
  (if $mode == "agent" then
    all(.[]; .service == "k3s-agent.service" and .node_name == "mwc-ci-worker" and (.node_uid | length) > 0) and
    (map(.node_uid) | unique | length) == 1 and map(.agent_config_present) == [true,true,false]
  else true end)
' "$dir/boot-evidence.jsonl"
