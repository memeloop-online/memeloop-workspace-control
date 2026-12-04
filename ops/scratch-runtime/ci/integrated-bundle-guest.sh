#!/usr/bin/env bash
# QEMU guest on the GitHub-hosted runner. Never install on a worker.
set -Eeuo pipefail
trap 'printf "Integrated worker proof failed at %s:%s\n" "${BASH_SOURCE[0]}" "$LINENO" >&2' ERR
umask 077
case "$(systemd-detect-virt --vm)" in kvm|qemu) ;; *) exit 2 ;; esac
src=/home/ubuntu/mwc-ci
base=/var/lib/mwc-ci-integrated
agent=/var/lib/rancher/k3s
worker_runtime_dir=/run/k3s/containerd
worker_cri_socket="$worker_runtime_dir/containerd.sock"
bundle_root="$worker_runtime_dir/io.containerd.runtime.v2.task/k8s.io"
pod_log_root=/var/log/pods
template="$agent/agent/etc/containerd/config-v3.toml.tmpl"
namespace=memeloop-workspace-control
node=mwc-ci-worker
fixtures=$src
online_out="$base/evidence"
kubeconfig=/var/lib/mwc-ci-server/k3s.yaml
kube() { KUBECONFIG="$kubeconfig" "$base/k3s" kubectl "$@"; }
cri() { "$base/k3s" crictl --runtime-endpoint "unix://$worker_cri_socket" "$@"; }
ctr_ci() { "$base/k3s" ctr -a "$worker_cri_socket" -n k8s.io "$@"; }
source "$src/online-bundle-proof.sh"

wait_agent() {
 timeout 120s bash -c 'until systemctl is-active --quiet k3s.service; do sleep 1; done'
 kube wait --for=condition=Ready "node/$node" --timeout=45s
}

worker_identity() {
 local agent_pid daemon_pid executable agent_sha cni_sha
 agent_pid=$(systemctl show k3s.service -p MainPID --value)
 daemon_pid=$(ss -H -xlnp | awk -v socket="$worker_cri_socket" '
  {for (i=1;i<=NF;i++) if ($i==socket && match($0,/pid=[0-9]+/)) {print substr($0,RSTART+4,RLENGTH-4); n++}}
  END {exit n!=1}')
 test "$(awk '$1=="PPid:" {print $2}' "/proc/$daemon_pid/status")" = "$agent_pid"
 executable=$(sha256sum "/proc/$daemon_pid/exe" | cut -d ' ' -f1)
 test "$executable" = "$(sha256sum "$1" | cut -d ' ' -f1)"
 agent_sha=$(sha256sum "/proc/$agent_pid/exe" | cut -d ' ' -f1)
 test "$agent_sha" = "$(sha256sum "$asset/bin/k3s" | cut -d ' ' -f1)"
 cni_sha=$(sha256sum "$agent/data/cni/cni" | cut -d ' ' -f1)
 test "$cni_sha" = "$(sha256sum "$asset/bin/cni" | cut -d ' ' -f1)"
 test "$(systemctl show k3s.service -p KillMode --value)" = process
 jq -n --argjson worker "$agent_pid" --argjson daemon "$daemon_pid" --arg hash "$executable" \
  --arg agent "$agent_sha" --arg cni "$cni_sha" \
  --arg boot "$(cat /proc/sys/kernel/random/boot_id)" --arg kernel "$(uname -r)" \
  '{worker_pid:$worker,daemon_pid:$daemon,daemon_sha256:$hash,worker_sha256:$agent,cni_sha256:$cni,boot_id:$boot,kernel:$kernel,kill_mode:"process"}'
}

check_worker_services() {
 local phase=$1 pods sandboxes
 pods=$(kube get pod -n topolvm-system -o json)
 sandboxes=$(cri pods --namespace topolvm-system --state ready -o json)
 jq -e -S --argjson sandboxes "$sandboxes" '
  [.items[]|select(.status.phase=="Running")|
    .metadata.uid as $uid |
    {uid:$uid,name:.metadata.name,role:.metadata.labels["app.kubernetes.io/component"],
     sandbox:([$sandboxes.items[]|select(.metadata.uid==$uid)|.id] | select(length==1) | first),
     containers:(.status.containerStatuses | map(select(.ready) | {name,containerID,restartCount})),
     expected:(.spec.containers|length)}]
  | sort_by(.name)
  | select((map(.role)|sort)==["controller","lvmd","node"] and all(.[]; (.containers|length)==.expected))' \
  <<< "$pods" > "$online_out/csi-$phase.json"
 if [[ $phase != before ]]; then cmp "$online_out/csi-before.json" "$online_out/csi-$phase.json"; fi
 check_online_stock_pods "$phase"
}

if [[ $1 == diagnostics ]]; then
 journalctl -b -n 150 -u k3s.service -u mwc-ci-control-plane.service --no-pager
 timeout 15s kube get nodes,pod,pvc -A -o wide || true
 exit
fi
test "$1" = run
mkdir -p "$base"/{gvisor,shims,state/mwc-native,state/mwc-runsc,evidence} /var/lib/mwc-ci-server
apt-get update
DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends lvm2 thin-provisioning-tools xfsprogs jq
install -m 0755 "$src/k3s" "$src/k3s-integrated-bundle-proof" "$src/mwc-runtime-wrapper" "$src/mwc-runsc-wrapper" "$base/"
tar -xzf "$src/gvisor.tar.gz" -C "$base/gvisor"
"$base/k3s" ctr version --help >/dev/null
asset=$(realpath -e "$agent/data/current")
ln -s "$asset/bin/containerd-shim-runc-v2" "$base/shims/containerd-shim-runc-v2"
ln -s "$base/gvisor/containerd-shim-runsc-v1" "$base/shims/containerd-shim-runsc-v1"
test -x "$base/shims/containerd-shim-runc-v2"

for kind in home scratch; do
 disk="/dev/disk/by-id/virtio-mwc-ci-$kind"
 if [[ $kind == home ]]; then size=12G; else size=6G; fi
 pvcreate "$disk"
 vgcreate "mwc-ci-$kind" "$disk"
 lvcreate -L "$size" --poolmetadatasize 32M -T "mwc-ci-$kind/pool"
done
vg=$(vgs --noheadings -o vg_uuid mwc-ci-scratch | tr -d '[:space:]-')
pool_name=$(dmsetup ls --target thin-pool | awk '$1 ~ /^mwc--ci--scratch-/ {print $1}')
pool=$(dmsetup info -c --noheadings -o uuid "$pool_name" | tr -d '[:space:]')
jq -n --arg runc "$(realpath -e "$asset/bin/runc")" --arg base "$base" --arg ns "$namespace" \
 --arg store "$agent/agent/containerd" --arg runtime "$worker_runtime_dir" --arg vg "$vg" --arg pool "$pool" \
 --arg dmsetup "$(realpath -e "$(command -v dmsetup)")" '
 {real_runtime:$runc,kubelet_root:"/var/lib/kubelet",cri_root:($store+"/io.containerd.grpc.v1.cri"),
  cri_state_root:($runtime+"/io.containerd.grpc.v1.cri"),workspace_namespace:$ns,pod_log_root:"/var/log/pods",
  bundle_root:($runtime+"/io.containerd.runtime.v2.task/k8s.io"),snapshot_root:($store+"/io.containerd.snapshotter.v1.overlayfs/snapshots"),
  state_root:($base+"/state/mwc-native"),mount_namespace:"/proc/1/ns/mnt",scratch_vg_uuid:$vg,scratch_pool_dm_uuid:$pool,dmsetup:$dmsetup}' \
 > /etc/mwc-runtime-wrapper.json
jq --arg base "$base" '.real_runtime=($base+"/gvisor/runsc") | .state_root=($base+"/state/mwc-runsc")' \
 /etc/mwc-runtime-wrapper.json > /etc/mwc-runsc-wrapper.json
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
sed -e "s|mwc-runsc-wrapper|gvisor/runsc|" -e "s|runsc-state|stock-runsc-state|" "$base/runsc.toml" > "$base/stock-runsc.toml"
install -d "$(dirname "$template")" "$agent/agent/etc/kubelet.conf.d"
cat > "$base/stock.tmpl" <<TOML
{{ template "base" . }}
[plugins.'io.containerd.cri.v1.runtime'.containerd.runtimes.ci-stock-runsc]
  runtime_type = 'io.containerd.runsc.v1'
  runtime_path = '$base/gvisor/containerd-shim-runsc-v1'
[plugins.'io.containerd.cri.v1.runtime'.containerd.runtimes.ci-stock-runsc.options]
  ConfigPath = '$base/stock-runsc.toml'
TOML
cp "$base/stock.tmpl" "$base/candidate.tmpl"
cat >> "$base/candidate.tmpl" <<TOML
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
cp "$base/stock.tmpl" "$template"
cat > "$agent/agent/etc/kubelet.conf.d/90-ci-node-status.conf" <<'YAML'
apiVersion: kubelet.config.k8s.io/v1beta1
kind: KubeletConfiguration
nodeStatusReportFrequency: 5s
YAML
head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n' > /var/lib/mwc-ci-server/join-token
ln -s "$base/k3s" "$base/worker"
cat > /etc/systemd/system/mwc-ci-control-plane.service <<UNIT
[Service]
Type=notify
KillMode=process
Delegate=yes
ExecStart=$base/k3s server --disable-agent --data-dir=/var/lib/mwc-ci-server --write-kubeconfig=$kubeconfig --token-file=/var/lib/mwc-ci-server/join-token --egress-selector-mode=cluster --disable=traefik,servicelb,metrics-server,local-storage,coredns
UNIT
cat > /etc/systemd/system/k3s.service <<UNIT
[Unit]
Requires=mwc-ci-control-plane.service
After=mwc-ci-control-plane.service
[Service]
Type=notify
KillMode=process
Delegate=yes
TimeoutStartSec=0
Restart=always
RestartSec=5s
ExecStartPre=-/sbin/modprobe br_netfilter
ExecStartPre=-/sbin/modprobe overlay
ExecStart=$base/worker agent --server=https://127.0.0.1:6443 --lb-server-port=16444 --token-file=/var/lib/mwc-ci-server/join-token --prefer-bundled-bin --node-name=$node
UNIT
systemctl daemon-reload
systemctl start --no-block k3s.service
wait_agent
worker_identity "$asset/bin/containerd" > "$online_out/worker-before.json"
node_uid=$(kube get node "$node" -o jsonpath='{.metadata.uid}')
test -n "$node_uid"
workspace_image=$(jq -er .workspace_image "$src/public-input-identity.json")
ctr_ci images import --platform linux/amd64 "$src/workspace-image.tar"
for _ in {1..30}; do
 if cri inspecti "$workspace_image" > "$online_out/workspace-image.json" 2>/dev/null; then break; fi
 sleep 1
done
test "$(jq -er .status.id "$online_out/workspace-image.json")" = "$(jq -er .workspace_config_digest "$src/public-input-identity.json")"
tar -xf "$src/helm.tgz" -C "$base"
KUBECONFIG="$kubeconfig" "$base/linux-amd64/helm" install topolvm "$src/topolvm.tgz" -n topolvm-system \
 --create-namespace -f "$src/topolvm-values.yaml" --wait --timeout 5m
for handler in ci-stock-runsc mwc-native mwc-runsc; do
 jq -n --arg name "$handler" '{apiVersion:"node.k8s.io/v1",kind:"RuntimeClass",metadata:{name:$name},handler:$name}' | kube apply -f -
done
unshare --mount --propagation unchanged sleep 1800 & online_bundle_peer_pid=$!
trap 'kill "$online_bundle_peer_pid" 2>/dev/null || true' EXIT
for _ in {1..40}; do
 if [[ $(readlink "/proc/$online_bundle_peer_pid/ns/mnt") != "$(readlink /proc/1/ns/mnt)" ]]; then break; fi
 sleep .1
done
test "$(readlink "/proc/$online_bundle_peer_pid/ns/mnt")" != "$(readlink /proc/1/ns/mnt)"
test "$(findmnt -N "$online_bundle_peer_pid" -n -T "$bundle_root" -o PROPAGATION)" = shared
start_online_stock_pod ci-stock-native ""
start_online_stock_pod ci-stock-gvisor ci-stock-runsc
check_worker_services before
log_inode=$(stat -c '%d:%i' "$pod_log_root")
mount --bind "$pod_log_root" "$pod_log_root"
cp "$base/candidate.tmpl" "$template"
ln -sfn "$base/k3s-integrated-bundle-proof" "$base/worker"
timeout 120s systemctl restart k3s.service
wait_agent
worker_identity "$src/containerd-private-bundle-proof" > "$online_out/worker-after-restart.json"
check_worker_services after-restart
check_online_new_stock ci-new-stock-native "" io.containerd.runc.v2
check_online_new_stock ci-new-stock-gvisor ci-stock-runsc io.containerd.runsc.v1
for variant in mwc-native mwc-runsc; do check_online_managed_pod "$variant"; done
systemctl stop k3s.service
unmount_status=0
if umount "$pod_log_root"; then
 test "$(stat -c '%d:%i' "$pod_log_root")" = "$log_inode" || unmount_status=1
else
 unmount_status=$?
 record_online_log_mount_users > "$online_out/log-bind-open-fds.txt" || true
fi
cp "$base/stock.tmpl" "$template"
ln -sfn "$base/k3s" "$base/worker"
systemctl start --no-block k3s.service
wait_agent
worker_identity "$asset/bin/containerd" > "$online_out/worker-after-rollback.json"
current_asset=$(realpath -e "$agent/data/current")
# K3s reuses its unpacked stock asset without rotating data/current. Record
# the loader pointer separately; the verified service and CRI are restored.
check_worker_services after-rollback
test "$node_uid" = "$(kube get node "$node" -o jsonpath='{.metadata.uid}')"
test "$unmount_status" -eq 0
jq -es 'length==3 and (map(.boot_id)|unique|length)==1 and (map(.worker_pid)|unique|length)==3 and
 (map(.daemon_pid)|unique|length)==3 and .[0].daemon_sha256==.[2].daemon_sha256 and .[0].daemon_sha256!=.[1].daemon_sha256' \
 "$online_out/worker-before.json" "$online_out/worker-after-restart.json" "$online_out/worker-after-rollback.json"
kube delete pod ci-stock-native ci-stock-gvisor --wait --timeout=120s
reclaim_online_pv default ci-stock-native ci-stock-gvisor
jq -n --arg stock "$asset" --arg current "$current_asset" \
 '{integrated_agent:true,stock_ids_and_volumes_preserved:true,stock_csi_pods_preserved:true,
   service_and_cri_rollback:true,data_current_pointer_reverted:($stock==$current),release_candidate:false}' > "$online_out/receipt.json"
