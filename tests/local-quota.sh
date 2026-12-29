#!/usr/bin/env bash
# A host-side fixture acknowledges each setup before the provisioner binds the PVC.
set -euo pipefail
test "${RUNNER_ENVIRONMENT:-}" = github-hosted
test "${GITHUB_ACTIONS:-}" = true
dir=$(mktemp -d "$RUNNER_TEMP/quota.XXXXXXXX")
export KUBECONFIG="$dir/kubeconfig"
kubectl() {
  if [[ -n ${k3s_started:-} ]]; then
    sudo "$dir/k3s" kubectl --kubeconfig "$KUBECONFIG" "$@"
  else
    command kubectl "$@"
  fi
}
curl -fsSL --retry 3 -o "$dir/kind" https://github.com/kubernetes-sigs/kind/releases/download/v0.31.0/kind-linux-amd64
echo "eb244cbafcc157dff60cf68693c14c9a75c4e6e6fedaf9cd71c58117cb93e3fa  $dir/kind" | sha256sum -c
chmod +x "$dir/kind"
mkdir "$dir/volumes"
truncate -s 512M "$dir/disk.img"
mkfs.ext4 -q -O project,quota -E quotatype=prjquota "$dir/disk.img"
sudo mount -o loop,prjquota "$dir/disk.img" "$dir/volumes"
cleanup() {
  if [[ -s $KUBECONFIG ]]; then
    kubectl get pods,pvc -o wide || true
    kubectl get events --field-selector type=Warning || true
    kubectl exec tenant-101 -- cat /sys/fs/cgroup/memory.events || true
  fi
  if [[ -n ${k3s_started:-} ]]; then
    if [[ -n ${supply_sts:-} ]]; then
      sudo systemctl stop mwc-supply-ci-{1,2} || true
      sudo journalctl -u mwc-supply-ci-1 -u mwc-supply-ci-2 -o cat || true
      kubectl delete sts "$supply_sts" --cascade=foreground --ignore-not-found --timeout=60s || true
    fi
    kubectl delete pod tenant-102 tenant-103 tenant-103-seed idmap-regression provisioned wffc --ignore-not-found --wait --timeout=45s || true
    sudo systemctl stop mwc-quota-ci || true
  else
    "$dir/kind" delete cluster --name quota
  fi
  if [[ -n ${project_mount:-} ]]; then
    sudo umount "$project_mount"
    sudo rmdir "$project_mount"
  fi
  sudo umount "$dir/volumes"
}
trap cleanup EXIT
"$dir/kind" create cluster --name quota --wait 120s \
  --image kindest/node:v1.35.0@sha256:452d707d4862f52530247495d180205e029056831160e22870e37e3f6c1ac31f --config=- <<EOF
kind: Cluster
apiVersion: kind.x-k8s.io/v1alpha4
nodes:
- role: control-plane
  extraMounts:
  - hostPath: $dir/volumes
    containerPath: /var/local-path-provisioner
EOF
image=docker.io/library/alpine@sha256:4bcff63911fcb4448bd4fdacec207030997caf25e9bea4045fa6c8c44de311d1
docker pull "$image"
docker tag "$image" mwc-quota:ci
"$dir/kind" load docker-image mwc-quota:ci --name quota
setup=$(cat <<'SCRIPT'
set -eu
base=${VOL_DIR%/*}
name=${VOL_DIR##*/}
pv=${name%%_*}
mkdir -p -m 0700 "$VOL_DIR"
echo "$VOL_SIZE_BYTES" > "$base/.request-$pv"
mv "$base/.request-$pv" "$base/.size-$pv"
until test -f "$base/.ready-$pv"; do sleep 1; done
SCRIPT
)
helper=$(kubectl -n local-path-storage get cm local-path-config -o json |
  jq -r '.data["helperPod.yaml"]' | sed 's|image: .*|image: mwc-quota:ci|')
# Stop the old controller before changing setup. Its cached Kind helper image
# lacks mv and sleep, but a new helper Pod mounts the updated script.
kubectl -n local-path-storage scale deployment/local-path-provisioner --replicas=0
kubectl -n local-path-storage wait --for=delete pod -l app=local-path-provisioner --timeout=90s
kubectl -n local-path-storage patch configmap local-path-config --type merge \
  -p "$(jq -n --arg setup "$setup" --arg helper "$helper" '{data:{setup:$setup,"helperPod.yaml":$helper}}')"
kubectl -n local-path-storage scale deployment/local-path-provisioner --replicas=1
kubectl -n local-path-storage rollout status deployment/local-path-provisioner --timeout=90s
for id in 101 102; do
  kubectl create -f - <<EOF
apiVersion: v1
kind: PersistentVolumeClaim
metadata: {name: home-$id}
spec:
  accessModes: [ReadWriteOnce]
  storageClassName: standard
  resources: {requests: {storage: 64Mi}}
---
apiVersion: v1
kind: Pod
metadata: {name: tenant-$id}
spec:
  restartPolicy: Never
  automountServiceAccountToken: false
  containers:
  - name: user
    image: mwc-quota:ci
    imagePullPolicy: Never
    command: ["sleep", "900"]
    securityContext: {runAsUser: 1000, runAsGroup: 1000, allowPrivilegeEscalation: false}
    resources: {limits: {ephemeral-storage: 16Mi, memory: 256Mi}}
    volumeMounts: [{name: home, mountPath: /workspace}]
  volumes:
  - name: home
    persistentVolumeClaim: {claimName: home-$id}
EOF
done
for id in 101 102; do
  pv=pvc-$(kubectl get pvc "home-$id" -o jsonpath='{.metadata.uid}')
  for _ in {1..60}; do
    [[ -f $dir/volumes/.size-$pv ]] && break
    sleep 1
  done
  if [[ ! -f $dir/volumes/.size-$pv ]]; then
    echo "Timed out waiting for the local-path helper to publish .size-$pv" >&2
    kubectl -n local-path-storage get pods -o 'custom-columns=NAME:.metadata.name,PHASE:.status.phase,IMAGE:.spec.containers[0].image' >&2 || true
    kubectl -n local-path-storage logs "helper-pod-create-$pv" >&2 || true
    exit 1
  fi
  test "$(kubectl get pvc "home-$id" -o jsonpath='{.status.phase}')" = Pending
  bash tests/quota-host.sh assign "$dir/volumes" "$pv" "home-$id"
  bash tests/quota-host.sh assign "$dir/volumes" "$pv" "home-$id"
done
for id in 101 102; do
  kubectl wait --for=condition=Ready "pod/tenant-$id" --timeout=120s
done
identity() {
  kubectl get pods tenant-101 tenant-102 -o json | jq -er '
    .items[] | select(.status.phase=="Running" and .status.containerStatuses[0].ready
      and .status.containerStatuses[0].restartCount==0) | .metadata.uid'
}
before=$(identity)
test "$(wc -l <<<"$before")" = 2
# shellcheck disable=SC2016 # Expand inside tenant 101.
kubectl exec tenant-101 -- sh -ec '
  cd /workspace
  if err=$(dd if=/dev/zero of=fill bs=1M count=80 conv=fsync 2>&1); then exit 1; fi
  echo "$err"
  echo "$err" | grep -i "quota exceeded"
  test "$(stat -c %s fill)" -gt 16777216
'
kubectl exec tenant-102 -- sh -ec 'echo keep > /workspace/neighbor'
# Leave the PVC full across multiple kubelet volume accounting intervals.
sleep 75
test "$before" = "$(identity)"
# shellcheck disable=SC2016 # Expand inside tenant 101.
kubectl exec tenant-101 -- sh -ec '
  cd /workspace
  rm fill
  mkdir files
  for n in $(seq 1 150); do
    if ! err=$(touch "files/$n" 2>&1); then
      echo "$err" | grep -i "quota exceeded"
      test "$n" -gt 100
      exit 0
    fi
  done
  exit 1
'
# shellcheck disable=SC2016 # Read the neighbor inside tenant 102.
kubectl exec tenant-102 -- sh -ec 'test "$(cat /workspace/neighbor)" = keep; touch /workspace/still-writable'
kubectl exec tenant-101 -- sh -ec 'cd /workspace; rm files/1; echo recovered > check'
test "$before" = "$(identity)"
test -z "$(kubectl get events --field-selector reason=Evicted -o name)"

# Free the inode-limit fixture while preserving the original check file.
# shellcheck disable=SC2016 # Expand inside tenant 101.
kubectl exec tenant-101 -- sh -ec 'cd /workspace; rm -rf files; test "$(cat check)" = recovered'
bash tests/quota-host.sh grow "$dir/volumes" "$(kubectl get pvc home-101 -o jsonpath='{.spec.volumeName}')" 131072
# shellcheck disable=SC2016 # Expand inside tenant 101.
kubectl exec tenant-101 -- sh -ec '
  cd /workspace
  test "$(cat check)" = recovered
  dd if=/dev/zero of=grow bs=1M count=80 conv=fsync 2>/dev/null
  test "$(stat -c %s grow)" = 83886080
  rm grow
  test ! -e grow
  test "$(cat check)" = recovered
'
test "$before" = "$(identity)"

oldpv=$(kubectl get pvc home-101 -o jsonpath='{.spec.volumeName}')
kubectl delete pod tenant-101 --wait=true --timeout=120s
kubectl delete pvc home-101 --wait=true --timeout=120s
kubectl wait --for=delete "pv/$oldpv" --timeout=180s
bash tests/quota-host.sh release "$dir/volumes" "$oldpv"
bash tests/quota-host.sh release "$dir/volumes" "$oldpv"
test ! -e "$dir/projects/$oldpv"
# shellcheck disable=SC2016 # Read the neighbor inside tenant 102.
kubectl exec tenant-102 -- sh -ec '
  echo after-release > /workspace/after-release
  test "$(cat /workspace/after-release)" = after-release
'
echo "Block/inode isolation and live quota growth passed; released tenant and neighbor writable"

# The nested Kind runtime cannot mount sysfs inside a Pod user namespace.
# Run the static local PV case directly on the disposable runner, retaining
# the same ext4 filesystem and neighbor. Never retry with hostUsers enabled.
neighbor_pv=$(kubectl get pvc home-102 -o jsonpath='{.spec.volumeName}')
read -r neighbor_project neighbor_path _ < "$dir/projects/$neighbor_pv"
curl -fsSL --retry 3 -o "$dir/k3s" https://github.com/k3s-io/k3s/releases/download/v1.36.2%2Bk3s1/k3s
echo "65a55ec56c24eab44383086166ec620a491952b7e23941a49ddca6e8a4c4b4de  $dir/k3s" | sha256sum -c
chmod +x "$dir/k3s"
docker build -t mwc-idmap:ci images/storage-shrink
docker save -o "$dir/image.tar" mwc-quota:ci mwc-idmap:ci
"$dir/kind" delete cluster --name quota
export KUBECONFIG="$dir/k3s.yaml"
mkdir -p "$dir/data/agent/etc/kubelet.conf.d"
printf '%s\n' 'apiVersion: kubelet.config.k8s.io/v1beta1' 'kind: KubeletConfiguration' \
  'userNamespaces:' '  idsPerPod: 262144' > "$dir/data/agent/etc/kubelet.conf.d/90-userns.conf"
sudo systemd-run --unit=mwc-quota-ci --property=Delegate=yes "$dir/k3s" server \
  --data-dir "$dir/data" --write-kubeconfig "$KUBECONFIG" --node-name=mwc-quota-ci \
  --prefer-bundled-bin --flannel-backend=host-gw --disable-network-policy \
  --disable=coredns,local-storage,metrics-server,servicelb,traefik
k3s_started=true
for _ in {1..60}; do
  if kubectl get node mwc-quota-ci >/dev/null 2>&1; then break; fi
  sleep 1
done
kubectl wait --for=condition=Ready node/mwc-quota-ci --timeout=120s
kubectl wait --for=create serviceaccount/default --timeout=90s
sudo env K3S_DATA_DIR="$dir/data" "$dir/k3s" ctr --address /run/k3s/containerd/containerd.sock \
  --namespace k8s.io images import "$dir/image.tar"
# 104 is a separate scratch project used only as rsync's source fixture.
for id in 102 104 103; do
  kubectl create -f - <<EOF
apiVersion: v1
kind: PersistentVolumeClaim
metadata: {name: home-$id}
spec:
  accessModes: [ReadWriteOnce]
  storageClassName: ""
  resources: {requests: {storage: 64Mi}}
EOF
  uid=$(kubectl get pvc "home-$id" -o jsonpath='{.metadata.uid}')
  pv=pvc-$uid
  path=$neighbor_path
  if [[ $id != 102 ]]; then
    path=${pv}_default_home-$id
    sudo mkdir -m 0700 "$dir/volumes/$path"
    echo 67108864 | sudo tee "$dir/volumes/.size-$pv" >/dev/null
    bash tests/quota-host.sh assign "$dir/volumes" "$pv" "home-$id"
  fi
  kubectl create -f - <<EOF
apiVersion: v1
kind: PersistentVolume
metadata: {name: $pv}
spec:
  capacity: {storage: 64Mi}
  accessModes: [ReadWriteOnce]
  persistentVolumeReclaimPolicy: Retain
  storageClassName: ""
  local: {path: "$dir/volumes/$path"}
  claimRef: {name: home-$id, namespace: default, uid: "$uid"}
  nodeAffinity:
    required:
      nodeSelectorTerms:
      - matchExpressions: [{key: kubernetes.io/hostname, operator: In, values: [mwc-quota-ci]}]
EOF
done
kubectl create -f - <<'EOF'
apiVersion: v1
kind: Pod
metadata: {name: tenant-102}
spec:
  hostUsers: false
  restartPolicy: Never
  terminationGracePeriodSeconds: 0
  automountServiceAccountToken: false
  containers:
  - name: user
    image: mwc-quota:ci
    imagePullPolicy: Never
    command: ["sleep", "600"]
    securityContext: {runAsUser: 1000, runAsGroup: 1000, allowPrivilegeEscalation: false}
    volumeMounts: [{name: data, mountPath: /workspace}]
  volumes:
  - name: data
    persistentVolumeClaim: {claimName: home-102}
---
apiVersion: v1
kind: Pod
metadata: {name: tenant-103-seed}
spec:
  hostUsers: false
  restartPolicy: Never
  terminationGracePeriodSeconds: 0
  automountServiceAccountToken: false
  containers:
  - name: user
    image: mwc-quota:ci
    imagePullPolicy: Never
    command: ["sleep", "600"]
    securityContext: {runAsUser: 1000, runAsGroup: 1000, allowPrivilegeEscalation: false}
    resources: {limits: {ephemeral-storage: 16Mi, memory: 256Mi}}
    volumeMounts: [{name: shared, mountPath: /seed}]
  volumes:
  - name: shared
    persistentVolumeClaim: {claimName: home-103}
EOF
kubectl wait --for=condition=Ready pod/tenant-102 pod/tenant-103-seed --timeout=120s
assert_userns() {
  test "$(kubectl get pod "$1" -o jsonpath='{.spec.hostUsers}')" = false
  for map in uid_map gid_map; do
    kubectl exec "$1" -- cat "/proc/self/$map" | awk '$1 == 0 && $2 > 0 && $3 > 1000 {mapped=1} END {exit !mapped}'
  done
}
assert_userns tenant-103-seed
assert_userns tenant-102
# shellcheck disable=SC2016 # Expand inside tenant 103 seed.
kubectl exec tenant-103-seed -- sh -ec '
  test "$(id -u):$(id -g)" = 1000:1000
  cd /seed
  mkdir home temporary
  chmod 0750 home
  chmod 0730 temporary
  echo home-original > home/home.sentinel
  echo temporary-original > temporary/temporary.sentinel
  chmod 0600 home/home.sentinel
  chmod 0640 temporary/temporary.sentinel
  test "$(cat home/home.sentinel)" = home-original
  test "$(cat temporary/temporary.sentinel)" = temporary-original
  test "$(stat -c "%u:%g:%a" home)" = 1000:1000:750
  test "$(stat -c "%u:%g:%a" temporary)" = 1000:1000:730
  test "$(stat -c "%u:%g:%a" home/home.sentinel)" = 1000:1000:600
  test "$(stat -c "%u:%g:%a" temporary/temporary.sentinel)" = 1000:1000:640
'
kubectl delete pod tenant-103-seed --wait=true --timeout=120s
read -r shared_project shared_path _ < "$dir/projects/$pv"
test "$shared_project" != "$neighbor_project"
for subtree in home temporary; do
  test "$(sudo lsattr -pd "$dir/volumes/$shared_path/$subtree" | awk '{print $1}')" = "$shared_project"
  test "$(sudo stat -c '%u:%g' "$dir/volumes/$shared_path/$subtree/$subtree.sentinel")" = 1000:1000
done

# Test the actual controller guard and image's rsync/proof on an idmapped local
# PV. Check from the host too: two overflow IDs must not masquerade as equality.
kubectl create configmap idmap-ci --from-file=src/kubernetes/storage_shrink/project_ids.py \
  --from-file=tests/project-idmap-ci.py
kubectl create -f - <<'EOF'
apiVersion: v1
kind: Pod
metadata: {name: idmap-regression}
spec:
  restartPolicy: Never
  hostUsers: false
  automountServiceAccountToken: false
  containers:
  - name: migrate
    image: mwc-idmap:ci
    imagePullPolicy: Never
    command: ["/usr/bin/python3", "-I", "/checks/project-idmap-ci.py"]
    securityContext:
      runAsUser: 0
      allowPrivilegeEscalation: false
      readOnlyRootFilesystem: true
      capabilities: {drop: ["ALL"], add: ["CHOWN","DAC_OVERRIDE","FOWNER","FSETID"]}
    volumeMounts:
    - {name: checks, mountPath: /checks, readOnly: true}
    - {name: scratch, mountPath: /tmp}
    - {name: fixture, mountPath: /fixture}
    - {name: shared, mountPath: /home-volume, subPath: home}
    - {name: shared, mountPath: /temporary-volume, subPath: temporary}
  volumes:
  - {name: checks, configMap: {name: idmap-ci}}
  - {name: scratch, emptyDir: {medium: Memory}}
  - {name: fixture, persistentVolumeClaim: {claimName: home-104}}
  - {name: shared, persistentVolumeClaim: {claimName: home-103}}
EOF
if ! kubectl wait --for=jsonpath='{.status.phase}'=Succeeded pod/idmap-regression --timeout=100s; then
  kubectl logs idmap-regression
  exit 1
fi
high="$dir/volumes/$shared_path/temporary/build-cache/state/layer"
test "$(sudo stat -c '%u:%g' "$high")" = 165535:231072
test "$(sudo lsattr -pd "$high" | awk '{print $1}')" = "$shared_project"
sudo python3 -I -c '
import runpy, sys
guard = runpy.run_path("src/kubernetes/storage_shrink/project_ids.py")
assert guard["check"]("source", sys.argv[1:]) == 240001
' "$dir/volumes/$shared_path/home" "$dir/volumes/$shared_path/temporary"
kubectl delete pod idmap-regression --wait=true --timeout=60s

shared_pod() {
  kubectl create -f - <<EOF
apiVersion: v1
kind: Pod
metadata: {name: ${1:-tenant-103}}
spec:
  hostUsers: false
  restartPolicy: Never
  terminationGracePeriodSeconds: 0
  automountServiceAccountToken: false
  containers:
  - name: user
    image: mwc-quota:ci
    imagePullPolicy: Never
    command: ["sleep", "600"]
    securityContext: {runAsUser: 1000, runAsGroup: 1000, allowPrivilegeEscalation: false}
    resources: {limits: {ephemeral-storage: 16Mi, memory: 256Mi}}
    volumeMounts:
    - {name: shared, mountPath: /workspace, subPath: home}
    - {name: shared, mountPath: /temporary, subPath: temporary}
  volumes:
  - name: shared
    persistentVolumeClaim: {claimName: ${2:-home-103}}
EOF
}
shared_pod
kubectl wait --for=condition=Ready pod/tenant-103 --timeout=120s

pod_identity() {
  kubectl get pod "$1" -o json | jq -er '
    select(.status.phase=="Running" and (.status.containerStatuses|length)==1
      and .status.containerStatuses[0].ready
      and .status.containerStatuses[0].restartCount==0)
    | "\(.metadata.uid):\(.status.containerStatuses[0].restartCount)"'
}
assert_shared_data() {
  assert_userns tenant-103
  # shellcheck disable=SC2016 # Expand inside tenant 103.
  kubectl exec tenant-103 -- sh -ec '
    test "$(cat /workspace/home.sentinel)" = home-original
    test "$(cat /temporary/temporary.sentinel)" = temporary-original
    test "$(stat -c "%u:%g:%a" /workspace)" = 1000:1000:750
    test "$(stat -c "%u:%g:%a" /temporary)" = 1000:1000:730
    test "$(stat -c "%u:%g:%a" /workspace/home.sentinel)" = 1000:1000:600
    test "$(stat -c "%u:%g:%a" /temporary/temporary.sentinel)" = 1000:1000:640
  '
}
assert_shared_data
test "$(kubectl exec tenant-103 -- id -u)" = 1000
test "$(kubectl exec tenant-102 -- id -u)" = 1000
shared_before=$(pod_identity tenant-103)
neighbor_before=$(pod_identity tenant-102)

# Each directory can use more than half of the original 64 MiB quota.
# shellcheck disable=SC2016 # Expand inside tenant 103.
kubectl exec tenant-103 -- sh -ec '
  dd if=/dev/zero of=/workspace/over-half bs=1M count=36 conv=fsync 2>/dev/null
  test "$(stat -c %s /workspace/over-half)" = 37748736
  rm /workspace/over-half
  dd if=/dev/zero of=/temporary/over-half bs=1M count=36 conv=fsync 2>/dev/null
  test "$(stat -c %s /temporary/over-half)" = 37748736
'

# Keep temporary over half full and fill home until the shared quota rejects writes.
# shellcheck disable=SC2016 # Expand inside tenant 103.
kubectl exec tenant-103 -- sh -ec '
  if err=$(dd if=/dev/zero of=/workspace/shared-fill bs=1M count=40 conv=fsync 2>&1); then
    echo "home write unexpectedly succeeded past the shared quota"
    exit 1
  fi
  echo "$err" | grep -i "quota exceeded"
  test "$(stat -c %s /workspace/shared-fill)" -gt 16777216
'
shared_used_kb=$(kubectl exec tenant-103 -- du -sk /workspace /temporary |
  awk '{total += $1} END {print total}')
test "$shared_used_kb" -gt 49152
test "$shared_used_kb" -le 65536

# The same-UID neighbor uses a separate project quota and remains writable.
# shellcheck disable=SC2016 # Expand inside tenant 102.
kubectl exec tenant-102 -- sh -ec '
  echo neighbor-while-shared-full > /workspace/neighbor-while-shared-full
  test "$(cat /workspace/neighbor-while-shared-full)" = neighbor-while-shared-full
'
sleep 75
test "$shared_before" = "$(pod_identity tenant-103)"
test "$neighbor_before" = "$(pod_identity tenant-102)"

# Removing the temporary test file frees the shared project quota for home.
# shellcheck disable=SC2016 # Expand inside tenant 103.
kubectl exec tenant-103 -- sh -ec '
  test "$(stat -c %s /workspace/shared-fill)" -gt 16777216
  rm /temporary/over-half
  test ! -e /temporary/over-half
  dd if=/dev/zero of=/workspace/after-free bs=1M count=32 conv=fsync 2>/dev/null
  test "$(stat -c %s /workspace/after-free)" = 33554432
'
test "$shared_before" = "$(pod_identity tenant-103)"
test "$neighbor_before" = "$(pod_identity tenant-102)"

# Rebuild only the Pod; sentinels and permissions in both subPaths must survive.
kubectl delete pod tenant-103 --wait=true --timeout=120s
shared_pod
kubectl wait --for=condition=Ready pod/tenant-103 --timeout=120s
test "$(kubectl get pvc home-103 -o jsonpath='{.metadata.uid}')" = "${pv#pvc-}"
test "$(kubectl get pvc home-103 -o jsonpath='{.spec.volumeName}')" = "$pv"
rebuilt_identity=$(pod_identity tenant-103)
test "${rebuilt_identity%%:*}" != "${shared_before%%:*}"
assert_shared_data
test "$neighbor_before" = "$(pod_identity tenant-102)"
echo "Shared home/temporary quota, neighbor isolation, recovery and Pod rebuild passed"

# Exercise the administrator's actual provisioning command against the same K3s.
project_mount=$(sudo mktemp -d /mnt/mwc-project.XXXXXXXX)
truncate -s 2G "$dir/project.img"
mkfs.ext4 -q -O project,quota -E quotatype=prjquota "$dir/project.img"
sudo mount -o loop,prjquota "$dir/project.img" "$project_mount"
fs_uuid=$(sudo findmnt -no UUID --mountpoint "$project_mount")
test -n "$fs_uuid"
workspace=4975e189-4555-4732-b765-8c57324a9a8a
installation=mwc-quota-ci
provision() {
  sudo env KUBECONFIG="$KUBECONFIG" python3 -I scripts/local-project/provision.py \
    --mount "$project_mount" --filesystem-uuid "$1" --node mwc-quota-ci \
    --namespace "${2:-default}" --range 20000 29999 --workspace "$workspace" \
    --gib 1 --inodes 10000 --tenant-userns --installation-id "$installation" "${@:3}"
}
if provision 00000000-0000-0000-0000-000000000001; then
  echo "Accepted an unrelated filesystem UUID"
  exit 1
fi
test ! -e "$project_mount/.mwc-projects"
target=$(provision "$fs_uuid")
claim=$(jq -er .claim_name <<<"$target")
volume=$(jq -er .pv_name <<<"$target")
kubectl -n default get pvc "$claim" -o json | jq -e \
  --arg workspace "$workspace" --arg installation "$installation" '
    .metadata.labels["workspace.memeloop.dev/workspace-id"] == $workspace and
    .metadata.labels["workspace.memeloop.dev/owner-installation"] == $installation'
kubectl get pv "$volume" -o json | jq -e --argjson target "$target" '
  .metadata.uid == $target.pv_uid and .spec.local.path == $target.path and
  .spec.persistentVolumeReclaimPolicy == "Retain" and
  .spec.claimRef.uid == $target.claim_uid and .status.phase == "Bound"'
shared_pod provisioned "$claim"
kubectl wait --for=condition=Ready pod/provisioned --timeout=90s
kubectl exec provisioned -- sh -ec 'echo home >/workspace/probe; echo tmp >/temporary/probe'
kubectl delete pod provisioned --wait --timeout=90s
repeat=$(provision "$fs_uuid")
jq -e --argjson first "$target" '
  .claim_uid == $first.claim_uid and .pv_uid == $first.pv_uid and .path == $first.path' <<<"$repeat"
path=$(jq -er .path <<<"$repeat")
test "$(sudo cat "$path/home/probe")" = home
test "$(sudo cat "$path/temporary/probe")" = tmp
kubectl delete pvc "$claim" --wait --timeout=60s
kubectl delete pv "$volume" --wait --timeout=60s
kubectl create namespace other-tenant
for namespace in other-tenant default; do
  if provision "$fs_uuid" "$namespace"; then
    echo "Retained data was reissued to a different PVC"
    exit 1
  fi
  test -z "$(kubectl get pvc -n "$namespace" "$claim" --ignore-not-found -o name)"
done
test "$(sudo cat "$path/home/probe")" = home

# Existing PVC mode: let the scheduler select the node, but run the actual
# one-shot node command in place of a controller.
workspace=4975e189-4555-4732-b765-8c57324a9a8b
claim="workspace-data-w-b7658c57324a9a8b-0"
slot=$project_mount/.mwc-projects/$workspace
kubectl create -f - <<EOF
apiVersion: storage.k8s.io/v1
kind: StorageClass
metadata: {name: mwc-local-project}
provisioner: workspace.memeloop.dev/local-project
volumeBindingMode: WaitForFirstConsumer
reclaimPolicy: Retain
EOF
create_wffc_claim() {
  kubectl create -f - <<EOF
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: $claim
  labels:
    workspace.memeloop.dev/owner-installation: $installation
    workspace.memeloop.dev/workspace-id: $workspace
    workspace.memeloop.dev/storage-role: home
spec:
  storageClassName: mwc-local-project
  accessModes: [ReadWriteOnce]
  resources: {requests: {storage: 1Gi}}
EOF
}
wait_selected() {
  kubectl wait --for=create "pvc/$claim" --timeout=60s
  kubectl wait --for=jsonpath='{.metadata.annotations.volume\.kubernetes\.io/selected-node}'=mwc-quota-ci \
    "pvc/$claim" --timeout=60s
}
schedule_wffc() {
  shared_pod wffc "$claim"
  wait_selected
}
bind_wffc() {
  provision "$fs_uuid" default --existing-claim "$claim" --claim-uid "$1" --storage-class mwc-local-project
}
check_wffc_binding() {
  kubectl wait --for=condition=Ready "pod/$1" --timeout=90s
  kubectl exec "$1" -- sh -ec 'echo retained >/workspace/probe; echo shared >/temporary/probe'
  kubectl get pvc -l "workspace.memeloop.dev/workspace-id=$workspace" -o json | jq -e --arg uid "$uid" '
    .items | length == 1 and .[0].metadata.uid == $uid and
    .[0].status.phase == "Bound" and .[0].spec.volumeName == ("pvc-" + $uid)'
  test -z "$(kubectl get pvc "mwc-project-$workspace" --ignore-not-found -o name)"
  kubectl get pv -o json | jq -e --arg uid "$uid" --arg path "$slot/volume" '
    [.items[] | select(.spec.claimRef.uid == $uid or .spec.local.path == $path)] |
    select(length == 1) | .[0] | .metadata.name == ("pvc-" + $uid) and
    .spec.claimRef.uid == $uid and .spec.storageClassName == "mwc-local-project" and
    .spec.persistentVolumeReclaimPolicy == "Retain" and .spec.capacity.storage == "1Gi" and
    .spec.local.path == $path and .spec.local.fsType == "ext4" and .status.phase == "Bound"'
}
check_wffc_retained() {
  test "$replacement" != "$uid"
  kubectl get pvc "$claim" -o json | jq -e --arg uid "$replacement" '
    .metadata.uid == $uid and .status.phase == "Pending" and (.spec.volumeName | not)'
  kubectl get pv -o json | jq -e --arg uid "$uid" --arg new "$replacement" --arg path "$slot/volume" '
    [.items[] | select(.spec.local.path == $path or .spec.claimRef.uid == $new or .metadata.name == ("pvc-" + $new))] |
    length == 1 and .[0].spec.claimRef.uid == $uid and .[0].status.phase == "Released"'
  test "$(sudo cat "$slot/volume/home/probe")" = retained
  test "$(sudo cat "$slot/volume/temporary/probe")" = shared
}
create_wffc_claim
uid=$(kubectl get pvc "$claim" -o jsonpath='{.metadata.uid}')
if bind_wffc "$uid"; then
  echo "Allocated before WaitForFirstConsumer selected a node"
  exit 1
fi
schedule_wffc
if bind_wffc "$(uuidgen)"; then
  echo "Accepted a stale PVC UID"
  exit 1
fi
sudo test ! -e "$slot"
bind_wffc "$uid" &
worker=$!
target=$(bind_wffc "$uid")
wait "$worker"
check_wffc_binding wffc
test "$target" = "$(bind_wffc "$uid")"
kubectl delete pod wffc --wait --timeout=60s
kubectl delete pvc "$claim" --wait --timeout=60s
kubectl wait --for=jsonpath='{.status.phase}'=Released "pv/pvc-$uid" --timeout=60s
create_wffc_claim
schedule_wffc
replacement=$(kubectl get pvc "$claim" -o jsonpath='{.metadata.uid}')
if bind_wffc "$replacement"; then
  echo "Reissued a retained project to a replacement PVC"
  exit 1
fi
check_wffc_retained
kubectl delete pod wffc --wait --timeout=60s

# Simulate a stop after the durable UID allocation but before PV publication.
workspace=4975e189-4555-4732-b765-8c57324a9a8c
claim="workspace-data-w-b7658c57324a9a8c-0"
create_wffc_claim
schedule_wffc
uid=$(kubectl get pvc "$claim" -o jsonpath='{.metadata.uid}')
namespace_uid=$(kubectl get namespace default -o jsonpath='{.metadata.uid}')
sudo python3 -I scripts/local-project/project.py allocate --tenant-userns \
  --mount "$project_mount" --filesystem-uuid "$fs_uuid" --range 20000 29999 \
  --workspace "$workspace" --namespace-uid "$namespace_uid" --claim-uid "$uid" \
  --kib 1048576 --inodes 10000
record=$project_mount/.mwc-projects/$workspace/record
before=$(sudo jq -c . "$record")
test -z "$(kubectl get pv "pvc-$uid" --ignore-not-found -o name)"
bind_wffc "$uid"
test "$before" = "$(sudo jq -c . "$record")"
kubectl wait --for=condition=Ready pod/wffc --timeout=90s

# Issue a dedicated node identity from this disposable K3s, not its admin kubeconfig.
user=mwc-supply:$installation:default:mwc-quota-ci
tls=$dir/data/server/tls
sudo openssl req -new -newkey ed25519 -noenc -subj "/CN=$user" -keyout "$dir/node.key" |
  sudo openssl x509 -req -days 1 -CA "$tls/client-ca.crt" -CAkey "$tls/client-ca.key" -out "$dir/node.crt"
node_config() {
  sudo "$dir/k3s" kubectl --kubeconfig "$dir/node.yaml" config "$@"
}
node_config set-cluster ci --server=https://127.0.0.1:6443 --certificate-authority="$tls/server-ca.crt" --embed-certs
node_config set-credentials node --client-certificate="$dir/node.crt" --client-key="$dir/node.key" --embed-certs
node_config set-context ci --cluster=ci --user=node
node_config use-context ci
kubectl create -f - <<'YAML'
apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata: {name: mwc-supply}
rules:
  - {apiGroups: [""], resources: [pods], verbs: [list]}
  - {apiGroups: [""], resources: [persistentvolumeclaims], verbs: [get, list]}
  - {apiGroups: [apps], resources: [statefulsets], verbs: [get]}
---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRole
metadata: {name: mwc-supply-read}
rules:
  - {apiGroups: [""], resources: [nodes], resourceNames: [mwc-quota-ci], verbs: [get]}
  - {apiGroups: [""], resources: [namespaces], resourceNames: [default], verbs: [get]}
  - {apiGroups: [storage.k8s.io], resources: [storageclasses], resourceNames: [mwc-local-project], verbs: [get]}
YAML
kubectl create rolebinding mwc-supply --role=mwc-supply --user="$user"
kubectl create clusterrole mwc-supply-pv --verb=get,create --resource=persistentvolumes
for role in mwc-supply-read mwc-supply-pv; do
  kubectl create clusterrolebinding "$role" --clusterrole="$role" --user="$user"
done

# Let the StatefulSet controller create both the single Home claim and its consumer.
workspace=4975e189-4555-4732-b765-8c57324a9a8d
supply_sts=w-b7658c57324a9a8d
claim=workspace-data-$supply_sts-0
slot=$project_mount/.mwc-projects/$workspace
kubectl label namespace default workspace.memeloop.dev/owner-installation="$installation" \
  app.kubernetes.io/managed-by=memeloop-workspace-control
kubectl create -f - <<EOF
apiVersion: apps/v1
kind: StatefulSet
metadata:
  name: $supply_sts
  labels: &workspace
    app.kubernetes.io/managed-by: memeloop-workspace-control
    workspace.memeloop.dev/owner-installation: $installation
    workspace.memeloop.dev/workspace-id: $workspace
spec:
  serviceName: $supply_sts
  replicas: 1
  selector: {matchLabels: *workspace}
  template:
    metadata:
      labels: {<<: *workspace, app.kubernetes.io/component: workspace}
    spec:
      hostUsers: false
      terminationGracePeriodSeconds: 0
      automountServiceAccountToken: false
      containers:
      - name: user
        image: mwc-quota:ci
        imagePullPolicy: Never
        command: ["sleep", "600"]
        securityContext: {runAsUser: 1000, runAsGroup: 1000, allowPrivilegeEscalation: false}
        volumeMounts:
        - {name: workspace-data, mountPath: /workspace, subPath: home}
        - {name: workspace-data, mountPath: /temporary, subPath: temporary}
  volumeClaimTemplates:
  - metadata:
      name: workspace-data
      labels: {<<: *workspace, workspace.memeloop.dev/storage-role: home}
    spec:
      storageClassName: mwc-local-project
      accessModes: [ReadWriteOnce]
      resources: {requests: {storage: 1Gi}}
EOF
wait_selected
uid=$(kubectl get pvc "$claim" -o jsonpath='{.metadata.uid}')
wait_supply_log() {
  for _ in {1..45}; do
    if sudo journalctl -u "mwc-supply-ci-$1" -o cat | grep -Fx "$2"; then return; fi
    sleep 1
  done
  echo "Missing supply result from worker $1: $2" >&2
  return 1
}
for worker in 1 2; do
  sudo systemd-run --unit="mwc-supply-ci-$worker" /usr/bin/python3 -I "$PWD/scripts/local-project/supply.py" \
    --kubeconfig "$dir/node.yaml" --namespace default --installation-id "$installation" \
    --node mwc-quota-ci --storage-class mwc-local-project --tenant-userns \
    --mount "$project_mount" --filesystem-uuid "$fs_uuid" --range 20000 29999 --inodes-per-gib 10000
done
check_wffc_binding "$supply_sts-0"
assert_userns "$supply_sts-0"
before=$(sudo jq -ce --arg uid "$uid" --arg ns "$namespace_uid" '
  select(.claimUID == $uid and .namespaceUID == $ns and .limits == [1048576, 10000])' "$slot/record")
target=$(bind_wffc "$uid")
wait_supply_log '*' "$target"

pv_uid=$(jq -er .pv_uid <<<"$target")
reclaim_pv=$(jq -er .pv_name <<<"$target")
reclaim_script=(scripts/local-project/reclaim.py)
reclaim() {
  sudo env KUBECONFIG="$KUBECONFIG" python3 -I "${reclaim_script[@]}" \
    --node mwc-quota-ci --namespace default --installation-id "$installation" \
    --mount "$project_mount" --filesystem-uuid "$fs_uuid" --range 20000 29999 \
    --deleted-workspace "$workspace" --claim-uid "$uid" --pv-uid "$pv_uid" "$@"
}
expect_reclaim_failure() {
  if reclaim --execute "$@"; then
    echo "Unexpectedly reclaimed an unsafe target" >&2
    exit 1
  fi
}
refuse_reclaim() {
  expect_reclaim_failure "$@"
  test "$before" = "$(sudo jq -c . "$slot/record")"
  test "$(sudo cat "$slot/volume/home/probe")" = retained
  test "$(kubectl get pv "$reclaim_pv" -o jsonpath='{.metadata.uid}')" = "$pv_uid"
}
refuse_open_file() {
  local -a reclaim_script=(-c '
import os, runpy, sys
os.open(sys.argv.pop(1), os.O_RDONLY)
runpy.run_path("scripts/local-project/reclaim.py", run_name="__main__")
' "$1")
  refuse_reclaim 2>&1 | grep -Fx "$2"
}
refuse_alias_pv() {
  kubectl get pv "pvc-$uid" -o json | jq --arg path "$1" '
    {apiVersion,kind,metadata:{name:"mwc-static-alias"},spec}
    | .spec.storageClassName = "" | del(.spec.claimRef) | .spec.local.path = $path' |
    kubectl create -f -
  refuse_reclaim
  kubectl delete pv mwc-static-alias --wait --timeout=60s
}
refuse_reclaim
kubectl scale sts "$supply_sts" --replicas=0
kubectl wait --for=delete "pod/$supply_sts-0" --timeout=60s
kubectl delete pvc "$claim" --wait --timeout=60s
kubectl wait --for=jsonpath='{.status.phase}'=Released "pv/pvc-$uid" --timeout=60s
kubectl scale sts "$supply_sts" --replicas=1
wait_selected
replacement=$(kubectl get pvc "$claim" -o jsonpath='{.metadata.uid}')
# Require a real retry from each polling process, not just a still-Pending PVC.
for worker in 1 2; do
  wait_supply_log "$worker" 'retained project belongs to a different PVC'
done
check_wffc_retained
test "$before" = "$(sudo jq -c . "$slot/record")"
echo "Concurrent supply bound one shared volume and refused a replacement PVC UID"

refuse_reclaim
kubectl delete sts "$supply_sts" --cascade=foreground --wait --timeout=60s
refuse_reclaim  # The replacement PVC is still present.
kubectl delete pvc "$claim" --wait --timeout=60s
refuse_reclaim --static
refuse_reclaim --pv-uid "$(uuidgen)"
refuse_reclaim --claim-uid "$(uuidgen)"
refuse_reclaim --deleted-workspace "$(uuidgen)"
refuse_reclaim --filesystem-uuid "$(uuidgen)"
mkdir "$dir/held-bind"
sudo mount --bind "$slot/volume/home" "$dir/held-bind"
refuse_reclaim
sudo umount "$dir/held-bind"
sudo mount --bind "$project_mount" "$dir/held-bind"
alias_home="$dir/held-bind/.mwc-projects/$workspace/volume/home"
refuse_reclaim
refuse_alias_pv "$alias_home"
refuse_open_file "$alias_home/probe" 'project filesystem has a root alias'
sudo umount "$dir/held-bind"
refuse_open_file "$slot/volume/home/probe" 'project still open by a process'

# A monitoring Pod can see the whole disk at another path. Keep its namespace
# alive while the host runs the real dry check, without sharing any mount back.
namespace_check() {
  local -a reclaim_script=(-c '
import runpy, subprocess, sys
holder = """
import mmap, os, subprocess, sys
mount, alias, home, neighbor, mode = sys.argv[1:]
subprocess.run(["mount", "--bind", mount, alias], check=True)
if mode == "neighbor":
    os.open(neighbor, os.O_RDONLY)
elif mode == "bind":
    subprocess.run(["mount", "--bind", home, alias], check=True)
elif mode == "cwd":
    os.chdir(home)
elif mode == "root":
    os.chroot(home)
elif mode == "exe":
    os.execl(home + "/reader", "reader")
elif mode == "fd":
    os.open(home + "/probe", os.O_RDONLY)
elif mode == "maps":
    held = mmap.mmap(os.open(home + "/probe", os.O_RDONLY), 0, access=mmap.ACCESS_READ)
    os.closerange(3, os.sysconf("SC_OPEN_MAX"))  # Close the duplicate held by mmap too.
print(sys.stdin.readline(), end="", flush=True)
sys.stdin.read()
"""
args = sys.argv[1:6]
del sys.argv[1:6]
with subprocess.Popen(["unshare", "--mount", "--propagation", "private",
                       sys.executable, "-I", "-c", holder, *args],
                      stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) as child:
    child.stdin.write("ready\n")
    child.stdin.flush()
    assert child.stdout.readline() == "ready\n"  # Also echoed by the copied cat executable.
    runpy.run_path("scripts/local-project/reclaim.py", run_name="__main__")
' "$project_mount" "$dir/held-bind" "$alias_home" "$dir/held-bind/${path#"$project_mount"/}/home/probe" "$1")
  reclaim
}
sudo cp /bin/cat "$slot/volume/home/reader"
namespace_check idle | jq -e '.result == "checked"'
namespace_check neighbor | jq -e '.result == "checked"'
for mode in bind cwd root exe fd maps; do
  case "$mode" in
    bind) expected='project still mounted' ;;
    maps) expected='project still mapped by a process' ;;
    *) expected='project still open by a process' ;;
  esac
  if err=$(namespace_check "$mode" 2>&1); then
    echo "Missed $mode reference in another mount namespace" >&2
    exit 1
  fi
  grep -Fx "$expected" <<<"$err"
done
sudo unlink "$slot/volume/home/reader"
sudo mv "$slot/volume/temporary" "$slot/saved"
sudo mkdir "$slot/volume/temporary"
refuse_reclaim
sudo rmdir "$slot/volume/temporary"
sudo mv "$slot/saved" "$slot/volume/temporary"
refuse_alias_pv "$slot/volume/home"
number=$(jq -er .project <<<"$before")
sudo touch "$project_mount/other-use"
sudo chattr -p "$number" "$project_mount/other-use"
refuse_reclaim
sudo unlink "$project_mount/other-use"
sudo ln "$slot/volume/home/probe" "$project_mount/outside-link"
refuse_reclaim
sudo unlink "$project_mount/outside-link"
sudo ln "$slot/volume/home/probe" "$slot/volume/temporary/shared-link"

# A tenant symlink must never be followed to the retained static project.
sudo ln -s "$path/home/probe" "$slot/volume/home/link"
reclaim | jq -e '.result == "checked"'
test "$(sudo jq -c . "$slot/record")" = "$before"
kubectl get pv "pvc-$uid" -o json | jq -e '.status.phase == "Released"'
# Force an interruption after the preconditioned PV deletion, while removing data.
sudo chattr +i "$slot/volume/temporary/probe"
if reclaim --execute; then
  echo "Reported success despite an immutable file" >&2
  exit 1
fi
test -z "$(kubectl get pv "pvc-$uid" --ignore-not-found -o name)"
sudo chattr -i "$slot/volume/temporary/probe"
expect_reclaim_failure --static
# On retry there is no PV. Intervene after the first walk or during the final cluster check.
(
  for file in probe late replace cluster; do
    reclaim_script=(-c '
import os, sys
sys.path.insert(0, "scripts/local-project")
import reclaim
name, mount, project = sys.argv[1:4]
del sys.argv[1:4]
scan = reclaim.check_inodes
def hold_file(volume, charged, inodes):
    path = volume / "temporary" / name
    if name in ("replace", "cluster"):
        fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        os.write(fd, name.encode())
        target = path.with_name("probe")
        os.replace(path, target)
        held = os.fstat(fd).st_ino
        assert held == target.stat().st_ino and held not in inodes
        assert reclaim.project.quotas(mount)[int(project)][5] == charged
    else:
        os.open(path, os.O_RDONLY | os.O_CREAT, 0o600)

def scan_then_open(volume, charged):
    reclaim.check_inodes = scan
    inodes = scan(volume, charged)
    if name == "cluster":
        # Replace the file as the next kubectl response arrives, before
        # check_cluster returns. A tree snapshot taken before that call is stale.
        kube = reclaim.provision.kube
        def query_then_replace(*args):
            reclaim.provision.kube = kube
            result = kube(*args)
            hold_file(volume, charged, inodes)
            return result
        reclaim.provision.kube = query_then_replace
    else:
        hold_file(volume, charged, inodes)
    return inodes
reclaim.check_inodes = scan_then_open
reclaim.main()
' "$file" "$project_mount" "$number")
    if err=$(reclaim --execute 2>&1); then exit 1; fi
    if [[ $file == late ]]; then
      grep -Fxq 'project inode usage changed' <<<"$err"
    else
      grep -Fxq 'project still open by a process' <<<"$err"
    fi
    if [[ $file == replace || $file == cluster ]]; then
      test "$(sudo cat "$slot/volume/temporary/probe")" = "$file"
    else
      test "$(sudo cat "$slot/volume/temporary/probe")" = shared
    fi
  done
)
reclaim --execute | jq -e '.result == "reclaimed"'
reclaim --execute | jq -e '.result == "reclaimed"'
test -z "$(kubectl get pv "pvc-$uid" --ignore-not-found -o name)"
sudo test ! -e "$slot/volume"
sudo jq -e --arg id "$pv_uid" --argjson old "$before" \
  '. == ($old + {reclaimPV:$id})' "$slot/record"
sudo repquota -Pnv -O csv "$project_mount" |
  awk -F, -v id="#$number" '$1==id && ($4 || $5 || $6 || $8 || $9 || $10) {exit 1}'
test "$(sudo cat "$path/home/probe")" = home
kubectl get pod wffc -o json | jq -e '.status.phase == "Running"'
if provision "$fs_uuid"; then
  echo "Reissued a retired workspace" >&2
  exit 1
fi
workspace=$(uuidgen)
target=$(provision "$fs_uuid")
jq -e --arg old "$slot/volume" '.path != $old' <<<"$target"
sudo jq -e --argjson old "$number" '.project != $old' "$project_mount/.mwc-projects/$workspace/record"
echo "Explicit release removed only the selected dynamic volume and reserved its project ID"

slot=$project_mount/.mwc-projects/$workspace
uid=$(jq -er .claim_uid <<<"$target")
pv_uid=$(jq -er .pv_uid <<<"$target")
reclaim_pv=mwc-project-pv-$workspace
before=$(sudo jq -c . "$slot/record")
echo retained | sudo tee "$slot/volume/home/probe"
# Reproduce the root metadata preserved by a TopoLVM → ext4 migration.
sudo chown 0:1000 "$slot/volume/home"
sudo chmod 2777 "$slot/volume/home"
refuse_reclaim --static
kubectl delete pvc "mwc-project-$workspace" --wait --timeout=60s
kubectl wait --for=jsonpath='{.status.phase}'=Released "pv/$reclaim_pv" --timeout=60s
refuse_reclaim
refuse_reclaim --static --storage-class mwc-local-project
refuse_reclaim --static --claim-uid "$(uuidgen)"
refuse_reclaim --static --pv-uid "$(uuidgen)"
reclaim --static | jq -e '.result == "checked"'
test "$(sudo stat -c '%u:%g:%a' "$slot/volume/home")" = 0:1000:2777
test "$before" = "$(sudo jq -c . "$slot/record")"

# Interrupt after PV deletion. Neither a different UID nor a dynamic retry may finish it.
sudo chattr +i "$slot/volume/home/probe"
expect_reclaim_failure --static
sudo chattr -i "$slot/volume/home/probe"
test -z "$(kubectl get pv "$reclaim_pv" --ignore-not-found -o name)"
sudo jq -e --arg id "$pv_uid" --argjson old "$before" \
  '. == ($old + {reclaimPV:$id,reclaimStatic:true})' "$slot/record"
expect_reclaim_failure --static --pv-uid "$(uuidgen)"
expect_reclaim_failure
test "$(sudo cat "$slot/volume/home/probe")" = retained
reclaim --static --execute | jq -e '.result == "reclaimed"'
reclaim --static --execute | jq -e '.result == "reclaimed"'
sudo test ! -e "$slot/volume"
test "$(sudo cat "$path/home/probe")" = home
echo "Static release resumed only with the original identity and preserved the neighbor"
