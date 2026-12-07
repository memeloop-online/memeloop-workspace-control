def unix_millis:
  capture("^(?<second>.*:[0-9]{2})(?:\\.(?<fraction>[0-9]+))?Z$") |
  ((.second + "Z" | fromdateiso8601) * 1000 + (((.fraction // "") + "000")[:3] | tonumber));

($samples | split("\n") | map(select(length > 0) | split("\t") |
  {key: .[0], value: {wave: .[1], sample: (.[2] | tonumber), start_ms: (.[3] | tonumber)}}) |
  from_entries) as $owned |
fromjson? | .fields as $f |
($f.workspace_id | strings | sub("^Some\\("; "") | sub("\\)$"; "")) as $id |
($owned[$id] // empty) as $sample |
(
  if $f.message == "workspace readiness job parked" then "readiness_job_parked"
  elif $f.message == "workspace readiness job awakened" then "readiness_job_awakened"
  elif $f.message == "workspace readiness job execution started" then "readiness_job_started"
  elif $f.message == "workspace observation committed" and $f.state == "Ready" then "ready_committed"
  elif $f.message == "workspace resource apply stage completed" and
    ([$f.phase] | inside(["observe_ready_replicas", "observe_running_workspace_connection",
      "observe_ready_pod_read", "observe_statefulset_read", "startup_plan", "scratch_claim",
      "stateful_set", "startup_approval"])) then $f.phase
  else empty end
) as $event |
{event: $event, wave: $sample.wave, sample: $sample.sample,
  elapsed_ms: ((.timestamp | unix_millis) - $sample.start_ms)} +
(if ($f.elapsed_ms | type) == "number" then {duration_ms: $f.elapsed_ms} else {} end) +
(if ($f.generation | type) == "number" then {generation: $f.generation} else {} end) +
(if ($f.success | type) == "boolean" then {success: $f.success} else {} end)
