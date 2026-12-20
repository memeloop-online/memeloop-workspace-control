#!/usr/bin/env bash
# A restarted workload waits for user cleanup. No resident rescue sidecar.
set -euo pipefail
test "${RUNNER_ENVIRONMENT:-}" = github-hosted
dir=$(mktemp -d "$RUNNER_TEMP/rescue.XXXXXXXX")
export KUBECONFIG="$dir/kubeconfig"
curl -fsSL --retry 3 -o "$dir/kind" https://github.com/kubernetes-sigs/kind/releases/download/v0.31.0/kind-linux-amd64
echo "eb244cbafcc157dff60cf68693c14c9a75c4e6e6fedaf9cd71c58117cb93e3fa  $dir/kind" | sha256sum -c
chmod +x "$dir/kind"

k() { kubectl --context kind-rescue -n lab "$@"; }
cleanup() {
  if [[ -s $KUBECONFIG ]]; then
    k get pods,pvc -o wide || true
    k get events --field-selector type=Warning || true
    k logs workspace --previous || true
    k logs workspace || true
    k get pod workspace -o jsonpath='{.status.containerStatuses}' || true
    if k get pod rescue >/dev/null 2>&1; then k logs rescue || true; fi
  fi
  "$dir/kind" delete cluster --name rescue
}
trap cleanup EXIT
"$dir/kind" create cluster --name rescue --wait 120s \
  --image kindest/node:v1.35.0@sha256:452d707d4862f52530247495d180205e029056831160e22870e37e3f6c1ac31f
image=docker.io/library/alpine@sha256:4bcff63911fcb4448bd4fdacec207030997caf25e9bea4045fa6c8c44de311d1
docker pull "$image"
docker tag "$image" mwc-rescue:ci
"$dir/kind" load docker-image mwc-rescue:ci --name rescue
k create namespace lab
k label namespace lab pod-security.kubernetes.io/enforce=restricted
k create -f - <<'EOF'
apiVersion: v1
kind: PersistentVolumeClaim
metadata: {name: home}
spec:
  accessModes: [ReadWriteOnce]
  storageClassName: standard
  resources: {requests: {storage: 64Mi}}
EOF

# Same restricted user, separate container memory budgets. The hostname
# selector keeps scheduling compatible with WaitForFirstConsumer.
pod() {
  local name=$1 restart=$2
  k create -f - <<EOF
apiVersion: v1
kind: Pod
metadata: {name: $name}
spec:
  nodeSelector: {kubernetes.io/hostname: rescue-control-plane}
  restartPolicy: $restart
  automountServiceAccountToken: false
  securityContext:
    runAsNonRoot: true
    runAsUser: 1000
    runAsGroup: 1000
    seccompProfile: {type: RuntimeDefault}
  containers:
  - name: user
    image: mwc-rescue:ci
    imagePullPolicy: Never
    securityContext:
      allowPrivilegeEscalation: false
      readOnlyRootFilesystem: true
      capabilities: {drop: ["ALL"]}
    resources: {limits: {cpu: 500m, memory: 64Mi}}
    env:
    - name: POD_UID
      valueFrom: {fieldRef: {fieldPath: metadata.uid}}
    volumeMounts: [{name: home, mountPath: /workspace}]
    command: ["/bin/sh", "-ec"]
    args:
    - |
      test "\$(id -u):\$(id -g)" = 1000:1000
      umask 077
      cd /workspace
$(sed 's/^/      /')
  volumes:
  - name: home
    persistentVolumeClaim: {claimName: home}
EOF
}

pod workspace OnFailure <<'WORKLOAD'
if ! test -d private; then
  mkdir private
  cd private
  echo "$POD_UID" > keep
  dd if=/dev/zero of=discard bs=1M count=4 conv=fsync
  # Replace PID 1. Bound the allocation even if memory enforcement is broken.
  exec awk 'BEGIN {
    s="x"; for (i=0;i<12;i++) s=s s
    for (i=0;i<32768;i++) a[i]=i s
    exit 42
  }'
fi
cd private
while test -e discard; do sleep 1; done
cp keep recovered
exec sleep 480
WORKLOAD
original_uid=$(k get pod workspace -o jsonpath='{.metadata.uid}')

claim_identity() {
  k get pvc home -o json | jq -er '
    select(.status.phase == "Bound") | [.metadata.uid, .spec.volumeName] | @tsv'
}
workspace_identity() {
  k get pod workspace -o json | jq -er '
    .status.containerStatuses[0] as $c |
    select($c.restartCount == 1 and $c.state.running and
           $c.lastState.terminated.reason == "OOMKilled" and
           $c.lastState.terminated.exitCode == 137) |
    [.metadata.uid, .spec.nodeName, $c.containerID] | @tsv'
}
k wait pod/workspace --for=jsonpath='{.status.containerStatuses[0].lastState.terminated.reason}'=OOMKilled --timeout=150s
k wait pod/workspace --for=condition=Ready --timeout=90s
workspace=$(workspace_identity)
claim=$(claim_identity)
echo "Confirmed OOMKilled (137), restarted workspace: $workspace; PVC/PV: $claim"

# No exec into the affected container is needed to perform the rescue.
pod rescue Never <<'RESCUE'
cd private
test "$(stat -c %u:%g keep)" = 1000:1000
test "$(stat -c %u:%g:%s discard)" = 1000:1000:4194304
rm discard
RESCUE
k wait pod/rescue --for=jsonpath='{.status.phase}'=Succeeded --timeout=90s
test "$(k get pod rescue -o jsonpath='{.spec.nodeName}')" = "$(k get pod workspace -o jsonpath='{.spec.nodeName}')"
k delete pod rescue --wait --timeout=60s
k exec workspace -- timeout 30 sh -ec '
  cd /workspace/private
  until test -s recovered; do sleep 1; done
  test ! -e discard
  cmp keep recovered
'
test "$(k exec workspace -- cat /workspace/private/recovered)" = "$original_uid"
test "$(workspace_identity)" = "$workspace"
test "$(claim_identity)" = "$claim"
echo "Same UID/GID rescued the original RWO volume; original workload resumed writes without another restart"
