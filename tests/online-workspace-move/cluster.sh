#!/usr/bin/env bash
# Disposable runner only. The worker /dev and shared kubelet mounts follow
# topolvm/topolvm v0.41.1 test/e2e/topolvm-cluster.yaml. Each worker's logical
# device classes map to different named host VGs (never two views of one PV).
set -euo pipefail
test "${GITHUB_ACTIONS:-}" = true
test "${RUNNER_ENVIRONMENT:-}" = github-hosted
dir=$RUNNER_TEMP/online-move
mkdir -m 700 "$dir"
mkdir "$dir/evidence"
export KUBECONFIG=$dir/kubeconfig
fetch() {
  curl -fsSL --retry 3 -o "$dir/$1" "$2"
  printf '%s  %s\n' "$3" "$dir/$1" | sha256sum -c
}
workers=(move-worker move-worker2)
chart_args=()
if [[ ${MWC_CI_STARTUP_K3S:-false} == true ]]; then
  workers=(move-worker)
  # A second controller cannot be scheduled beside the first on a single node.
  chart_args+=(--set-string controller.updateStrategy.type=Recreate)
  fetch k3s https://github.com/k3s-io/k3s/releases/download/v1.36.2%2Bk3s1/k3s \
    65a55ec56c24eab44383086166ec620a491952b7e23941a49ddca6e8a4c4b4de
  chmod +x "$dir/k3s"
else
  fetch kind https://github.com/kubernetes-sigs/kind/releases/download/v0.31.0/kind-linux-amd64 \
    eb244cbafcc157dff60cf68693c14c9a75c4e6e6fedaf9cd71c58117cb93e3fa
  chmod +x "$dir/kind"
  fetch calico.yaml https://raw.githubusercontent.com/projectcalico/calico/v3.31.3/manifests/calico.yaml \
    4b2e4053abc87427c214128f0e1b065d2f0dbadeb6be4ca3bdc6754e33af0ca7
fi
fetch chart.tgz https://github.com/topolvm/topolvm/releases/download/topolvm-chart-v17.2.0/topolvm-17.2.0.tgz \
  4b6c070da0b38f098c9ef6b6a38ef4e2dfff52adecedc280ad92bfab408f90ee
# Use the same host-lvmd topology as v0.41.1 test/e2e/Makefile's kind
# target. Its default LVM command enters PID 1 and runs /sbin/lvm: the VGs
# and LVM userspace here belong to the runner, not the nested kind workers.
image=ghcr.io/topolvm/topolvm-with-sidecar@sha256:70548dbe0c6addcccf79a557f29e95db2e6dc2cba2102988c91f30086004d0fc
cid=$(docker create "$image" /lvmd)
docker cp "$cid:/hypertopolvm" "$dir/lvmd"
docker rm "$cid" >/dev/null
storage_diagnostics() {
  local rc=$?
  trap - EXIT
  if ((rc)); then
    for ((n=1; n<=${#workers[@]}; n++)); do
      sudo journalctl -u "mwc-ci-lvmd$n" --no-pager -n 80 > "$dir/evidence/lvmd$n.log" || true
    done
    if [[ -s $KUBECONFIG ]]; then
      kubectl -n topolvm-system get ds,deploy,pods -o wide > "$dir/evidence/driver-objects.txt" || true
      kubectl -n topolvm-system get events > "$dir/evidence/driver-events.txt" || true
      kubectl -n topolvm-system logs -l app.kubernetes.io/instance=topolvm \
        --all-containers --prefix --tail=40 > "$dir/evidence/driver.log" 2>&1 || true
    fi
  fi
  exit "$rc"
}
trap storage_diagnostics EXIT
for ((n=1; n<=${#workers[@]}; n++)); do
  mkdir "$dir/lvmd$n"
  if [[ ${MWC_CI_STARTUP_K3S:-false} != true ]]; then
    mkdir "$dir/kubelet$n"
    sudo mount --bind "$dir/kubelet$n" "$dir/kubelet$n"
    sudo mount --make-rshared "$dir/kubelet$n"
  fi
  for role in home scratch; do
    disk=$dir/$n-$role.raw
    # At 4x thin provisioning a native wave of 20 needs 40 GiB of advertised Home.
    # Keep the original two pools for the two-volume move scenario.
    pool_gib=3
    if [[ ${MWC_CI_STARTUP:-false} == true && $role == home ]]; then
      pool_gib=6
      case ${MWC_CI_STARTUP_WAVE:-} in
        ramp|jump-*|native-poll-*) pool_gib=12 ;;
      esac
    fi
    truncate -s "$((pool_gib + 1))G" "$disk"
    device=$(sudo losetup --find --show "$disk")
    sudo vgcreate "mwc-ci-$n-$role" "$device"
    sudo lvcreate -L "${pool_gib}G" --poolmetadatasize 32M -T "mwc-ci-$n-$role/pool"
  done
  jq -n --arg n "$n" --arg socket "$dir/lvmd$n/lvmd.sock" '
    {"socket-name":$socket,"device-classes":(["home","scratch"]|map({name:("mwc-ci-"+.),
    "volume-group":("mwc-ci-"+$n+"-"+.),type:"thin",default:(.=="scratch"),"spare-gb":0,
    "thin-pool":{name:"pool","overprovision-ratio":4}}))}' > "$dir/lvmd$n.json"
  sudo systemd-run --unit="mwc-ci-lvmd$n" "$dir/lvmd" --config="$dir/lvmd$n.json" --metrics-bind-address=
done
if [[ ${MWC_CI_STARTUP_K3S:-false} == true ]]; then
  # Run user-namespaced Pods directly on the runner, as in local-quota.sh.
  sudo systemd-run --unit=mwc-startup-k3s --property=Delegate=yes "$dir/k3s" server \
    --data-dir "$dir/k3s-data" --write-kubeconfig "$dir/k3s.yaml" --node-name "${workers[0]}" \
    --disable=traefik,servicelb,metrics-server,local-storage --prefer-bundled-bin
  for _ in {1..60}; do
    if sudo "$dir/k3s" kubectl --kubeconfig "$dir/k3s.yaml" --request-timeout=2s get node "${workers[0]}" >/dev/null 2>&1; then break; fi
    sleep 1
  done
  sudo install -m 600 -o "$(id -u)" "$dir/k3s.yaml" "$KUBECONFIG"
  kubectl config rename-context default mwc-startup-k3s
  socket=$dir/lvmd1/lvmd.sock
  test -S "$socket"
else
  jq -n --arg dir "$dir" '
    {kind:"Cluster",apiVersion:"kind.x-k8s.io/v1alpha4",
     networking:{disableDefaultCNI:true,podSubnet:"192.168.0.0/16"},
     nodes:([{role:"control-plane"}]+[1,2|{role:"worker",extraMounts:[
       {hostPath:"/dev",containerPath:"/dev"},
       {hostPath:($dir+"/lvmd"+tostring),containerPath:"/tmp/topolvm"},
       {hostPath:($dir+"/kubelet"+tostring),containerPath:"/var/lib/kubelet",propagation:"Bidirectional"}]}])}
  ' > "$dir/kind.json"
  "$dir/kind" create cluster --name move --config "$dir/kind.json" --kubeconfig "$KUBECONFIG" \
    --image kindest/node:v1.35.0@sha256:452d707d4862f52530247495d180205e029056831160e22870e37e3f6c1ac31f
  kubectl apply --server-side -f "$dir/calico.yaml"
  socket=/tmp/topolvm/lvmd.sock
  for node in "${workers[@]}"; do
    docker exec "$node" test -S "$socket"
    if [[ ${MWC_CI_STARTUP:-false} == true ]]; then
      # https://github.com/kubernetes-sigs/kind/issues/3436
      # kind masks DMI files under /sys. For hostUsers:false the kernel needs
      # a fully visible sysfs to allow the sandbox's read-only sysfs mount.
      # Keep it under a root-only parent in the disposable worker's mount namespace.
      docker exec "$node" mkdir -m 700 /run/mwc-startup /run/mwc-startup/sysfs
      docker exec "$node" mount -t sysfs -o ro,nosuid,nodev,noexec sysfs /run/mwc-startup/sysfs
      # https://github.com/kubernetes-sigs/kind/pull/4179
      # The pinned node image already makes bin/mount-product-files.sh executable.
      # The user-namespaced createContainer hook also needs to traverse /kind.
      docker exec "$node" chmod 0755 /kind
    fi
  done
fi
kubectl wait --for=condition=Ready node --all --timeout=5m
kubectl label node "${workers[@]}" mwc-ci-storage=true
helm install topolvm "$dir/chart.tgz" -n topolvm-system --create-namespace \
  -f tests/runtime-product-vm/topolvm-values.yaml --set lvmd.managed=false \
  --set-string "node.nodeSelector.mwc-ci-storage=true,node.lvmdSocket=$socket" "${chart_args[@]}" --wait --timeout=6m
if [[ ${MWC_CI_STARTUP:-false} == true ]]; then
  controller_profile=${MWC_CI_STARTUP_STORAGE_CONTROLLER:-released}
  controller_image=$image
  controller_version=0.41.1
  case $controller_profile in
    released)
      # The published controller replaces only this binary. Keep the node driver,
      # lvmd and CSI sidecars from the same upstream fixture in both profiles.
      controller_image=ghcr.io/memeloop-online/memeloop-workspace-control-topolvm-controller@sha256:78da459df4061ddc7c0c39cd7681233d3d9728599f997f62a33ae1a413afa497
      controller_version=0.41.1-mwc250ms-lv-metadata
      kubectl -n topolvm-system set image deployment/topolvm-controller "topolvm-controller=$controller_image"
      kubectl -n topolvm-system rollout status deployment/topolvm-controller --timeout=4m
      ;;
    upstream) ;;
    *) printf 'Unknown startup storage controller: %s\n' "$controller_profile" >&2; exit 2 ;;
  esac
  version=$(kubectl -n topolvm-system exec deployment/topolvm-controller -c topolvm-controller -- /topolvm-controller --version)
  test "$version" = "topolvm-controller version $controller_version"
  mkdir -p "$dir/evidence/startup"
  jq -nc --arg profile "$controller_profile" --arg controller_image "$controller_image" --arg version "$controller_version" \
    --arg fixture_image "$image" '{event:"storage_controller",profile:$profile,controller_image:$controller_image,
      controller_version:$version,node_and_sidecar_image:$fixture_image}' > "$dir/evidence/startup/storage-controller.jsonl"
fi
kubectl get node -o wide > "$dir/evidence/nodes.txt"
sudo lvs -o vg_name,vg_uuid,lv_name,lv_uuid > "$dir/evidence/lvm.txt"
for n in "${workers[@]}"; do
  deadline=$((SECONDS + 180))
  kubectl wait --for=jsonpath='{.metadata.labels.topology\.topolvm\.io/node}'="$n" "node/$n" --timeout=3m
  # Kubelet publishes the node label and the CSINode registration separately.
  until kubectl get "csinode/$n" --ignore-not-found -o json | jq -se \
    'any(.[].spec.drivers[]?; .name=="topolvm.io" and (.topologyKeys|index("topology.topolvm.io/node")!=null))' >/dev/null; do
    if ((SECONDS >= deadline)); then echo "TopoLVM did not register on $n" >&2; exit 1; fi
    sleep 1
  done
done
# Check WFFC for the claims used by the selected fixture on each worker.
claims='{"mwc-ci-home":1,"mwc-ci-scratch":1}'
if [[ ${MWC_CI_STARTUP:-false} == true ]]; then claims='{"mwc-ci-home":2}'; fi
worker_nodes=$(jq -nc '$ARGS.positional' --args "${workers[@]}")
for attempt in {1..60}; do
  kubectl get csistoragecapacities.storage.k8s.io -n topolvm-system -o json |
    jq '[.items[]|{storageClassName,nodeTopology,capacity,maximumVolumeSize}]' > "$dir/evidence/advertised-capacity.json"
  if jq -e --argjson claims "$claims" --argjson nodes "$worker_nodes" '
    def bytes: capture("^(?<n>[0-9]+)(?<u>Ki|Mi|Gi|Ti)?$") |
      (.n|tonumber) * ({"Ki":1024,"Mi":1048576,"Gi":1073741824,"Ti":1099511627776}[.u//""]//1);
    . as $all | all($nodes[]; . as $n |
      all($claims|to_entries[]; .key as $c | (.value*1073741824) as $size | any($all[];
        .nodeTopology.matchLabels["topology.topolvm.io/node"]==$n and .storageClassName==$c
        and ((.capacity//"0"|bytes)>=$size) and ((.maximumVolumeSize//.capacity//"0"|bytes)>=$size))))' \
      "$dir/evidence/advertised-capacity.json" >/dev/null; then break; fi
  if ((attempt==60)); then echo "TopoLVM did not advertise $claims GiB on ${workers[*]}" >&2; exit 1; fi
  sleep 2
done

if [[ ${MWC_CI_STARTUP:-false} == true ]]; then exit 0; fi

# A single-platform OCI manifest is referenced by digest, not by a mutable CI
# tag. Import the same blob under its digest on both nodes without a registry.
repo=localhost/online-move-helper
docker buildx create --driver docker-container --name online-move-ci --use
docker buildx build --provenance=false --platform linux/amd64 -t "$repo:ci" \
  --output "type=oci,dest=$dir/helper.tar" images/storage-shrink
digest=$(tar -xOf "$dir/helper.tar" index.json | jq -er '.manifests|select(length==1)|.[0].digest')
for node in move-worker move-worker2; do
  docker exec -i "$node" ctr -n k8s.io images import - < "$dir/helper.tar"
  # The OCI import creates the named :ci record. Check its actual target
  # before registering a second name for that same descriptor in k8s.io.
  target=$(docker exec "$node" ctr -n k8s.io images ls | awk -v name="$repo:ci" '$1==name {print $3}')
  test "$target" = "$digest"
  docker exec "$node" ctr -n k8s.io images tag --local "$repo:ci" "$repo@$digest"
  # CRI updates its image cache asynchronously after containerd creates a name.
  for attempt in {1..15}; do
    if docker exec "$node" crictl inspecti "$repo@$digest" 2>/dev/null |
      jq -e --arg ref "$repo@$digest" '.status.repoDigests | index($ref) != null' >/dev/null; then
      break
    fi
    if ((attempt == 15)); then echo "CRI did not resolve $repo@$digest on $node" >&2; exit 1; fi
    sleep 1
  done
done
printf '%s@%s\n' "$repo" "$digest" > "$dir/helper-image"
