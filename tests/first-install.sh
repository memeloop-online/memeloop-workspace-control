#!/usr/bin/env bash
# A fresh hosted runner, never a caller-provided Kubernetes context.
set -euo pipefail
[[ ${GITHUB_ACTIONS:-} == true && ${RUNNER_ENVIRONMENT:-} == github-hosted ]]
# Neither the server nor browser acceptance needs the candidate job's attestation identity.
unset ACTIONS_ID_TOKEN_REQUEST_URL ACTIONS_ID_TOKEN_REQUEST_TOKEN
(cd web && npm ci --ignore-scripts && npx --no-install playwright-core install --with-deps chromium)
umask 077
dir=$(mktemp -d "$RUNNER_TEMP/mwc-install.XXXXXXXX")
ns=memeloop-workspace-control
cluster=
container=
cleanup() {
  if [[ -n $container ]]; then docker rm -fv "$container" >/dev/null; fi
  if [[ -n $cluster ]]; then docker rm -fv "$cluster" >/dev/null; fi
}
trap cleanup EXIT

if [[ $# == 1 && $1 == --pr && $GITHUB_EVENT_NAME == pull_request ]]; then
  # Exercise the same two entry points before publication, without registry credentials.
  repository=localhost/mwc-first-install
  image=$repository:pr
  docker build -t "$image" .
  container=$(docker create "$image")
  mkdir "$dir/bin"
  docker cp "$container:/usr/local/bin/memeloop-workspace-control" "$dir/bin/"
  images="image.repository=$repository,image.tag=pr,image.pullPolicy=Never,workspace.ttydImage=localhost/mwc-ttyd:unused"
else
  [[ $# == 0 ]] || exit 2
  archive=$(python3 -c '
import json, os
from scripts.release import artifacts as a
env = os.environ
manifest = json.loads((a.ASSETS / "manifest.json").read_bytes())
tag = a.version()
a.validate(manifest, env["GITHUB_REPOSITORY"], env["GITHUB_SHA"], tag,
           int(env["GITHUB_RUN_ID"]), int(env["GITHUB_RUN_ATTEMPT"]))
name = a.archive_name(tag)
a.require(a.checksum(a.ASSETS / name) == manifest["binary_sha256"], "binary mismatch")
print(name)')
  repo="ghcr.io/${GITHUB_REPOSITORY,,}"
  digest=$(jq -er --arg r "$repo" '.images[$r].digest' release-assets/manifest.json)
  ttyd=$(jq -er --arg r "$repo-ttyd" '.images[$r].digest' release-assets/manifest.json)
  echo "Installing $GITHUB_SHA from CI $GITHUB_RUN_ID/$GITHUB_RUN_ATTEMPT: $repo@$digest"
  (cd release-assets && sha256sum -c "$archive.sha256")
  tar xzf "release-assets/$archive" -C "$dir"
  images="image.repository=$repo,image.digest=$digest,workspace.ttydImage=$repo-ttyd@$ttyd"
fi
node web/e2e/first-install.mjs "$dir/bin/memeloop-workspace-control"

# Same pinned K3s release as restricted_ssh_runtime.sh.
curl -fsSL --retry 2 -o "$dir/k3s" https://github.com/k3s-io/k3s/releases/download/v1.36.2%2Bk3s1/k3s
printf '%s  %s\n' 65a55ec56c24eab44383086166ec620a491952b7e23941a49ddca6e8a4c4b4de "$dir/k3s" | sha256sum -c -
chmod +x "$dir/k3s"
export KUBECONFIG="$dir/kubeconfig"
# Keep CNI routes and iptables out of the release runner's network namespace.
# Only the API is published to loopback; no Docker config or runner home is mounted.
cluster=$(docker run -d --privileged --tmpfs /run -p 127.0.0.1:6443:6443 \
  -v "$dir/k3s:/bin/k3s:ro" -v /var/lib/rancher/k3s -v /var/lib/kubelet \
  alpine:3.22.1@sha256:4bcff63911fcb4448bd4fdacec207030997caf25e9bea4045fa6c8c44de311d1 \
  /bin/k3s server --node-name=mwc-first-install --snapshotter=native \
  --disable=traefik,servicelb,metrics-server --prefer-bundled-bin)
# Probe the published API with the same host kubeconfig used by Helm and the browser drill.
# A node visible inside the container does not establish host connectivity.
probe_cluster() {
  stage=kubeconfig
  docker cp "$cluster:/etc/rancher/k3s/k3s.yaml" "$KUBECONFIG" || return 1
  [[ -s $KUBECONFIG ]] || return 1
  stage=/readyz
  local reply
  reply=$(kubectl --request-timeout=2s get --raw=/readyz 2>&1 >/dev/null) || {
    case $reply in
      *refused*) stage="/readyz connection refused" ;;
      *x509*) stage="/readyz TLS validation" ;;
      *timeout*|*"deadline exceeded"*) stage="/readyz timeout" ;;
    esac
    return 1
  }
  stage=node-registration
  kubectl --request-timeout=2s get node mwc-first-install
}
wait_for_cluster() {
  stage=container
  for _ in {1..90}; do
    [[ $(docker inspect -f '{{.State.Running}}' "$cluster") == true ]] || break
    if probe_cluster; then
      stage=node-Ready
      kubectl wait --for=condition=Ready node/mwc-first-install --timeout=120s
      return
    fi
    sleep 1
  done
  return 1
}
if ! wait_for_cluster >/dev/null 2>&1; then
  echo "K3s not ready: $stage" >&2
  docker inspect -f 'K3s status={{.State.Status}} exit={{.State.ExitCode}} oom={{.State.OOMKilled}}' "$cluster" >&2
  exit 1
fi
if [[ -n $container ]]; then
  ctr=(docker exec -i "$cluster" /bin/k3s ctr -n k8s.io images)
  docker save "$image" | "${ctr[@]}" import --snapshotter native -
  "${ctr[@]}" ls -q | grep -Fx "$image"
fi
kubectl create namespace "$ns"
k() { kubectl -n "$ns" "$@"; }
openssl rand -base64 32 | tr -d '\n' |
  k create secret generic mwc-encryption --from-file=encryption-key=/dev/stdin
openssl rand -hex 32 | tr -d '\n' |
  k create secret generic mwc-internal-auth --from-file=internal-auth-token=/dev/stdin
helm upgrade --install "$ns" "deploy/helm/$ns" --namespace "$ns" \
  --set installationId=example,mode=sqlite,jumpHost.enabled=false \
  --set "$images" \
  --set workspace.storageClassName=local-path,workspace.scratchStorageClassName=local-path \
  --set secrets.encryptionSecretName=mwc-encryption,secrets.internalAuthSecretName=mwc-internal-auth
k rollout status statefulset/mwc-example --timeout=4m
# The pod and Chromium must reach the same HTTPS issuer. Bind only to this Docker bridge.
gateway=$(docker inspect --format '{{.NetworkSettings.Networks.bridge.Gateway}}' "$cluster")
node web/e2e/first-install.mjs --helm "$gateway"
