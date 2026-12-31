#!/usr/bin/env bash
# Runs only in the opt-in, disposable GitHub-hosted K3s job.
set -Eeuo pipefail
test "${GITHUB_ACTIONS:-}" = true
test "${RUNNER_ENVIRONMENT:-}" = github-hosted
umask 077
dir=${1:?a dedicated runner directory is required}
image=ghcr.io/memeloop-online/memeloop-workspace-control-workspace-rust@sha256:bf8fe7a669283da38740f9e39b991aa95becafc5af72183b0d31c1a84c6091d6
unit=mwc-restricted-ssh-ci
installation=restricted-ci
k3s=$dir/k3s
kubeconfig=$dir/kubeconfig.yaml
fixture=$dir/regular-statefulset.json
helm=${2:?the verified Helm binary is required}
mkdir -p "$dir"
MWC_RESTRICTED_SSH_ROOT_FIXTURE="$fixture" MWC_RESTRICTED_SSH_IMAGE="$image" \
  cargo test --locked --all-features --test kubernetes_resources export_regular_root_fixture -- --exact

# Same verified public K3s release as the existing flannel acceptance.
curl -fsSL --retry 2 -o "$k3s" https://github.com/k3s-io/k3s/releases/download/v1.36.2%2Bk3s1/k3s
printf '%s  %s\n' 65a55ec56c24eab44383086166ec620a491952b7e23941a49ddca6e8a4c4b4de "$k3s" | sha256sum -c
chmod +x "$k3s"
ns=$(jq -er '.metadata.namespace' "$fixture")
pod=
forward_pid=
server_pid=
cluster() { sudo "$k3s" kubectl --kubeconfig "$kubeconfig" "$@"; }
k() { cluster --namespace "$ns" "$@"; }
source tests/jump_publication_runtime.sh
close_forward() {
  if [[ -n $forward_pid ]]; then
    kill "$forward_pid" 2>/dev/null || true
    wait "$forward_pid" 2>/dev/null || true
    forward_pid=
  fi
}
cleanup() {
  local code=$?
  close_forward
  cleanup_jump
  if [[ -n $server_pid ]]; then kill "$server_pid" 2>/dev/null || true; fi
  if ((code != 0)); then
    sudo journalctl -q -u "$unit" -n 45 --no-pager || true
    k get pods,pvc,events --request-timeout=5s || true
    if [[ -n $pod ]]; then k logs "$pod" --all-containers --request-timeout=5s || true; fi
    if [[ -f $dir/mwc.log ]]; then
      tail -n 60 "$dir/mwc.log" | jq -Rc 'fromjson? | .fields |
        {phase,success,error_kind,error_api_code,generation,state,elapsed_ms,wake_at,repair_at} |
        with_entries(select(.value != null)) | select(length > 0)'
    fi
  fi
  sudo systemctl stop "$unit" || true
}
trap cleanup EXIT
sudo systemd-run --unit="$unit" --property=Delegate=yes "$k3s" server \
  --data-dir="$dir/data" --write-kubeconfig="$kubeconfig" --node-name="$unit" \
  --disable=traefik,servicelb,metrics-server --prefer-bundled-bin
for _ in {1..60}; do
  if k get node "$unit" --request-timeout=2s >/dev/null 2>&1; then break; fi
  sleep 1
done
k wait --for=condition=Ready "node/$unit" --timeout=120s
k create namespace "$ns"
k label namespace "$ns" pod-security.kubernetes.io/enforce=restricted \
  pod-security.kubernetes.io/enforce-version=v1.36 \
  "workspace.memeloop.dev/owner-installation=$installation" \
  app.kubernetes.io/managed-by=memeloop-workspace-control
# Pod admission requires the default ServiceAccount even with token mounting disabled.
k wait --for=create serviceaccount/default --timeout=30s

# A StatefulSet dry-run alone does not exercise Pod Security enforcement.
# Complete a direct Pod render with the Home reference the StatefulSet
# controller normally adds, then check that the regular root profile is refused.
jq '. as $set | $set.spec.volumeClaimTemplates[0].metadata.name as $home | {
    apiVersion:"v1", kind:"Pod",
    metadata:($set.spec.template.metadata + {name:"regular-root-rejected",namespace:$set.metadata.namespace}),
    spec:($set.spec.template.spec |
          .volumes += [{name:$home,persistentVolumeClaim:{claimName:$home}}])
  }' "$fixture" > "$dir/root.json"
if k create --dry-run=server -f "$dir/root.json" > "$dir/root.log" 2>&1; then
  echo "ordinary root Pod was unexpectedly admitted" >&2
  exit 1
fi
if ! grep -E 'is forbidden: violates PodSecurity "restricted:v1\.36": .*runAsUser=0' "$dir/root.log"; then
  echo "Restricted Pod Security did not reject the ordinary Pod for running as root:" >&2
  cat "$dir/root.log" >&2
  exit 1
fi

# Install the chart's real controller identity and grants, without rewriting rules.
controller="mwc-$installation"
render() {
  "$helm" template "$installation" deploy/helm/memeloop-workspace-control \
    --namespace "$ns" --show-only "templates/$1.yaml" \
    --set "installationId=$installation,secrets.encryptionSecretName=enc,secrets.internalAuthSecretName=auth" \
    --set 'serviceAccount.rbacScope=namespace,workspace.clusterAccess=false' \
    --set 'workspace.storageClassName=local-path,workspace.scratchStorageClassName=local-path' \
    --set 'workspace.ttydImage=unused.invalid/ttyd:ci,jumpHost.hostKeySecretName=jump-host,jumpHost.replicas=1' \
    --set 'jumpHost.image.repository=mwc-ssh-jump-ci,jumpHost.image.tag=latest,jumpHost.image.pullPolicy=Never'
}
render serviceaccount-rbac | k create -f -
k create token "$controller" --duration=20m > "$dir/controller.token"
k config view --raw --minify --flatten -o json |
  jq --arg ns "$ns" --rawfile token "$dir/controller.token" '
    .contexts[0].context |= (.user = "controller" | .namespace = $ns) |
    .users = [{name:"controller",user:{token:($token | rtrimstr("\n"))}}]
  ' > "$dir/controller.kubeconfig"
rm "$dir/controller.token"

as_controller() { sudo "$k3s" kubectl --kubeconfig "$dir/controller.kubeconfig" "$@"; }
as_controller get "namespace/$ns" -o name
as_controller get storageclass/local-path -o name
as_controller get endpointslices.discovery.k8s.io -o name
for check in 'get clusterrolebindings' 'create clusterrolebindings' 'bind clusterrole/cluster-admin' \
  "patch namespace/$ns" 'get namespace/default' 'get storageclass/unrelated' \
  'get secret/unrelated -n default' 'patch statefulsets.apps -n default' \
  'create serviceaccounts' 'list secrets' 'patch pods --subresource=resize'; do
  read -r -a access <<< "$check"
  if as_controller auth can-i "${access[@]}" > "$dir/auth.result"; then
    echo "unexpected controller permission: $check" >&2
    exit 1
  fi
  grep -Eq '^no( - .+)?$' "$dir/auth.result"
done

export MWC_INSTALLATION_ID=$installation MWC_INSTANCE_ID=$installation
export MWC_DATABASE_URL="sqlite://$dir/control-plane.sqlite?mode=rwc"
export MWC_LISTEN_ADDRESS=127.0.0.1:0
export KUBECONFIG="$dir/controller.kubeconfig"
export MWC_KUBERNETES_ENABLED=true MWC_WORKSPACE_CLUSTER_ACCESS=false
export MWC_TTYD_IMAGE=unused.invalid/ttyd:ci
export MWC_STORAGE_CLASS_NAME=local-path MWC_SCRATCH_STORAGE_CLASS_NAME=local-path
MWC_ENCRYPTION_KEY=$(openssl rand -base64 32)
MWC_INTERNAL_AUTH_TOKEN=$(openssl rand -hex 32)
prepare_jump
export MWC_ENCRYPTION_KEY MWC_INTERNAL_AUTH_TOKEN
api_token=$(openssl rand -hex 32)
printf 'Authorization: Bearer %s\n' "$api_token" > "$dir/api.header"
binary=target/debug/memeloop-workspace-control
MWC_ADMIN_TOKEN="$api_token" "$binary" admin create-user \
  --display-name 'Restricted CI setup' --system-admin > "$dir/mwc.log" 2>&1
unset api_token
RUST_LOG=info "$binary" > "$dir/mwc.log" 2>&1 &
server_pid=$!
unset MWC_ENCRYPTION_KEY MWC_INTERNAL_AUTH_TOKEN
# Read this process's bound listener so a previous CI service cannot satisfy readiness.
address=
for _ in {1..60}; do
  kill -0 "$server_pid"
  address=$(jq -Rr 'fromjson? | .fields | select(.message == "control plane listening") | .address' "$dir/mwc.log")
  if [[ -n $address ]]; then break; fi
  sleep 0.5
done
base="http://${address:?MWC did not report its bound listener}"
curl --fail --silent --show-error --max-time 2 "$base/readyz" >/dev/null
start_jump

api() {
  local path=$1 status
  shift
  curl --fail --silent --show-error --max-time 10 -H "@$dir/api.header" \
    -H 'Content-Type: application/json' "$base/api/v1/$path" "$@" || {
    status=$?
    printf 'MWC API request failed: /api/v1/%s\n' "$path" >&2
    return "$status"
  }
}
owner=$(api me | jq -er '.user_id')
org=$(api organizations -H 'Idempotency-Key: restricted-ci-org' --data \
  "$(jq -nc --arg owner "$owner" '{name:"Restricted CI",owner_user_id:$owner}')" | jq -er '.id')
api admin/images -X PUT -H 'Idempotency-Key: restricted-ci-image' --data \
  "$(jq -nc --arg image "$image" '{image:$image}')" >/dev/null
template=$(api templates -H 'Idempotency-Key: restricted-ci-template' --data \
  "$(jq -nc --arg image "$image" '{yaml:({apiVersion:"workspace.memeloop.dev/v1",kind:"WorkspaceTemplate",
    metadata:{name:"Restricted Rust CI"},spec:{image:$image,access_mode:"internal",
      restricted_ssh:true,workspace_user:"workspace",workspace_home:"/workspace",
      resources:{cpu_millis:2000,memory_mib:4096,gpu_count:0,disk_gib:20},
      pod_requests:{cpu_millis:1000,memory_mib:1024},
      storage_policy:{temporary_storage_gib:10}}} | tojson)}')" | jq -er '.id')
for key in client wrong jump-client; do
  ssh-keygen -q -t ed25519 -N '' -f "$dir/$key"
done
# The jump authenticates a user key; only the original inline key goes into the workspace.
jq -n --rawfile key "$dir/jump-client.pub" '
  {key:"ci-jump",kind:"ssh_public_key",target:"/workspace/.ssh/authorized_keys",
   value:{encoding:"utf8",value:$key},sensitive:false,locked:false,version:1}' |
  api "injections/user/$owner/ci-jump" -X PUT -H 'Idempotency-Key: restricted-ci-jump' --data-binary @- >/dev/null
jq -n --arg org "$org" --arg owner "$owner" --arg template "$template" --rawfile key "$dir/client.pub" '
  {organization_id:$org,owner_id:$owner,template_id:$template,name:"restricted-ssh-ci",
   temporary_storage_gib:10,user_injection_refs:[],
   inline_workspace_injections:[{key:"ci-ssh-key",kind:"ssh_public_key",
     target:"/workspace/.ssh/authorized_keys",value:{encoding:"utf8",value:$key},
     sensitive:false,locked:false,version:1}]}
' > "$dir/create.json"

# Durations use a monotonic clock; Kubernetes timestamps are separate UTC observations.
now_ms() { python3 -c 'from time import monotonic_ns; print(monotonic_ns() // 1000000)'; }
request_at=$(date -u +%FT%T.%3NZ)
intent_ms=$(now_ms)
status=$(api workspaces -H 'Idempotency-Key: restricted-ci-create' --data-binary "@$dir/create.json" \
  -o "$dir/accepted.json" -w '%{http_code}')
ack_ms=$(now_ms)
test "$status" = 201
# The explicit 20 + 10 request must create one 30 GiB disk.
jq -e '.workspace | .resources.disk_gib == 30 and .storage_policy.temporary_storage_gib == 0' \
  "$dir/accepted.json" >/dev/null
id=$(jq -er '.workspace.id' "$dir/accepted.json")
prefix="w-$(jq -er '.workspace.short_id' "$dir/accepted.json")"
pod=$prefix-0
home_claim=workspace-data-$pod
tmp_claim=$prefix-scratch

await_state() {
  local state=$1 deadline=$((SECONDS + ${2:-180}))
  while ((SECONDS < deadline)); do
    api "workspaces/$id" > "$dir/state.json"
    if jq -e --arg state "$state" '.workspace.state == $state' "$dir/state.json" >/dev/null; then return; fi
    if jq -e '.workspace.state == "failed"' "$dir/state.json" >/dev/null; then break; fi
    sleep 0.5
  done
  jq -c '.workspace | {id,state,generation}' "$dir/state.json" >&2
  return 1
}

open_forward() {
  k port-forward --address=127.0.0.1 "pod/$pod" ":$remote_port" > "$dir/forward.log" 2>&1 &
  forward_pid=$!
  for _ in {1..40}; do
    port=$(sed -En "s/^Forwarding from 127\.0\.0\.1:([0-9]+) -> $remote_port$/\1/p" "$dir/forward.log")
    if [[ -n $port ]]; then return; fi
    sleep 0.25
  done
  cat "$dir/forward.log" >&2
  return 1
}

await_state ready
api_ready_ms=$(now_ms)
jq -er '.ssh_connection.known_hosts_entry' "$dir/state.json" > "$dir/known_hosts"
alias=$(jq -er '.ssh_connection.alias' "$dir/state.json")
jq -er '.ssh_connection.config' "$dir/state.json" > "$dir/workspace-ssh-config"
ssh -G -T -F "$dir/workspace-ssh-config" "$alias" | grep -Fx "hostkeyalias $alias" > /dev/null
pin_jump
first_jump create
service_before=$(workspace_service)
login="$(jq -er '.ssh_connection.user' "$dir/state.json")@127.0.0.1"
remote_port=$(jq -er '.ssh_connection.port | numbers' "$dir/state.json")
printf '%s %s\n' "$alias" "$(cat "$dir/wrong.pub")" > "$dir/wrong_hosts"
strict() {
  local key=$1 known=$2
  shift 2
  timeout 15 ssh -F /dev/null -o BatchMode=yes -o ConnectTimeout=3 -o IdentitiesOnly=yes \
    -o StrictHostKeyChecking=yes -o "UserKnownHostsFile=$dir/$known" -o GlobalKnownHostsFile=/dev/null \
    -o "HostKeyAlias=$alias" -i "$dir/$key" -p "$port" "$@"
}

observe_connection() {
  local phase=$1 forward_ready_ms ssh_ms deadline=$((SECONDS + 25))
  open_forward
  forward_ready_ms=$(now_ms)
  until strict client known_hosts "$login" true > "$dir/probe.log" 2>&1; do
    if ((SECONDS >= deadline)); then cat "$dir/probe.log" >&2; return 1; fi
    sleep 0.5
  done
  ssh_ms=$(now_ms)
  k get "pod/$pod" -o json | jq -ce \
    --arg phase "$phase" --arg request_at "$request_at" --argjson intent "$intent_ms" --argjson ack "$ack_ms" \
    --argjson ready "$api_ready_ms" --argjson forward "$forward_ready_ms" --argjson ssh "$ssh_ms" '
      {phase:$phase,storage_class:"local-path",request_at:$request_at,
       elapsed_ms:{api_ack:($ack-$intent),api_ready_observed:($ready-$intent),
                   forward_ready_observed:($forward-$intent),strict_ssh_observed:($ssh-$intent)},
       pod_created_at:.metadata.creationTimestamp,
       pod_conditions:[.status.conditions[] | select(.status == "True") | {type,lastTransitionTime}],
       init_finished_at:[.status.initContainerStatuses[]? | {name,finishedAt:.state.terminated.finishedAt}],
       container_started_at:[.status.containerStatuses[] | {name,startedAt:.state.running.startedAt}]}
    '
}

claim_identity() {
  k get "pvc/$1" -o json | jq -ce '
    select(.status.phase == "Bound" and .spec.storageClassName == "local-path" and
      .spec.resources.requests.storage == "30Gi") |
    [.metadata.uid, .spec.volumeName] | select(all(type == "string" and length > 0))
  '
}

check_shared_mounts() {
  local scratch
  scratch=$(k get "pvc/$tmp_claim" --ignore-not-found -o name)
  test -z "$scratch"
  k get "pod/$pod" -o json | jq -e --arg home "$home_claim" --argjson socket "$1" '
    [.spec.volumes[] | select(.persistentVolumeClaim)] as $claims |
    (.spec.containers[] | select(.name == "workspace") | .volumeMounts) as $mounts |
    def shared($path; $sub):
      any($mounts[]; .mountPath == $path and .name == $claims[0].name and .subPath == $sub);
    ($claims | length) == 1 and $claims[0].persistentVolumeClaim.claimName == $home and
    shared("/workspace"; "home") and shared("/tmp"; "temporary/tmp") and
    shared("/run/lock"; "temporary/run-lock") and
    (any($mounts[]; .mountPath == "/tmp/codex-daemon-1000") == $socket)
  ' >/dev/null
}

record_storage() {
  local phase=$1 claim=$2 pv=$3 created_at bound_at
  created_at=$(k get "pvc/$claim" -o jsonpath='{.metadata.creationTimestamp}')
  bound_at=$(k get "pv/$pv" -o jsonpath='{.status.lastPhaseTransitionTime}')
  jq -nc --arg phase "$phase" --arg claim "$claim" --arg created "$created_at" --arg bound "$bound_at" \
    '{phase:$phase,claim:$claim,pvc_created_at:$created,pv_bound_at:($bound | select(length > 0) // null)}'
}

observe_connection create
home_before=$(claim_identity "$home_claim")
home_pv=$(jq -r '.[1]' <<< "$home_before")
record_storage create "$home_claim" "$home_pv"
check_shared_mounts false
pod_before=$(k get "pod/$pod" -o jsonpath='{.metadata.uid}')
# The variables in this command belong to the remote workspace.
# shellcheck disable=SC2016
strict client known_hosts -T -- "$login" '
  set -eu
  test "$(id -u)" = 1000
  test "$PWD" = /workspace
  rustc --version
  grep -Eq "^CapEff:[[:space:]]*0+$" /proc/self/status
  test ! -e /etc/ssh/platform/ssh_host_ed25519_key
  test ! -e /run/mwc-ssh/workspace_client
  test ! -e /var/run/secrets/kubernetes.io/serviceaccount/token
  printf temporary-data > "$TMPDIR/tmp-write"
  grep -Eq "^[^ ]+ [^ ]+ [^ ]+ [^ ]+ /run/lock " /proc/self/mountinfo
  printf temporary-lock > /run/lock/mwc-ci-write
  test "$(cat /run/lock/mwc-ci-write)" = temporary-lock
  if [ "$(readlink -f /var/lock)" = /run/lock ]; then
    test "$(cat /var/lock/mwc-ci-write)" = temporary-lock
  fi
  printf persistent-home > "$HOME/home-write"
  mkdir -p "$HOME/.local/bin"
  printf "#!/bin/sh\nprintf leading-dash-ok\n" > "$HOME/.local/bin/-mwc-leading"
  chmod +x "$HOME/.local/bin/-mwc-leading"
'
test "$(strict client known_hosts -T -- "$login" -mwc-leading)" = leading-dash-ok
strict client known_hosts -tt "$login" 'test -t 0 && test -t 1'
if strict wrong known_hosts "$login" true > "$dir/wrong-user.log" 2>&1; then exit 1; fi
grep -q 'Permission denied' "$dir/wrong-user.log"
if strict client wrong_hosts "$login" true > "$dir/wrong-host.log" 2>&1; then exit 1; fi
grep -q 'Host key verification failed' "$dir/wrong-host.log"

action() {
  local status
  status=$(api "workspaces/$id/actions/$1" -X POST -H "Idempotency-Key: restricted-ci-$1" \
    -o "$dir/action.json" -w '%{http_code}')
  test "$status" = 202
}

observe_stop() {
  local phase=$1 elapsed=null
  shift
  if k wait "$@" --timeout=180s > "$dir/$phase.log" 2>&1; then
    elapsed=$(($(now_ms) - stop_ms))
  fi
  jq -nc --arg phase "$phase" --argjson elapsed "$elapsed" '{($phase):$elapsed}'
}

close_forward
stop_ms=$(now_ms)
observe_stop desired_zero --for=jsonpath='{.spec.replicas}'=0 "statefulset/$prefix" > "$dir/stop-scale.json" &
scale_observer=$!
observe_stop pod_removed --for=delete "pod/$pod" > "$dir/stop-pod.json" &
pod_observer=$!
action stop
stop_ack_ms=$(now_ms)
await_state stopped
stopped_ms=$(now_ms)
wait "$scale_observer" "$pod_observer"
stop_timing=$(jq -sc --argjson ack "$((stop_ack_ms - stop_ms))" --argjson stopped "$((stopped_ms - stop_ms))" \
  '{phase:"stop",elapsed_ms:({api_ack:$ack,api_stopped_observed:$stopped} + add)}' \
  "$dir/stop-scale.json" "$dir/stop-pod.json")
printf '%s\n' "$stop_timing"
jq -e '.elapsed_ms | (.pod_removed | type == "number") and
  (.api_stopped_observed - .pod_removed < 15000)' <<< "$stop_timing" >/dev/null
remaining=$(k get "pod/$pod" "pvc/$tmp_claim" --ignore-not-found -o name)
test -z "$remaining"
test "$(claim_identity "$home_claim")" = "$home_before"

generation=$(jq -er '.workspace.generation' "$dir/state.json")
api "workspaces/$id/image" -X PUT -H 'Idempotency-Key: restricted-ci-codex-socket' --data \
  "$(jq -nc --arg image "$image" --argjson generation "$generation" \
    '{image:$image,expected_generation:$generation,codex_daemon_uid:1000}')" \
  | jq -e '.workspace.state == "stopped" and .workspace.codex_daemon_uid == 1000' >/dev/null
test -z "$(k get "pod/$pod" "pvc/$tmp_claim" --ignore-not-found -o name)"

block_pod_creation
request_at=$(date -u +%FT%T.%3NZ)
intent_ms=$(now_ms)
action start
ack_ms=$(now_ms)
delay_publication
await_state ready 15
api_ready_ms=$(now_ms)
first_jump start
check_publication
jq -er '.ssh_connection.known_hosts_entry' "$dir/state.json" | cmp "$dir/known_hosts" -
observe_connection start
pod_after=$(k get "pod/$pod" -o jsonpath='{.metadata.uid}')
test "$pod_after" != "$pod_before"
test "$(claim_identity "$home_claim")" = "$home_before"
check_shared_mounts true
record_storage start "$home_claim" "$home_pv"
# shellcheck disable=SC2016
strict client known_hosts -T -- "$login" '
  set -eu
  test "$(cat "$HOME/home-write")" = persistent-home
  test "$(cat "$TMPDIR/tmp-write")" = temporary-data
  test "$(cat /run/lock/mwc-ci-write)" = temporary-lock
  socket_dir=/tmp/codex-daemon-$(id -u)
  socket_permissions=$(stat -c %u:%a "$socket_dir")
  socket_device=$(stat -c %d "$socket_dir")
  tmp_device=$(stat -c %d /tmp)
  printf "Restricted Codex socket uid:mode=%s devices socket=%s tmp=%s\n" "$socket_permissions" "$socket_device" "$tmp_device"
  test "$socket_permissions" = 1000:700
  test "$socket_device" != "$tmp_device"
  touch "$socket_dir/mwc-ci-write"
'
echo 'Restricted API lifecycle retained the shared disk, its separate data directories and the SSH pin.'
