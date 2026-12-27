#!/usr/bin/env bash
# Only the disposable hosted startup fixture sources these functions.

startup_snapshot_loop() {
  local snapshot=$1 output=$2 label=${3:-16-shared} started finished bundle
  local reads=0 published=0 elapsed=0
  trap 'exit 0' TERM
  trap 'jq -nc --arg wave "$label" --argjson reads "$reads" --argjson published "$published" --argjson elapsed "$elapsed" \
    "{event:\"shared_polling\",wave:\$wave,list_iterations:\$reads,published_snapshots:\$published,list_elapsed_ms:\$elapsed}" >> "$output"' EXIT
  while :; do
    started=$(now_ms)
    reads=$((reads + 1))
    if bundle=$(k get pods,pvc -o json 2>/dev/null); then
      finished=$(now_ms)
      if jq -ce --argjson started "$started" --argjson finished "$finished" '
        select(.items|type=="array") |
        {snapshot_ms:$finished,snapshot_started_ms:$started,items}
      ' <<< "$bundle" > "$snapshot.next"; then
        mv -f "$snapshot.next" "$snapshot"
        published=$((published + 1))
      fi
    else
      finished=$(now_ms)
    fi
    elapsed=$((elapsed + finished - started))
    sleep 0.5
  done
}

startup_snapshot_read() {
  local snapshot=$1 pod=$2 home=$3 tmp=$4 observed
  observed=$(now_ms)
  jq -ce --argjson observed "$observed" --arg pod "$pod" --arg home "$home" --arg tmp "$tmp" '
    select($observed - .snapshot_started_ms <= 6000) |
    {snapshot_ms,items:[.items[] | .metadata.name as $name |
      select((.kind=="Pod" and $name==$pod) or
             (.kind=="PersistentVolumeClaim" and ($name==$home or $name==$tmp)))]}
  ' "$snapshot"
}
