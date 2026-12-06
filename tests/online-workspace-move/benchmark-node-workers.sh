#!/usr/bin/env bash
# Optional hooks for the same GitHub-hosted kind installation used by startup.sh.
worker_repo=memeloop-online/memeloop-workspace-control
worker_source=cbd6a413c0dcc69954dcfb6a9bf121a6281183de
worker_image="ghcr.io/$worker_repo-topolvm-node@sha256:eb40854f6e3867059d0e51e34a8f5d1692b7d19f531a8cc20d4289214150ef71"
worker_arms=(1a 2a 2b 1b)
worker_workload=daemonset/topolvm-node

if [[ ${BASH_SOURCE[0]} == "$0" ]]; then
  set -euo pipefail
  test "${GITHUB_ACTIONS:-}" = true
  test "${RUNNER_ENVIRONMENT:-}" = github-hosted
  gh attestation verify "oci://$worker_image" --repo "$worker_repo" \
    --signer-workflow "$worker_repo/.github/workflows/topolvm-volume-queues.yml" \
    --source-ref refs/heads/main --source-digest "$worker_source"
  exit
fi

worker_k() { k -n topolvm-system "$@"; }

worker_pod_state() {
  local node_name=$1 workers=${2:-}
  worker_k get pods -l "$worker_selector" --field-selector "spec.nodeName=$node_name,status.phase=Running" -o json |
    jq -ce --arg image "$worker_image" --arg owner "$worker_owner" --arg workers "$workers" '
      [.items[] | select(.metadata.deletionTimestamp==null and any(.metadata.ownerReferences[]?; .uid==$owner))
        | select($workers=="" or any(.spec.containers[]; .name=="topolvm-node" and .image==$image and
            (.args|index("--logical-volume-workers="+$workers))!=null))
        | {pod:.metadata.name,uid:.metadata.uid,
            container:(.status.containerStatuses[]|select(.name=="topolvm-node" and .ready)|{id:.containerID,image_id:.imageID})}]
      | select(length==1)|.[0]
    '
}

worker_switch() {
  local arm=$1 workers=${1:0:1} patch previous previous_pod version cri deadline
  if [[ $(worker_pod_state move-worker2) != "$worker_peer" ]]; then not_started "peer_node_changed_before_arm_$arm"; return 1; fi
  previous=$(worker_pod_state "$worker_node")
  previous_pod=$(jq -er '.pod' <<< "$previous")
  patch=$(jq -nc --arg image "$worker_image" --argjson args "$worker_args" --arg workers "$workers" '
    {spec:{updateStrategy:{type:"OnDelete",rollingUpdate:null},template:{spec:{containers:[{name:"topolvm-node",image:$image,
      args:($args+["--zap-log-level=debug","--logical-volume-workers="+$workers])}]}}}}
  ')
  worker_k patch "$worker_workload" --type=strategic -p "$patch"
  worker_k delete "pod/$previous_pod" --wait=false
  deadline=$((SECONDS + 180))
  until worker_state=$(worker_pod_state "$worker_node" "$workers") && [[ $(jq -er '.uid' <<< "$worker_state") != "$(jq -er '.uid' <<< "$previous")" ]]; do
    if ((SECONDS >= deadline)); then not_started "node_worker_rotation_timeout_$arm"; return 1; fi
    sleep 1
  done
  if [[ $(worker_pod_state move-worker2) != "$worker_peer" ]]; then not_started "peer_node_changed_during_rotation_$arm"; return 1; fi
  worker_pod=$(jq -er '.pod' <<< "$worker_state")
  version=$(worker_k exec "$worker_pod" -c topolvm-node -- /topolvm-node --version)
  [[ $version == 'topolvm-node version 0.41.1-mwc-volume-workers' ]]
  cri=$(docker exec "$worker_node" crictl inspecti "$worker_image")
  jq -ne --argjson pod "$worker_state" --argjson cri "$cri" --arg image "$worker_image" '
    ($pod.container.image_id|split("@")[-1]|split("://")[-1]) as $actual |
    ($cri.status.repoDigests|index($image))!=null and ($actual==($image|split("@")[-1]) or $actual==$cri.status.id)
  ' >/dev/null
  jq -nc --arg arm "$arm" --argjson workers "$workers" --arg image "$worker_image" \
    --arg version "$version" --argjson pod "$worker_state" \
    '{event:"worker_arm",arm:$arm,workers:$workers,image:$image,version:$version,pod_uid:$pod.uid,peer_unchanged:true}' >> "$worker_report"
}

worker_snapshot() {
  local arm=$1 point=$2 state metrics='' record
  if ! state=$(worker_pod_state "$worker_node" "${arm:0:1}") || [[ $state != "$worker_state" ]]; then
    jq -nc --arg arm "$arm" --arg point "$point" \
      '{event:"worker_identity_changed",arm:$arm,point:$point}' >> "$worker_report"
    return 1
  fi
  if ! metrics=$(worker_k get --raw "/api/v1/namespaces/topolvm-system/pods/$worker_pod:8080/proxy/metrics" 2>/dev/null); then metrics=''; fi
  record=$(jq -Rsc --arg arm "$arm" --arg point "$point" --argjson workers "${arm:0:1}" '
    def names: {
      "controller_runtime_max_concurrent_reconciles{controller=\"logicalvolume\"}":"effective_workers",
      "process_start_time_seconds":"process_start_time_seconds",
      "workqueue_queue_duration_seconds_count{controller=\"logicalvolume\",name=\"logicalvolume\"}":"queue_count",
      "workqueue_queue_duration_seconds_sum{controller=\"logicalvolume\",name=\"logicalvolume\"}":"queue_seconds",
      "workqueue_work_duration_seconds_count{controller=\"logicalvolume\",name=\"logicalvolume\"}":"work_count",
      "workqueue_work_duration_seconds_sum{controller=\"logicalvolume\",name=\"logicalvolume\"}":"work_seconds"
    };
    [split("\n")[] | capture("^(?<key>[^ ]+) (?<value>[^ ]+)$")? |
      {key:names[.key],value:(.value|tonumber?)} | select(.key!=null)] | from_entries as $m |
    {event:"worker_metrics",arm:$arm,point:$point,expected_workers:$workers,
      metric_verified:(if $m.effective_workers==null then null else $m.effective_workers==$workers end),metrics:$m}
  ' <<< "$metrics") || return 1
  printf '%s\n' "$record" >> "$worker_report"
}

worker_storage_events() {
  local arm=$1 wave=$2 count=$3 i identities pvs events
  local -a rows
  for ((i=1; i<=count; i++)); do rows+=("$worker_output/$wave-$i.jsonl"); done
  pvs=$(worker_k get pv -o json) || return 1
  identities=$(jq -nc --argjson pvs "$pvs" '
    [$pvs.items[] | select(.spec.csi.driver=="topolvm.io") | {key:.metadata.name,value:.spec.csi.volumeHandle}]
    | from_entries as $handles |
    [inputs|select(.phase=="observed_objects") |
      (input_filename|capture("-(?<sample>[0-9]+)\\.jsonl$").sample|tonumber) as $sample |
      .details.claims[]|select(.pv!=null and $handles[.pv]!=null)|{sample:$sample,role,pv,handle:$handles[.pv]}]
  ' "${rows[@]}") || return 1
  events=$(worker_k logs "$worker_pod" -c topolvm-node --timestamps --since-time="$worker_since" --limit-bytes=4000000 |
    jq -Rc --arg arm "$arm" --argjson volumes "$identities" '
      (capture("^(?<at>\\S+) (?<record>\\{.*\\})$")?) as $line |
      ($line.record|fromjson?) as $r |
      ({
        "entered LV create":"lv_reconcile_entered","starting CreateLV RPC":"lv_rpc_started",
        "completed CreateLV RPC":"lv_rpc_finished","created new LV":"lv_created",
        "NodePublishVolume called":"node_publish_started","NodePublishVolume(fs) succeeded":"node_publish_succeeded"
      }[$r.msg // ""] // empty) as $phase |
      ($volumes[]|select(.pv==$r.name or .handle==$r.volume_id)) as $v |
      {event:"storage_phase",arm:$arm,sample:$v.sample,role:$v.role,phase:$phase,at:$line.at}
    ') || return 1
  [[ -n $events ]] || return 1
  printf '%s\n' "$events" >> "$worker_report"
}

# Called after all SSH probes have ended and before cleanup can delete PV identities.
worker_wave_evidence() {
  local arm=$1 wave=$2 count=$3 peer_unchanged=false coverage
  worker_snapshot "$arm" after || true
  if ! worker_storage_events "$arm" "$wave" "$count"; then
    jq -nc --arg arm "$arm" '{event:"storage_phase_unavailable",arm:$arm}' >> "$worker_report"
  fi
  if [[ $(worker_pod_state move-worker2) == "$worker_peer" ]]; then peer_unchanged=true; fi
  # Only an unambiguous ordered span for each volume and a verified single
  # process justify an A/B storage result. Preserve partial timing rows too.
  coverage=$(jq -sc --arg arm "$arm" --argjson count "$count" --argjson peer_unchanged "$peer_unchanged" '
    def ordered($log; $phases):
      [$phases[] as $phase | [$log[] | select(.phase==$phase) | .at|rtrimstr("Z")]] |
      all(.[];length==1) and (map(.[0]) == (map(.[0])|sort));
    map(select(.arm==$arm)) as $records |
    ([$records[] | select(.event=="worker_metrics" and .point=="before")][0] // {}) as $before |
    ([$records[] | select(.event=="worker_metrics" and .point=="after")][0] // {}) as $after |
    [$records[] | select(.event=="storage_phase")] as $logs |
    [range(1;$count+1) as $sample | ("home","tmp") as $role |
      ([$logs[] | select(.sample==$sample and .role==$role)]) as $log |
      select(ordered($log; ["lv_reconcile_entered","lv_rpc_started","lv_rpc_finished","lv_created"]) and
             ordered($log; ["node_publish_started","node_publish_succeeded"])) |
      {sample:$sample,role:$role}] as $complete |
    ($before.metric_verified==true and $after.metric_verified==true and
      $before.metrics.process_start_time_seconds!=null and
      $before.metrics.process_start_time_seconds==$after.metrics.process_start_time_seconds and
      all(("queue_count","queue_seconds","work_count","work_seconds"); . as $key |
        $before.metrics[$key]!=null and $after.metrics[$key]!=null)) as $metrics |
    {event:"storage_coverage",arm:$arm,expected_volumes:($count*2),complete_volumes:($complete|length),
      metrics_verified:$metrics,peer_unchanged:$peer_unchanged,
      complete:($peer_unchanged and $metrics and ($complete|length)==($count*2))}
  ' "$worker_report") || return 1
  printf '%s\n' "$coverage" >> "$worker_report"
}

benchmark_node_workers() {
  local driver arm wave warmup comparison
  worker_node=$1
  worker_output=$2
  worker_report=$worker_output/node-workers.jsonl
  driver=$(worker_k get "$worker_workload" -o json)
  worker_owner=$(jq -er '.metadata.uid' <<< "$driver")
  worker_selector=$(jq -er '.spec.selector.matchLabels|to_entries|map(.key+"="+.value)|join(",")' <<< "$driver")
  worker_peer=$(worker_pod_state move-worker2)
  worker_args=$(jq -ce '
    .spec.template.spec.containers[]|select(.name=="topolvm-node" and .command[0]=="/topolvm-node")
    | (.args//[]) | select(all(.[]; (startswith("--logical-volume-workers") or startswith("--zap-log-level"))|not))
  ' <<< "$driver")
  for arm in "${worker_arms[@]}"; do
    warmup=warmup-$arm
    wave=8-$arm
    worker_switch "$arm"
    run_startup_wave "$warmup" 1
    wave8_capacity "$warmup"
    worker_snapshot "$arm" before || true
    worker_since=$(date -u '+%Y-%m-%dT%H:%M:%SZ')
    run_startup_wave "$wave" 8 "$arm"
  done
  comparison=$(jq -sc '
    [$ARGS.positional[] as $arm | select(any(.[]; .event=="storage_coverage" and .arm==$arm and .complete)) | $arm] as $complete |
    {event:"storage_comparison",complete_arms:$complete,expected_arms:$ARGS.positional,
      available:($complete==$ARGS.positional)}
  ' --args "${worker_arms[@]}" < "$worker_report")
  printf '%s\n' "$comparison" >> "$worker_report"
}
