#!/usr/bin/env bash
# A host-side fixture acknowledges each setup before the provisioner binds the PVC.
set -euo pipefail
test "${RUNNER_ENVIRONMENT:-}" = github-hosted
dir=$(mktemp -d "$RUNNER_TEMP/quota.XXXXXXXX")
export KUBECONFIG="$dir/kubeconfig"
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
  "$dir/kind" delete cluster --name quota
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
kubectl -n local-path-storage patch configmap local-path-config --type merge \
  -p "$(jq -n --arg setup "$setup" --arg helper "$helper" '{data:{setup:$setup,"helperPod.yaml":$helper}}')"
kubectl -n local-path-storage rollout restart deployment/local-path-provisioner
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
    command: ["sleep", "600"]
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
