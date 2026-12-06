#!/usr/bin/env bash
# Disposable GitHub-hosted kind only. The artifact contains allowlisted phase records, never raw logs or credentials.
set -euo pipefail
test "${GITHUB_ACTIONS:-}" = true
test "${RUNNER_ENVIRONMENT:-}" = github-hosted
umask 077
lab=${RUNNER_TEMP:?}/online-move
data=$lab/startup
evidence=$lab/evidence/startup
mkdir -p "$data" "$evidence"
export KUBECONFIG=$lab/kubeconfig
test "$(kubectl config current-context)" = kind-move
ns=memeloop-workspace-control
node=move-worker
installation=online-startup-ci
image=ghcr.io/memeloop-online/memeloop-workspace-control-workspace-rust@sha256:bf8fe7a669283da38740f9e39b991aa95becafc5af72183b0d31c1a84c6091d6
home_class=mwc-ci-home
tmp_class=mwc-ci-scratch
bin=$RUNNER_TEMP/online-move-bin/memeloop-workspace-control
k() { kubectl --request-timeout=6s -n "$ns" "$@"; }
now_ms() {
  # /proc/uptime is a runner-local monotonic clock with 10 ms resolution.
  local ticks _
  read -r ticks _ < /proc/uptime
  printf '%s0\n' "${ticks/./}"
}
not_started() {
  jq -nc --arg reason "$1" '{event:"startup_not_run",reason:$reason}' >> "$evidence/profile.jsonl"
}
case ${MWC_CI_STARTUP_WAVE:-baseline} in
  baseline) waves=(warmup 1 2 4); max_wave=4 ;;
  8) waves=(warmup 8); max_wave=8 ;;
  node-workers-ab)
    # shellcheck source=tests/online-workspace-move/benchmark-node-workers.sh
    source tests/online-workspace-move/benchmark-node-workers.sh
    max_wave=8
    ;;
  *) not_started unknown_startup_wave; exit 1 ;;
esac
if [[ ${MWC_CI_STARTUP_WAVE:-baseline} == node-workers-ab ]]; then
  run_plan=$(jq -nc '$ARGS.positional|map({arm:.,workers:(.[:1]|tonumber),waves:["warmup",8]})' --args "${worker_arms[@]}")
else
  run_plan=$(jq -nc '$ARGS.positional | map(if .=="warmup" then . else tonumber end)' --args "${waves[@]}")
fi

jq -nc --arg sha "$GITHUB_SHA" --arg image "$image" --arg node "$node" --argjson plan "$run_plan" \
  '{event:"profile",source_sha:$sha,image:$image,node:$node,runner:"GitHub-hosted kind",ssh_route:"loopback kubectl port-forward",clock:"client monotonic, 10 ms resolution; observed phase times are upper bounds",controller_clock:"wall clock relative to POST; Kubernetes condition times have second precision",storage:"XFS TopoLVM WaitForFirstConsumer",home_gib:1,tmp_gib:1,buildkit:false,request_scope:"template before CPU overcommit",requests:{cpu_millis:500,memory_mib:256},limits:{cpu_millis:2000,memory_mib:2048},run_plan:$plan}' \
  > "$evidence/profile.jsonl"
k get node "$node" -o json | jq -c '{event:"node_allocatable",allocatable:.status.allocatable}' >> "$evidence/profile.jsonl"
kubectl --request-timeout=6s -n topolvm-system get csistoragecapacities.storage.k8s.io -o json | jq -c --arg node "$node" --arg home "$home_class" --arg tmp "$tmp_class" '
  [.items[] | select(.nodeTopology.matchLabels["topology.topolvm.io/node"]==$node and (.storageClassName==$home or .storageClassName==$tmp)) |
    {class:.storageClassName,capacity,maximumVolumeSize}] | {event:"csi_capacity",classes:.}
' >> "$evidence/profile.jsonl"
quantity='
  def bytes: capture("^(?<n>[0-9]+)(?<u>Ki|Mi|Gi|Ti)?$") |
    (.n|tonumber) * ({"Ki":1024,"Mi":1048576,"Gi":1073741824,"Ti":1099511627776}[.u//""]//1);
  def cpu_millis: if endswith("m") then rtrimstr("m")|tonumber else tonumber*1000 end;
'
# One 1 GiB claim per workspace in each thin pool. The optional larger wave
# checks scheduler requests using its warmup Pod rather than template CPU.
jq -se --arg home "$home_class" --arg tmp "$tmp_class" --argjson count "$max_wave" "$quantity"'
  ($count!=4 or (map(select(.event=="node_allocatable"))[0].allocatable |
    ((.cpu|cpu_millis) >= 2000)
    and ((.memory|bytes) >= 1073741824)))
  and (map(select(.event=="csi_capacity"))[0].classes as $classes |
    all(($home,$tmp); . as $class | any($classes[];
      .class==$class and ((.capacity//"0"|bytes)>=(1073741824*$count))
      and ((.maximumVolumeSize//.capacity//"0"|bytes)>=1073741824))))
' "$evidence/profile.jsonl" >/dev/null || {
  not_started "insufficient_allocatable_or_advertised_capacity_for_wave_of_$max_wave"
  exit 1
}
k create namespace "$ns"
k label namespace "$ns" pod-security.kubernetes.io/enforce=restricted \
  pod-security.kubernetes.io/enforce-version=v1.35 \
  "workspace.memeloop.dev/owner-installation=$installation" app.kubernetes.io/managed-by=memeloop-workspace-control
k wait --for=create serviceaccount/default --timeout=30s
# Match the verified Helm used by the Restricted K3s fixture. The runner's
# Helm 3 render created the RoleBinding but omitted its namespaced Role.
if ! curl -fsSL --connect-timeout 10 --max-time 30 --retry 2 --retry-max-time 60 \
    https://get.helm.sh/helm-v4.2.4-linux-amd64.tar.gz -o "$data/helm.tgz" ||
  ! printf '%s  %s\n' c306b46f719b0a4da32d0f78ee21bf90ce8d602f15b22ab753f0674d1670a7f3 "$data/helm.tgz" | sha256sum -c - ||
  ! tar -xzf "$data/helm.tgz" -C "$data" linux-amd64/helm; then
  not_started verified_helm_unavailable
  exit 1
fi
"$data/linux-amd64/helm" template "$installation" deploy/helm/memeloop-workspace-control \
  --namespace "$ns" --show-only templates/serviceaccount-rbac.yaml \
  --set "installationId=$installation,secrets.encryptionSecretName=enc,secrets.internalAuthSecretName=auth" \
  --set 'serviceAccount.rbacScope=namespace,workspace.clusterAccess=false,workspace.ttydImage=unused.invalid/ttyd:ci,jumpHost.enabled=false' \
  --set "workspace.storageClassName=$home_class,workspace.scratchStorageClassName=$tmp_class" | k create -f -
token_duration=30m
if [[ ${MWC_CI_STARTUP_WAVE:-baseline} == node-workers-ab ]]; then token_duration=55m; fi
k create token "mwc-$installation" --duration="$token_duration" > "$data/controller.token"
k config view --raw --minify --flatten -o json |
  jq --arg ns "$ns" --rawfile token "$data/controller.token" '
    .contexts[0].context |= (.user="controller" | .namespace=$ns) |
    .users=[{name:"controller",user:{token:($token|rtrimstr("\n"))}}]
  ' > "$data/controller.kubeconfig"
rm "$data/controller.token"
# This is the server's first Kubernetes request. Use its actual credential
# so a missing Role or unusable kubeconfig fails before the benchmark.
if ! k --kubeconfig "$data/controller.kubeconfig" --request-timeout=10s \
    get networkpolicies.networking.k8s.io -o name >/dev/null 2>"$data/kube-preflight.err"; then
  not_started controller_kubernetes_preflight_failed
  exit 1
fi

export MWC_INSTALLATION_ID=$installation MWC_INSTANCE_ID=$installation
export MWC_DATABASE_URL="sqlite://$data/ci.sqlite?mode=rwc"
export MWC_LISTEN_ADDRESS=127.0.0.1:0 MWC_INTERNAL_LISTEN_ADDRESS=127.0.0.1:0
export MWC_KUBERNETES_ENABLED=true MWC_WORKSPACE_CLUSTER_ACCESS=false MWC_TTYD_IMAGE=unused.invalid/ttyd:ci
export MWC_STORAGE_CLASS_NAME=$home_class MWC_SCRATCH_STORAGE_CLASS_NAME=$tmp_class
MWC_ENCRYPTION_KEY=$(openssl rand -base64 32)
MWC_INTERNAL_AUTH_TOKEN=$(openssl rand -hex 32)
export MWC_ENCRYPTION_KEY MWC_INTERNAL_AUTH_TOKEN
token=$(openssl rand -hex 32)
printf 'Authorization: Bearer %s\n' "$token" > "$data/api.header"
MWC_ADMIN_TOKEN="$token" "$bin" admin create-user --display-name 'Hosted startup CI' --system-admin > "$data/admin.log" 2>&1
unset token
: > "$data/controller.log"
KUBECONFIG="$data/controller.kubeconfig" RUST_LOG=info "$bin" > "$data/controller.log" 2>&1 &
controller=$!
finish_controller() {
  local clock_file
  kill "$controller" 2>/dev/null || true
  # Join only on privately recorded POST clocks and workspace IDs. Neither the
  # clocks, IDs, nor raw controller log go into the uploaded projection.
  for clock_file in "$data"/*/observation-clock; do
    if [[ -f $clock_file ]]; then cat "$clock_file"; fi
  done > "$data/observation-clocks"
  if [[ -s $data/observation-clocks ]]; then
    if jq -Rc --rawfile samples "$data/observation-clocks" \
      -f tests/online-workspace-move/startup-controller-events.jq "$data/controller.log" > "$data/controller-phases.jsonl" &&
      [[ -s $data/controller-phases.jsonl ]]; then
      mv "$data/controller-phases.jsonl" "$evidence/"
    else
      printf '%s\n' '{"event":"controller_phase_projection_unavailable"}' >> "$evidence/profile.jsonl"
    fi
  fi
}
trap finish_controller EXIT
address=''
for _ in {1..60}; do
  if ! kill -0 "$controller" 2>/dev/null; then
    controller_exit=0
    wait "$controller" || controller_exit=$?
    jq -nc --rawfile log "$data/controller.log" --argjson code "$controller_exit" '
      {event:"startup_not_run",reason:"controller_exited_before_listening",exit_code:$code,
        kubernetes_client_configured:($log|contains("configured finite Kubernetes API requests")),
        network_policies_refreshed:($log|contains("existing workspace network policies refreshed"))}
    ' >> "$evidence/profile.jsonl"
    exit 1
  fi
  address=$(jq -Rr 'fromjson?|.fields|select(.message=="control plane listening")|.address' "$data/controller.log")
  if [[ -n $address ]]; then break; fi
  sleep 0.5
done
if [[ $address != 127.0.0.1:* ]]; then not_started controller_listener_timeout; exit 1; fi
if ! curl -fsS --noproxy '*' --max-time 5 "http://$address/readyz" >/dev/null; then not_started controller_readiness_failed; exit 1; fi
api() {
  local path=$1; shift
  curl -sS --noproxy '*' --max-time 10 -H "@$data/api.header" -H 'Content-Type: application/json' \
    "http://$address/api/v1/$path" "$@"
}
owner=$(api me --fail | jq -er '.user_id')
org=$(api organizations --fail -H 'Idempotency-Key: startup-org' -d \
  "$(jq -nc --arg owner "$owner" '{name:"Hosted startup CI",owner_user_id:$owner}')" | jq -er '.id')
api admin/node-pools/default --fail -X PUT -H 'Idempotency-Key: startup-pool' -d \
  '{"display_name":"Hosted startup worker","placement":{"selector":{},"required_hosts":["move-worker"],"preferred_hosts":[]},"enabled":true}' >/dev/null
api admin/images --fail -X PUT -H 'Idempotency-Key: startup-image' -d "$(jq -nc --arg image "$image" '{image:$image}')" >/dev/null
template=$(api templates --fail -H 'Idempotency-Key: startup-template' -d \
  "$(jq -nc --arg image "$image" '{yaml:({apiVersion:"workspace.memeloop.dev/v1",kind:"WorkspaceTemplate",
    metadata:{name:"Hosted Restricted Rust"},spec:{image:$image,access_mode:"internal",restricted_ssh:true,buildkit:false,
    workspace_user:"workspace",workspace_home:"/workspace",resources:{cpu_millis:2000,memory_mib:2048,gpu_count:0,disk_gib:1},
    pod_requests:{cpu_millis:500,memory_mib:256},storage_policy:{temporary_storage_gib:1}}}|tojson)}')" | jq -er '.id')
ssh-keygen -q -t ed25519 -N '' -f "$data/client"

sample() {
  local wave=$1 index=$2 barrier=$3
  local name="startup-$wave-$index" sample_dir="$data/$wave-$index" log="$evidence/$wave-$index.jsonl"
  local start deadline status id pod home tmp resources observed state='' port failure='' shell_result
  local pod_uid='' observed_uid phase_state condition pin_port host_alias login bound_volumes claim role scheduled_node
  local wall_us wall_ms read_started api_state last_not_ready_started last_not_ready_finished=''
  local forward_attempt=0 forward_file forward_started forward_listened forward_seen listener_pattern
  local ssh_started ssh_finished ssh_status ssh_result
  local -a pvs
  local -A seen=()
  forward=''
  mark() {
    local phase=$1 ms=${2:-$(now_ms)} payload=${3:-null}
    jq -nc --arg phase "$phase" --argjson ms "$((ms - start))" --argjson details "$payload" \
      '{phase:$phase,elapsed_ms:$ms,details:$details}' >> "$log"
  }
  first() {
    local phase=$1 ms=$2 payload=${3:-null}
    if [[ ! ${seen[$phase]+x} ]]; then mark "$phase" "$ms" "$payload"; seen[$phase]=1; fi
  }
  trap 'if [[ -n $forward ]]; then kill "$forward" 2>/dev/null || true; wait "$forward" 2>/dev/null || true; fi' EXIT
  mkdir -p "$sample_dir"
  jq -nc --arg name "$name" --arg org "$org" --arg owner "$owner" --arg template "$template" \
    --arg node "$node" --rawfile pub "$data/client.pub" '
    {organization_id:$org,owner_id:$owner,template_id:$template,name:$name,node_pool:"default",node_name:$node,
      inline_workspace_injections:[{key:"ci-ssh-key",kind:"ssh_public_key",target:"/workspace/.ssh/authorized_keys",
        value:{encoding:"utf8",value:$pub},sensitive:false,locked:false,version:1}]}
  ' > "$sample_dir/request.json"
  touch "$sample_dir/armed"
  until [[ -f $barrier ]]; do sleep 0.03; done
  deadline=$((SECONDS + 150))
  if [[ $wave == warmup* ]]; then deadline=$((SECONDS + 240)); fi
  start=$(now_ms)
  wall_us=${EPOCHREALTIME/./}
  wall_ms=$((wall_us / 1000))
  if ! status=$(api workspaces -H "Idempotency-Key: $name" --data-binary "@$sample_dir/request.json" -o "$sample_dir/accepted.json" -w '%{http_code}'); then
    mark post "$start"
    mark post_transport_failure; return 1
  fi
  observed=$(now_ms)
  mark post "$start"
  mark post_response "$observed" "{\"http\":$((10#$status))}"
  if [[ $status != 201 ]]; then mark post_rejected; return 1; fi
  id=$(jq -er '.workspace.id' "$sample_dir/accepted.json")
  pod=w-$(jq -er '.workspace.short_id' "$sample_dir/accepted.json")-0
  home=workspace-data-$pod
  tmp=${pod%-0}-scratch
  printf '%s\n' "$id" "$pod" "$home" "$tmp" > "$sample_dir/owned"
  printf '%s\t%s\t%s\t%s\n' "$id" "$wave" "$index" "$wall_ms" > "$sample_dir/observation-clock"

  while ((SECONDS < deadline)); do
    if ! resources=$(k get "pod/$pod" "pvc/$home" "pvc/$tmp" --ignore-not-found -o json); then failure=kubernetes_read; break; fi
    observed=$(now_ms)
    state=$(jq -c --arg home "$home" --arg tmp "$tmp" '
      ([.items[]?|select(.kind=="Pod")][0]) as $pod |
      {pod:{uid:$pod.metadata.uid,created_at:$pod.metadata.creationTimestamp,
        node:$pod.spec.nodeName,conditions:[$pod.status.conditions[]?|select(.status=="True")|{type,at:.lastTransitionTime}],
        requests:[($pod.spec.containers[]?|{name,requests:.resources.requests,init:false}),
          ($pod.spec.initContainers[]?|{name,requests:.resources.requests,init:true})],
        init_finished:[$pod.status.initContainerStatuses[]?|{name,at:.state.terminated.finishedAt}],
        container_started:[$pod.status.containerStatuses[]?|{name,at:.state.running.startedAt}],
        image_id:[$pod.status.containerStatuses[]?|select(.name=="workspace")|.imageID]},
      claims:[.items[]?|select(.kind=="PersistentVolumeClaim" and (.metadata.name==$home or .metadata.name==$tmp))|
        {role:(if .metadata.name==$home then "home" else "tmp" end),size:.spec.resources.requests.storage,
        phase:.status.phase,class:.spec.storageClassName,uid:.metadata.uid,created_at:.metadata.creationTimestamp,pv:.spec.volumeName}]}
    ' <<< "$resources")
    observed_uid=$(jq -r '.pod.uid//empty' <<< "$state")
    if [[ -n $observed_uid ]]; then
      if [[ -n $pod_uid && $pod_uid != "$observed_uid" ]]; then failure=pod_replaced; break; fi
      pod_uid=$observed_uid
      if [[ ! ${seen[pod_created]+x} ]]; then first pod_created "$observed" "$(jq -c '.pod|{uid,created_at}' <<< "$state")"; fi
      for condition in PodScheduled PodReadyToStartContainers Initialized Ready; do
        if [[ ${seen[$condition]+x} ]]; then continue; fi
        phase_state=$(jq -c --arg c "$condition" '.pod.conditions[]|select(.type==$c)' <<< "$state")
        if [[ $condition == Ready && -n $phase_state ]]; then
          # The kubelet's condition time has only second precision; keep both
          # that estimate and the independent client observation timestamp.
          phase_state=$(jq -c --argjson wall "$wall_ms" '
            . + {transition_elapsed_ms: (try ((.at | fromdateiso8601) * 1000 - $wall) catch null)}
          ' <<< "$phase_state")
        fi
        if [[ -n $phase_state ]]; then first "$condition" "$observed" "$phase_state"; fi
      done
    fi
    # Report PVC creation and WFFC binding as separate observations.
    while read -r claim; do
      role=$(jq -er '.role' <<< "$claim")
      first "${role}_claim_created" "$observed" "$(jq -c '{created_at}' <<< "$claim")"
      if jq -e '.phase=="Bound"' <<< "$claim" >/dev/null; then first "${role}_bound" "$observed"; fi
    done < <(jq -c '.claims[]' <<< "$state")
    if [[ ! ${seen[mwc_ready]+x} || ! -s $sample_dir/known_hosts ]]; then
      read_started=$(now_ms)
      if ! api "workspaces/$id" --fail > "$sample_dir/status.json"; then failure=mwc_read; break; fi
      observed=$(now_ms)
      api_state=$(jq -er '.workspace.state' "$sample_dir/status.json")
      if [[ ! ${seen[mwc_ready]+x} ]]; then
        if [[ $api_state == ready ]]; then
          if [[ -n $last_not_ready_finished ]]; then
            mark mwc_last_not_ready_get "$last_not_ready_finished" "{\"request_started_ms\":$((last_not_ready_started - start))}"
            last_not_ready_finished=''
          fi
          first mwc_ready "$observed" "{\"request_started_ms\":$((read_started - start))}"
        else
          last_not_ready_started=$read_started
          last_not_ready_finished=$observed
        fi
      fi
      if [[ $api_state == failed ]]; then failure=mwc_failed; break; fi
      if jq -er '.ssh_connection.known_hosts_entry' "$sample_dir/status.json" > "$sample_dir/pin"; then
        mv "$sample_dir/pin" "$sample_dir/known_hosts"
        first pin_ready "$observed" "{\"request_started_ms\":$((read_started - start)),\"saved_ms\":$(( $(now_ms) - start ))}"
      fi
    fi
    scheduled_node=$(jq -r '.pod.node//empty' <<< "$state")
    if [[ -n $scheduled_node && $scheduled_node != "$node" ]]; then failure=wrong_node; break; fi
    if [[ -n $scheduled_node && -s $sample_dir/known_hosts && ! ${seen[strict_ssh]+x} ]]; then
      pin_port=$(jq -er '.ssh_connection.port|numbers' "$sample_dir/status.json")
      host_alias=$(jq -er '.ssh_connection.host_key_alias' "$sample_dir/status.json")
      login=$(jq -er '.ssh_connection.user' "$sample_dir/status.json")
      if [[ -z $forward ]] || ! kill -0 "$forward" 2>/dev/null; then
        forward_attempt=$((forward_attempt + 1))
        forward_file="$sample_dir/forward.listen.$forward_attempt"
        listener_pattern="^Forwarding from 127[.]0[.]0[.]1:([0-9]+) -> $pin_port$"
        forward_started=$(now_ms)
        kubectl -n "$ns" port-forward --address=127.0.0.1 --pod-running-timeout=4s "pod/$pod" ":$pin_port" > >(
          while IFS= read -r line; do
            if [[ $line =~ $listener_pattern ]]; then
              printf '%s %s\n' "${BASH_REMATCH[1]}" "$(now_ms)" > "$forward_file"
            fi
          done
        ) 2>&1 &
        forward=$!
        mark ssh_forward_started "$forward_started" "{\"forward_attempt\":$forward_attempt}"
      fi
      if [[ -s $forward_file ]] && read -r port forward_listened < "$forward_file"; then
        forward_seen=$(now_ms)
        ssh_started=$(now_ms)
        ssh_status=0
        shell_result=$(timeout 5 ssh -T -F /dev/null -o BatchMode=yes -o ConnectTimeout=2 -o IdentitiesOnly=yes \
          -o StrictHostKeyChecking=yes -o GlobalKnownHostsFile=/dev/null -o "UserKnownHostsFile=$sample_dir/known_hosts" \
          -o "HostKeyAlias=$host_alias" -i "$data/client" -p "$port" "$login@127.0.0.1" 'id -u' 2> "$sample_dir/ssh.err") || ssh_status=$?
        ssh_finished=$(now_ms)
        first ssh_forward_listening "$forward_listened" "{\"forward_attempt\":$forward_attempt}"
        first ssh_forward "$forward_seen"
        if ((ssh_status != 0)); then
          ssh_result=ssh_error
        elif [[ $shell_result != 1000 ]]; then
          ssh_result=wrong_uid
        else
          ssh_result=success
          first strict_ssh "$ssh_finished"
        fi
        mark ssh_attempt "$ssh_finished" "{\"started_ms\":$((ssh_started - start)),\"result\":\"$ssh_result\",\"exit_code\":$ssh_status,\"forward_attempt\":$forward_attempt,\"forward_listening_ms\":$((forward_listened - start))}"
      fi
    fi
    if [[ ${seen[strict_ssh]+x} && ${seen[mwc_ready]+x} && ${seen[PodScheduled]+x} && ${seen[PodReadyToStartContainers]+x} &&
      ${seen[Initialized]+x} && ${seen[Ready]+x} && ${seen[home_bound]+x} && ${seen[tmp_bound]+x} ]]; then
      mapfile -t pvs < <(jq -r '.claims[].pv | "pv/"+.' <<< "$state")
      if ! bound_volumes=$(k get "${pvs[@]}" -o json) ||
        ! jq -e --argjson claims "$(jq -c '.claims' <<< "$state")" --arg home "$home_class" --arg tmp "$tmp_class" '
          .items as $pvs | ($pvs|length)==2 and all($claims[]; . as $claim |
            .size=="1Gi" and .class==(if .role=="home" then $home else $tmp end) and
            any($pvs[]; .metadata.name==$claim.pv and .spec.claimRef.uid==$claim.uid and .spec.csi.driver=="topolvm.io"))
        ' <<< "$bound_volumes" >/dev/null; then
        failure=unexpected_storage
        break
      fi
      mark observed_objects "$(now_ms)" "$state"
      mark startup_succeeded
      return 0
    fi
    sleep 0.5
  done
  if [[ -n $last_not_ready_finished ]]; then
    mark mwc_last_not_ready_get "$last_not_ready_finished" "{\"request_started_ms\":$((last_not_ready_started - start))}"
  fi
  if [[ -n $state ]]; then mark observed_objects "$(now_ms)" "$state"; fi
  mark startup_failed "$(now_ms)" "$(jq -nc --arg reason "${failure:-deadline}" --argjson seen "$(jq -cs '[.[].phase]' "$log")" '{reason:$reason,last_phases:$seen}')"
  return 1
}

cleanup_sample() {
  local wave=$1 index=$2 sample_dir="$data/$1-$2" log="$evidence/$1-$2.jsonl"
  local id pod home tmp status resources pvs deadline=$((SECONDS + 120)) start
  local -a owned
  start=$(now_ms)
  cleaned() {
    jq -nc --arg status "$1" --argjson elapsed "$(( $(now_ms) - start ))" \
      '{phase:"cleanup",status:$status,duration_ms:$elapsed}' >> "$log"
  }
  if [[ ! -s $sample_dir/owned ]]; then cleaned no_confirmed_workspace; return 1; fi
  mapfile -t owned < "$sample_dir/owned"
  id=${owned[0]} pod=${owned[1]} home=${owned[2]} tmp=${owned[3]}
  if ! status=$(api "workspaces/$id/actions/delete" -X POST -H "Idempotency-Key: delete-startup-$wave-$index" -o /dev/null -w '%{http_code}'); then cleaned delete_transport_failure; return 1; fi
  if [[ $status != 202 ]]; then cleaned delete_rejected; return 1; fi
  while ((SECONDS < deadline)); do
    if ! status=$(api "workspaces/$id" -o "$sample_dir/deleted.json" -w '%{http_code}'); then cleaned api_read_failed; return 1; fi
    if [[ $status == 404 ]] || { [[ $status == 200 ]] && jq -e '.workspace.state=="deleted"' "$sample_dir/deleted.json" >/dev/null; }; then
      if ! resources=$(k get "pod/$pod" "pvc/$home" "pvc/$tmp" --ignore-not-found -o name); then cleaned kube_read_failed; return 1; fi
      if [[ -z $resources ]]; then
        if ! pvs=$(k get pv -o json); then cleaned pv_read_failed; return 1; fi
        if jq -e --arg ns "$ns" --arg home "$home" --arg tmp "$tmp" '
          all(.items[]; .spec.claimRef | .namespace!=$ns or (.name!=$home and .name!=$tmp))
        ' <<< "$pvs" >/dev/null; then cleaned deleted_pod_claims_and_pvs; return 0; fi
      fi
    fi
    sleep 0.5
  done
  cleaned deadline
  return 1
}

wave8_capacity() {
  local warmup=$1 fit
  if ! fit=$(jq -nce --slurpfile profile "$evidence/profile.jsonl" --slurpfile warmup_rows "$evidence/$warmup-1.jsonl" \
    --slurpfile accepted "$data/$warmup-1/accepted.json" --arg warmup_name "$warmup" "$quantity"'
    ($warmup_rows[]|select(.phase=="observed_objects")|.details.pod.requests) as $containers |
    def effective($key; parse):
      [([$containers[]|select(.init|not)|(.requests[$key]//"0"|parse)]|add//0),
        ([$containers[]|select(.init)|(.requests[$key]//"0"|parse)]|max//0)]|max;
    ($profile[]|select(.event=="node_allocatable")|.allocatable) as $node |
    {cpu_millis:effective("cpu";cpu_millis),memory_bytes:effective("memory";bytes),
      ephemeral_bytes:effective("ephemeral-storage";bytes),pods:1} as $pod |
    ($pod|map_values(. * 8)) as $need |
    {event:"wave_capacity",wave:8,cpu_overcommit_ratio:$accepted[0].workspace.cpu_overcommit_ratio,
      effective_request_per_pod:$pod,total_requested:$need,
      fits_node_allocatable:(($node.cpu|cpu_millis)>=$need.cpu_millis and ($node.memory|bytes)>=$need.memory_bytes and
        ($node["ephemeral-storage"]|bytes)>=$need.ephemeral_bytes and ($node.pods|tonumber)>=$need.pods)}
    + (if $warmup_name=="warmup" then {} else {warmup:$warmup_name} end)
  '); then
    not_started wave_8_capacity_evidence_unavailable
    return 1
  fi
  printf '%s\n' "$fit" >> "$evidence/profile.jsonl"
  if ! jq -e '.fits_node_allocatable' <<< "$fit" >/dev/null; then
    not_started wave_8_exceeds_node_allocatable
    return 1
  fi
}

run_startup_wave() {
  local wave=$1 count=$2 arm=${3:-} barrier barrier_deadline i pid failed
  local -a pids
  if [[ $wave != warmup* ]]; then
    if ! docker exec "$node" crictl inspecti "$image" >/dev/null; then
      jq -nc --arg wave "$wave" '{event:"wave_not_started",wave:$wave,reason:"warm_image_absent"}' >> "$evidence/profile.jsonl"
      exit 1
    fi
    jq -nc --arg wave "$wave" '{event:"warm_image_present",wave:$wave}' >> "$evidence/profile.jsonl"
  fi
  barrier=$data/$wave.go
  pids=()
  for ((i=1; i<=count; i++)); do sample "$wave" "$i" "$barrier" & pids+=("$!"); done
  barrier_deadline=$((SECONDS + 15))
  for ((i=1; i<=count; i++)); do
    until [[ -f $data/$wave-$i/armed ]] || ((SECONDS>=barrier_deadline)); do sleep 0.03; done
    if [[ ! -f $data/$wave-$i/armed ]]; then
      kill "${pids[@]}" 2>/dev/null || true
      for pid in "${pids[@]}"; do wait "$pid" || true; done
      jq -nc --arg wave "$wave" '{event:"wave_not_started",wave:$wave,reason:"barrier_deadline"}' >> "$evidence/profile.jsonl"
      exit 1
    fi
  done
  touch "$barrier"
  failed=0
  for pid in "${pids[@]}"; do wait "$pid" || failed=1; done
  if [[ -n $arm ]]; then worker_wave_evidence "$arm" "$wave" "$count" || true; fi
  # Keep every sample alive until all wave probes have reached a terminal state.
  pids=()
  for ((i=1; i<=count; i++)); do cleanup_sample "$wave" "$i" & pids+=("$!"); done
  for pid in "${pids[@]}"; do wait "$pid" || failed=1; done
  jq -nc --arg wave "$wave" --argjson expected "$count" --argjson failed "$failed" \
    '{event:"wave_finished",wave:$wave,expected:$expected,passed:($failed==0)}' >> "$evidence/profile.jsonl"
  ((failed==0))
}

if [[ ${MWC_CI_STARTUP_WAVE:-baseline} == node-workers-ab ]]; then
  benchmark_node_workers "$node" "$evidence"
else
  for wave in "${waves[@]}"; do
    count=$wave; if [[ $wave == warmup ]]; then count=1; fi
    if [[ $wave == 8 ]]; then wave8_capacity warmup; fi
    run_startup_wave "$wave" "$count"
  done
fi
