#!/usr/bin/env bash
# Runs only in the opt-in, disposable GitHub-hosted K3s job.
set -Eeuo pipefail
test "${GITHUB_ACTIONS:-}" = true
test "${RUNNER_ENVIRONMENT:-}" = github-hosted
umask 077
dir=${1:?a dedicated runner directory is required}
image=ghcr.io/memeloop-online/memeloop-workspace-control-workspace-rust@sha256:bf8fe7a669283da38740f9e39b991aa95becafc5af72183b0d31c1a84c6091d6
unit=mwc-restricted-ssh-ci
k3s=$dir/k3s
kubeconfig=$dir/kubeconfig.yaml
fixture=$dir/fixture.json
mkdir -p "$dir"
for key in client host wrong; do
  ssh-keygen -q -t ed25519 -N '' -f "$dir/$key"
done
MWC_RESTRICTED_SSH_FIXTURE_DIR="$dir" MWC_RESTRICTED_SSH_IMAGE="$image" \
  cargo test --locked --all-features --test kubernetes_resources export_restricted_ssh_runtime_fixture -- --exact

# Same verified public K3s release as the existing flannel acceptance.
curl -fsSL --retry 2 -o "$k3s" https://github.com/k3s-io/k3s/releases/download/v1.36.2%2Bk3s1/k3s
printf '%s  %s\n' 65a55ec56c24eab44383086166ec620a491952b7e23941a49ddca6e8a4c4b4de "$k3s" | sha256sum -c
chmod +x "$k3s"
ns=$(jq -er '.statefulSet.metadata.namespace' "$fixture")
pod=$(jq -er '.statefulSet.metadata.name + "-0"' "$fixture")
forward_pid=
k() { sudo "$k3s" kubectl --kubeconfig "$kubeconfig" --namespace "$ns" "$@"; }
cleanup() {
  local code=$?
  if [[ -n $forward_pid ]]; then kill "$forward_pid" 2>/dev/null || true; fi
  if ((code != 0)); then
    sudo journalctl -q -u "$unit" -n 45 --no-pager || true
    k get pods,pvc,events --request-timeout=5s || true
    k logs "$pod" --all-containers --request-timeout=5s || true
  fi
  sudo systemctl stop "$unit" || true
}
trap cleanup EXIT
sudo systemd-run --unit="$unit" --property=Delegate=yes "$k3s" server \
  --data-dir="$dir/data" --write-kubeconfig="$kubeconfig" --node-name="$unit" \
  --disable=traefik,servicelb,metrics-server --prefer-bundled-bin
for _ in {1..60}; do
  if k get node "$unit" --request-timeout=2s >/dev/null 2>&1; then break; fi
  sleep 1
done
k wait --for=condition=Ready "node/$unit" --timeout=120s
k create namespace "$ns"
k label namespace "$ns" pod-security.kubernetes.io/enforce=restricted \
  pod-security.kubernetes.io/enforce-version=v1.36
# Pod admission requires the default ServiceAccount even with token mounting disabled.
k wait --for=create serviceaccount/default --timeout=30s

# A StatefulSet dry-run alone does not exercise Pod Security enforcement.
# Complete a direct Pod render with the Home reference the StatefulSet
# controller normally adds, then check that the regular root profile is refused.
jq '.regularStatefulSet as $set | $set.spec.volumeClaimTemplates[0].metadata.name as $home | {
    apiVersion:"v1", kind:"Pod",
    metadata:($set.spec.template.metadata + {name:"regular-root-rejected",namespace:$set.metadata.namespace}),
    spec:($set.spec.template.spec |
          .volumes += [{name:$home,persistentVolumeClaim:{claimName:$home}}])
  }' "$fixture" > "$dir/root.json"
if k create --dry-run=server -f "$dir/root.json" > "$dir/root.log" 2>&1; then
  echo "ordinary root Pod was unexpectedly admitted" >&2
  exit 1
fi
if ! grep -E 'is forbidden: violates PodSecurity "restricted:v1\.36": .*runAsUser=0' "$dir/root.log"; then
  echo "Restricted Pod Security did not reject the ordinary Pod for running as root:" >&2
  cat "$dir/root.log" >&2
  exit 1
fi

host_secret=$(jq -er '.hostSecretName' "$fixture")
k create secret generic "$host_secret" \
  --from-file="ssh_host_ed25519_key=$dir/host" --from-file="ssh_host_ed25519_key.pub=$dir/host.pub"
jq -c '{apiVersion:"v1",kind:"List",items:[
  .scratchClaim,.workspaceConfig,.environmentSecret,.environmentConfig,.fileSecret,.fileConfig,.service,.statefulSet
]}' "$fixture" | k create -f -
k rollout status "statefulset/${pod%-0}" --timeout=240s
k wait --for=condition=Ready "pod/$pod" --timeout=30s
k get pvc -o json | jq -e '[.items[] | select(.status.phase=="Bound") | .spec.volumeName] | unique | length==2' >/dev/null
k port-forward --address=127.0.0.1 "pod/$pod" :2222 > "$dir/forward.log" 2>&1 &
forward_pid=$!
port=
for _ in {1..40}; do
  port=$(sed -n 's/^Forwarding from 127.0.0.1:\([0-9]*\) -> 2222$/\1/p' "$dir/forward.log")
  if [[ -n $port ]]; then break; fi
  sleep 0.25
done
test -n "$port"
printf 'restricted-ci %s\n' "$(cat "$dir/host.pub")" > "$dir/known_hosts"
printf 'restricted-ci %s\n' "$(cat "$dir/wrong.pub")" > "$dir/wrong_hosts"
strict() {
  local key=$1 known=$2
  shift 2
  timeout 15 ssh -F /dev/null -o BatchMode=yes -o ConnectTimeout=3 -o IdentitiesOnly=yes \
    -o StrictHostKeyChecking=yes -o "UserKnownHostsFile=$dir/$known" -o GlobalKnownHostsFile=/dev/null \
    -o HostKeyAlias=restricted-ci -i "$dir/$key" -p "$port" "$@"
}
# The variables in this command belong to the remote workspace.
# shellcheck disable=SC2016
strict client known_hosts -T -- workspace@127.0.0.1 '
  set -eu
  test "$(id -u)" = 1000
  test "$PWD" = /workspace
  rustc --version
  grep -Eq "^CapEff:[[:space:]]*0+$" /proc/self/status
  test ! -e /etc/ssh/platform/ssh_host_ed25519_key
  test ! -e /run/mwc-ssh/workspace_client
  test ! -e /var/run/secrets/kubernetes.io/serviceaccount/token
  touch "$TMPDIR/tmp-write"
  mkdir -p "$HOME/.local/bin"
  printf "#!/bin/sh\nprintf leading-dash-ok\n" > "$HOME/.local/bin/-mwc-leading"
  chmod +x "$HOME/.local/bin/-mwc-leading"
'
test "$(strict client known_hosts -T -- workspace@127.0.0.1 -mwc-leading)" = leading-dash-ok
strict client known_hosts -tt workspace@127.0.0.1 'test -t 0 && test -t 1'
if strict wrong known_hosts workspace@127.0.0.1 true > "$dir/wrong-user.log" 2>&1; then exit 1; fi
grep -q 'Permission denied' "$dir/wrong-user.log"
if strict client wrong_hosts workspace@127.0.0.1 true > "$dir/wrong-host.log" 2>&1; then exit 1; fi
grep -q 'Host key verification failed' "$dir/wrong-host.log"
