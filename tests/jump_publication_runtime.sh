#!/usr/bin/env bash
# Sourced by restricted_ssh_runtime.sh on its disposable hosted K3s only.
jump_pid=
quota_active=false
selector_held=false
gap_pid=

forward_jump() {
  jump_k port-forward --address=127.0.0.1 "service/$controller-ssh-jump" 22222:22 > "$dir/jump-forward.log" 2>&1 &
  jump_pid=$!
  for _ in {1..40}; do
    if grep -q '^Forwarding from 127\.0\.0\.1:22222 ' "$dir/jump-forward.log"; then return; fi
    kill -0 "$jump_pid"
    sleep 0.25
  done
  return 1
}

run_jump() {
  LC_ALL=C timeout 15 ssh "$@" -F "$dir/workspace-ssh-config" -T "$alias" 'printf jump-ok'
}

first_jump() {
  local result
  result=$(run_jump)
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
  if [[ -n $gap_pid ]]; then gap_nft "$gap_pid" delete table ip mwc_ci_gap || true; fi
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

# Use the runner's tools, not extra capabilities or binaries in the jump image.
# Check the namespace *after* entry so even a stale PID cannot target the host.
gap_nft() {
  # shellcheck disable=SC2016 # Expand the arguments in the namespace's shell.
  sudo nsenter --target "$1" --net -- sh -ec '
    test ! /proc/self/ns/net -ef /proc/1/ns/net
    exec nft "$@"
  ' sh "${@:2}"
}

jump_forward_gap() {
  local expected=$1 cid pid ip result status=0 hits began ended hold_ms=400
  cid=$(jump_k get pods -l "app.kubernetes.io/instance=$controller,app.kubernetes.io/name=mwc-ssh-jump" -o json |
    jq -er --arg node "$unit" '.items | select(length == 1) | .[0] |
      select(.spec.nodeName == $node and .spec.hostNetwork != true) |
      .status.containerStatuses[] | select(.name == "openssh" and .ready) |
      .containerID | capture("^containerd://(?<id>[0-9a-f]{64})$").id')
  pid=$(sudo env K3S_DATA_DIR="$dir/data" "$k3s" ctr --namespace k8s.io tasks list |
    awk -v id="$cid" '$1 == id && $3 == "RUNNING" {print $2}')
  [[ $pid =~ ^[1-9][0-9]*$ ]]
  ip=$(jq -er '.ip | select(test("^[0-9.]+$"))' <<< "$service_before")

  # Arm once for the first SYN, not for a wall-clock interval during SSH auth.
  # The token cannot refill within run_jump's 15s deadline. Subsequent attempts
  # see the same refusal until the element expires, without a Service patch.
  gap_nft "$pid" -f - <<EOF
create table ip mwc_ci_gap
add set ip mwc_ci_gap blocked { type ipv4_addr; flags dynamic; timeout ${hold_ms}ms; size 1; }
add chain ip mwc_ci_gap jump_output { type filter hook output priority filter; policy accept; }
add rule ip mwc_ci_gap jump_output ip daddr $ip tcp dport 2222 tcp flags & (syn | ack) == syn limit rate 1/minute burst 1 packets add @blocked { ip daddr }
add rule ip mwc_ci_gap jump_output ip daddr @blocked tcp dport 2222 tcp flags & (syn | ack) == syn counter reject with tcp reset
EOF
  gap_pid=$pid
  began=$(now_ms)
  result=$(run_jump -v 2>"$dir/jump-gap.log") || status=$?
  ended=$(now_ms)
  hits=$(gap_nft "$pid" -j list chain ip mwc_ci_gap jump_output |
    jq -er '.nftables[].rule.expr[]? | .counter.packets // empty')
  gap_nft "$pid" delete table ip mwc_ci_gap
  gap_pid=
  printf '{"phase":"jump_forward_gap","attempts":1,"configured_gap_ms":%d,"rejected_syns":%d,"ssh_exit":%d,"ssh_ms":%d}\n' \
    "$hold_ms" "$hits" "$status" "$((ended - began))"
  ((hits > 0))
  if [[ $expected == refused ]]; then
    [[ $status == 255 && -z $result ]]
    grep -Fq 'Authenticated to 127.0.0.1 ' "$dir/jump-gap.log"
    grep -Fq 'open failed: connect failed: Connection refused' "$dir/jump-gap.log"
  else
    [[ $expected == recovered && $status == 0 && $result == jump-ok ]]
  fi
}
