#!/usr/bin/env bash
# Disposable hosted runner only. All state stays on this single K3s node.
set -euo pipefail
set +x
[[ ${GITHUB_ACTIONS:-} == true && ${RUNNER_ENVIRONMENT:-} == github-hosted ]]
unset GH_TOKEN GITHUB_TOKEN ACTIONS_ID_TOKEN_REQUEST_URL ACTIONS_ID_TOKEN_REQUEST_TOKEN
unset HELM_KUBEAPISERVER HELM_KUBECONTEXT HELM_KUBETOKEN
umask 077
pair=$(realpath "$1")
lab=$(mktemp -d "$RUNNER_TEMP/mwc-recovery.XXXXXXXX")
export KUBECONFIG="$lab/kubeconfig"
ns=memeloop-workspace-control
unit=mwc-recovery
pod=$unit-0
db=control-plane.sqlite
forward=
stop_forward() {
  if [[ -n $forward ]]; then
    kill "$forward" 2>/dev/null || true
    wait "$forward" || true
    forward=
  fi
}
cleanup() {
  stop_forward
  sudo systemctl stop "$unit" 2>/dev/null || true
}
k() { kubectl -n "$ns" "$@"; }

trap cleanup EXIT
bash tests/hosted-k3s.sh "$lab" "$unit"
kubectl create namespace "$ns"
# Namespace-scoped controllers can read the installation identity, not patch it.
kubectl label namespace "$ns" workspace.memeloop.dev/owner-installation=recovery \
  app.kubernetes.io/managed-by=memeloop-workspace-control

claim() {
  k create -f - <<EOF
apiVersion: v1
kind: PersistentVolumeClaim
metadata: {name: $1}
spec:
  storageClassName: local-path
  accessModes: [ReadWriteOnce]
  resources: {requests: {storage: 1Gi}}
EOF
}

# Only resolve a path after the controller and any provisioning Pod are gone.
offline_path() {
  local claim=$1 pv path
  k get pods -o json | jq -e --arg claim "$claim" \
    'all(.items[].spec.volumes[]?; .persistentVolumeClaim.claimName != $claim)' >/dev/null || return 1
  pv=$(k get pvc "$claim" -o jsonpath='{.spec.volumeName}') || return 1
  path=$(kubectl get pv "$pv" -o json | jq -er --arg claim "$claim" --arg ns "$ns" '
    select(.spec.storageClassName=="local-path" and .spec.claimRef.name==$claim
      and .spec.claimRef.namespace==$ns) | .spec.hostPath.path // .spec.local.path') || return 1
  path=$(sudo realpath -e "$path") || return 1
  [[ $path == "$lab/storage/"* ]] || return 1
  echo "$path"
}

fence() {
  k scale "statefulset/$unit" --replicas=0
  k wait --for=delete "pod/$pod" --timeout=180s
}

copy_sqlite() {
  mkdir "$2"
  sudo sh -ec '
    cd "$1"
    for file in control-plane.sqlite control-plane.sqlite-wal control-plane.sqlite-shm control-plane.sqlite-journal; do
      if test -f "$file"; then install -m 600 -o "$2" "$file" "$3/$file"; fi
    done' sh "$1" "$(id -u)" "$2"
}

fingerprint() {
  sudo sh -ec 'cd "$1"; sha256sum control-plane.sqlite*' sh "$1"
}

ready() {
  local role=$1 claim=$2 image
  image=$(jq -er --arg r "$role" '.[$r] | .imageRepository+"@"+.imageDigest' "$pair/pair.json")
  k scale "statefulset/$unit" --replicas=1
  k rollout status "statefulset/$unit" --timeout=5m
  k get "pod/$pod" -o json | jq -e --arg ref "$image" --arg claim "$claim" '
    any(.spec.volumes[]; .name=="data" and .persistentVolumeClaim.claimName==$claim)
    and any(.spec.containers[]; .name=="control-plane" and .image==$ref)
    and any(.status.containerStatuses[]; .name=="control-plane" and .ready)' >/dev/null
  echo "Ready: $image on $claim"
}

deploy() {
  local role=$1 chart=$2
  jq -e --arg r "$role" --slurpfile manifest "$pair/$role-assets/manifest.json" '
    .[$r] as $p | $p.imageRepository as $repo |
    {installationId:"recovery",mode:"sqlite",sqlite:{existingClaim:"control-a"},
     image:{repository:$repo,digest:$p.imageDigest},jumpHost:{enabled:false},
     secrets:{encryptionSecretName:"drill-encryption",internalAuthSecretName:"drill-auth"},
     serviceAccount:{rbacScope:"namespace"},
     workspace:{clusterAccess:false,storageClassName:"local-path",scratchStorageClassName:"local-path",
       ttydImage:($repo+"-ttyd@"+$manifest[0].images[$repo+"-ttyd"].digest)}}' \
    "$pair/pair.json" >"$lab/$role.json"
  helm upgrade --install recovery "$chart" -n "$ns" --reset-values -f "$lab/$role.json" >/dev/null
  ready "$role" control-a
}

witness() {
  local phase=$1 origin
  : >"$lab/forward.log"
  kubectl -n "$ns" port-forward --address=127.0.0.1 "pod/$pod" :8080 >"$lab/forward.log" 2>&1 &
  forward=$!
  for _ in {1..60}; do
    kill -0 "$forward"
    origin=$(sed -n 's/^Forwarding from \(127\.0\.0\.1:[0-9]*\) -> .*/http:\/\/\1/p' "$lab/forward.log")
    [[ -n $origin ]] && break
    sleep 1
  done
  [[ -n $origin ]]
  curl -fsS --max-time 10 "$origin/readyz" >/dev/null
  MWC_TEST_ORIGIN="$origin" MWC_TEST_NAMESPACE="$ns" MWC_TEST_API_KEY="$admin" \
    MWC_TEST_IMAGE="$workspace" python3 scripts/backup/workspace_witness.py "$phase" "$lab" || {
      echo "Recovery witness failed during $phase" >&2
      k get pods,statefulsets,pvc
      k get events -o custom-columns=KIND:.involvedObject.kind,REASON:.reason,COUNT:.count
      return 1
    }
  stop_forward
}

# Only the references are backed up. The witness checks bytes on the retained home.
workspace_claims() {
  k get pvc -o json | jq -e '
    [.items[] | select(.metadata.name != "control-a" and .metadata.name != "control-b") |
      {name:.metadata.name,uid:.metadata.uid,pv:.spec.volumeName,class:.spec.storageClassName}]
    | sort_by(.name) | select(length > 0 and all(.[]; .pv != null))'
}

inputs=$lab/inputs
mkdir "$inputs"
openssl rand -base64 32 | tr -d '\n' |
  k create secret generic drill-encryption --from-file=encryption-key=/dev/stdin
openssl rand -hex 32 | tr -d '\n' |
  k create secret generic drill-auth --from-file=internal-auth-token=/dev/stdin
claim control-a
deploy old "$pair/chart.tgz"
admin=$(openssl rand -hex 32)
workspace=$(jq -er '.old.workspaceImage' "$pair/pair.json")
printf '%s\n' "$admin" | k exec -i "$pod" -- sh -ec '
  IFS= read -r MWC_ADMIN_TOKEN
  export MWC_ADMIN_TOKEN
  exec memeloop-workspace-control --installation-id recovery admin create-user \
    --display-name "Recovery operator" --system-admin' >/dev/null 2>&1
witness seed
fence

# Capture the stopped release, not the future chart defaults. Include any WAL.
a=$(offline_path control-a)
copy_sqlite "$a" "$lab/source"
jq '.old + {installationId:"recovery",mode:"sqlite"}' "$pair/pair.json" >"$inputs/release.json"
cp "$pair/chart.tgz" "$inputs/chart.tgz"
helm get values recovery -n "$ns" --all -o json >"$inputs/values.yaml"
k get secret drill-encryption drill-auth -o json |
  jq '{apiVersion:"v1",kind:"List",items:[.items[] |
    {apiVersion:"v1",kind:"Secret",metadata:{name:.metadata.name},type,data}]}' >"$inputs/secrets.yaml"
workspace_claims >"$inputs/volumes.json"
age-keygen -o "$lab/identity" 2>/dev/null
age-keygen -y "$lab/identity" >"$lab/recipients"
backup=(python3 scripts/backup/recovery.py)
digest=$(TMPDIR="$lab" "${backup[@]}" backup --inputs "$inputs" --sqlite "$lab/source/$db" \
  --recipients "$lab/recipients" --output "$lab/point.age")
echo "Encrypted recovery point SHA-256: $digest"

deploy candidate "$pair/candidate-chart.tgz"
witness upgrade
previous=$(k get "pod/$pod" -o jsonpath='{.metadata.uid}')
k rollout restart "statefulset/$unit"
ready candidate control-a
[[ $(k get "pod/$pod" -o jsonpath='{.metadata.uid}') != "$previous" ]]
witness restart
fence
[[ $(offline_path control-a) == "$a" ]]
workspace_claims | cmp "$inputs/volumes.json" -
fingerprint "$a" >"$lab/retained.sha256"
copy_sqlite "$a" "$lab/upgraded"
schema=$(sqlite3 -batch -bail -init /dev/null -readonly "$lab/upgraded/$db" 'SELECT max(version) FROM schema_migrations;')
[[ $schema == "$(jq -er '.candidate.schema' "$pair/pair.json")" ]]
echo "Candidate offline SQLite schema=$schema"

restored=$lab/restored
"${backup[@]}" restore --bundle "$lab/point.age" --sha256 "$digest" \
  --identity "$lab/identity" --target "$restored"
grep -Fx "sqlite schema=$(jq -er '.old.schema' "$pair/pair.json")" "$restored/RESTORED"
workspace_claims | cmp "$restored/volumes.json" -

# local-path waits for a consumer. Bind B without ever starting MWC on the empty claim.
claim control-b
old_image=$(jq -er '.imageRepository+"@"+.imageDigest' "$restored/release.json")
k create -f - <<EOF
apiVersion: v1
kind: Pod
metadata: {name: bind-b}
spec:
  automountServiceAccountToken: false
  restartPolicy: Never
  containers:
    - name: bind
      image: $old_image
      command: ["/bin/sh", "-c", "exit 0"]
      volumeMounts: [{name: data, mountPath: /var/lib/mwc}]
  volumes:
    - name: data
      persistentVolumeClaim: {claimName: control-b}
EOF
k wait --for=jsonpath='{.status.phase}'=Succeeded pod/bind-b --timeout=120s
k delete pod bind-b --wait
b=$(offline_path control-b)
[[ $a != "$b" ]]
contents=$(sudo find "$b" -mindepth 1 -print -quit)
[[ -z $contents ]]
sudo install -o 19000 -g 19000 -m 600 "$restored/$db" "$b/$db"
sudo cmp "$restored/$db" "$b/$db"

# Exercise the archived Secret bytes and values. Only the controller claim changes.
k delete secret drill-encryption drill-auth
k create -f "$restored/secrets.yaml" >/dev/null 2>&1
helm upgrade recovery "$restored/chart.tgz" -n "$ns" --reset-values \
  -f "$restored/values.yaml" --set-string sqlite.existingClaim=control-b >/dev/null
ready old control-b
witness restore
fingerprint "$a" | cmp "$lab/retained.sha256" -
echo "Restored predecessor on fresh control-b; upgraded control-a retained"
