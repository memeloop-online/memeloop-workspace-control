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
helm template "$installation" deploy/helm/memeloop-workspace-control \
  --namespace "$ns" --show-only templates/serviceaccount-rbac.yaml \
  --set "installationId=$installation,secrets.encryptionSecretName=enc,secrets.internalAuthSecretName=auth" \
  --set-string "workspace.storageShrink.helperImage=$MWC_STORAGE_SHRINK_IMAGE,workspace.storageShrink.xattrPolicy=posix-user" \
  --set 'workspace.ttydImage=unused.invalid/ttyd:ci,jumpHost.enabled=false' | w apply -f -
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
api admin/images -X PUT -H 'Idempotency-Key: move-image' -d "$(jq -nc --arg image "$image" '{image:$image}')" >/dev/null
template=$(api templates -H 'Idempotency-Key: move-template' -d \
  "$(jq -nc --arg image "$image" '{yaml:({apiVersion:"workspace.memeloop.dev/v1",kind:"WorkspaceTemplate",
    metadata:{name:"CI move"},spec:{image:$image,access_mode:"internal",restricted_ssh:true,
    workspace_user:"workspace",workspace_home:"/workspace",resources:{cpu_millis:500,memory_mib:512,gpu_count:0,disk_gib:1},
    pod_requests:{cpu_millis:100,memory_mib:128},storage_policy:{temporary_storage_gib:1}}}|tojson)}')" | jq -er .id)
api workspaces -H 'Idempotency-Key: move-workspace' -d \
  "$(jq -nc --arg org "$org" --arg owner "$owner" --arg template "$template" \
    '{organization_id:$org,owner_id:$owner,template_id:$template,name:"ci-move",node_pool:"default",node_name:"move-worker"}')" > "$dir/created.json"
id=$(jq -er .workspace.id "$dir/created.json")
pod="w-$(jq -er .workspace.short_id "$dir/created.json")-0"
shrink="workspaces/$id/storage-shrink"
await_ready() {
  local until_s=$((SECONDS+360))
  while ((SECONDS < until_s)); do
    api "workspaces/$id" > "$dir/workspace.json"
    case $(jq -r .workspace.state "$dir/workspace.json") in ready) return;; failed) return 1;; esac
    sleep 1
  done
  return 1
}
exec_workspace() { w exec "$pod" -c workspace -- sh -euc "$@"; }
pod_node() { w get "pod/$pod" -o jsonpath='{.spec.nodeName}'; }
await_ready
test "$(pod_node)" = move-worker
exec_workspace 'for d in /workspace /tmp; do printf "before\n" > "$d/move-marker"; done; sync'
w get "pod/$pod" -o json > "$dir/original-pod.json"
for volume in home temporary; do
  mount=/tmp
  if [[ $volume == home ]]; then mount=/workspace; fi
  claim=$(jq -er --arg path "$mount" '
    . as $pod | (.spec.containers[]|select(.name=="workspace")|.volumeMounts[]|select(.mountPath==$path).name) as $v |
    .spec.volumes[]|select(.name==$v) |
    .persistentVolumeClaim.claimName // (select(.ephemeral != null) | $pod.metadata.name+"-"+$v)' "$dir/original-pod.json")
  w get pvc "$claim" -o json > "$dir/$volume-claim.json"
  kubectl get pv "$(jq -er .spec.volumeName "$dir/$volume-claim.json")" -o json |
    jq -e --slurpfile claim "$dir/$volume-claim.json" \
      'select(.spec.csi.driver=="topolvm.io") | {name:$claim[0].metadata.name,uid:$claim[0].metadata.uid,
        class:.spec.storageClassName,pv:.metadata.uid,handle:.spec.csi.volumeHandle}' \
      > "$dir/evidence/original-$volume.json"
done

for outcome in failed completed; do
  generation=$(jq -er .workspace.generation "$dir/workspace.json")
  op=$(api "$shrink" -H "Idempotency-Key: move-$outcome" -d \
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
  exec_workspace 'for d in /workspace /tmp; do grep -Fx before "$d/move-marker"; printf "%s\n" "$1" >> "$d/move-marker"; done; sync' sh "$op"
  if [[ $outcome == failed ]]; then
    # Reject only this operation's final Home exporter. Allow the seed, all
    # source restarts, and all subsequent operations on the same workspace.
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
  fi
  kill -CONT "$controller"
  until_s=$((SECONDS+760))
  while ((SECONDS < until_s)); do
    api "$shrink" > "$dir/operation.json"
    phase=$(jq -er .phase "$dir/operation.json")
    if [[ $phase == completed || $phase == failed ]]; then break; fi
    sleep 1
  done
  jq -e --arg op "$op" --arg outcome "$outcome" '.id==$op and .phase==$outcome' "$dir/operation.json" >/dev/null
  await_ready
  exec_workspace 'for d in /workspace /tmp; do grep -Fx "$1" "$d/move-marker"; done' sh "$op"
  if [[ $outcome == failed ]]; then
    test "$(pod_node)" = move-worker
    jq -e '.switched==false and (.error | contains("403"))' "$dir/operation.json" >/dev/null
    side=source
  else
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
    "$dir/operation.json" > "$dir/evidence/$outcome.json"
done
