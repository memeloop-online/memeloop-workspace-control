#!/usr/bin/env bash
# Haixia stock-to-integrated K3s switch; use the host console, not a workload or kubectl.
set -Eeuo pipefail
umask 077
export LC_ALL=C
service=k3s.service
original=/usr/local/bin/k3s
agent_config=/etc/rancher/k3s/haixia-agent.yaml
k3s=/var/lib/rancher/k3s
data=$k3s/data
containerd=$k3s/agent/etc/containerd
base=/var/lib/mwc-online-k3s
dropin=/etc/systemd/system/k3s.service.d/90-mwc-online-k3s.conf
fragment=$containerd/config-v3.toml.d/90-mwc-online-k3s.toml
native_cfg=/etc/mwc-runtime-wrapper.json
runsc_cfg=/etc/mwc-runsc-wrapper.json
logs=/var/log/pods
watchdog=mwc-online-k3s-rollback
logunit=/etc/systemd/system/mwc-online-k3s-logs.service
unit=/org/freedesktop/systemd1/unit/k3s_2eservice
jq() { "$base/jq-linux-amd64" "$@"; }
bus() { busctl --json=short get-property org.freedesktop.systemd1 "$unit" org.freedesktop.systemd1.Service "$1"; }
die() { printf '%s\n' "$*" >&2; exit 1; }
sum() { sha256sum "$1" | cut -d ' ' -f 1; }
real() { realpath -e -- "$1"; }
active_main() { systemctl show "$service" -p MainPID --value; }
engine() { pgrep -P "$1" -x containerd; }
absent() { [[ ! -e $1 && ! -L $1 ]]; }
unit_guard() {
 [[ $(systemctl show "$service" -p KillMode --value) == process ]] || die 'K3s must use KillMode=process'
 for property in ExecStop ExecStopPost; do
  bus "$property" | jq -e '.data | length == 0' >/dev/null || die "Unexpected K3s ${property}"
 done
}
unit_signature() {
 bus ExecStart | jq -ecS '.data | map(.[0:3])' | sha256sum | cut -d ' ' -f 1
}
check_argv() {
 bus ExecStart | jq -e --arg entry "$1" --arg file "$agent_config" '
  (.data | map(.[0:3])) == [[$entry, [$entry, "agent", "--config", $file], false]]' >/dev/null ||
  die 'K3s ExecStart does not match the rehearsed agent command'
}
environment_signature() {
 {
  for property in Environment EnvironmentFiles PassEnvironment UnsetEnvironment ExecStartPre; do
   bus "$property" | jq -ecS --arg prop "$property" 'if $prop=="ExecStartPre" then .data | map(.[0:3]) else .data end'
  done
  # The configured environment and secret file contents never reach the console or receipt.
  bus EnvironmentFiles | jq -r '.data[]? | @tsv' | while IFS=$'\t' read -r path optional; do
   [[ $path == /* && $path != *[\*\?\[\]]* ]] || die 'Unsupported environment file path'
   if [[ -f $path ]]; then sum "$path"; elif [[ $optional != true ]]; then die 'Required environment file is absent'; fi
  done
  sum "$agent_config"
 } | sha256sum | cut -d ' ' -f 1
}
service_ready() {
 local exe=$1 launch=$2 pid ep
 local -a argv
 systemctl is-active --quiet "$service" || return 1
 pid=$(active_main) || return 1
 ep=$(engine "$pid") || return 1
 [[ $pid =~ ^[1-9][0-9]*$ && $ep =~ ^[1-9][0-9]*$ ]] || return 1
 mapfile -d '' -t argv < "/proc/$pid/cmdline" || return 1
 # The worker replaces its argv with this exact title to hide credentials.
 [[ ${argv[0]:-} == "$launch agent" || ( ${argv[0]:-} == "$launch" && ${argv[1]:-} == agent ) ]] || return 1
 [[ $(sum "/proc/$pid/exe") == "$(jq -er .stock_worker_sha256 "$base/integrated-packaging.json")" ]] || return 1
 [[ $(readlink "/proc/$ep/ns/mnt") == "$(readlink /proc/1/ns/mnt)" ]] || return 1
 [[ $(sum "/proc/$ep/exe") == "$exe" ]] || return 1
 timeout 5 "$stock/bin/crictl" --runtime-endpoint unix:///run/k3s/containerd/containerd.sock info | jq -e 'any(.status.conditions[]; .type == "RuntimeReady" and .status)' >/dev/null
}
stop_worker() {
 local pid ep=''
 pid=$(active_main)
 if [[ $pid != 0 ]]; then
  ep=$(engine "$pid" || true)
  [[ -z $ep || $ep =~ ^[1-9][0-9]*$ ]] || die 'Could not identify integrated containerd'
 fi
 timeout 90 systemctl stop "$service"
 if [[ $(systemctl show "$service" -p ActiveState --value) == failed && $(active_main) == 0 ]]; then
  systemctl reset-failed "$service"
 fi
 [[ $(active_main) == 0 && $(systemctl show "$service" -p ActiveState --value) == inactive ]]
 [[ ( $pid == 0 || ! -e /proc/$pid ) && ( -z $ep || ! -e /proc/$ep ) ]] || die 'Original K3s or containerd process survived the stop'
}
publish_file() {
 local src=$1 dest=$2 mode=$3 temp
 mkdir -p -- "$(dirname "$dest")"
 temp=$(mktemp "$(dirname "$dest")/.mwc-stage.XXXXXX")
 install -m "$mode" "$src" "$temp"
 stat -c %d:%i "$temp" > "$src.owned"
 if ! ln -T -- "$temp" "$dest"; then rm -f "$temp"; die "Concurrent file at $dest"; fi
 rm "$temp"
}
remove_owned() {
 local src=$1 dest=$2
 if absent "$dest"; then return 0; fi
 if [[ -f $src.owned && -f $dest && ! -L $dest && $(stat -c %d:%i "$dest") == "$(cat "$src.owned")" ]] && cmp -s "$src" "$dest"; then
  rm -- "$dest"
 else
  printf 'Kept unowned file: %s\n' "$dest" >&2
 fi
}
put_link() {
 local dest=$1 target=$2 temp
 temp=$(mktemp -d "$(dirname "$dest")/.mwc-link.XXXXXX")
 ln -s -- "$target" "$temp/link"
 mv -T -- "$temp/link" "$dest"
 rmdir "$temp"
}
restore_links() (
 local name old cur prev
 [[ $(active_main) == 0 && $(real "$data") == "$data" && $(real "$data/cni") == "$data/cni" ]] || exit 1
 [[ -f $data/.lock && ! -L $data/.lock ]] || exit 1
 exec 8<>"$data/.lock"
 flock -x -w 10 8
 if absent "$data/current"; then cur=''; else cur=$(readlink "$data/current"); fi
 if absent "$data/previous"; then prev=''; else prev=$(readlink "$data/previous"); fi
 # K3s rotates current to previous before creating the new link.
 [[ $cur == "$stock" || $cur == "$candidate" || ( -z $cur && $prev == "$stock" ) ]]
 [[ $prev == "$stock" || $prev == "$previous" ]]
 while IFS= read -r name; do
  if absent "$data/cni/$name"; then old=''; else old=$(readlink "$data/cni/$name"); fi
  # K3s unlinks each packaged CNI alias before replacing it.
  [[ $old == "$stock/bin/cni" || $old == "$candidate/bin/cni" || ( -z $old && $prev == "$stock" ) ]] || exit 1
 done < "$base/cni-links"
 while IFS= read -r name; do
  put_link "$data/cni/$name" "$stock/bin/cni"
 done < "$base/cni-links"
 put_link "$data/current" "$stock"
 if [[ -n $previous ]]; then put_link "$data/previous" "$previous"; else rm -f -- "$data/previous"; fi
)
load_receipt() {
 [[ -d $base && $(stat -c '%u:%a' "$base") == 0:700 ]] || die 'Missing root-owned staged transaction'
 stock=$(cat "$base/stock")
 candidate=$(cat "$base/candidate")
 previous=$(cat "$base/previous")
 [[ $stock =~ ^/var/lib/rancher/k3s/data/[0-9a-f]{64}$ && $candidate =~ ^/var/lib/rancher/k3s/data/[0-9a-f]{64}$ &&
    ( -z $previous || $previous =~ ^/var/lib/rancher/k3s/data/[0-9a-f]{64}$ ) ]] || die 'Invalid recorded K3s assets'
 daemon=$(jq -er .candidate_daemon_sha256 "$base/integrated-packaging.json")
}
render() {
 local vg lv dm runc pool_name id
 local -a pools=()
 dm=$(real "$(command -v dmsetup)")
 vg=$(vgs --noheadings -o vg_uuid mwc-scratch-thin 9>&- | tr -d '[:space:]-')
 lv=$(lvs --noheadings -o lv_uuid mwc-scratch-thin/pool 9>&- | tr -d '[:space:]-')
 [[ $vg =~ ^[[:alnum:]]{32}$ && $lv =~ ^[[:alnum:]]{32}$ ]] || die 'Cannot identify the MWC scratch LV'
 while IFS= read -r pool_name; do
  id=$("$dm" info -c --noheadings -o uuid "$pool_name" | tr -d '[:space:]')
  case "$id" in "LVM-$vg$lv"|"LVM-$vg$lv"-*) pools+=("$id") ;; esac
 done < <("$dm" ls --target thin-pool | awk '{print $1}')
 [[ ${#pools[@]} == 1 ]] || die 'The MWC scratch LV has no unique active thin-pool target'
 runc=$(real "$stock/bin/runc")
 mkdir -p "$base"/{gvisor,shims,state/native,state/runsc}
 tar -xjf "$base/gvisor.tar.bz2" -C "$base/gvisor" --no-same-owner
 [[ -x $base/gvisor/runsc && -x $base/gvisor/containerd-shim-runsc-v1 ]] || die 'Incomplete pinned gVisor release'
 ln -s "$stock/bin/containerd-shim-runc-v2" "$base/shims/containerd-shim-runc-v2"
 ln -s "$base/gvisor/containerd-shim-runsc-v1" "$base/shims/containerd-shim-runsc-v1"
 jq -n --arg b "$base" --arg runc "$runc" --arg vg "$vg" --arg pool "${pools[0]}" --arg dm "$dm" --arg root "$k3s/agent/containerd" '
  {real_runtime:$runc,workspace_namespace:"memeloop-workspace-control",kubelet_root:"/var/lib/kubelet",pod_log_root:"/var/log/pods",
   cri_root:($root+"/io.containerd.grpc.v1.cri"),cri_state_root:"/run/k3s/containerd/io.containerd.grpc.v1.cri",
   bundle_root:"/run/k3s/containerd/io.containerd.runtime.v2.task/k8s.io",snapshot_root:($root+"/io.containerd.snapshotter.v1.overlayfs/snapshots"),
   state_root:($b+"/state/native"),mount_namespace:"/proc/1/ns/mnt",scratch_vg_uuid:$vg,scratch_pool_dm_uuid:$pool,dmsetup:$dm}' > "$base/native.json"
 jq --arg b "$base" '.real_runtime=($b+"/gvisor/runsc") | .state_root=($b+"/state/runsc")' "$base/native.json" > "$base/runsc.json"
 cat > "$base/runsc.toml" <<TOML
binary_name = '$base/mwc-runsc-wrapper'
root = '$base/runsc-state'
grouping = true
[runsc_config]
  systemd-cgroup = 'true'
  platform = 'systrap'
  overlay2 = 'none'
  file-access = 'shared'
  file-access-mounts = 'shared'
  oci-seccomp = 'true'
  gvisor-marker-file = 'true'
TOML
 cat > "$base/runtime.toml" <<TOML
[plugins.'io.containerd.cri.v1.runtime'.containerd.runtimes.mwc-native]
  runtime_type = 'io.containerd.runc.v2'
  runtime_path = '$base/shims/containerd-shim-runc-v2'
[plugins.'io.containerd.cri.v1.runtime'.containerd.runtimes.mwc-native.options]
  BinaryName = '$base/mwc-runtime-wrapper'
  SystemdCgroup = true
[plugins.'io.containerd.cri.v1.runtime'.containerd.runtimes.mwc-runsc]
  runtime_type = 'io.containerd.runsc.v1'
  runtime_path = '$base/shims/containerd-shim-runsc-v1'
[plugins.'io.containerd.cri.v1.runtime'.containerd.runtimes.mwc-runsc.options]
  ConfigPath = '$base/runsc.toml'
[plugins.'io.containerd.runtime.v2.task']
  private_bundle_runtime_paths = ['$base/shims/containerd-shim-runc-v2', '$base/shims/containerd-shim-runsc-v1']
TOML
 cat > "$base/override.conf" <<UNIT
[Unit]
Requires=mwc-online-k3s-logs.service
After=mwc-online-k3s-logs.service
[Service]
ExecStart=
ExecStart=$base/k3s-integrated-bundle-proof agent --config $agent_config
UNIT
 cat > "$base/logs.service" <<UNIT
[Unit]
Description=Prepare the MWC Pod log bind for the K3s agent
[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=$base/switch prepare-logs
UNIT
}
stage() {
 local directory=$1 manifest_sha=$2 host=$3 name actual_host
 IFS= read -r actual_host < /proc/sys/kernel/hostname
 [[ $actual_host == "$host" && $manifest_sha =~ ^[0-9a-f]{64}$ ]] || die 'Host or independently verified manifest digest does not match'
 for path in "$base" "$dropin" "$logunit" "$fragment" "$native_cfg" "$runsc_cfg"; do absent "$path" || die "Already present: $path"; done
 grep -Fx "imports = [\"$containerd/config-v3.toml.d/*.toml\"]" "$containerd/config.toml" >/dev/null || die 'Existing K3s runtime does not read scoped TOML fragments'
 [[ -d $logs && ! -L $logs ]] && ! mountpoint -q "$logs" || die 'A different setup already owns the Pod log mount'
 mkdir -m 0700 "$base"
 for name in SHA256SUMS k3s-integrated-bundle-proof integrated-packaging.json mwc-runtime-wrapper mwc-runsc-wrapper gvisor.tar.bz2 jq-linux-amd64; do
  install -m 0600 "$directory/$name" "$base/"
 done
 test "$(sum "$base/SHA256SUMS")" = "$manifest_sha"
 (cd "$base"; awk 'NF != 2 || $1 !~ /^[a-f0-9]+$/ || length($1)!=64 || $2 !~ /^(k3s-integrated-bundle-proof|integrated-packaging\.json|mwc-runtime-wrapper|mwc-runsc-wrapper|gvisor\.tar\.bz2|jq-linux-amd64)$/ {exit 1} {print $2}' SHA256SUMS | sort -u | grep -xcE '.+' | grep -qx 6; sha256sum --strict -c SHA256SUMS)
 chmod 0700 "$base"/{k3s-integrated-bundle-proof,mwc-runtime-wrapper,mwc-runsc-wrapper,jq-linux-amd64}
 unit_guard
 check_argv "$original"
 jq -er --arg d "$data" '$d+"/"+.stock_asset_sha256' "$base/integrated-packaging.json" > "$base/stock"
 jq -er --arg d "$data" '$d+"/"+.candidate_asset_sha256' "$base/integrated-packaging.json" > "$base/candidate"
 readlink "$data/previous" > "$base/previous" || test ! -e "$data/previous"
 load_receipt
 [[ $stock != "$candidate" && $(readlink "$data/current") == "$stock" && $(sum "$original") == "$(jq -er .stock_release_sha256 "$base/integrated-packaging.json")" &&
    $(sum "$base/k3s-integrated-bundle-proof") == "$(jq -er .candidate_launcher_sha256 "$base/integrated-packaging.json")" &&
    $(sum "$stock/bin/cni") == "$(jq -er .cni_sha256 "$base/integrated-packaging.json")" ]] || die 'Stock or staged release identity differs from rehearsal'
 absent "$candidate" || die 'Candidate asset is already extracted; only a fresh verified candidate is supported'
 sum "$stock/bin/containerd" > "$base/stock-daemon"
 service_ready "$(cat "$base/stock-daemon")" "$original"
 find "$data/cni" -maxdepth 1 -type l -lname "$stock/bin/cni" -printf '%f\n' | sort > "$base/cni-links"
 grep -qx cni "$base/cni-links"
 unit_signature > "$base/exec.sha256"
 environment_signature > "$base/environment.sha256"
 stat -c %d:%i "$logs" > "$base/log-inode"
 install -m 0700 "$(real "${BASH_SOURCE[0]}")" "$base/switch"
 render
 touch "$base/staged"
 printf 'staged ExecStart=%s environment=%s\n' "$(cat "$base/exec.sha256")" "$(cat "$base/environment.sha256")"
}
activate() {
 load_receipt
 [[ -f $base/staged && ! -e $base/armed ]]
 check_argv "$original"
 test "$(unit_signature)" = "$(cat "$base/exec.sha256")"
 test "$(environment_signature)" = "$(cat "$base/environment.sha256")"
 service_ready "$(cat "$base/stock-daemon")" "$original"
 absent "$candidate" || die 'Candidate asset is already extracted; stop was not requested'
 for path in "$dropin" "$logunit" "$fragment" "$native_cfg" "$runsc_cfg"; do absent "$path" || die "Already present: $path"; done
 systemd-run --unit="$watchdog" --property=Type=oneshot --on-active=5m --timer-property=AccuracySec=1s "$base/switch" rollback-watchdog
 touch "$base/armed"
 publish_file "$base/native.json" "$native_cfg" 0600
 publish_file "$base/runsc.json" "$runsc_cfg" 0600
 publish_file "$base/runtime.toml" "$fragment" 0600
 publish_file "$base/logs.service" "$logunit" 0644
 publish_file "$base/override.conf" "$dropin" 0644
 touch "$base/stop-attempted"
 sync -f "$base"
 stop_worker
 systemctl daemon-reload
 check_argv "$base/k3s-integrated-bundle-proof"
 test "$(environment_signature)" = "$(cat "$base/environment.sha256")"
 systemctl start --no-block "$service"
 printf 'K3s activation started; watchdog armed. Validate the existing workload identities before confirming.\n'
}
prepare_logs() {
  load_receipt
  [[ $(stat -c %d:%i "$logs") == "$(cat "$base/log-inode")" ]] || die 'Pod log directory inode changed'
  if ! mountpoint -q "$logs"; then
   mount --bind "$logs" "$logs"
   printf '%s %s\n' "$(cat /proc/sys/kernel/random/boot_id)" "$(findmnt -nr -M "$logs" -o ID)" > "$base/log-mount"
  fi
  [[ $(cat "$base/log-mount") == "$(cat /proc/sys/kernel/random/boot_id) $(findmnt -nr -M "$logs" -o ID)" ]] ||
    die 'Unrelated mount at Pod log directory'
}
check_candidate() {
 check_argv "$base/k3s-integrated-bundle-proof"
 test "$(environment_signature)" = "$(cat "$base/environment.sha256")"
 service_ready "$daemon" "$base/k3s-integrated-bundle-proof"
 [[ $(readlink "$data/current") == "$candidate" && $(readlink "$data/previous") == "$stock" ]]
 while IFS= read -r name; do [[ $(readlink "$data/cni/$name") == "$candidate/bin/cni" ]] || return 1; done < "$base/cni-links"
}
rollback() {
 load_receipt
 [[ -f $base/armed ]] || return 0
 local path expected log_failure=0
 if [[ -f $base/stop-attempted ]]; then
  # The stock daemon cannot clean a managed bundle; drain those tasks first.
  if compgen -G '/run/k3s/containerd/io.containerd.runtime.v2.task/k8s.io/.mwc-private-*' >/dev/null; then
   die 'Managed container bundles remain; drain them with the candidate daemon before rollback'
  fi
  stop_worker
  if [[ -f $logunit ]]; then systemctl stop mwc-online-k3s-logs.service; fi
  restore_links
  if mountpoint -q "$logs"; then
   if [[ -f $base/log-mount && $(cat "$base/log-mount") == "$(cat /proc/sys/kernel/random/boot_id) $(findmnt -nr -M "$logs" -o ID)" ]]; then
    umount "$logs" || log_failure=1
   else
    log_failure=1
   fi
  fi
 fi
 for entry in "$native_cfg native.json" "$runsc_cfg runsc.json" "$fragment runtime.toml" "$logunit logs.service" "$dropin override.conf"; do
  read -r path expected <<< "$entry"
  remove_owned "$base/$expected" "$path"
 done
 if [[ -f $base/stop-attempted ]]; then
  systemctl daemon-reload
  check_argv "$original"
  test "$(unit_signature)" = "$(cat "$base/exec.sha256")"
  systemctl start --no-block "$service"
 fi
 local stock_daemon deadline=$((SECONDS + 60))
 stock_daemon=$(cat "$base/stock-daemon")
 while ((SECONDS < deadline)); do
  if service_ready "$stock_daemon" "$original"; then break; fi
  sleep 1
 done
 service_ready "$stock_daemon" "$original" || die 'Stock agent or CRI did not recover; rollback receipt retained'
 [[ $log_failure == 0 && $(stat -c %d:%i "$logs") == "$(cat "$base/log-inode")" ]] || die 'Stock is running; original log mount needs console verification'
 [[ $(readlink "$data/current") == "$stock" ]] || die 'Unexpected package pointer after stock agent start'
 if systemctl is-active --quiet "$watchdog.timer"; then systemctl stop "$watchdog.timer"; fi
 rm -f -- "$base/armed" "$base/confirmed" "$base/stop-attempted"
}
[[ $EUID == 0 && $(readlink /proc/self/ns/mnt) == "$(readlink /proc/1/ns/mnt)" ]] || die 'Use the host mount namespace directly'
case "${1:-}" in
 stage|activate|status|confirm) [[ $(uname -rm) == '7.0.12-arch1-1 x86_64' ]] || die 'Requires the rehearsed Arch kernel' ;;
esac
exec 9>/run/mwc-online-k3s.lock
flock -x -w 195 9
if [[ ${1:-} != stage ]]; then unit_guard; fi
case "${1:-}" in
 stage) [[ $# == 4 ]]; stage "$2" "$3" "$4" ;;
 activate) activate ;;
 status) load_receipt; check_candidate ;;
 confirm) load_receipt; [[ -f $base/armed ]]; check_candidate; touch "$base/confirmed"; systemctl stop "$watchdog.timer" ;;
 rollback) rollback ;;
 rollback-watchdog) [[ -f $base/confirmed ]] || rollback ;;
 prepare-logs) prepare_logs ;;
 *) die 'Usage: haixia-k3s.sh stage RELEASE_DIRECTORY VERIFIED_MANIFEST_SHA256 HOSTNAME | activate | status | confirm | rollback' ;;
esac
