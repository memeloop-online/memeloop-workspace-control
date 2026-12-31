#!/usr/bin/env bash
# Sourced by the two disposable hosted K3s fixtures. cluster uses the fixture
# kubeconfig; MWC itself runs with only the chart's namespaced controller grants.
fixture_chart() {
  local template=$1 jump_enabled=${2:-true}
  "$helm" template "$installation" deploy/helm/memeloop-workspace-control \
    --namespace "$ns" --show-only "templates/$template.yaml" \
    --set "installationId=$installation,secrets.encryptionSecretName=enc,secrets.internalAuthSecretName=auth" \
    --set 'serviceAccount.rbacScope=namespace,workspace.clusterAccess=false,workspace.ttydImage=unused.invalid/ttyd:ci' \
    --set "workspace.storageClassName=$home_class,workspace.scratchStorageClassName=$tmp_class" \
    --set "jumpHost.enabled=$jump_enabled,jumpHost.hostKeySecretName=jump-host,jumpHost.replicas=0" \
    --set 'jumpHost.image.repository=mwc-ssh-jump-ci,jumpHost.image.tag=latest,jumpHost.image.pullPolicy=Never'
}

jump_k() { cluster -n "$MWC_JUMP_HOST_NAMESPACE" "$@"; }

prepare_jump() {
  local private=$1 k3s_bin=$2 k3s_data=$3 gateway
  cluster -n kube-system rollout status deployment/coredns --timeout=90s
  gateway=$(ip -j -4 addr show dev cni0 | jq -er '.[0].addr_info[0].local')
  export MWC_INTERNAL_LISTEN_ADDRESS="$gateway:0" MWC_INTERNAL_SSH_VIA_JUMP=true
  export MWC_JUMP_HOST_NAMESPACE=mwc-jump-ci
  docker save mwc-ssh-jump-ci:latest |
    sudo env K3S_DATA_DIR="$k3s_data" "$k3s_bin" ctr --namespace k8s.io images import -
  # Keep the stock OpenSSH server outside the Restricted workspace namespace.
  cluster create namespace "$MWC_JUMP_HOST_NAMESPACE"
  ssh-keygen -q -t ed25519 -N '' -f "$private/ssh_host_ed25519_key"
  MWC_SSH_JUMP_HOST_PUBLIC_KEY=$(<"$private/ssh_host_ed25519_key.pub")
  export MWC_SSH_JUMP_HOST_PUBLIC_KEY
  jump_k create secret generic jump-host --from-file="$private/ssh_host_ed25519_key" \
    --from-file="$private/ssh_host_ed25519_key.pub"
  printf '%s' "$MWC_INTERNAL_AUTH_TOKEN" |
    jump_k create secret generic auth --from-file=internal-auth-token=/dev/stdin
  # Reserve the address for MWC before starting sshd with the actual auth listener.
  fixture_chart jump-host | jump_k create -f -
  MWC_SSH_PUBLIC_HOST=$(jump_k get "service/mwc-$installation-ssh-jump" -o jsonpath='{.spec.clusterIP}')
  export MWC_SSH_PUBLIC_HOST
}

start_jump() {
  local internal deployment="deployment/mwc-$installation-ssh-jump"
  internal=$(jq -Rner 'first(inputs | fromjson? | .fields |
    select(.message == "internal authorization listener started") | .actual_address)' "$1")
  jump_k set env "$deployment" "MWC_CONTROL_PLANE_URL=http://$internal"
  jump_k scale "$deployment" --replicas=1
  jump_k rollout status "$deployment" --timeout=90s
}

register_jump_key() {
  # The jump uses the caller's user key. Only the inline key goes into the workspace.
  ssh-keygen -q -t ed25519 -N '' -f "$1/jump-client"
  jq -n --rawfile key "$1/jump-client.pub" '
    {key:"ci-jump",kind:"ssh_public_key",target:"/workspace/.ssh/authorized_keys",
     value:{encoding:"utf8",value:$key},sensitive:false,locked:false,version:1}' |
    api "injections/user/$owner/ci-jump" --fail -X PUT -H 'Idempotency-Key: ci-jump' --data-binary @- >/dev/null
}

pin_jump() {
  local sample=$1 private=$2 status=$3 prefix=$4 alias=$5 host=${MWC_SSH_PUBLIC_HOST%:*}
  local pin=$host
  if [[ $host != "$MWC_SSH_PUBLIC_HOST" ]]; then pin="[$host]:${MWC_SSH_PUBLIC_HOST##*:}"; fi
  jq -er --arg key "$MWC_SSH_JUMP_HOST_PUBLIC_KEY" --arg host "$prefix.$ns.svc.cluster.local" \
    --arg jump "  ProxyJump access+${prefix#w-}@$MWC_SSH_PUBLIC_HOST" --arg alias "$alias" '
    select(.jump_host_key.public_key == $key) | .ssh_connection |
    select(.hostname == $host and .port == 2222 and .host_key_alias == $alias and
           (.config | split("\n") | index($jump) != null)) | .config' \
    "$status" > "$sample/workspace-ssh-config" || return 1
  cp "$sample/known_hosts" "$sample/jump-known-hosts" || return 1
  printf '%s %s\n' "$pin" "$MWC_SSH_JUMP_HOST_PUBLIC_KEY" >> "$sample/jump-known-hosts" || return 1
  # -F also applies to the ProxyJump subprocess. Keep the product Host block unchanged.
  printf 'Host %s\n  IdentityFile %s/jump-client\nHost %s\n  IdentityFile %s/client\n' \
    "$host" "$private" "$alias" "$private" >> "$sample/workspace-ssh-config" || return 1
  printf '%s\n' 'Host *' '  BatchMode yes' '  IdentitiesOnly yes' '  ConnectTimeout 5' \
    '  StrictHostKeyChecking yes' "  UserKnownHostsFile $sample/jump-known-hosts" \
    '  GlobalKnownHostsFile /dev/null' >> "$sample/workspace-ssh-config"
}
