#!/usr/bin/env bash
# Run after all SSH/Ready timings and before fixture teardown.

startup_scheduler_phase_finish() {
  local wave=$1 count=$2 i input owned="$data/$1.scheduler-owned.jsonl" out="$evidence/scheduler-$1.jsonl"
  local -a samples=()
  for ((i=1; i<=count; i++)); do
    input="$evidence/$wave-$i.jsonl"
    if [[ -s $input ]]; then samples+=("$input"); fi
  done
  if ((${#samples[@]} == 0)); then return; fi
  if ! jq -c 'select(.phase=="observed_objects") | .details as $sample |
    {sample:(input_filename|capture("-(?<index>[0-9]+)\\.jsonl$").index|tonumber),
      pod_uid:($sample.pod_timeout.uid // $sample.pod.uid), timeout:($sample.pod_timeout != null),
      home_uid:[$sample.claims[] | select(.role=="home").uid][0],
      tmp_uid:[$sample.claims[] | select(.role=="tmp").uid][0]}
  ' "${samples[@]}" > "$owned"; then
    jq -nc --arg wave "$wave" '{event:"scheduler_owner_projection_unavailable",wave:$wave}' >> "$out"
    return
  fi
  (
    k get --raw "/api/v1/namespaces/$ns/events" | jq -c -L tests/online-workspace-move --arg wave "$wave" --slurpfile owned "$owned" \
      -f tests/online-workspace-move/startup-scheduler-events.jq
  ) >> "$out" || jq -nc --arg wave "$wave" '{event:"scheduler_events_unavailable",wave:$wave}' >> "$out"
  (
    k get pv -o json | jq -c --arg wave "$wave" --slurpfile owned "$owned" '
      ($owned | map(.sample as $sample |
        [{uid:.home_uid,sample:$sample,role:"home"},{uid:.tmp_uid,sample:$sample,role:"tmp"}][]) |
        map(select(.uid != null) | {key:.uid,value:{sample,role}}) | from_entries) as $claims |
      .items[] | select(.status.phase=="Bound") |
      ($claims[.spec.claimRef.uid // ""] // empty) + {event:"pv_bound",wave:$wave,
        created_at:.metadata.creationTimestamp,bound_at:.status.lastPhaseTransitionTime}
    '
  ) >> "$out" || jq -nc --arg wave "$wave" '{event:"pv_phases_unavailable",wave:$wave}' >> "$out"
}
