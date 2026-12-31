#!/usr/bin/env bash
# Sourced by restricted_ssh_runtime.sh on its disposable hosted K3s only.
jump_pid=
quota_active=false
selector_held=false
jump_k() { cluster -n "$MWC_JUMP_HOST_NAMESPACE" "$@"; }

prepare_jump() {
  local gateway
  cluster -n kube-system rollout status deployment/coredns --timeout=90s
  gateway=$(ip -j -4 addr show dev cni0 | jq -er '.[0].addr_info[0].local')
  export MWC_INTERNAL_LISTEN_ADDRESS="$gateway:0" MWC_INTERNAL_SSH_VIA_JUMP=true
  export MWC_JUMP_HOST_NAMESPACE=mwc-jump-ci MWC_SSH_PUBLIC_HOST=127.0.0.1:22222
  docker save mwc-ssh-jump-ci:latest |
    sudo env K3S_DATA_DIR="$dir/data" "$k3s" ctr --namespace k8s.io images import -
  # The stock OpenSSH server needs its own namespace outside the Restricted workspace.
  cluster create namespace "$MWC_JUMP_HOST_NAMESPACE"
  ssh-keygen -q -t ed25519 -N '' -f "$dir/ssh_host_ed25519_key"
  MWC_SSH_JUMP_HOST_PUBLIC_KEY=$(<"$dir/ssh_host_ed25519_key.pub")
  export MWC_SSH_JUMP_HOST_PUBLIC_KEY
  jump_k create secret generic jump-host --from-file="$dir/ssh_host_ed25519_key" \
    --from-file="$dir/ssh_host_ed25519_key.pub"
  printf '%s' "$MWC_INTERNAL_AUTH_TOKEN" |
    jump_k create secret generic auth --from-file=internal-auth-token=/dev/stdin
}

start_jump() {
  local internal
  internal=$(jq -Rner 'first(inputs | fromjson? | .fields |
    select(.message == "internal authorization listener started") | .actual_address)' "$dir/mwc.log")
  render jump-host | sed "/name: MWC_CONTROL_PLANE_URL/{n;s|value: .*|value: http://$internal|;}" |
    jump_k create -f -
  jump_k rollout status "deployment/$controller-ssh-jump" --timeout=90s
  jump_k port-forward --address=127.0.0.1 "service/$controller-ssh-jump" 22222:22 > "$dir/jump-forward.log" 2>&1 &
  jump_pid=$!
  for _ in {1..40}; do
    if grep -q '^Forwarding from 127\.0\.0\.1:22222 ' "$dir/jump-forward.log"; then return; fi
    kill -0 "$jump_pid"
    sleep 0.25
  done
  return 1
}

pin_jump() {
  grep -Fx "  ProxyJump access+${prefix#w-}@$MWC_SSH_PUBLIC_HOST" "$dir/workspace-ssh-config" >/dev/null
  jq -e --arg key "$MWC_SSH_JUMP_HOST_PUBLIC_KEY" --arg host "$prefix.$ns.svc.cluster.local" '
    .jump_host_key.public_key == $key and .ssh_connection.hostname == $host and
    .ssh_connection.port == 2222' "$dir/state.json" >/dev/null
  cp "$dir/known_hosts" "$dir/jump-known-hosts"
  printf '[127.0.0.1]:22222 %s\n' "$MWC_SSH_JUMP_HOST_PUBLIC_KEY" >> "$dir/jump-known-hosts"
  # -F also applies to the ProxyJump subprocess. Keep the product Host block unchanged.
  printf 'Host 127.0.0.1\n  IdentityFile %s/jump-client\nHost %s\n  IdentityFile %s/client\n' \
    "$dir" "$alias" "$dir" >> "$dir/workspace-ssh-config"
  printf '%s\n' 'Host *' '  BatchMode yes' '  IdentitiesOnly yes' '  ConnectTimeout 5' \
    '  StrictHostKeyChecking yes' "  UserKnownHostsFile $dir/jump-known-hosts" \
    '  GlobalKnownHostsFile /dev/null' >> "$dir/workspace-ssh-config"
}

first_jump() {
  local result
  result=$(timeout 15 ssh -F "$dir/workspace-ssh-config" -T "$alias" 'printf jump-ok')
  test "$result" = jump-ok
  jq -nc --arg phase "$1" --argjson elapsed "$(($(now_ms) - api_ready_ms))" \
    '{phase:$phase,route:"proxyjump",attempts:1,ready_to_command_ms:$elapsed}'
}

workspace_service() {
  k get "service/$prefix" -o json | jq -ceS --arg id "$id" --arg installation "$installation" '
    select(.metadata.labels["workspace.memeloop.dev/workspace-id"] == $id and
           .metadata.labels["workspace.memeloop.dev/owner-installation"] == $installation) |
    {uid:.metadata.uid,ip:.spec.clusterIP,selector:.spec.selector}'
}

change_selector() {
  local patch
  patch=$(jq -nc --argjson before "$1" --argjson after "$2" '
    [{op:"test",path:"/metadata/uid",value:$before.uid},
     {op:"test",path:"/spec/selector",value:$before.selector},
     {op:"replace",path:"/spec/selector",value:$after.selector}]')
  k patch "service/$prefix" --type=json -p "$patch"
}

cleanup_jump() {
  if $selector_held; then change_selector "$held_service" "$service_before" || true; fi
  if $quota_active; then k delete quota/jump-publication --ignore-not-found || true; fi
  if [[ -n $jump_pid ]]; then kill "$jump_pid" 2>/dev/null || true; fi
}

block_pod_creation() {
  # Start reapplies the Service. Hold only Pod admission in this one-workspace
  # namespace until that apply has finished, even with a hot image and volume.
  k create quota jump-publication --hard=pods=0
  quota_active=true
  k wait quota/jump-publication --for=jsonpath='{.status.hard.pods}'=0 --timeout=30s
}

ready_pod() {
  k get "pod/$pod" -o json | jq -ce --arg old "$pod_before" '
    select(.metadata.uid != $old and .metadata.deletionTimestamp == null and
           any(.status.conditions[]; .type == "Ready" and .status == "True")) |
    {uid:.metadata.uid,ip:.status.podIP}'
}

slices() {
  k get endpointslices.discovery.k8s.io -l "kubernetes.io/service-name=$prefix" -o json
}

delay_publication() {
  local generation deadline=$((SECONDS + 10)) ready_ms existing
  generation=$(jq -er '.workspace.generation' "$dir/action.json")
  until jq -Rne --arg id "$id" --argjson g "$generation" '
    any(inputs | fromjson? | .fields;
        .workspace_id == $id and .generation == $g and .phase == "service" and .success)
    ' "$dir/mwc.log" >/dev/null; do
    if ((SECONDS >= deadline)); then echo 'Start did not apply the Service' >&2; return 1; fi
    sleep 0.25
  done
  k wait "statefulset/$prefix" --for=jsonpath='{.spec.replicas}'=1 --timeout=10s
  held_service=$(jq -cS '.selector["ci.mwc.invalid/hold"] = "true"' <<< "$service_before")
  change_selector "$service_before" "$held_service"
  selector_held=true
  existing=$(k get "pod/$pod" --ignore-not-found -o name)
  test -z "$existing"
  k delete quota/jump-publication
  quota_active=false
  k wait --for=create "pod/$pod" --timeout=15s
  k wait --for=condition=Ready "pod/$pod" --timeout=20s
  hot_pod=$(ready_pod)
  ready_ms=$(now_ms)
  # Span several publication retries. A full apply after the 60s checkpoint
  # would invalidate the experiment, even if the Service eventually works.
  while :; do
    test "$(ready_pod)" = "$hot_pod"
    test "$(workspace_service)" = "$held_service"
    slices | jq -e 'all(.items[]; (.endpoints | length) == 0)' >/dev/null
    api "workspaces/$id" | jq -e --argjson g "$generation" '
      .workspace.generation == $g and .workspace.state == "starting" and
      .ssh_connection == null and .ssh_host == null' >/dev/null
    if (($(now_ms) - ready_ms >= 20000)); then break; fi
    sleep 0.5
  done
  release_ms=$(now_ms)
  ((release_ms - intent_ms < 45000))
  change_selector "$held_service" "$service_before"
  selector_held=false
  printf '{"phase":"publication_hold","pod_ready_without_endpoint_ms":%d}\n' "$((release_ms - ready_ms))"
}

check_publication() {
  ((api_ready_ms - intent_ms < 60000))
  test "$(workspace_service)" = "$service_before"
  test "$(ready_pod)" = "$hot_pod"
  slices | jq -e --argjson pod "$hot_pod" '
    any(.items[]; .metadata.deletionTimestamp == null and
        any(.ports[]?; .port == 2222 and .protocol == "TCP") and
        any(.endpoints[]?; .targetRef.uid == $pod.uid and (.addresses | index($pod.ip)) != null and
            .conditions.ready == true and .conditions.terminating != true))' >/dev/null
  printf '{"phase":"publication_recovered","release_to_api_ready_ms":%d}\n' "$((api_ready_ms - release_ms))"
}
