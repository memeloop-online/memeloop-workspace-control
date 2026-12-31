#!/usr/bin/env bash
# Sourced by the disposable hosted startup fixture.
# shellcheck disable=SC2154 # Fixture globals are defined by startup.sh.

startup_node_logging() {
  # As in tests/topolvm-node/measure-queue.sh, enable NodePublishVolume
  # timestamps on the disposable driver before any samples are launched.
  local patch
  patch=$(k -n topolvm-system get daemonset/topolvm-node -o json |
    jq -ce --arg image "${1:-}" '.spec.template.spec.containers[] | select(.name=="topolvm-node") |
      {name,args:((.args//[])+["--zap-log-level=debug"])} +
      (if $image=="" then {} else {image:$image,imagePullPolicy:"Never"} end) |
      {spec:{template:{spec:{containers:[.]}}}}') || return 1
  k -n topolvm-system patch daemonset/topolvm-node --type=strategic -p "$patch" || return 1
  kubectl -n topolvm-system rollout status daemonset/topolvm-node --timeout=180s
}

startup_publish_driver() {
  local diagnostic=localhost/mwc-topolvm-node:publish-phases version
  if [[ ${MWC_CI_STARTUP_K3S:-false} == true ]]; then
    docker save "$diagnostic" | sudo env K3S_DATA_DIR="$lab/k3s-data" "$lab/k3s" ctr -n k8s.io images import -
  else
    "$lab/kind" load docker-image "$diagnostic" --name move
  fi
  startup_node_logging "$diagnostic"
  version=$(kubectl -n topolvm-system exec daemonset/topolvm-node -c topolvm-node -- /topolvm-node --version)
  test "$version" = 'topolvm-node version 0.41.1-mwc-publish-phases'
  jq -nc --arg image "$diagnostic" --arg version "$version" \
    '{event:"publish_driver",image:$image,version:$version,clock:"monotonic",unit:"us"}' >> "$evidence/profile.jsonl"
}

startup_psi_totals() {
  local resource mode _ total
  for resource in cpu io memory; do
    [[ -r /proc/pressure/$resource ]] || continue
    while read -r mode _ _ _ total; do
      if [[ $mode == some || $mode == full ]]; then
        printf '%s %s %s\n' "$resource" "$mode" "${total#total=}"
      fi
    done < "/proc/pressure/$resource"
  done | jq -Rsc 'reduce (split("\n")[] | select(length>0) | split(" ")) as $r
    ({}; .[$r[0]][$r[1]] = ($r[2]|tonumber))'
}

startup_node_phase_begin() {
  startup_node_started_ms=$(now_ms) || return 1
  startup_node_started_wall=$EPOCHREALTIME
  startup_node_psi_before=$(startup_psi_totals)
}

startup_node_phase_end() {
  startup_node_finished_ms=$(now_ms)
  startup_node_finished_wall=$EPOCHREALTIME
  startup_node_psi_after=$(startup_psi_totals) || startup_node_psi_after='{}'
}

startup_node_phase_finish() {
  local wave=$1 count=$2 report="$evidence/node-phases-$1.jsonl" since wave_json
  local i claim_rows pv_names volumes driver pods fixture_node pod events coverage
  local -a rows=() names=()
  if [[ $wave == 16 ]]; then report="$evidence/node-phases.jsonl"; fi
  wave_json=$(jq -nc --arg wave "$wave" 'try ($wave|tonumber) catch $wave') || return 1
  [[ -n ${startup_node_psi_before:-} ]] || return 1
  jq -nc --argjson wave "$wave_json" --argjson before "$startup_node_psi_before" --argjson after "$startup_node_psi_after" \
    --argjson start_ms "$startup_node_started_ms" --argjson end_ms "$startup_node_finished_ms" \
    --argjson start_wall "$startup_node_started_wall" --argjson end_wall "$startup_node_finished_wall" '
    {event:"runner_psi",wave:$wave,scope:"runner_vm",start_monotonic_ms:$start_ms,end_monotonic_ms:$end_ms,
      duration_ms:($end_ms-$start_ms),start_wall_epoch_s:$start_wall,end_wall_epoch_s:$end_wall,
      before_total_us:$before,after_total_us:$after,delta_us:(reduce ($after|keys[]) as $resource ({};
        reduce ($after[$resource]|keys[]) as $mode (.;
          if $before[$resource][$mode]!=null and $after[$resource][$mode]>=$before[$resource][$mode]
          then .[$resource][$mode] = ($after[$resource][$mode]-$before[$resource][$mode]) else . end)))}
  ' >> "$report" || return 1

  for ((i=1; i<=count; i++)); do
    if [[ -s $evidence/$wave-$i.jsonl ]]; then rows+=("$evidence/$wave-$i.jsonl"); fi
  done
  ((${#rows[@]})) || return 1
  claim_rows=$(jq -nc '[inputs|select(.phase=="observed_objects")|
    (input_filename|capture("-(?<sample>[0-9]+)\\.jsonl$").sample|tonumber) as $sample |
    .details as $view | $view.claims[] |
    select(.role=="home" and .pv!=null and .uid!=null and $view.pod.uid!=null and $view.pod.node!=null) |
    {sample:$sample,role,pv,claim_uid:.uid,pod_uid:$view.pod.uid,node:$view.pod.node}]' "${rows[@]}") || return 1
  pv_names=$(jq -er 'map(.pv)|unique[]' <<< "$claim_rows") || return 1
  mapfile -t names <<< "$pv_names"
  # Only request this wave's known PVs and join with the exact claim UID.
  volumes=$(k get pv "${names[@]}" --ignore-not-found -o json 2>/dev/null |
    jq -ce --argjson claims "$claim_rows" '
    [(.items // [.])[] | select(.spec.csi.driver=="topolvm.io" and .spec.csi.volumeHandle!=null) |
      . as $pv | $claims[] | select(.pv==$pv.metadata.name and .claim_uid==$pv.spec.claimRef.uid) |
      . + {handle:$pv.spec.csi.volumeHandle}]
  ') || return 1
  driver=$(k -n topolvm-system get daemonset/topolvm-node -o jsonpath='{.metadata.uid}' 2>/dev/null) || return 1
  pods=$(k -n topolvm-system get pods --field-selector=status.phase=Running -o json 2>/dev/null) || return 1
  since=$(date -u -d "@$startup_node_started_wall" '+%Y-%m-%dT%H:%M:%S.%NZ') || return 1
  for fixture_node in "${nodes[@]}"; do
    if ! pod=$(jq -er --arg node "$fixture_node" --arg owner "$driver" '
      [.items[] | select(.spec.nodeName==$node and .metadata.deletionTimestamp==null and
        any(.metadata.ownerReferences[]?; .controller==true and .uid==$owner) and
        any(.status.containerStatuses[]?; .name=="topolvm-node" and .ready)) | .metadata.name] |
      select(length==1)|.[0]
    ' <<< "$pods") || ! events=$(k -n topolvm-system logs "$pod" -c topolvm-node --timestamps \
      --since-time="$since" --limit-bytes=4000000 2>/dev/null |
      jq -Rc --argjson wave "$wave_json" --arg node "$fixture_node" --argjson volumes "$volumes" \
        --argjson diagnostic "${MWC_CI_PUBLISH_PHASES:-false}" -f tests/online-workspace-move/startup-node-events.jq); then
      jq -nc --argjson wave "$wave_json" --arg node "$fixture_node" '{event:"node_log_unavailable",wave:$wave,node:$node}' >> "$report" || return 1
    elif [[ -n $events ]]; then
      printf '%s\n' "$events" >> "$report" || return 1
    fi
  done
  coverage=$(jq -sc --argjson wave "$wave_json" --argjson count "$count" '
    def order_key: capture("^(?<second>.*:[0-9]{2})(?:\\.(?<fraction>[0-9]+))?Z$") |
      .second+"."+(((.fraction//"")+"000000000")[:9]);
    [map(select(.event=="storage_phase" and (.phase|startswith("node_publish_")))) |
      group_by([.sample,.role,.node])[] |
      (map(select(.phase=="node_publish_started")|.at|order_key)) as $start |
      (map(select(.phase=="node_publish_succeeded")|.at|order_key)) as $end |
      select(($start|length)==1 and ($end|length)==1 and $start[0] <= $end[0])] as $complete |
    {event:"node_publish_coverage",wave:$wave,expected_volumes:$count,complete_volumes:($complete|length)}
  ' "$report") || return 1
  printf '%s\n' "$coverage" >> "$report"
}
