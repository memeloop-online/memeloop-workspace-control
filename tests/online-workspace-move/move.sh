#!/usr/bin/env bash
# No externally supplied API, kubeconfig, identity, or workspace. The only API
# client below talks to the PR binary backed by a new private SQLite database.
set -euo pipefail
test "${GITHUB_ACTIONS:-}" = true
test "${RUNNER_ENVIRONMENT:-}" = github-hosted
umask 077
dir=$RUNNER_TEMP/online-move
export KUBECONFIG=$dir/kubeconfig
test "$(kubectl config current-context)" = kind-move
ns=memeloop-workspace-control
installation=online-move-ci
bin=$RUNNER_TEMP/online-move-bin/memeloop-workspace-control
MWC_STORAGE_SHRINK_IMAGE=$(<"$dir/helper-image")
w() { kubectl -n "$ns" "$@"; }
kubectl create namespace "$ns"
kubectl label namespace "$ns" "workspace.memeloop.dev/owner-installation=$installation" \
  app.kubernetes.io/managed-by=memeloop-workspace-control
# Default the ServiceAccount namespace without overriding the capacity Role in topolvm-system.
cp "$KUBECONFIG" "$dir/rbac.kubeconfig"
kubectl --kubeconfig="$dir/rbac.kubeconfig" config set-context --current --namespace="$ns"
helm template "$installation" deploy/helm/memeloop-workspace-control \
  --namespace "$ns" --show-only templates/serviceaccount-rbac.yaml \
  --set "installationId=$installation,secrets.encryptionSecretName=enc,secrets.internalAuthSecretName=auth" \
  --set-string "workspace.storageShrink.helperImage=$MWC_STORAGE_SHRINK_IMAGE,workspace.storageShrink.xattrPolicy=posix-user" \
  --set 'workspace.scratchStorageClassName=mwc-ci-scratch,workspace.scratchFallback.storageClassName=mwc-ci-fallback,workspace.scratchFallback.capacityNamespace=topolvm-system' \
  --set 'workspace.ttydImage=unused.invalid/ttyd:ci,jumpHost.enabled=false' | kubectl --kubeconfig="$dir/rbac.kubeconfig" apply -f -
w create token "mwc-$installation" --duration=1h > "$dir/controller.token"
kubectl config view --raw --minify --flatten -o json |
  jq --arg ns "$ns" --rawfile token "$dir/controller.token" '
    .contexts[0].context |= (.user="controller" | .namespace=$ns) |
    .users=[{name:"controller",user:{token:($token|rtrimstr("\n"))}}]
  ' > "$dir/controller.kubeconfig"
export MWC_INSTALLATION_ID=$installation MWC_INSTANCE_ID=$installation
export MWC_DATABASE_URL="sqlite://$dir/ci.sqlite?mode=rwc"
export MWC_LISTEN_ADDRESS=127.0.0.1:0 MWC_INTERNAL_LISTEN_ADDRESS=127.0.0.1:0
export MWC_KUBERNETES_ENABLED=true MWC_WORKSPACE_CLUSTER_ACCESS=false
export MWC_TTYD_IMAGE=unused.invalid/ttyd:ci MWC_STORAGE_CLASS_NAME=mwc-ci-home
export MWC_SCRATCH_STORAGE_CLASS_NAME=mwc-ci-scratch MWC_STORAGE_SHRINK_XATTR_POLICY=posix-user
# Exercise the same fallback-enabled startup guard on rollback and resume.
export MWC_SCRATCH_FALLBACK_STORAGE_CLASS_NAME=mwc-ci-fallback MWC_SCRATCH_FALLBACK_CAPACITY_NAMESPACE=topolvm-system
MWC_ENCRYPTION_KEY=$(openssl rand -base64 32)
MWC_INTERNAL_AUTH_TOKEN=$(openssl rand -hex 32)
export MWC_STORAGE_SHRINK_IMAGE MWC_ENCRYPTION_KEY MWC_INTERNAL_AUTH_TOKEN
token=$(openssl rand -hex 32)
printf 'Authorization: Bearer %s\n' "$token" > "$dir/api.header"
MWC_ADMIN_TOKEN="$token" "$bin" admin create-user --display-name CI --system-admin > "$dir/admin.log" 2>&1
KUBECONFIG="$dir/controller.kubeconfig" RUST_LOG=info "$bin" > "$dir/controller.log" 2>&1 & controller=$!
cleanup() {
  result=$?
  trap - EXIT
  if [[ -n ${recovery_cordoned_node:-} ]]; then kubectl uncordon "$recovery_cordoned_node" || true; fi
  kill -CONT "$controller" 2>/dev/null || true
  kill "$controller" 2>/dev/null || true
  if ((result)); then
    w get pods,pvc -o wide > "$dir/evidence/objects.txt" || true
    w get events -o custom-columns=OBJECT:.involvedObject.name,REASON:.reason \
      > "$dir/evidence/event-reasons.txt" || true
    # Only the scheduler's predicate messages, not arbitrary container events,
    # Pod environments, API headers, or termination messages.
    w get events --field-selector reason=FailedScheduling -o json |
      jq '[.items[] | {pod:.involvedObject.name,uid:.involvedObject.uid,message}]' \
      > "$dir/evidence/failed-scheduling.json" || true
    w get pods,pvc -o json | jq '[.items[] |
      if .kind=="Pod" then {pod:.metadata.name,node:.spec.nodeName,selector:.spec.nodeSelector,
        affinity:.spec.affinity.nodeAffinity,requests:[((.spec.initContainers//[])+.spec.containers)[]|{name,requests:.resources.requests}]}
      else {pvc:.metadata.name,class:.spec.storageClassName,size:.spec.resources.requests.storage,
        selectedNode:.metadata.annotations["volume.kubernetes.io/selected-node"],phase:.status.phase} end]' \
      > "$dir/evidence/scheduling-inputs.json" || true
    kubectl get nodes -o json | jq '[.items[] | {node:.metadata.name,hostname:.metadata.labels["kubernetes.io/hostname"],
      topology:(.metadata.labels|with_entries(select(.key|startswith("topology.topolvm.io/")))),
      capacity:(.metadata.annotations//{}|with_entries(select(.key|startswith("capacity.topolvm.io/")))),
      taints:.spec.taints,allocatable:.status.allocatable}]' > "$dir/evidence/node-scheduling.json" || true
    kubectl get csinodes -o json | jq '[.items[]|{node:.metadata.name,
      driver:[.spec.drivers[]?|select(.name=="topolvm.io")|{name,topologyKeys}]}]' \
      > "$dir/evidence/csi-registration.json" || true
    kubectl get csistoragecapacities.storage.k8s.io -A -o json | jq '[.items[] |
      select(.storageClassName=="mwc-ci-home" or .storageClassName=="mwc-ci-scratch") |
      {storageClassName,nodeTopology,capacity,maximumVolumeSize}]' > "$dir/evidence/csi-capacity.json" || true
  fi
  exit "$result"
}
trap cleanup EXIT
for i in {1..90}; do
  kill -0 "$controller"
  address=$(jq -Rr 'fromjson?|.fields|select(.message=="control plane listening")|.address' "$dir/controller.log")
  if [[ -n $address ]]; then break; fi
  sleep 1
done
[[ $address == 127.0.0.1:* ]]
api() {
  local path=$1; shift
  curl -fsS --max-time 15 -H "@$dir/api.header" -H 'Content-Type: application/json' \
    "http://$address/api/v1/$path" "$@"
}
owner=$(api me | jq -er '.user_id')
org=$(api organizations -H 'Idempotency-Key: move-org' -d \
  "$(jq -nc --arg id "$owner" '{name:"CI move",owner_user_id:$id}')" | jq -er .id)
api admin/node-pools/default -X PUT -H 'Idempotency-Key: move-pool' -d \
  '{"display_name":"CI nodes","placement":{"selector":{},"required_hosts":["move-worker","move-worker2"],"preferred_hosts":[]},"enabled":true}' >/dev/null
image=ghcr.io/memeloop-online/memeloop-workspace-control-workspace@sha256:93360d7ff4ab3d1c46e87eb156f3ba5c6367b0b5c816491a3f1d00e72aafd379
# The published sha-3962491 linux/amd64 manifest and its OCI config digest.
restart_image=ghcr.io/memeloop-online/memeloop-workspace-control-workspace@sha256:9719e4ef29c042a520cccff687edc709c78ad8917c72b26cd0cbf6466fad459a
restart_config=sha256:3db4feec139332f0c1267f09230c29acaecce49e6fcabfd05aff97b96a431df0
api admin/images -X PUT -H 'Idempotency-Key: move-image' -d "$(jq -nc --arg image "$image" '{image:$image}')" >/dev/null
api admin/images -X PUT -H 'Idempotency-Key: restart-image' -d "$(jq -nc --arg image "$restart_image" '{image:$image}')" >/dev/null
template=$(api templates -H 'Idempotency-Key: move-template' -d \
  "$(jq -nc --arg image "$image" '{yaml:({apiVersion:"workspace.memeloop.dev/v1",kind:"WorkspaceTemplate",
    metadata:{name:"CI move"},spec:{image:$image,access_mode:"internal",restricted_ssh:true,cpu_overcommit_ratio:10,
    workspace_user:"workspace",workspace_home:"/workspace",resources:{cpu_millis:500,memory_mib:512,gpu_count:0,disk_gib:1},
    pod_requests:{cpu_millis:100,memory_mib:128},storage_policy:{temporary_storage_gib:1}}}|tojson)}')" | jq -er .id)
ssh-keygen -q -t ed25519 -N '' -f "$dir/client"
# Seed an existing two-volume workspace in this runner's private database.
# Restore the validated template inside the insert transaction, before the
# worker can observe the queued job. Keep the real IDs, injections and jobs.
two_volume_fixture() {
  python3 - "$dir/ci.sqlite" "$1" <<'PY'
import sqlite3
import sys

with sqlite3.connect(f"file:{sys.argv[1]}?mode=rw", uri=True) as db:
    if sys.argv[2] == "install":
        db.execute("""
            CREATE TRIGGER ci_move_two_volumes AFTER INSERT ON workspaces
            WHEN NEW.installation_id = 'online-move-ci' AND NEW.name = 'ci-move'
            BEGIN
                UPDATE workspaces SET (disk_gib, temporary_storage_gib, template_snapshot_yaml) =
                    (SELECT disk_gib, temporary_storage_gib, template_yaml FROM workspace_templates
                     WHERE installation_id = NEW.installation_id AND id = NEW.template_id)
                WHERE id = NEW.id;
            END
        """)
    else:
        db.execute("DROP TRIGGER ci_move_two_volumes")
PY
}
two_volume_fixture install
api workspaces -H 'Idempotency-Key: move-workspace' -d \
  "$(jq -nc --arg org "$org" --arg owner "$owner" --arg template "$template" --rawfile pub "$dir/client.pub" \
    '{organization_id:$org,owner_id:$owner,template_id:$template,name:"ci-move",node_pool:"default",node_name:"move-worker",
      inline_workspace_injections:[{key:"ci-ssh-key",kind:"ssh_public_key",target:"/workspace/.ssh/authorized_keys",
        value:{encoding:"utf8",value:$pub},sensitive:false,locked:false,version:1},
        {key:"ci-recovery-config",kind:"config_file",target:"/workspace/ci-recovery.conf",
        value:{encoding:"utf8",value:"ci-recovery-original"},sensitive:false,locked:false,version:1}]}')" > "$dir/created.json"
two_volume_fixture remove
id=$(jq -er .workspace.id "$dir/created.json")
pod="w-$(jq -er .workspace.short_id "$dir/created.json")-0"
shrink="workspaces/$id/storage-shrink"
await_state() {
  local until_s=$((SECONDS+360))
  while ((SECONDS < until_s)); do
    api "workspaces/$id" > "$dir/workspace.json"
    case $(jq -r .workspace.state "$dir/workspace.json") in "$1") return;; failed) return 1;; esac
    sleep 1
  done
  return 1
}
exec_workspace() { w exec "$pod" -c workspace -- sh -euc "$@"; }
pod_node() { w get "pod/$pod" -o jsonpath='{.spec.nodeName}'; }
check_original_ssh() (
  local phase=$1 forward port alias login remote_port
  jq -e --slurpfile original "$dir/ssh.json" '.ssh_connection == $original[0]' "$dir/workspace.json" >/dev/null
  read -r alias login remote_port < <(jq -er '[.host_key_alias,.user,.port]|@tsv' "$dir/ssh.json")
  kubectl -n "$ns" port-forward --address=127.0.0.1 "pod/$pod" ":$remote_port" > "$dir/forward.log" 2>&1 &
  forward=$!
  trap 'kill "$forward" 2>/dev/null || true; wait "$forward" 2>/dev/null || true' EXIT
  for _ in {1..100}; do
    port=$(sed -nE 's/^Forwarding from 127\.0\.0\.1:([0-9]+) .*/\1/p' "$dir/forward.log")
    [[ -n $port ]] && break
    sleep 0.1
  done
  test -n "$port"
  timeout 15 ssh -T -F /dev/null -o BatchMode=yes -o IdentitiesOnly=yes -o StrictHostKeyChecking=yes \
    -o GlobalKnownHostsFile=/dev/null -o "UserKnownHostsFile=$dir/known_hosts" -o "HostKeyAlias=$alias" \
    -i "$dir/client" -p "$port" "$login@127.0.0.1" 'id -u' > "$dir/evidence/$phase-ssh-uid"
  cmp "$dir/expected-uid" "$dir/evidence/$phase-ssh-uid"
)
snapshot_volumes() {
  local phase=$1 pod_json=$2 volume mount claim
  for volume in home temporary; do
    mount=/tmp
    if [[ $volume == home ]]; then mount=/workspace; fi
    claim=$(jq -er --arg path "$mount" '
      (.spec.containers[]|select(.name=="workspace")|.volumeMounts[]|select(.mountPath==$path).name) as $v |
      .spec.volumes[]|select(.name==$v)|.persistentVolumeClaim.claimName' "$pod_json")
    w get pvc "$claim" -o json > "$dir/$volume-claim.json"
    kubectl get pv "$(jq -er .spec.volumeName "$dir/$volume-claim.json")" -o json |
      jq -e --slurpfile claim "$dir/$volume-claim.json" '
        $claim[0] as $pvc | select($pvc.status.phase=="Bound" and $pvc.metadata.deletionTimestamp==null and
          .spec.csi.driver=="topolvm.io" and .spec.claimRef.uid==$pvc.metadata.uid) |
        {name:$pvc.metadata.name,uid:$pvc.metadata.uid,class:.spec.storageClassName,pv:.metadata.uid,handle:.spec.csi.volumeHandle}' \
        > "$dir/evidence/$phase-$volume.json"
  done
}
await_state ready
test "$(pod_node)" = move-worker
jq -e '.workspace | .resources.disk_gib==1 and .storage_policy.temporary_storage_gib==1' \
  "$dir/workspace.json" >/dev/null
# Stop deletes the default scratch PVC, unlike a shared disk.
w get "pod/$pod" -o json > "$dir/before-stop-pod.json"
snapshot_volumes before-stop "$dir/before-stop-pod.json"
exec_workspace 'printf persistent > /workspace/ci-stop; touch /tmp/ci-stop /run/lock/ci-stop'
api "workspaces/$id/actions/stop" -X POST -H 'Idempotency-Key: move-stop' -o /dev/null
await_state stopped
scratch=$(jq -er .name "$dir/evidence/before-stop-temporary.json")
remaining=$(w get "pod/$pod" "pvc/$scratch" --ignore-not-found -o name)
test -z "$remaining"
api "workspaces/$id/actions/start" -X POST -H 'Idempotency-Key: move-start' -o /dev/null
await_state ready
test "$(pod_node)" = move-worker
exec_workspace 'grep -Fx persistent /workspace/ci-stop; test ! -e /tmp/ci-stop; test ! -e /run/lock/ci-stop'
exec_workspace 'mkdir /workspace/ci-inode; for d in /workspace /tmp; do printf "before\n" > "$d/move-marker"; done; sync'
w get "pod/$pod" -o json > "$dir/original-pod.json"
snapshot_volumes original "$dir/original-pod.json"
cmp "$dir/evidence/before-stop-home.json" "$dir/evidence/original-home.json"
jq -se '.[0].uid!=.[1].uid and .[0].pv!=.[1].pv and .[0].handle!=.[1].handle' \
  "$dir/evidence/before-stop-temporary.json" "$dir/evidence/original-temporary.json" >/dev/null
jq -se '.[0].class=="mwc-ci-home" and .[1].class=="mwc-ci-scratch" and
  .[0].uid!=.[1].uid and .[0].pv!=.[1].pv and .[0].handle!=.[1].handle' \
  "$dir/evidence/original-home.json" "$dir/evidence/original-temporary.json" >/dev/null

# Default TMP has no explicit binding. Using Stop here would delete the claim.
generation=$(jq -er '.workspace | select(.scratch_volume_binding==null) | .generation' "$dir/workspace.json")
restart_generation=$((generation+1))
api "workspaces/$id/image" -X PUT -H 'Idempotency-Key: restart-workspace-image' -d \
  "$(jq -nc --arg image "$restart_image" --argjson g "$generation" \
    '{image:$image,expected_generation:$g,restart:true}')" > "$dir/restart-accepted.json"
jq -e --arg image "$restart_image" --argjson g "$restart_generation" \
  '.workspace | .state=="restarting" and .generation==$g and .image==$image' "$dir/restart-accepted.json" >/dev/null
await_state ready
jq -e --arg image "$restart_image" --argjson g "$restart_generation" \
  '.workspace | .generation==$g and .image==$image and .scratch_volume_binding==null' "$dir/workspace.json" >/dev/null
w wait --for=condition=Ready "pod/$pod" --timeout=30s
w get "pod/$pod" -o json > "$dir/restarted-pod.json"
jq -e --arg image "$restart_image" --arg manifest "${restart_image##*@}" --arg config "$restart_config" \
  --arg g "$restart_generation" --slurpfile original "$dir/original-pod.json" '
  .metadata.uid!=$original[0].metadata.uid and .metadata.deletionTimestamp==null and
  .metadata.annotations["workspace.memeloop.dev/generation"]==$g and .spec.nodeName==$original[0].spec.nodeName and
  any(.spec.containers[]; .name=="workspace" and .image==$image) and
  any(.status.conditions[]; .type=="Ready" and .status=="True") and
  any(.status.containerStatuses[]; .name=="workspace" and .ready and
    (.imageID | endswith($manifest) or endswith($config)))' \
  "$dir/restarted-pod.json" >/dev/null
snapshot_volumes restarted "$dir/restarted-pod.json"
for volume in home temporary; do
  cmp "$dir/evidence/original-$volume.json" "$dir/evidence/restarted-$volume.json"
done
marker_checksum=$(printf 'before\n' | sha256sum | cut -d ' ' -f 1)
exec_workspace 'for d in /workspace /tmp; do printf "%s  %s\n" "$1" "$d/move-marker" | sha256sum --check --status; done' sh "$marker_checksum"
jq --slurpfile original "$dir/original-pod.json" --slurpfile accepted "$dir/restart-accepted.json" \
  --slurpfile ready "$dir/workspace.json" '
  {old_pod_uid:$original[0].metadata.uid,new_pod_uid:.metadata.uid,node:.spec.nodeName,
   accepted:($accepted[0].workspace|{state,generation,image}), ready:($ready[0].workspace|{state,generation}),
   image_id:(.status.containerStatuses[]|select(.name=="workspace")|.imageID)}' \
  "$dir/restarted-pod.json" > "$dir/evidence/restarted-pod.json"

jq -e '.ssh_connection' "$dir/workspace.json" > "$dir/ssh.json"
jq -er '.known_hosts_entry' "$dir/ssh.json" > "$dir/known_hosts"
exec_workspace 'id -u workspace' > "$dir/expected-uid"
check_original_ssh original
for scenario in denied completed; do
  outcome=failed
  if [[ $scenario == completed ]]; then outcome=completed; fi
  generation=$(jq -er .workspace.generation "$dir/workspace.json")
  op=$(api "$shrink" -H "Idempotency-Key: move-$scenario" -d \
    "$(jq -nc --argjson g "$generation" '{expected_generation:$g,move_to:{node_pool:"default",node_name:"move-worker2"}}')" | jq -er .id)
  prefix=move-${op//-/}
  # Pause only the external CI controller process once the exporter exists.
  # Helpers finish the authenticated seed normally; the pause makes the
  # observation deterministic even for a tiny fixture. No product clock edits.
  w wait --for=create "pod/$prefix-export" --timeout=5m
  kill -STOP "$controller"
  original_pod=$(w get "pod/$pod" -o jsonpath='{.metadata.uid}')
  exec_workspace 'for d in /workspace /tmp; do test "$(stat -f -c %T "$d")" = xfs; grep -Fx before "$d/move-marker"; done'
  w wait --for=jsonpath='{.status.phase}'=Succeeded "pod/$prefix-export" "pod/$prefix-import" --timeout=5m
  test "$(pod_node)" = move-worker
  test "$(w get "pod/$pod" -o jsonpath='{.metadata.uid}')" = "$original_pod"
  for volume in home temporary; do
    w get "pvc/$prefix-$volume-seed" -o json | jq -e \
      '.spec.dataSource.kind=="PersistentVolumeClaim" and .status.phase=="Bound"' >/dev/null
  done
  if [[ $scenario == completed ]]; then
    # TopoLVM mounts the device directly. Match the live Home's RW filesystem
    # at CSI publish time; both container mounts and the seed PVC stay read-only.
    source_claim=$(w get "pvc/$prefix-home-seed" -o jsonpath='{.spec.dataSource.name}')
    w get "pod/$prefix-export" -o json | jq --arg name "$prefix-identity" \
      --arg source "$source_claim" --arg seed "$prefix-home-seed" --arg code '
import os
import sys
sys.path.insert(0, "/usr/local/lib/mwc")
from storage_delta import directory_identity
for root in ("/home-volume", "/seed-volume"):
    assert os.statvfs(root).f_flag & os.ST_RDONLY
original = directory_identity("/home-volume", "ci-inode")
snapshot = directory_identity("/seed-volume", "ci-inode")
assert original[0] != snapshot[0] and original[1:] == snapshot[1:]
' '
      .spec as $s | {apiVersion:"v1",kind:"Pod",metadata:{name:$name},spec:{
        restartPolicy:"Never",automountServiceAccountToken:false,nodeSelector:$s.nodeSelector,
        securityContext:$s.securityContext,containers:[{name:"identity",image:$s.containers[0].image,
          securityContext:$s.containers[0].securityContext,command:["/usr/bin/python3","-I","-c",$code],
          volumeMounts:[{name:"home",mountPath:"/home-volume",readOnly:true},
                        {name:"seed",mountPath:"/seed-volume",readOnly:true}]}],
        volumes:[{name:"home",persistentVolumeClaim:{claimName:$source}},
                 {name:"seed",persistentVolumeClaim:{claimName:$seed,readOnly:true}}]}}' | w create -f -
    w wait --for=jsonpath='{.status.phase}'=Succeeded "pod/$prefix-identity" --timeout=90s
    w delete "pod/$prefix-identity" --wait=true
  fi
  exec_workspace 'for d in /workspace /tmp; do grep -Fx before "$d/move-marker"; printf "%s\n" "$1" >> "$d/move-marker"; done; sync' sh "$op"
  if [[ $scenario == denied ]]; then
    # Reproduce a field-manager conflict on the original workspace before
    # rollback. Modify only the fixture's generated non-secret file slot.
    files="${pod%-0}-files-config"
    w get configmap "$files" -o json | jq -e \
      '.data | with_entries(select(.value == "ci-recovery-original")) | select(length == 1)' \
      > "$dir/original-injected-files.json"
    w patch configmap "$files" --type=merge --field-manager=kubectl-patch \
      -p "$(jq -c '{data:map_values(. + "\n")}' "$dir/original-injected-files.json")"
  fi
  # Exercise both recovery choices against a real admission denial.
  {
    jq -n --arg name "$prefix-delta-home-export" --arg ns "$ns" '
      {apiVersion:"admissionregistration.k8s.io/v1",kind:"ValidatingAdmissionPolicy",
       metadata:{name:"ci-final-denial"},spec:{failurePolicy:"Fail",matchConstraints:{resourceRules:[
       {apiGroups:[""],apiVersions:["v1"],operations:["CREATE"],resources:["pods"]}]},
       validations:[{expression:("object.metadata.namespace != "+($ns|tojson)+" || object.metadata.name != "+($name|tojson)),
       reason:"Forbidden",message:"CI final exporter denial"}]}}' | kubectl create -f -
    kubectl create -f - <<'YAML'
apiVersion: admissionregistration.k8s.io/v1
kind: ValidatingAdmissionPolicyBinding
metadata: {name: ci-final-denial}
spec: {policyName: ci-final-denial, validationActions: [Deny]}
YAML
    for i in {1..30}; do
      if ! w run "$prefix-delta-home-export" --image=unused.invalid/ci --restart=Never --dry-run=server \
        > "$dir/denial.log" 2>&1 && grep -Fq 'CI final exporter denial' "$dir/denial.log"; then break; fi
      sleep 1
    done
    grep -Fq 'CI final exporter denial' "$dir/denial.log"
  }
  kill -CONT "$controller"
  if [[ $scenario == completed && ${MWC_CI_CUTOVER_TIMEOUT:-false} == true ]]; then
    # The same operation must finish even beyond the former cutover deadline.
    w wait --for=delete "pod/$pod" --timeout=2m
    kill -STOP "$controller"
    paused=$SECONDS
    while ((SECONDS - paused < 605)); do sleep 10; done
    kill -CONT "$controller"
  fi
  resumed=$SECONDS
  until_s=$((SECONDS+760))
  requested=false
  while ((SECONDS < until_s)); do
    api "$shrink" > "$dir/operation.json"
    phase=$(jq -er .phase "$dir/operation.json")
    if [[ $phase == copying && $requested == false ]] &&
      jq -e --arg id "$op" '.id==$id and .switched==false and (.error // "" | contains("403"))' "$dir/operation.json" >/dev/null; then
      for volume in home temporary; do
        read -r claim uid < <(jq -er --arg v "$volume" '.[$v].destination|[.claim_name,.claim_uid]|@tsv' "$dir/operation.json")
        test "$(w get "pvc/$claim" -o jsonpath='{.metadata.uid}')" = "$uid"
      done
      kubectl delete validatingadmissionpolicybinding ci-final-denial
      kubectl delete validatingadmissionpolicy ci-final-denial
      jq '[.home.destination.claim_uid,.temporary.destination.claim_uid]' "$dir/operation.json" > "$dir/paused-uids.json"
      api "$shrink/recover" -H "Idempotency-Key: recover-$op" \
        -d "$(jq -nc --arg id "$op" --arg s "$scenario" '{operation_id:$id,rollback:($s=="denied")}')" |
        jq -e --arg id "$op" --arg s "$scenario" \
          '.id==$id and .phase==(if $s=="denied" then "rolling_back" else "copying" end)' >/dev/null
      requested=true
    fi
    if [[ $phase == completed || $phase == failed ]]; then break; fi
    sleep 1
  done
  test "$requested" = true
  jq -e --arg op "$op" --arg outcome "$outcome" '.id==$op and .phase==$outcome' "$dir/operation.json" >/dev/null
  await_state ready
  check_original_ssh "$scenario"
  if [[ $scenario == denied ]]; then
    w get configmap "$files" -o json | jq -e --slurpfile original "$dir/original-injected-files.json" \
      '.data[$original[0] | keys[0]] == "ci-recovery-original"' >/dev/null
  fi
  printf '%s\n' "$((SECONDS-resumed))" > "$dir/evidence/$scenario-controller-resume-to-ssh-seconds"
  exec_workspace 'for d in /workspace /tmp; do grep -Fx "$1" "$d/move-marker"; done' sh "$op"
  if [[ $outcome == failed ]]; then
    test "$(pod_node)" = move-worker
    expected_error=403
    jq -e --arg error "$expected_error" '.switched==false and (.error | contains($error))' "$dir/operation.json" >/dev/null
    side=source
  else
    jq -e --slurpfile uids "$dir/paused-uids.json" \
      '[.home.destination.claim_uid,.temporary.destination.claim_uid]==$uids[0]' "$dir/operation.json" >/dev/null
    test "$(pod_node)" = move-worker2
    jq -e '.switched and all(.home,.temporary; .verified and (.digest|length)==64 and
      .source_volume.csi_volume_handle != .destination_volume.csi_volume_handle)' "$dir/operation.json" >/dev/null
    side=destination
  fi
  w get "pod/$pod" -o json > "$dir/current-pod.json"
  for volume in home temporary; do
    jq -e --arg v "$volume" --slurpfile orig "$dir/evidence/original-$volume.json" '
      .[$v] | [.source.claim_name,.source.claim_uid,.source_volume.storage_class_name,.source_volume.pv_uid,.source_volume.csi_volume_handle]
      == [$orig[0].name,$orig[0].uid,$orig[0].class,$orig[0].pv,$orig[0].handle]' "$dir/operation.json" >/dev/null
    # Success retains both originals too; this fixture never confirms reclaim.
    original=$(jq -er .name "$dir/evidence/original-$volume.json")
    test "$(w get pvc "$original" -o jsonpath='{.metadata.uid}')" = "$(jq -er .uid "$dir/evidence/original-$volume.json")"
    read -r claim uid < <(jq -er --arg v "$volume" --arg side "$side" '.[$v][$side]|[.claim_name,.claim_uid]|@tsv' "$dir/operation.json")
    test "$(w get "pvc/$claim" -o jsonpath='{.metadata.uid}')" = "$uid"
    jq -e --arg claim "$claim" 'any(.spec.volumes[]; .persistentVolumeClaim.claimName==$claim)' "$dir/current-pod.json" >/dev/null
  done
  jq '{id,phase,switched,home:{verified:.home.verified,source:.home.source_volume,destination:.home.destination_volume},
    temporary:{verified:.temporary.verified,source:.temporary.source_volume,destination:.temporary.destination_volume}}' \
    "$dir/operation.json" > "$dir/evidence/$scenario.json"
done

# Reuse the moved workspace. Re-adopt its mounted Home to advance intent without
# changing the already-applied StatefulSet, as in an in-place Home adoption.
set_name=${pod%-0}
w get "statefulset/$set_name" -o json > "$dir/recovery-set.json"
jq -e '.spec.template.spec.nodeName == null' "$dir/recovery-set.json" >/dev/null
set_uid=$(jq -er .metadata.uid "$dir/recovery-set.json")
gen_key=workspace.memeloop.dev/generation
applied=$(jq -er --arg key "$gen_key" '.spec.template.metadata.annotations[$key]|tonumber' "$dir/recovery-set.json")
old_uid=$(jq -er .metadata.uid "$dir/current-pod.json")
revision=$(jq -er '.metadata.labels["controller-revision-hash"]' "$dir/current-pod.json")
node=$(jq -er .spec.nodeName "$dir/current-pod.json")
snapshot_volumes before-recovery "$dir/current-pod.json"
generation=$(jq -er '.workspace | select(.state=="ready") | .generation' "$dir/workspace.json")
if ((applied == generation)); then
  payload=$(jq -ec --argjson g "$generation" '.workspace.home_volume_binding |
    {namespace,claim_name,claim_uid,capacity_gib,expected_generation:$g}' "$dir/workspace.json")
  api "workspaces/$id/home-pvc" -X PUT -H 'Idempotency-Key: adopt-mounted-home' -d "$payload" > "$dir/adopted.json"
  generation=$(jq -er --argjson g "$generation" '.workspace | select(.state=="ready" and .generation==($g+1)) | .generation' "$dir/adopted.json")
fi
((applied < generation))
w get "pod/$pod" -o json | jq -e --arg uid "$old_uid" --arg key "$gen_key" --arg applied "$applied" '
  .metadata.uid==$uid and .metadata.annotations[$key]==$applied and
  any(.status.conditions[]; .type=="Ready" and .status=="True")' >/dev/null
kubectl get node "$node" -o json | jq -e '.spec.unschedulable != true' >/dev/null

# Hold the replacement Pending until the real controller has parked recovery.
recovery_log_start=$((1 + $(wc -l < "$dir/controller.log")))
recovery_event() {
  tail -n "+$recovery_log_start" "$dir/controller.log" | jq -Rnce \
    --arg message "$1" --arg workspace "$id" --arg job "${2:-}" '
    [inputs | fromjson? | select(.fields.message==$message and
      (.fields.workspace_id|contains($workspace)) and ($job=="" or .fields.job_id==$job))] | last // empty'
}
recovery_cordoned_node=$node
kubectl cordon "$node"
w delete "pod/$pod" --wait=false
observed_pending=false
for _ in {1..45}; do
  if parked=$(recovery_event 'workspace readiness job parked') &&
    w get "pod/$pod" -o json > "$dir/pending-replacement.json" 2>/dev/null &&
    jq -e --arg old "$old_uid" --arg set "$set_uid" '
      .metadata.uid!=$old and any(.metadata.ownerReferences[]; .controller and .uid==$set) and
      .status.phase=="Pending" and (.spec.nodeName==null)' "$dir/pending-replacement.json" >/dev/null; then
    observed_pending=true; break
  fi
  sleep 1
done
test "$observed_pending" = true
api "workspaces/$id" | jq -e --argjson g "$generation" '.workspace | .state=="starting" and .generation==$g' >/dev/null
job=$(jq -er .fields.job_id <<< "$parked")
deadline=$(jq -er .fields.wake_at <<< "$parked")
# Read only this fixture's parked job; an ordinary start job cannot pass.
python3 - "$dir/ci.sqlite" "$job" "$generation" "$deadline" <<'PY'
import sqlite3
import sys

path, job, generation, deadline = sys.argv[1:]
with sqlite3.connect(f"file:{path}?mode=ro", uri=True) as db:
    row = db.execute("""SELECT status, available_at,
        json_extract(payload_json,'$.runtime_observation'),
        json_extract(payload_json,'$.reconciled_generation') FROM jobs WHERE id=?""", (job,)).fetchone()
assert row == ("pending", int(deadline), 1, int(generation)), row
PY
kubectl uncordon "$node"
recovery_cordoned_node=
await_state ready
awakened=$(recovery_event 'workspace readiness job awakened' "$job")
awakened_at=$(jq -er .timestamp <<< "$awakened")
jq -e --argjson g "$generation" '.fields.generation==$g' <<< "$awakened" >/dev/null
execution=$(recovery_event 'workspace readiness job execution started' "$job")
execution_at=$(jq -er .timestamp <<< "$execution")
committed=$(recovery_event 'workspace observation committed')
jq -e --argjson g "$generation" '.fields | .generation==$g and .state=="Ready"' <<< "$committed" >/dev/null
committed_at=$(jq -er .timestamp <<< "$committed")
parked_at=$(jq -er .timestamp <<< "$parked")
for at in "$awakened_at" "$execution_at" "$committed_at"; do
  test "$(date -u -d "$at" +%s)" -lt "$deadline"
done
execution_ns=$(date -u -d "$execution_at" +%s%N)
(( $(date -u -d "$parked_at" +%s%N) <= execution_ns && execution_ns <= $(date -u -d "$committed_at" +%s%N) ))
# An early wake followed by another park does not prove an early Ready commit.
test "$(recovery_event 'workspace readiness job parked' "$job" | jq -er .timestamp)" = "$parked_at"
jq -e --argjson g "$generation" '.workspace | .state=="ready" and .generation==$g' "$dir/workspace.json" >/dev/null

uid=$(jq -er .metadata.uid "$dir/pending-replacement.json")
w get "pod/$pod" -o json > "$dir/recovered-pod.json"
jq -e --arg uid "$uid" --arg set "$set_uid" --arg revision "$revision" --arg node "$node" \
  --arg key "$gen_key" --arg applied "$applied" '
  .metadata.uid==$uid and .metadata.labels["controller-revision-hash"]==$revision and
  .metadata.annotations[$key]==$applied and .spec.nodeName==$node and
  any(.metadata.ownerReferences[]; .controller and .uid==$set) and
  any(.status.conditions[]; .type=="Ready" and .status=="True")' "$dir/recovered-pod.json" >/dev/null
snapshot_volumes after-recovery "$dir/recovered-pod.json"
for volume in home temporary; do
  cmp "$dir/evidence/before-recovery-$volume.json" "$dir/evidence/after-recovery-$volume.json"
done
exec_workspace 'for d in /workspace /tmp; do grep -Fx "$1" "$d/move-marker"; done' sh "$op"
jq -n --arg timestamp "$awakened_at" --arg committed "$committed_at" --argjson deadline "$deadline" \
  --argjson applied "$applied" --argjson desired "$generation" \
  '{awakened_at:$timestamp,committed_ready_at:$committed,scheduled_fallback_epoch:$deadline,applied_generation:$applied,
    desired_generation:$desired,replaced_pod_ready:true,both_volumes_preserved:true}' > "$dir/evidence/runtime-recovery.json"
