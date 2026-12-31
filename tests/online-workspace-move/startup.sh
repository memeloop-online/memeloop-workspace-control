#!/usr/bin/env bash
# Disposable GitHub-hosted runners only. Upload allowlisted phase records, never raw logs or credentials.
set -euo pipefail
test "${GITHUB_ACTIONS:-}" = true
test "${RUNNER_ENVIRONMENT:-}" = github-hosted
database=${MWC_CI_STARTUP_DATABASE:-sqlite}
case "$database" in
  sqlite|postgres) ;;
  *) echo "Unknown startup database" >&2; exit 1 ;;
esac
umask 077
lab=${RUNNER_TEMP:?}/online-move
data=$lab/startup
evidence=$lab/evidence/startup
mkdir -p "$data" "$evidence"
export KUBECONFIG=$lab/kubeconfig
if [[ ${MWC_CI_STARTUP_K3S:-false} == true ]]; then
  test "$(kubectl config current-context)" = mwc-startup-k3s
  runner="GitHub-hosted native K3s"
  psa_version=v1.36
else
  test "$(kubectl config current-context)" = kind-move
  runner="GitHub-hosted kind"
  psa_version=v1.35
fi
ns=memeloop-workspace-control
node=move-worker
nodes=("$node")
installation=online-startup-ci
image=ghcr.io/memeloop-online/memeloop-workspace-control-workspace-rust@sha256:bf8fe7a669283da38740f9e39b991aa95becafc5af72183b0d31c1a84c6091d6
home_class=mwc-ci-home
tmp_class=mwc-ci-scratch
bin=$RUNNER_TEMP/online-move-bin/memeloop-workspace-control
cluster() { kubectl --kubeconfig="$lab/kubeconfig" "$@"; }
k() { kubectl --request-timeout=6s -n "$ns" "$@"; }
source tests/jump_runtime.sh
now_ms() {
  # /proc/uptime is a runner-local monotonic clock with 10 ms resolution.
  local ticks _
  read -r ticks _ < /proc/uptime
  printf '%s0\n' "${ticks/./}"
}
not_started() {
  jq -nc --arg reason "$1" '{event:"startup_not_run",reason:$reason}' >> "$evidence/profile.jsonl"
}
startup_wave=${MWC_CI_STARTUP_WAVE:-baseline}
restricted_ssh=true
psa=restricted
ttyd_image=''
via_jump=false
ssh_route='loopback kubectl port-forward'
poll_pair() {
  case $startup_wave in
    *-ab) waves+=("$1-per-sample" "$1-shared") ;;
    *-ba) waves+=("$1-shared" "$1-per-sample") ;;
  esac
}
reporter=tests/online-workspace-move/startup_report.py
rounds=${MWC_CI_STARTUP_ROUNDS:-1}
if [[ ! $rounds =~ ^[1-9][0-9]*$ ]]; then not_started invalid_startup_rounds; exit 1; fi
# shellcheck source=tests/online-workspace-move/startup-node-phases.sh
source tests/online-workspace-move/startup-node-phases.sh
# shellcheck source=tests/online-workspace-move/startup-scheduler-phases.sh
source tests/online-workspace-move/startup-scheduler-phases.sh
# shellcheck source=tests/online-workspace-move/startup-ssh-phases.sh
source tests/online-workspace-move/startup-ssh-phases.sh
# shellcheck source=tests/online-workspace-move/startup-object-snapshot.sh
source tests/online-workspace-move/startup-object-snapshot.sh
case $startup_wave in
  baseline) waves=(warmup 1 2 4); max_wave=4 ;;
  8) waves=(warmup 8); max_wave=8 ;;
  ramp) waves=(warmup 5 10 20); max_wave=20 ;;
  jump-ramp|jump-hot|jump-hot-standard|jump-worker-abba|jump-worker-baab)
    via_jump=true
    ssh_route=proxyjump
    max_wave=20
    if [[ $startup_wave == jump-hot-standard ]]; then
      if [[ ${MWC_CI_STARTUP_K3S:-false} != true ]]; then not_started standard_requires_native_k3s; exit 1; fi
      # The stock bootstrap starts sshd as root inside the Pod user namespace.
      restricted_ssh=false
      psa=baseline
      ttyd_image=ghcr.io/memeloop-online/memeloop-workspace-control-ttyd@sha256:cc408d2cb9c3fe457b206cffae4a15264ae15f037eac0b1f4dde86058d499012
    fi
    if [[ $startup_wave == jump-hot* ]]; then
      waves=(warmup {2,5,10,20}-"$startup_wave"-shared)
      hot_cycles=$rounds
      rounds=1
    elif [[ $startup_wave == jump-ramp ]]; then
      waves=(warmup 5-jump-shared 10-jump-shared 20-jump-shared)
    else
      if [[ $rounds != 1 ]]; then not_started use_fixed_jump_worker_plan; exit 1; fi
      arm_a=20-jump-32-shared arm_b=20-jump-4-shared
      case $startup_wave in
        jump-worker-abba) waves=(warmup "$arm_a" "$arm_b" "$arm_b-r2" "$arm_a-r2") ;;
        jump-worker-baab) waves=(warmup "$arm_b" "$arm_a" "$arm_a-r2" "$arm_b-r2") ;;
      esac
    fi
    ;;
  native-poll-ab|native-poll-ba) waves=(warmup); max_wave=20; poll_pair "$max_wave" ;;
  16|poll-ab|poll-ba)
    waves=(warmup-1 warmup-2)
    if [[ $startup_wave == 16 ]]; then waves+=(16); else poll_pair 16; fi
    max_wave=8
    nodes+=(move-worker2)
    ;;
  node-workers-ab)
    # shellcheck source=tests/online-workspace-move/benchmark-node-workers.sh
    source tests/online-workspace-move/benchmark-node-workers.sh
    max_wave=8
    ;;
  *) not_started unknown_startup_wave; exit 1 ;;
esac
if [[ $startup_wave == node-workers-ab ]]; then
  if [[ $rounds != 1 ]]; then not_started use_fixed_worker_abba_plan; exit 1; fi
  run_plan=$(jq -nc '$ARGS.positional|map({arm:.,workers:(.[:1]|tonumber),waves:["warmup",8]})' --args "${worker_arms[@]}")
else
  # Only repeat measured waves. Keep first-round filenames and keys stable.
  plan=("${waves[@]}")
  for ((round=2; round<=rounds; round++)); do
    for wave in "${plan[@]}"; do
      if [[ $wave != warmup* ]]; then waves+=("$wave-r$round"); fi
    done
  done
  run_plan=$(jq -nc '$ARGS.positional | map(. as $wave | try tonumber catch $wave)' --args "${waves[@]}")
fi

pool_hosts=$(jq -nc '$ARGS.positional' --args "${nodes[@]}")
jq -nc --arg sha "$GITHUB_SHA" --arg image "$image" --arg node "$node" --argjson nodes "$pool_hosts" --argjson plan "$run_plan" --arg runner "$runner" \
  --arg database "$database" --arg ssh_route "$ssh_route" --arg wave "$startup_wave" \
  --argjson restricted "$restricted_ssh" --arg psa "$psa" --arg ttyd "$ttyd_image" \
  '{event:"profile",startup_wave:$wave,restricted_ssh:$restricted,pod_security:$psa,ttyd_image:(if $restricted then null else $ttyd end),
    database:$database,source_sha:$sha,image:$image,node:$node,nodes:$nodes,runner:$runner,ssh_route:$ssh_route,clock:"client monotonic, 10 ms resolution; observed phase times are upper bounds",controller_clock:"wall clock relative to POST; Kubernetes condition times have second precision",storage:"XFS TopoLVM WaitForFirstConsumer",home_gib:2,tmp_gib:0,buildkit:false,request_scope:"template before CPU overcommit",requests:{cpu_millis:500,memory_mib:256},limits:{cpu_millis:2000,memory_mib:2048},run_plan:$plan}' \
  > "$evidence/profile.jsonl"
for target in "${nodes[@]}"; do
  k get node "$target" -o json | jq -c '{event:"node_allocatable",node:.metadata.name,allocatable:.status.allocatable}'
done >> "$evidence/profile.jsonl"
kubectl --request-timeout=6s -n topolvm-system get csistoragecapacities.storage.k8s.io -o json | jq -c --argjson nodes "$pool_hosts" --arg home "$home_class" --arg tmp "$tmp_class" '
  .items as $items | $nodes[] as $node |
  {event:"csi_capacity",node:$node,classes:[$items[] |
    select(.nodeTopology.matchLabels["topology.topolvm.io/node"]==$node and (.storageClassName==$home or .storageClassName==$tmp)) |
    {class:.storageClassName,capacity,maximumVolumeSize}]}
' >> "$evidence/profile.jsonl"
quantity='
  def bytes: capture("^(?<n>[0-9]+)(?<u>Ki|Mi|Gi|Ti)?$") |
    (.n|tonumber) * ({"Ki":1024,"Mi":1048576,"Gi":1073741824,"Ti":1099511627776}[.u//""]//1);
  def cpu_millis: if endswith("m") then rtrimstr("m")|tonumber else tonumber*1000 end;
'
# One 2 GiB claim per workspace in the Home pool. The optional larger wave
# checks scheduler requests using its warmup Pod rather than template CPU.
jq -se --arg home "$home_class" --argjson count "$max_wave" "$quantity"'
  ($count!=4 or (map(select(.event=="node_allocatable"))[0].allocatable |
    ((.cpu|cpu_millis) >= 2000)
    and ((.memory|bytes) >= 1073741824)))
  and all(.[]|select(.event=="csi_capacity")|.classes; any(.[];
    .class==$home and ((.capacity//"0"|bytes)>=(2147483648*$count))
    and ((.maximumVolumeSize//.capacity//"0"|bytes)>=2147483648)))
' "$evidence/profile.jsonl" >/dev/null || {
  not_started "insufficient_allocatable_or_advertised_capacity_for_wave_of_$max_wave"
  exit 1
}
if [[ ${MWC_CI_PUBLISH_PHASES:-false} == true ]]; then
  startup_publish_driver
elif [[ $startup_wave != node-workers-ab ]]; then
  startup_node_logging || printf '%s\n' '{"event":"node_debug_unavailable"}' >> "$evidence/profile.jsonl"
fi
k create namespace "$ns"
k label namespace "$ns" pod-security.kubernetes.io/enforce="$psa" \
  pod-security.kubernetes.io/enforce-version="$psa_version" \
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
helm=$data/linux-amd64/helm
fixture_chart serviceaccount-rbac "$via_jump" | k create -f -
token_duration=30m
if [[ $startup_wave == node-workers-ab ]]; then token_duration=55m; fi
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
if [[ $database == postgres ]]; then
  # Same PostgreSQL 17 fixture as CI, on a private, dynamically assigned port.
  set +x
  password=$(openssl rand -hex 32)
  pg=$(POSTGRES_PASSWORD="$password" docker run --rm -d -p 127.0.0.1::5432 \
    -e POSTGRES_DB=mwc_test -e POSTGRES_USER=postgres -e POSTGRES_PASSWORD postgres:17-bookworm)
  stop_postgres() { docker rm -f "$pg" >/dev/null || true; }
  trap stop_postgres EXIT
  if ! timeout 60 docker exec "$pg" sh -ec \
    'until pg_isready -q -h 127.0.0.1 -U postgres -d mwc_test; do sleep 1; done'; then
    not_started postgres_not_ready
    exit 1
  fi
  pg_address=$(docker port "$pg" 5432/tcp)
  export MWC_DATABASE_URL="postgresql://postgres:$password@$pg_address/mwc_test"
  unset password
else
  export MWC_DATABASE_URL="sqlite://$data/ci.sqlite?mode=rwc"
fi
export MWC_LISTEN_ADDRESS=127.0.0.1:0 MWC_INTERNAL_LISTEN_ADDRESS=127.0.0.1:0
export MWC_KUBERNETES_ENABLED=true MWC_WORKSPACE_CLUSTER_ACCESS=false MWC_TTYD_IMAGE=${ttyd_image:-unused.invalid/ttyd:ci}
export MWC_STORAGE_CLASS_NAME=$home_class MWC_SCRATCH_STORAGE_CLASS_NAME=$tmp_class
MWC_ENCRYPTION_KEY=$(openssl rand -base64 32)
MWC_INTERNAL_AUTH_TOKEN=$(openssl rand -hex 32)
if "$via_jump"; then
  prepare_jump "$data" "$lab/k3s" "$lab/k3s-data"
fi
export MWC_ENCRYPTION_KEY MWC_INTERNAL_AUTH_TOKEN
token=$(openssl rand -hex 32)
printf 'Authorization: Bearer %s\n' "$token" > "$data/api.header"
MWC_ADMIN_TOKEN="$token" "$bin" admin create-user --display-name 'Hosted startup CI' --system-admin > "$data/admin.log" 2>&1
unset token
: > "$data/controller.log"
controller_log_level=info,memeloop_workspace_control::kubernetes::client::apply=debug
KUBECONFIG="$data/controller.kubeconfig" RUST_LOG="$controller_log_level" "$bin" > "$data/controller.log" 2>&1 &
controller=$!
unset MWC_ENCRYPTION_KEY MWC_INTERNAL_AUTH_TOKEN
startup_snapshot_pid=''
startup_observer_pid=''
active_wave=''
active_pids=()
original_workers=''
stop_snapshot() {
  if [[ -n $startup_snapshot_pid ]]; then
    kill "$startup_snapshot_pid" 2>/dev/null || true
    wait "$startup_snapshot_pid" 2>/dev/null || true
    startup_snapshot_pid=''
  fi
  if [[ -n $startup_observer_pid ]]; then
    if ! wait "$startup_observer_pid"; then
      printf '%s\n' '{"event":"jump_observer_unavailable"}' >> "$startup_observer_log" || true
    fi
    startup_observer_pid=''
  fi
}
finish_controller() {
  local clock_file pid restore_failed=0
  stop_snapshot
  # Restore before a possibly slow interrupted-wave cleanup, while MWC is still up.
  if [[ -n $original_workers ]] && ! set_jump_workers restore "$original_workers"; then
    printf '%s\n' '{"event":"jump_worker_restore_failed"}' >> "$evidence/profile.jsonl"
    restore_failed=1
  fi
  if [[ -n $active_wave ]]; then
    for pid in "${active_pids[@]}"; do kill "$pid" 2>/dev/null || true; done
    for pid in "${active_pids[@]}"; do wait "$pid" || true; done
    cleanup_wave "$active_wave" "$active_count" || true
  fi
  kill "$controller" 2>/dev/null || true
  if [[ $database == postgres ]]; then stop_postgres; fi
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
  python3 "$reporter" report "$data" "$evidence" || {
    printf '%s\n' '{"event":"startup_summary_failed"}' >> "$evidence/profile.jsonl"
    return 1
  }
  if ((restore_failed)); then exit 1; fi
}
trap finish_controller EXIT
trap 'exit 143' TERM
trap 'exit 130' INT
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
api_header=$data/api.header
api() {
  local path=$1; shift
  curl -sS --noproxy '*' --max-time 10 -H "@$api_header" -H 'Content-Type: application/json' \
    "http://$address/api/v1/$path" "$@"
}
owner=$(api me --fail | jq -er '.user_id')
org=$(api organizations --fail -H 'Idempotency-Key: startup-org' -d \
  "$(jq -nc --arg owner "$owner" '{name:"Hosted startup CI",owner_user_id:$owner}')" | jq -er '.id')
api admin/node-pools/default --fail -X PUT -H 'Idempotency-Key: startup-pool' -d \
  "$(jq -nc --argjson hosts "$pool_hosts" '{display_name:"Hosted startup worker",placement:{selector:{},required_hosts:$hosts,preferred_hosts:[]},enabled:true}')" >/dev/null
api admin/images --fail -X PUT -H 'Idempotency-Key: startup-image' -d "$(jq -nc --arg image "$image" '{image:$image}')" >/dev/null
template=$(api templates --fail -H 'Idempotency-Key: startup-template' -d \
  "$(jq -nc --arg image "$image" --argjson restricted "$restricted_ssh" '{yaml:({apiVersion:"workspace.memeloop.dev/v1",kind:"WorkspaceTemplate",
    metadata:{name:(if $restricted then "Hosted Restricted Rust" else "Hosted Standard Rust" end)},
    spec:{image:$image,access_mode:"internal",restricted_ssh:$restricted,buildkit:false,
    workspace_user:"workspace",workspace_home:"/workspace",resources:{cpu_millis:2000,memory_mib:2048,gpu_count:0,disk_gib:2},
    pod_requests:{cpu_millis:500,memory_mib:256},storage_policy:{temporary_storage_gib:0}}}|tojson)}')" | jq -er '.id')
ssh-keygen -q -t ed25519 -N '' -f "$data/client"
if "$via_jump"; then
  start_jump "$data/controller.log"
  # Use a single ordinary member for every POST, status read and SSH login.
  token=$(openssl rand -hex 32)
  printf 'Authorization: Bearer %s\n' "$token" > "$data/member.header"
  printf '%s' "$token" | jq -Rs --arg org "$org" '
    {display_name:"Hosted jump member",token:.,organization_id:$org,organization_role:"member"}' |
    api admin/users --fail -H 'Idempotency-Key: startup-member' --data-binary @- >/dev/null
  unset token
  api_header=$data/member.header
  owner=$(api me --fail | jq -er --arg org "$org" '
    select(.system_admin==false and any(.memberships[]; .organization_id==$org and .role=="member")) | .user_id')
  register_jump_key "$data"
fi
mkdir "$data/created"
pg_sql() { docker exec -i "$pg" psql -XqAt -v ON_ERROR_STOP=1 -U postgres -d mwc_test; }
observe_queue() {
  if [[ $database == sqlite ]]; then
    python3 "$reporter" observe "$data"
    return
  fi
  # Match the reporter's first pending insert and first claim, using database time.
  pg_sql <<'SQL'
BEGIN;
CREATE TABLE ci_queue (workspace text PRIMARY KEY, job text, inserted timestamptz, claimed timestamptz);
CREATE FUNCTION ci_observe() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  IF TG_OP = 'INSERT' AND NEW.status = 'pending' THEN
    INSERT INTO ci_queue VALUES (NEW.workspace_id, NEW.id, clock_timestamp(), NULL)
      ON CONFLICT DO NOTHING;
  ELSIF TG_OP = 'UPDATE' AND NEW.status = 'running' THEN
    UPDATE ci_queue SET claimed = clock_timestamp()
      WHERE workspace = NEW.workspace_id AND job = NEW.id AND claimed IS NULL;
  END IF;
  RETURN NEW;
END;
$$;
CREATE TRIGGER ci_watch AFTER INSERT OR UPDATE OF status ON jobs
  FOR EACH ROW WHEN (NEW.kind = 'reconcile_workspace' AND NEW.workspace_id IS NOT NULL)
  EXECUTE FUNCTION ci_observe();
COMMIT;
SQL
}
observe_queue ||
  printf '%s\n' '{"event":"queue_observation_unavailable"}' >> "$evidence/profile.jsonl"

sample() {
  local wave=$1 index=$2 barrier=$3 target=$4 snapshot=$5 barrier_ms post_details
  local name="startup-$wave-$index" sample_dir="$data/$wave-$index" log="$evidence/$wave-$index.jsonl"
  local start deadline status id pod home tmp resources observed state='' port failure='' shell_result
  local pod_uid='' observed_uid phase_state condition pin_port host_alias login pv claim role scheduled_node
  local wall_us wall_ms read_started api_state last_not_ready_started last_not_ready_finished=''
  local forward_attempt=0 forward_file forward_started forward_listened forward_seen listener_pattern
  local ssh_started ssh_finished ssh_status ssh_result ssh_kind
  local ssh_details ssh_stage k_poll_started k_poll_finished k_decode_finished snapshot_ms
  local k_poll_count=0 timeout_state probe=false
  local -a ssh_debug=() ssh_command=()
  if [[ $wave != warmup* && ( $startup_wave == 16 || $startup_wave == *poll-* || -n $snapshot ) ]]; then
    probe=true
    ssh_debug=(-v)
  fi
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
  jq -nc --arg name "$name" --arg org "$org" --arg owner "$owner" --arg template "$template" --argjson jump "$via_jump" \
    --arg node "$target" --rawfile pub "$data/client.pub" '
    {organization_id:$org,owner_id:$owner,template_id:$template,name:$name,node_pool:"default",node_name:$node,
      inline_workspace_injections:[{key:"ci-ssh-key",kind:"ssh_public_key",target:"/workspace/.ssh/authorized_keys",
        value:{encoding:"utf8",value:$pub},sensitive:false,locked:false,version:1}]}
    + (if $jump then {user_injection_refs:[]} else {} end)
  ' > "$sample_dir/request.json"
  touch "$sample_dir/armed"
  until [[ -f $barrier ]]; do sleep 0.03; done
  read -r barrier_ms < "$barrier"
  deadline=$((SECONDS + 150))
  if [[ $wave == warmup* ]]; then deadline=$((SECONDS + 240)); fi
  start=$(now_ms)
  wall_us=${EPOCHREALTIME/./}
  wall_ms=$((wall_us / 1000))
  post_details="{\"target_node\":\"$target\",\"wave_offset_ms\":$((start - barrier_ms))}"
  # Persist the attempt even if interrupted in curl. Avoid a jq fork on the start line.
  printf '{"phase":"post","elapsed_ms":0,"details":%s}\n' "$post_details" >> "$log"
  if status=$(api workspaces -H "Idempotency-Key: $name" --data-binary "@$sample_dir/request.json" -o "$sample_dir/accepted.json" -w '%{http_code}'); then
    observed=$(now_ms)
    mark post_response "$observed" "{\"http\":$((10#$status))}"
  else
    local curl_exit=$?
    mark post_transport_failure "$(now_ms)" "{\"curl_exit\":$curl_exit}"
    return 1
  fi
  if [[ $status != 201 ]]; then mark post_rejected; return 1; fi
  if "$via_jump"; then
    # Cleanup uses a different, privileged caller for the member's workspaces.
    id=$(jq -er --slurpfile request "$sample_dir/request.json" '
      def identity: {name,organization_id,owner_id,template_id};
      .workspace | select(identity == ($request[0]|identity)) | .id' "$sample_dir/accepted.json")
  else
    id=$(jq -er '.workspace.id' "$sample_dir/accepted.json")
  fi
  pod=w-$(jq -er '.workspace.short_id' "$sample_dir/accepted.json")-0
  # Reserve each returned workspace once across concurrent samples and rounds.
  if ! mkdir "$data/created/$id" 2>/dev/null; then mark duplicate_workspace; return 1; fi
  home=workspace-data-$pod
  # Track the old name too: a second PVC is a regression, not a readiness prerequisite.
  tmp=${pod%-0}-scratch
  printf '%s\n' "$id" "$pod" "$home" "$tmp" > "$sample_dir/owned"
  printf '%s\t%s\t%s\t%s\n' "$id" "$wave" "$index" "$wall_ms" > "$sample_dir/observation-clock"
  mark admitted_placement "$observed" "$(jq -c '.workspace|{node_pool,node_name}' "$sample_dir/accepted.json")"
  if ! jq -e '.workspace | .resources.disk_gib==2 and .storage_policy.temporary_storage_gib==0' \
    "$sample_dir/accepted.json" >/dev/null; then mark unexpected_storage; return 1; fi

  while ((SECONDS < deadline)); do
    if "$probe"; then
      k_poll_started=$(now_ms)
      k_poll_count=$((k_poll_count + 1))
    fi
    if [[ -n $snapshot ]]; then
      if ! resources=$(startup_snapshot_read "$snapshot" "$pod" "$home" "$tmp"); then
        failure=snapshot_unavailable
        break
      fi
    elif ! resources=$(k get "pod/$pod" "pvc/$home" "pvc/$tmp" --ignore-not-found -o json); then
      failure=kubernetes_read
      break
    fi
    observed=$(now_ms)
    k_poll_finished=$observed
    state=$(jq -c --arg home "$home" --arg tmp "$tmp" '
      ([.items[]?|select(.kind=="Pod")][0]) as $pod |
      {pod:{uid:$pod.metadata.uid,created_at:$pod.metadata.creationTimestamp,
        host_users:$pod.spec.hostUsers,
        single_disk:([$pod.spec.volumes[]? | .persistentVolumeClaim.claimName // empty]==[$home]),
        node:$pod.spec.nodeName,conditions:[$pod.status.conditions[]?|select(.status=="True")|{type,at:.lastTransitionTime}],
        requests:[($pod.spec.containers[]?|{name,requests:.resources.requests,init:false}),
          ($pod.spec.initContainers[]?|{name,requests:.resources.requests,init:true})],
        init_finished:[$pod.status.initContainerStatuses[]?|{name,at:.state.terminated.finishedAt}],
        container_started:[$pod.status.containerStatuses[]?|
          select(.name=="workspace" or .name=="ssh-gateway" or .name=="ttyd")|
          {name,at:.state.running.startedAt,image_id:.imageID}],
        image_id:[$pod.status.containerStatuses[]?|select(.name=="workspace")|.imageID]},
      claims:[.items[]?|select(.kind=="PersistentVolumeClaim" and (.metadata.name==$home or .metadata.name==$tmp))|
        {role:(if .metadata.name==$home then "home" else "tmp" end),size:.spec.resources.requests.storage,
        phase:.status.phase,class:.spec.storageClassName,uid:.metadata.uid,created_at:.metadata.creationTimestamp,pv:.spec.volumeName}]}
    ' <<< "$resources")
    if "$probe"; then k_decode_finished=$(now_ms); fi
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
    if [[ -n $scheduled_node && $scheduled_node != "$target" ]]; then failure=wrong_node; break; fi
    ssh_command=()
    if "$via_jump"; then
      # Do not wait for a later Pod snapshot, preflight the route or retry a failed command.
      if [[ ${seen[mwc_ready]+x} && ! ${seen[strict_ssh]+x} ]]; then
        if ! host_alias=$(jq -er '.ssh_connection.alias' "$sample_dir/status.json") ||
          ! pin_jump "$sample_dir" "$data" "$sample_dir/status.json" "${pod%-0}" "$host_alias"; then
          failure=jump_config
          break
        fi
        ssh_command=(timeout 15 ssh "${ssh_debug[@]}" -T -F "$sample_dir/workspace-ssh-config" "$host_alias")
      fi
    elif [[ -n $scheduled_node && -s $sample_dir/known_hosts && ! ${seen[strict_ssh]+x} ]]; then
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
        ssh_command=(timeout 5 ssh "${ssh_debug[@]}" -T -F /dev/null -o BatchMode=yes -o ConnectTimeout=2 -o IdentitiesOnly=yes
          -o StrictHostKeyChecking=yes -o GlobalKnownHostsFile=/dev/null -o "UserKnownHostsFile=$sample_dir/known_hosts"
          -o "HostKeyAlias=$host_alias" -i "$data/client" -p "$port" "$login@127.0.0.1")
      fi
    fi
    if ((${#ssh_command[@]})); then
      ssh_started=$(now_ms)
      ssh_status=0
      shell_result=$("${ssh_command[@]}" 'id -u' 2> "$sample_dir/ssh.err") || ssh_status=$?
      ssh_finished=$(now_ms)
      if ((ssh_status != 0)); then
        ssh_result=ssh_error
      elif [[ $shell_result != 1000 ]]; then
        ssh_result=wrong_uid
      else
        ssh_result=success
      fi
      ssh_details="\"started_ms\":$((ssh_started - start)),\"result\":\"$ssh_result\",\"exit_code\":$ssh_status"
      if [[ $ssh_result == ssh_error ]]; then
        ssh_kind=$(python3 tests/online-workspace-move/startup_ssh.py "$ssh_status" \
          2>/dev/null < "$sample_dir/ssh.err") || ssh_kind=other
        ssh_details+=",\"ssh_error_kind\":\"$ssh_kind\""
      fi
      if "$via_jump"; then
        ssh_details+=',"route":"proxyjump"'
      else
        first ssh_forward_listening "$forward_listened" "{\"forward_attempt\":$forward_attempt}"
        first ssh_forward "$forward_seen"
        ssh_details+=",\"forward_attempt\":$forward_attempt,\"forward_listening_ms\":$((forward_listened - start))"
      fi
      if "$probe"; then
        ssh_stage=$(startup_ssh_stage "$sample_dir/ssh.err" "$ssh_result")
        ssh_details+=",\"ssh_stage\":\"$ssh_stage\",\"k_poll_started_ms\":$((k_poll_started - start)),\"k_poll_finished_ms\":$((k_poll_finished - start)),\"k_decode_finished_ms\":$((k_decode_finished - start))"
      fi
      if [[ -n $snapshot ]]; then
        snapshot_ms=$(jq -er .snapshot_ms <<< "$resources")
        ssh_details+=",\"k_snapshot_age_ms\":$((k_poll_finished - snapshot_ms))"
      fi
      if [[ $ssh_result == success ]]; then first strict_ssh "$ssh_finished"; fi
      mark ssh_attempt "$ssh_finished" "{$ssh_details}"
      if "$via_jump" && [[ $ssh_result != success ]]; then failure=$ssh_result; break; fi
    fi
    if [[ ${seen[strict_ssh]+x} && ${seen[mwc_ready]+x} && ${seen[PodScheduled]+x} && ${seen[PodReadyToStartContainers]+x} &&
      ${seen[Initialized]+x} && ${seen[Ready]+x} && ${seen[home_bound]+x} ]]; then
      if ! pv=$(jq -er 'select(.pod.host_users==false and .pod.single_disk and (.claims|length)==1) | .claims[0].pv' <<< "$state") ||
        ! k get "pv/$pv" -o json | jq -e --argjson state "$state" --arg home "$home_class" '
          $state.claims[0] as $claim |
          $claim.role=="home" and $claim.size=="2Gi" and $claim.class==$home and $claim.phase=="Bound" and
          .metadata.name==$claim.pv and .spec.claimRef.uid==$claim.uid and .spec.csi.driver=="topolvm.io"
        ' >/dev/null; then
        failure=unexpected_storage
        break
      fi
      mark observed_objects "$(now_ms)" "$state"
      if "$probe"; then mark startup_probe_count "$(now_ms)" "{\"object_reads\":$k_poll_count}"; fi
      mark startup_succeeded
      return 0
    fi
    sleep 0.5
  done
  if [[ -n $last_not_ready_finished ]]; then
    mark mwc_last_not_ready_get "$last_not_ready_finished" "{\"request_started_ms\":$((last_not_ready_started - start))}"
  fi
  # Reuse the last poll only on timeout. Never pass the raw Pod to mark or the artifact.
  if [[ -z $failure && -n $pod_uid ]] && timeout_state=$(
    jq -ce -L tests/online-workspace-move --arg uid "$pod_uid" --argjson ms "$((k_poll_finished - start))" --argjson state "$state" \
      -f tests/online-workspace-move/startup-pod-timeout.jq <<< "$resources" 2>/dev/null
  ); then
    state=$timeout_state
  fi
  if [[ -n $state ]]; then mark observed_objects "$(now_ms)" "$state"; fi
  if "$probe"; then mark startup_probe_count "$(now_ms)" "{\"object_reads\":$k_poll_count}"; fi
  mark startup_failed "$(now_ms)" "$(jq -nc --arg reason "${failure:-deadline}" --argjson seen "$(jq -cs '[.[].phase]' "$log")" '{reason:$reason,last_phases:$seen}')"
  return 1
}

cleanup_sample() {
  local wave=$1 index=$2 sample_dir="$data/$1-$2" log="$evidence/$1-$2.jsonl"
  local id pod home tmp status resources pvs deadline=$((SECONDS + 120)) start
  local -a owned objects
  start=$(now_ms)
  cleaned() {
    jq -nc --arg status "$1" --argjson elapsed "$(( $(now_ms) - start ))" \
      '{phase:"cleanup",status:$status,duration_ms:$elapsed}' >> "$log"
  }
  if [[ ! -s $sample_dir/owned ]]; then
    # A lost response can hide a committed create. Never POST again to discover it.
    if ! python3 "$reporter" recover "$data" "$sample_dir" > "$sample_dir/recovered"; then
      cleaned no_confirmed_workspace; return 1
    fi
    mv "$sample_dir/recovered" "$sample_dir/owned"
    printf '%s\n' '{"phase":"post_recovered"}' >> "$log"
  fi
  mapfile -t owned < "$sample_dir/owned"
  id=${owned[0]} pod=${owned[1]} home=${owned[2]} tmp=${owned[3]}
  objects=("pod/$pod" "pvc/$home" "pvc/$tmp")
  if "$via_jump"; then objects+=("service/${pod%-0}"); fi
  # Members cannot delete. Only the exact accepted/recovered request above gets an admin DELETE action.
  if ! status=$(api_header="$data/api.header" api "workspaces/$id/actions/delete" -X POST \
    -H "Idempotency-Key: delete-startup-$wave-$index" -o /dev/null -w '%{http_code}'); then cleaned delete_transport_failure; return 1; fi
  if [[ $status != 202 ]]; then cleaned delete_rejected; return 1; fi
  while ((SECONDS < deadline)); do
    if ! status=$(api "workspaces/$id" -o "$sample_dir/deleted.json" -w '%{http_code}'); then cleaned api_read_failed; return 1; fi
    if [[ $status == 404 ]] || { [[ $status == 200 ]] && jq -e '.workspace.state=="deleted"' "$sample_dir/deleted.json" >/dev/null; }; then
      if ! resources=$(k get "${objects[@]}" --ignore-not-found -o name); then cleaned kube_read_failed; return 1; fi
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

# Private, report-only projection for startup_report.py's recover and report
# commands. The controller and all MWC CLI calls continue to use PostgreSQL.
project_postgres() {
  pg_sql <<'SQL' > "$data/pg-report.jsonl" || return 1
SELECT json_build_array(id, short_id, installation_id, organization_id, owner_id, name, template_id)
  FROM workspaces WHERE installation_id = 'online-startup-ci';
SELECT to_regclass('ci_queue') IS NOT NULL AS observed \gset
\if :observed
SELECT json_build_array(workspace, extract(epoch FROM inserted)/86400, extract(epoch FROM claimed)/86400)
  FROM ci_queue;
\endif
SQL
  python3 -c '
import json, sqlite3, sys
with sqlite3.connect(sys.argv[1]) as db:
    db.execute("CREATE TABLE IF NOT EXISTS workspaces (id PRIMARY KEY, short_id, installation_id, organization_id, owner_id, name, template_id)")
    db.execute("CREATE TABLE IF NOT EXISTS ci_queue (workspace PRIMARY KEY, inserted, claimed)")
    for row in map(json.loads, sys.stdin):
        if len(row) == 7:
            db.execute("INSERT OR REPLACE INTO workspaces VALUES (?,?,?,?,?,?,?)", row)
        else:
            db.execute("INSERT OR REPLACE INTO ci_queue VALUES (?,?,?)", row)
' "$data/ci.sqlite" < "$data/pg-report.jsonl"
}

cleanup_wave() {
  local wave=$1 count=$2 i pid failed=0
  local -a cleaners=()
  if [[ $database == postgres ]]; then
    project_postgres || printf '%s\n' '{"event":"postgres_projection_unavailable"}' >> "$evidence/profile.jsonl"
  fi
  for ((i=1; i<=count; i++)); do cleanup_sample "$wave" "$i" & cleaners+=("$!"); done
  for pid in "${cleaners[@]}"; do wait "$pid" || failed=1; done
  return "$failed"
}

node_wave_capacity() {
  local warmup=$1 target=$2 wave=$3 per_node=$4 fit
  if ! fit=$(jq -nce --slurpfile profile "$evidence/profile.jsonl" --slurpfile warmup_rows "$evidence/$warmup-1.jsonl" \
    --slurpfile accepted "$data/$warmup-1/accepted.json" --arg warmup_name "$warmup" --arg node "$target" \
    --arg wave "$wave" --argjson per_node "$per_node" "$quantity"'
    ($warmup_rows[]|select(.phase=="observed_objects")|.details.pod.requests) as $containers |
    def effective($key; parse):
      [([$containers[]|select(.init|not)|(.requests[$key]//"0"|parse)]|add//0),
        ([$containers[]|select(.init)|(.requests[$key]//"0"|parse)]|max//0)]|max;
    ($profile[]|select(.event=="node_allocatable" and .node==$node)|.allocatable) as $alloc |
    {cpu_millis:effective("cpu";cpu_millis),memory_bytes:effective("memory";bytes),
      ephemeral_bytes:effective("ephemeral-storage";bytes),pods:1} as $pod |
    ($pod|map_values(. * $per_node)) as $need |
    {event:"wave_capacity",wave:(try ($wave|tonumber) catch $wave),node:$node,expected_on_node:$per_node,
      cpu_overcommit_ratio:$accepted[0].workspace.cpu_overcommit_ratio,
      effective_request_per_pod:$pod,total_requested:$need,
      fits_node_allocatable:(($alloc.cpu|cpu_millis)>=$need.cpu_millis and ($alloc.memory|bytes)>=$need.memory_bytes and
        ($alloc["ephemeral-storage"]|bytes)>=$need.ephemeral_bytes and ($alloc.pods|tonumber)>=$need.pods)}
    + (if $warmup_name=="warmup" then {} else {warmup:$warmup_name} end)
  '); then
    not_started "wave_${per_node}_capacity_evidence_unavailable"
    return 1
  fi
  printf '%s\n' "$fit" >> "$evidence/profile.jsonl"
  if ! jq -e '.fits_node_allocatable' <<< "$fit" >/dev/null; then
    not_started "wave_${per_node}_exceeds_node_allocatable"
    return 1
  fi
}

runner_resources() {
  local point=$1 wave=$2 cpu memory raw_device raw_free container_root container_device container_free pools
  cpu=$(nproc) || return 1
  memory=$(free -b | awk '$1=="Mem:" {print $7}') || return 1
  raw_device=$(stat -Lc %d "$lab") || return 1
  raw_free=$(df -B1 --output=avail "$lab" | awk 'NR==2 {print $1}') || return 1
  container_root=$(docker info --format '{{.DockerRootDir}}') || return 1
  container_device=$(sudo stat -Lc %d "$container_root") || return 1
  container_free=$(sudo df -B1 --output=avail "$container_root" | awk 'NR==2 {print $1}') || return 1
  pools=$(sudo lvs --reportformat json --units b --nosuffix -o vg_name,lv_size,data_percent,metadata_percent \
    mwc-ci-{1,2}-home/pool | jq -ce '[.report[].lv[] | (.vg_name|split("-")) as $vg |
      {worker:($vg[2]|tonumber),role:$vg[3],bytes:(.lv_size|tonumber),
      data_percent:(.data_percent|tonumber),metadata_percent:(.metadata_percent|tonumber)}] | select(length==2)') || return 1
  jq -nc --arg point "$point" --arg wave "$wave" --argjson cpu "$cpu" --argjson memory "$memory" \
    --argjson raw_device "$raw_device" --argjson raw_free "$raw_free" \
    --argjson container_device "$container_device" --argjson container_free "$container_free" --argjson pools "$pools" '
    {event:"runner_resources",wave:(if $wave=="16" then 16 else $wave end),point:$point,cpu_millis:($cpu*1000),memory_available_bytes:$memory,thin_pools:$pools,
      backings:([{device:$raw_device,purpose:"kind_kubelet_and_thin_backing",available_bytes:$raw_free},
        {device:$container_device,purpose:"docker_storage",available_bytes:$container_free}] |
        group_by(.device) | map({device:.[0].device,purposes:map(.purpose),available_bytes:(map(.available_bytes)|min)}))}
  ' >> "$evidence/profile.jsonl"
}

wave16_runner_capacity() {
  local wave=$1 fit
  if ! runner_resources before_wave "$wave" || ! fit=$(jq -sce --arg wave "$wave" '
    map(select(.event=="wave_capacity" and .wave==16)) as $nodes |
    select(($nodes|length)==2 and ($nodes|map(.node)|unique|length)==2) |
    (reduce ($nodes[].total_requested|to_entries[]) as $request ({};
      .[$request.key] += $request.value)) as $need |
    (map(select(.event=="runner_resources" and .point=="before_wave" and (.wave|tostring)==$wave))|last) as $runner |
    {event:"runner_capacity",wave:$runner.wave,total_requested:$need,checks:{
      cpu:($need.cpu_millis <= $runner.cpu_millis),memory:($need.memory_bytes <= $runner.memory_available_bytes),
      ephemeral:all($runner.backings[]; .available_bytes >= $need.ephemeral_bytes),
      thin_pool_space:all($runner.thin_pools[]; .data_percent < 100 and .metadata_percent < 100)}}
  ' "$evidence/profile.jsonl"); then
    not_started wave_16_runner_capacity_unavailable
    return 1
  fi
  printf '%s\n' "$fit" >> "$evidence/profile.jsonl"
  # Kubelet does not split the ephemeral request between its filesystems. When
  # separate, require that headroom on each; CSI checks the separate PVC quotas.
  if ! jq -e '.checks|all(.[]; .)' <<< "$fit" >/dev/null; then
    not_started wave_16_runner_capacity_insufficient
    return 1
  fi
}

image_cache() {
  if [[ ${MWC_CI_STARTUP_K3S:-false} == true ]]; then
    sudo env K3S_DATA_DIR="$lab/k3s-data" "$lab/k3s" crictl images -o json
  else
    docker exec "$1" crictl images -o json
  fi | jq -ce --arg image "$image" --arg ttyd "$ttyd_image" '
    def cached($ref): any(.[] | .repoDigests[]?; .==$ref);
    .images | arrays |
    {workspace:cached($image)} + (if $ttyd=="" then {} else {ttyd:cached($ttyd)} end) |
    {present:.,cache:(if all(.[]; .) then "warm" else "cold" end)}'
}

startup_metrics() {
  local internal
  internal=$(jq -Rr 'fromjson?|.fields|select(.message=="internal authorization listener started")|.actual_address' "$data/controller.log") || return 1
  [[ $internal == "${MWC_INTERNAL_LISTEN_ADDRESS%:*}:"* ]] || return 1
  curl -fsS --noproxy '*' --max-time 3 "http://$internal/metrics" |
    jq -Rsc --arg wave "$1" --arg point "$2" '
      [split("\n")[]|capture("^(?<key>mwc_jobs_(?:pending|oldest_pending_age_seconds|max_active_attempts)) (?<value>[0-9]+)$") |
        .value |= tonumber] | from_entries | {event:"queue_snapshot",wave:$wave,point:$point,metrics:.}
    ' >> "$evidence/profile.jsonl"
}

# Keep the admin header local to scaling calls. All measured requests use the Member.
jump_workers() {
  api_header="$data/api.header" api admin/scaling --fail "$@" | jq -er '.job_worker_concurrency | numbers'
}

set_jump_workers() {
  local wave=$1 requested=$2 applied readback
  applied=$(jump_workers -X PUT -d "{\"job_worker_concurrency\":$requested}") || return 1
  # The worker pool polls settings every second. Keep the refresh outside wave timing.
  if [[ $wave != restore ]]; then sleep 2; fi
  readback=$(jump_workers) || return 1
  jq -nc --arg wave "$wave" --argjson original "$original_workers" --argjson requested "$requested" \
    --argjson applied "$applied" --argjson readback "$readback" \
    '{event:"jump_worker_config",wave:$wave,original:$original,requested:$requested,applied:$applied,readback:$readback}' \
    >> "$evidence/profile.jsonl" || return 1
  [[ $applied == "$requested" && $readback == "$requested" ]]
}

run_startup_wave() {
  local wave=$1 count=$2 arm=${3:-} target barrier barrier_deadline i pid failed cache all_warm=true
  local snapshot=''
  local -a pids targets=("${nodes[@]}")
  if [[ -n ${4:-} ]]; then targets=("$4"); fi
  if [[ $wave == *-shared* ]]; then snapshot=$data/$wave.snapshot; fi
  for target in "${targets[@]}"; do
    cache=$(image_cache "$target") || cache='{"cache":"unknown"}'
    jq -nc --arg wave "$wave" --arg node "$target" --argjson cache "$cache" \
      '{event:"image_cache",wave:$wave,node:$node} + $cache' >> "$evidence/profile.jsonl"
    if ! jq -e '.cache=="warm"' <<< "$cache" >/dev/null; then all_warm=false; fi
  done
  if "$all_warm" && [[ $wave != warmup* ]]; then
    jq -nc --arg wave "$wave" '{event:"warm_image_present",wave:$wave}' >> "$evidence/profile.jsonl"
  fi
  startup_metrics "$wave" before || true
  barrier=$data/$wave.go
  pids=()
  for ((i=1; i<=count; i++)); do
    target=${targets[$(( (i - 1) * ${#targets[@]} / count ))]}
    sample "$wave" "$i" "$barrier" "$target" "$snapshot" & pids+=("$!")
  done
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
  if [[ -n $snapshot ]]; then
    startup_snapshot_loop "$snapshot" "$evidence/snapshot-polling.jsonl" "$wave" &
    startup_snapshot_pid=$!
    barrier_deadline=$((SECONDS + 15))
    until [[ -s $snapshot ]]; do
      if ((SECONDS >= barrier_deadline)) || ! kill -0 "$startup_snapshot_pid" 2>/dev/null; then
        kill "${pids[@]}" 2>/dev/null || true
        stop_snapshot
        for pid in "${pids[@]}"; do wait "$pid" || true; done
        not_started snapshot_initial_list_failed
        return 1
      fi
      sleep 0.03
    done
    if [[ ${GITHUB_EVENT_NAME:-} == workflow_dispatch && ${MWC_CI_JUMP_OBSERVE:-false} == true &&
          ${MWC_CI_STARTUP_K3S:-false} == true &&
          $via_jump == true && ( $count == 2 || $count == 5 ) ]]; then
      startup_observer_log=$evidence/jump-path-$wave.jsonl
      # The runner owns the evidence file; only the observer needs elevated reads.
      (
        exec sudo -n python3 -I tests/online-workspace-move/startup_jump_observe.py \
          "$lab" "$ns" "$wave" "$count" "$startup_snapshot_pid"
      ) > "$startup_observer_log" 2>/dev/null &
      startup_observer_pid=$!
    fi
  fi
  startup_node_phase_begin || printf '%s\n' '{"event":"node_phases_unavailable","point":"before_wave"}' >> "$evidence/profile.jsonl"
  jq -nc --arg wave "$wave" --argjson count "$count" \
    '{event:"wave_started",wave:$wave,expected:$count}' >> "$evidence/profile.jsonl"
  active_count=$count
  active_pids=("${pids[@]}")
  active_wave=$wave
  now_ms > "$barrier.pending"
  mv "$barrier.pending" "$barrier"
  failed=0
  for pid in "${pids[@]}"; do wait "$pid" || failed=1; done
  active_pids=()
  startup_node_phase_end
  stop_snapshot
  startup_metrics "$wave" after || true
  if [[ -n $arm ]]; then worker_wave_evidence "$arm" "$wave" "$count" || true; fi
  startup_node_phase_finish "$wave" "$count" || jq -nc --arg wave "$wave" '{event:"node_phases_unavailable",wave:$wave,point:"after_wave"}' >> "$evidence/profile.jsonl"
  if ((${#targets[@]} > 1)); then
    runner_resources before_cleanup "$wave" || jq -nc --arg wave "$wave" '{event:"runner_resources_unavailable",wave:$wave,point:"before_cleanup"}' >> "$evidence/profile.jsonl"
  fi
  startup_scheduler_phase_finish "$wave" "$count" 2>/dev/null ||
    printf '%s\n' 'scheduler evidence unavailable; continuing cleanup' >&2
  if [[ $startup_wave == jump-hot* && $wave != warmup && $failed == 0 ]]; then
    python3 tests/online-workspace-move/startup_hot.py "$data" "$evidence" "$address" "$ns" \
      "$wave" "$count" "$hot_cycles" "$owner" "$org" > "$evidence/hot-$wave.jsonl" || failed=1
  fi
  # Keep every sample alive until all wave probes have reached a terminal state.
  active_wave=''
  cleanup_wave "$wave" "$count" || failed=1
  jq -nc --arg wave "$wave" --argjson expected "$count" --argjson failed "$failed" \
    '{event:"wave_finished",wave:$wave,expected:$expected,passed:($failed==0)}' >> "$evidence/profile.jsonl"
  ((failed==0))
}

if [[ $startup_wave == node-workers-ab ]]; then
  benchmark_node_workers "$node" "$evidence"
elif ((${#nodes[@]} > 1)); then
  run_startup_wave warmup-1 1 '' "${nodes[0]}"
  run_startup_wave warmup-2 1 '' "${nodes[1]}"
  node_wave_capacity warmup-1 "${nodes[0]}" 16 8
  node_wave_capacity warmup-2 "${nodes[1]}" 16 8
  for wave in "${waves[@]:2}"; do
    wave16_runner_capacity "$wave"
    run_startup_wave "$wave" 16
  done
else
  if [[ $startup_wave == jump-worker-* ]]; then
    worker_baseline=$(jump_workers) || { not_started jump_worker_baseline_unavailable; exit 1; }
    jq -nc --argjson workers "$worker_baseline" \
      '{event:"jump_worker_baseline",wave:"warmup",job_worker_concurrency:$workers}' >> "$evidence/profile.jsonl"
  fi
  for wave in "${waves[@]}"; do
    count=${wave%%-*}; if [[ $wave == warmup ]]; then count=1; fi
    if [[ $wave != warmup && $max_wave -gt 4 ]]; then
      node_wave_capacity warmup "$node" "$wave" "$count"
    fi
    if [[ $startup_wave == jump-worker-* && $wave != warmup ]]; then
      # Arm the EXIT handler before PUT, including a lost update response.
      original_workers=$worker_baseline
      workers=${wave#20-jump-}
      set_jump_workers "$wave" "${workers%%-*}" || { not_started "worker_config_failed_$wave"; exit 1; }
    fi
    run_startup_wave "$wave" "$count"
  done
fi
