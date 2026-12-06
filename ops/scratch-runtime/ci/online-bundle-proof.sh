# Sourced only by the disposable hosted TopoLVM proof.

prepare_online_bundle_proof() {
 local config="$base/containerd.toml"
 local candidate="$base/containerd-online.toml"
 local shims="$base/online-shims"
 mkdir -m 0700 "$shims"
 ln -s "$(command -v containerd-shim-runc-v2)" "$shims/containerd-shim-runc-v2"
 ln -s "$base/gvisor/containerd-shim-runsc-v1" "$shims/containerd-shim-runsc-v1"
 sed -e "/runtimes\.mwc-native\]/a\    runtime_path = '$shims/containerd-shim-runc-v2'" \
     -e "s|runtime_path = '$base/gvisor/containerd-shim-runsc-v1'|runtime_path = '$shims/containerd-shim-runsc-v1'|" \
     "$config" > "$candidate"
 sed -i '/runtimes\.mwc-native\]/,$d' "$config"
 sed -e "s|binary_name = '$base/mwc-runsc-wrapper'|binary_name = '$base/gvisor/runsc'|" \
     -e "s|root = '$base/runsc-state'|root = '$base/stock-runsc-state'|" \
     "$base/runsc.toml" > "$base/stock-runsc.toml"
 cat >> "$config" <<TOML
  [plugins.'io.containerd.cri.v1.runtime'.containerd.runtimes.ci-stock-runsc]
    runtime_type = 'io.containerd.runsc.v1'
    runtime_path = '$base/gvisor/containerd-shim-runsc-v1'
    [plugins.'io.containerd.cri.v1.runtime'.containerd.runtimes.ci-stock-runsc.options]
      ConfigPath = '$base/stock-runsc.toml'
TOML
 sed -n '/runtimes\.ci-stock-runsc\]/,$p' "$config" >> "$candidate"
 cat >> "$candidate" <<TOML
[plugins.'io.containerd.runtime.v2.task']
  private_bundle_runtime_paths = ['$shims/containerd-shim-runc-v2', '$shims/containerd-shim-runsc-v1']
TOML
}

stop_online_daemon() {
 kill -TERM "$containerd_pid"
 timeout 20 tail --pid="$containerd_pid" -f /dev/null
 local status=0
 wait "$containerd_pid" || status=$?
 containerd_pid=''
 test "$status" -eq 0 || test "$status" -eq 143
}

start_online_daemon() {
 local executable="$1" config="$2"
 "$executable" --config "$config" >> "$out/containerd.log" 2>&1 & containerd_pid=$!
 for _ in {1..60}; do
  if cri --timeout 3s info 2>/dev/null | jq -e 'any(.status.conditions[]; .type=="RuntimeReady" and .status)' >/dev/null; then
   test "$(sha256sum "$executable" | cut -d ' ' -f 1)" = "$(sha256sum "/proc/$containerd_pid/exe" | cut -d ' ' -f 1)"
   return
  fi
  sleep 1
 done
 return 1
}

record_online_log_mount_users() {
 local mount_id
 mount_id="$(findmnt -n -M "$pod_log_root" -o ID)"
 python3 - "$mount_id" <<'PY'
from pathlib import Path
import sys

wanted = "mnt_id:\t" + sys.argv[1]
for proc in Path("/proc").iterdir():
    if not proc.name.isdecimal():
        continue
    try:
        for fd in (proc / "fdinfo").iterdir():
            try:
                if wanted in fd.read_text().splitlines():
                    print(proc.name, (proc / "comm").read_text().strip(), fd.name)
            except (FileNotFoundError, PermissionError, ProcessLookupError):
                pass
    except (FileNotFoundError, PermissionError, ProcessLookupError):
        pass
PY
}

start_online_stock_pod() {
 local pod="$1" handler="$2"
 jq -n --arg name "$pod" --arg handler "$handler" --arg image "$workspace_image" '
  {apiVersion:"v1",kind:"List",items:[
   {apiVersion:"v1",kind:"PersistentVolumeClaim",metadata:{name:$name},
    spec:{storageClassName:"mwc-ci-home",accessModes:["ReadWriteOnce"],resources:{requests:{storage:"1Gi"}}}},
   {apiVersion:"v1",kind:"Pod",metadata:{name:$name},
    spec:({automountServiceAccountToken:false,restartPolicy:"Never",
      volumes:[{name:"csi",persistentVolumeClaim:{claimName:$name}}],
      containers:[{name:"app",image:$image,imagePullPolicy:"Never",
        command:["sh","-ec","printf stock-root > /tmp/live; printf stock-csi > /ci/live; sync -f /ci/live; echo stock-log; exec sleep 3600"],
        volumeMounts:[{name:"csi",mountPath:"/ci"}]}]} +
      (if $handler=="" then {} else {runtimeClassName:$handler} end))}
  ]}
 ' | kube apply -f -
 kube wait --for=condition=Ready "pod/$pod" --timeout=180s
}

online_sandbox_id() {
 cri pods --namespace "$1" --name "^$2$" --state ready -q | grep -xE '[a-f0-9]{64}'
}

online_stock_identity() {
 local pod="$1" expected="$2" doc id uid sandbox pv publish shim_info runtime app_pid app guest root csi pvc pv_identity log
 test "$(kube exec "$pod" -- cat /tmp/live /ci/live)" = stock-rootstock-csi
 test "$(kube logs "$pod")" = stock-log
 doc="$(kube get pod "$pod" -o json)"
 uid="$(jq -er .metadata.uid <<< "$doc")"
 id="$(jq -er '.status.containerStatuses[]|select(.ready and .restartCount==0)|.containerID|sub("^containerd://";"")' <<< "$doc")"
 sandbox="$(online_sandbox_id default "$pod")"
 runtime="$(ctr_ci containers info "$id" | jq -er .Runtime.Name)"
 test "$runtime" = "$expected"
 if [ "$expected" = io.containerd.runsc.v1 ]; then
  kube exec "$pod" -- test -f /proc/gvisor/kernel_is_gvisor
 else
  kube exec "$pod" -- test ! -e /proc/gvisor/kernel_is_gvisor
 fi
 app_pid="$(cri inspect "$id" | jq -er '.info.pid | select(type=="number" and .>1)')"
 pv="$(kube get "pvc/$pod" -o jsonpath='{.spec.volumeName}')"
 publish="/var/lib/kubelet/pods/$uid/volumes/kubernetes.io~csi/$pv/mount"
 test "$(findmnt -n -M "$publish" -o FSTYPE)" = xfs
 test "$(findmnt -n -M "$bundle_root/$id/rootfs" -o PROPAGATION)" = shared
 shim_info="$(python3 - "$bundle_root/$sandbox/bootstrap.json" "$sandbox" "$runtime" <<'PY'
import json
import pathlib
import re
import subprocess
import sys

record = json.loads(pathlib.Path(sys.argv[1]).read_text())
socket = next(value for key, value in record.items() if key.lower() == "address").removeprefix("unix://")
pids = {pid for line in subprocess.check_output(["ss", "-H", "-xlnp"], text=True).splitlines()
        if socket in line.split() for pid in re.findall(r"pid=(\d+)", line)}
sandbox, runtime = sys.argv[2:]
shim = {"io.containerd.runc.v2": "containerd-shim-runc-v2",
        "io.containerd.runsc.v1": "containerd-shim-runsc-v1"}[runtime]
owners = []
for pid in pids:
    try:
        argv = pathlib.Path("/proc", pid, "cmdline").read_bytes().rstrip(b"\0").split(b"\0")
    except (FileNotFoundError, ProcessLookupError):
        continue
    if (pathlib.PurePath(argv[0].decode(errors="replace")).name == shim
            and (b"-id", sandbox.encode()) in zip(argv, argv[1:])):
        owners.append(pid)
if len(owners) != 1:
    raise RuntimeError(f"expected one Task shim owner for {runtime} ({len(owners)} of {len(pids)} socket holders)")
pid, = owners
ticks = pathlib.Path("/proc", pid, "stat").read_text().rsplit(")", 1)[1].split()[19]
print(f"{pid}:{ticks}")
PY
 )"
 app="$(python3 -c 'import pathlib, sys; path=sys.argv[1]; print(path+":"+pathlib.Path("/proc",path,"stat").read_text().rsplit(")",1)[1].split()[19])' "$app_pid")"
 guest="$(kube exec "$pod" -- cat /proc/1/stat | python3 -c 'import sys; print(sys.stdin.read().rsplit(")",1)[1].split()[19])')"
 root="$(findmnt -n -M "$bundle_root/$id/rootfs" -o ID)"
 csi="$(findmnt -n -M "$publish" -o ID,MAJ:MIN)"
 pvc="$(kube get "pvc/$pod" -o json | jq -er '.metadata.uid | select(length>0)')"
 pv_identity="$(kube get "pv/$pv" -o json | jq -er '[.metadata.uid, .spec.csi.volumeHandle] | select(all(.[];type=="string" and length>0)) | join(":")')"
 log="$(stat -c %d:%i "$pod_log_root/default_${pod}_${uid}/app/0.log")"
 jq -n --arg pod "$uid" --arg id "$id" --arg sandbox "$sandbox" --arg runtime "$runtime" --arg shim "$shim_info" \
  --arg app "$app" --arg guest "$guest" --arg root "$root" --arg csi "$csi" --arg pvc "$pvc" --arg pv "$pv_identity" --arg log "$log" \
  '{pod_uid:$pod,container_id:$id,sandbox_id:$sandbox,runtime:$runtime,shim:$shim,host_app_process:$app,guest_pid1_start_ticks:$guest,root_mount_id:$root,csi_mount:$csi,pvc_uid:$pvc,pv_uid_and_handle:$pv,log_inode:$log}'
}

check_online_stock_pods() {
 local phase="$1"
 online_stock_identity ci-stock-native io.containerd.runc.v2 > "$online_out/native-$phase.json"
 online_stock_identity ci-stock-gvisor io.containerd.runsc.v1 > "$online_out/gvisor-$phase.json"
 if [ "$phase" != before ]; then
  cmp "$online_out/native-before.json" "$online_out/native-$phase.json"
  cmp "$online_out/gvisor-before.json" "$online_out/gvisor-$phase.json"
 fi
}

check_online_new_stock() {
 local pod="$1" handler="$2" expected="$3" id
 start_online_stock_pod "$pod" "$handler"
 online_stock_identity "$pod" "$expected" > "$online_out/$pod.json"
 id="$(jq -er .container_id "$online_out/$pod.json")"
 # A new stock overlay is expected to propagate, validating the peer observer.
 test "$(findmnt -N "$online_bundle_peer_pid" -n -M "$bundle_root/$id/rootfs" -o FSTYPE,PROPAGATION | xargs)" = 'overlay shared'
 kube delete pod "$pod" --wait --timeout=120s
 reclaim_online_pv default "$pod"
}

check_workspace_full_disk() {
 local pod="$1" uid="$2" key="$3" evidence="$4" publish="$5" upper="$6" home_publish="$7"
 local address before current scratch_device home_device logical blocks buildkit=false
 before=$(kube get -n "$namespace" "pod/$pod" -o json)
 address=$(jq -er '.status.podIP' <<< "$before")
 printf '[%s]:2222 %s\n' "$address" "$(cut -d ' ' -f 1,2 "$key.pub")" > "$key.known"
 kube exec -n "$namespace" "$pod" -c workspace -- cat /run/mwc-ssh/ttyd_client_key > "$key.client"
 chmod 0600 "$key.client"
 workspace_ssh() {
  ssh -F /dev/null -p 2222 -o BatchMode=yes -o StrictHostKeyChecking=yes -o ConnectTimeout=5 \
   -o GlobalKnownHostsFile=/dev/null -o IdentitiesOnly=yes -o "UserKnownHostsFile=$key.known" -i "$key.client" "user@$address" "$@"
 }
 workspace_exec() { kube exec -n "$namespace" "$pod" -c workspace -- "$@"; }
 same_pod() {
  current=$(kube get -n "$namespace" "pod/$pod" -o json)
  jq -e --arg uid "$uid" --argjson before "$before" '
   def containers: [.status.containerStatuses[]|{name,containerID,restartCount}]|sort_by(.name);
   .metadata.uid==$uid and any(.status.conditions[];.type=="Ready" and .status=="True")
   and containers==($before|containers)
  ' <<< "$current" >/dev/null
 }
 mkdir -p "$evidence"
 jq '[.status.containerStatuses[]|{name,containerID,restartCount}]' <<< "$before" > "$evidence/baseline-containers.json"
 kube exec -i -n "$namespace" "$pod" -c workspace -- sh -ec \
  'cat > /usr/local/bin/mwc-budget-probe; chmod 0755 /usr/local/bin/mwc-budget-probe' < "$src/mwc-budget-probe"
 local probe=/usr/local/bin/mwc-budget-probe
 workspace_ssh 'printf home-marker > "$HOME/mwc-ci-home-marker"; printf tmp-marker > /tmp/mwc-ci-tmp-marker; : > /tmp/mwc-ci-scratch-full'
 scratch_device=$(stat -Lc %d "$publish")
 home_device=$(stat -Lc %d "$home_publish")
 test "$(findmnt -n -M "$home_publish" -o FSTYPE)" = xfs
 test "$home_device" != "$scratch_device"
 test "$(stat -Lc %d "$upper" "$publish/data/tmp" | sort -u)" = "$scratch_device"
 test "$(cat "$publish/data/tmp/mwc-ci-tmp-marker")" = tmp-marker
 test "$(cat "$home_publish/mwc-ci-home-marker")" = home-marker
 jq -n --arg scratch "$scratch_device" --arg home "$home_device" \
  '{tmp_marker_in_csi_publish:true,root_upper_device:$scratch,tmp_device:$scratch,home_marker_in_separate_csi_publish:true,home_device:$home}' > "$evidence/storage-layout.json"
 if jq -e 'any(.status.containerStatuses[]; .name=="buildkitd" and .ready)' <<< "$before" >/dev/null; then
  buildkit=true
  workspace_ssh 'printf buildkit-marker > /run/mwc-buildkit/mwc-ci-buildkit-marker; buildctl debug workers' > "$evidence/buildkit-workers-before.txt"
  test "$(cat "$publish/data/build-cache/mwc-ci-buildkit-marker")" = buildkit-marker
  test "$(kube exec -n "$namespace" "$pod" -c buildkitd -- cat /var/lib/mwc-buildkit/mwc-ci-buildkit-marker)" = buildkit-marker
 fi
 workspace_exec "$probe" write /mwc-ci-root-fill 2415919104 > "$evidence/root-over-two-gib.json"
 jq -e '.written_bytes==2415919104 and .fsync_errno==0' "$evidence/root-over-two-gib.json" >/dev/null
 read -r logical blocks < <(stat -Lc '%s %b' "$upper/mwc-ci-root-fill")
 test "$logical" -eq 2415919104 && test "$((blocks * 512))" -ge 2415919104
 # Cross multiple kubelet eviction cycles while root writes exceed the old limit.
 for _ in {1..12}; do same_pod; sleep 5; done
 workspace_exec "$probe" fill /mwc-ci-root-fill > "$evidence/root-full.json"
 jq -e '.write_errno==28' "$evidence/root-full.json" >/dev/null
 workspace_exec "$probe" pwrite-once /tmp/mwc-ci-scratch-full > "$evidence/tmp-full.json"
 jq -e '.pwrite_errno==28 or .fsync_errno==28' "$evidence/tmp-full.json" >/dev/null
 for _ in {1..6}; do same_pod; sleep 5; done
 workspace_ssh 'printf home-still-writable > "$HOME/mwc-ci-separate" && test "$(cat "$HOME/mwc-ci-home-marker")" = home-marker && echo ok' > "$evidence/strict-ssh-scratch-full.txt"
 workspace_exec unlink /mwc-ci-root-fill
 workspace_exec "$probe" fill /home/user/mwc-ci-home-fill > "$evidence/home-full.json"
 jq -e '.write_errno==28' "$evidence/home-full.json" >/dev/null
 for _ in {1..6}; do same_pod; sleep 5; done
 workspace_ssh 'printf tmp-still-writable > /tmp/mwc-ci-after-full && test "$(cat "$HOME/mwc-ci-home-marker")" = home-marker && echo ok' > "$evidence/strict-ssh-home-full.txt"
 workspace_exec unlink /home/user/mwc-ci-home-fill
 workspace_ssh 'printf home-writable-again > "$HOME/mwc-ci-recovered" && test "$(cat /tmp/mwc-ci-after-full)" = tmp-still-writable && echo ok' > "$evidence/strict-ssh-recovered.txt"
 if $buildkit; then
  workspace_ssh 'buildctl debug workers' > "$evidence/buildkit-workers-after.txt"
 fi
 same_pod
 jq '[.status.containerStatuses[]|{name,containerID,restartCount}]' <<< "$current" > "$evidence/final-containers.json"
 kube get events -n "$namespace" --field-selector "involvedObject.uid=$uid" -o json | \
  jq -e 'all(.items[]; .reason!="Evicted" and .reason!="EvictionThresholdMet")' > "$evidence/no-evictions.json"
}

check_online_managed_pod() {
 local runtime="$1" pressure="${2:-false}" fixture="$fixtures/$1-buildkit-false.json" pod uid names doc workspace_id app_ids id publish upper home_pv
 if [[ $pressure == true && $runtime == mwc-native ]]; then fixture="$fixtures/mwc-native-buildkit-true.json"; fi
 pod="$(jq -er .names.pod "$fixture")"
 jq '{apiVersion:"v1",kind:"List",items:([.namespace,.scratch,.service,.config]+.injections)}' "$fixture" | kube apply -f -
 names="$(jq -er .identity.metadata.name "$fixture")"
 ssh-keygen -q -t ed25519 -N '' -f "$base/online-host-$runtime"
 kube create secret generic -n "$namespace" "$names" \
  --from-file="ssh_host_ed25519_key=$base/online-host-$runtime" --from-file="ssh_host_ed25519_key.pub=$base/online-host-$runtime.pub"
 if $pressure; then
  # Keep the disposable fixture small enough to fill the actual Home filesystem.
  jq '.statefulset | (.spec.volumeClaimTemplates[].spec.resources.requests.storage)="2Gi"' "$fixture" | kube apply -f -
 else
  jq '.statefulset' "$fixture" | kube apply -f -
 fi
 kube wait -n "$namespace" --for=create "pod/$pod" --timeout=120s
 kube wait -n "$namespace" --for=condition=Ready "pod/$pod" --timeout=420s
 doc="$(kube get -n "$namespace" "pod/$pod" -o json)"
 if [[ $pressure == true && $runtime == mwc-native ]]; then
  jq -e 'any(.status.containerStatuses[]; .name=="buildkitd" and .ready)' <<< "$doc" >/dev/null
 fi
 uid="$(jq -er .metadata.uid <<< "$doc")"
 workspace_id="$(jq -er '.status.containerStatuses[]|select(.name=="workspace" and .ready)|.containerID|sub("^containerd://";"")' <<< "$doc")"
 app_ids="$(jq -er '.status.containerStatuses[]|select(.ready)|.containerID|sub("^containerd://";"")' <<< "$doc")"
 grep -Fxq "$workspace_id" <<< "$app_ids"
 local config=/etc/mwc-runtime-wrapper.json receipt
 if [[ $runtime == mwc-runsc ]]; then config=/etc/mwc-runsc-wrapper.json; fi
 receipt="$(jq -er .state_root "$config")/$workspace_id.json"
 publish="$(jq -er --arg uid "$uid" 'select(.phase=="created" and .pod_uid==$uid)|.scratch.path' "$receipt")"
 upper="$(jq -er .upper "$receipt")"
 test "$(findmnt -n -M "$publish" -o FSTYPE)" = xfs
 local -a ids
 mapfile -t ids <<< "$app_ids"
 ids+=("$(online_sandbox_id "$namespace" "$pod")")
 for id in "${ids[@]}"; do
  [[ $id =~ ^[a-f0-9]{64}$ ]]
  test "$(findmnt -n -M "$bundle_root/$id" -o PROPAGATION)" = private
  test "$(findmnt -n -M "$bundle_root/$id/rootfs" -o FSTYPE,PROPAGATION | xargs)" = 'overlay private'
  # The empty bind can appear in a shared peer; the managed overlay must not.
  awk -v root="$bundle_root/$id/rootfs" '$5==root {found=1} END {exit found}' "/proc/$online_bundle_peer_pid/mountinfo"
 done
 kube exec -n "$namespace" "$pod" -c workspace -- sh -ec 'printf managed-root > /var/ci-root-test; sync -f /var/ci-root-test'
 if [ "$runtime" = mwc-runsc ]; then
  kube exec -n "$namespace" "$pod" -c workspace -- test -f /proc/gvisor/kernel_is_gvisor
 fi
 test "$(cat "$upper/var/ci-root-test")" = managed-root
 test "$(stat -Lc %d "$upper")" = "$(stat -Lc %d "$publish")"
 test "$(readlink "$pod_log_root/${namespace}_${pod}_${uid}")" = "$publish/runtime-private/logs/$uid"
 if $pressure; then
  home_pv="$(kube get pvc -n "$namespace" "$(jq -er .names.home "$fixture")" -o jsonpath='{.spec.volumeName}')"
  check_workspace_full_disk "$pod" "$uid" "$base/online-host-$runtime" "$online_out/$runtime-full-disk" \
   "$publish" "$upper" "/var/lib/kubelet/pods/$uid/volumes/kubernetes.io~csi/$home_pv/mount"
 fi
 check_online_stock_pods "$runtime-active"
 kube delete statefulset -n "$namespace" "${pod%-0}" --wait --timeout=120s
 kube wait -n "$namespace" --for=delete "pod/$pod" --timeout=120s
 for id in "${ids[@]}"; do
  for _ in {1..30}; do
   if [ ! -e "$bundle_root/$id" ] && [ ! -e "$bundle_root/.$id" ]; then break; fi
   sleep 1
  done
  test ! -e "$bundle_root/$id"
  test ! -e "$bundle_root/.$id"
  awk -v root="$bundle_root/$id" -v renamed="$bundle_root/.$id" \
   '$5==root || index($5,root"/")==1 || $5==renamed || index($5,renamed"/")==1 {found=1} END {exit found}' \
   /proc/self/mountinfo "/proc/$online_bundle_peer_pid/mountinfo"
 done
 reclaim_online_pv "$namespace" "$(jq -er .names.home "$fixture")" "$(jq -er .names.scratch "$fixture")"
 jq -n --arg runtime "$runtime" '{runtime:$runtime,private_bundle:true,private_overlay:true,overlay_not_propagated:true,bundle_reclaimed:true}' > "$online_out/$runtime.json"
}

reclaim_online_pv() {
 local ns="$1" claim pv
 shift
 local -a pvs=()
 for claim in "$@"; do
  pv="$(kube get pvc -n "$ns" "$claim" -o jsonpath='{.spec.volumeName}')"
  test -n "$pv"
  pvs+=("pv/$pv")
 done
 kube delete pvc -n "$ns" "$@" --timeout=120s
 kube wait --for=delete "${pvs[@]}" --timeout=120s
}

run_online_bundle_proof() {
 online_out="$out/online-bundle-proof"
 mkdir -p "$online_out"
 local kubectl_version host_boot runtime unmount_status=0
 kubectl_version="$(kube version -o json | jq -er .serverVersion.gitVersion)"
 host_boot="$(cat /proc/sys/kernel/random/boot_id)"
 kube apply -f - <<'YAML'
apiVersion: node.k8s.io/v1
kind: RuntimeClass
metadata: {name: ci-stock-runsc}
handler: ci-stock-runsc
YAML
 # Observe a real peer that already shared the parent when new bundles mount.
 unshare --mount --propagation unchanged sleep 1200 & online_bundle_peer_pid=$!
 for _ in {1..40}; do
  if [ "$(readlink "/proc/$online_bundle_peer_pid/ns/mnt")" != "$(readlink "$mount_namespace")" ]; then break; fi
  sleep 0.1
 done
 test "$(readlink "/proc/$online_bundle_peer_pid/ns/mnt")" != "$(readlink "$mount_namespace")"
 test "$(findmnt -N "$online_bundle_peer_pid" -n -T "$bundle_root" -o PROPAGATION)" = shared
 start_online_stock_pod ci-stock-native ""
 start_online_stock_pod ci-stock-gvisor ci-stock-runsc
 check_online_stock_pods before
 pin_product_log_root
 stop_online_daemon
 start_online_daemon "$RUNNER_TEMP/product-storage-bin/containerd-private-bundle-proof" "$base/containerd-online.toml"
 check_online_stock_pods after-restart
 check_online_new_stock ci-new-stock-native "" io.containerd.runc.v2
 check_online_new_stock ci-new-stock-gvisor ci-stock-runsc io.containerd.runsc.v1
 for runtime in mwc-native mwc-runsc; do check_online_managed_pod "$runtime"; done
 # Stop the candidate before attempting to remove the log bind. Start the
 # stock daemon even if existing processes still pin the mount.
 stop_online_daemon
 if umount "$pod_log_root"; then
  test "$(stat -c %d:%i "$pod_log_root")" = "$log_inode" || unmount_status=1
 else
  unmount_status=$?
  record_online_log_mount_users > "$online_out/log-bind-open-fds.txt" || true
 fi
 start_online_daemon "$containerd_daemon" "$base/containerd.toml"
 check_online_stock_pods after-rollback
 test "$(cat /proc/sys/kernel/random/boot_id)" = "$host_boot"
 kube delete pod ci-stock-native ci-stock-gvisor --wait --timeout=120s
 reclaim_online_pv default ci-stock-native ci-stock-gvisor
 test "$unmount_status" -eq 0
 jq -n --arg k3s "$kubectl_version" --arg linux "$(uname -r)" \
  '{k3s:$k3s,linux:$linux,process_only_restart:true,stock_runc_runsc_and_real_csi_preserved:true,new_stock_overlays_propagated:true,rollback_preserved_stock:true,release_candidate:false}' > "$online_out/receipt.json"
}
