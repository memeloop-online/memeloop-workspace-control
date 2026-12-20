#!/usr/bin/env bash
# The runner assigns projects to empty, provisioned PVCs. This tests kernel and
# kubelet behavior, not a production provisioner or an eviction under node pressure.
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
  kubectl wait --for=condition=Ready "pod/tenant-$id" --timeout=120s
  pv=$(kubectl get pvc "home-$id" -o jsonpath='{.spec.volumeName}')
  path=$(kubectl get pv "$pv" -o json | jq -er '.spec.hostPath.path // .spec.local.path')
  [[ $path == /var/local-path-provisioner/"$pv"_default_home-"$id" ]]
  home="$dir/volumes/${path##*/}"
  sudo chattr -p "$id" +P "$home"
  sudo setquota -P "$id" 0 65536 0 128 "$dir/volumes"
  sudo chown 1000:1000 "$home"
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
echo "Block and inode quota isolation passed; both original Pods running without restarts"
