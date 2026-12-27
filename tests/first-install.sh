#!/usr/bin/env bash
# A fresh hosted runner, never a caller-provided Kubernetes context.
set -euo pipefail
[[ ${GITHUB_ACTIONS:-} == true && ${RUNNER_ENVIRONMENT:-} == github-hosted ]]
umask 077
dir=$(mktemp -d "$RUNNER_TEMP/mwc-install.XXXXXXXX")
ns=memeloop-workspace-control
cluster=
pid=
cleanup() {
  if [[ -n $pid ]]; then kill "$pid" 2>/dev/null || true; fi
  if [[ -n $cluster ]]; then docker rm -fv "$cluster" >/dev/null; fi
}
trap cleanup EXIT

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

verify() {
  local base=http://127.0.0.1:18080
  curl -fsS --retry 25 --retry-connrefused --retry-delay 1 "$base/readyz" >/dev/null
  curl -fsS "$base/" | grep -i '<!doctype html' >/dev/null
  curl -fsS "$base/api/v1/system/info" | jq -e --arg id "$1" \
    '.installation_id == $id and .database_mode == "sqlite"' >/dev/null
  [[ $(curl -sS -o /dev/null -w '%{http_code}' "$base/api/v1/me") == 401 ]]
  printf 'Authorization: Bearer %s\n' "$initial_key" |
    curl -fsS -H @- "$base/api/v1/me" |
    jq -e '.system_admin == true and .display_name == "Administrator" and .user_id != null' >/dev/null
  echo "$1: console, readiness and first administrator API login verified"
}

(
  cd "$dir"
  # The candidate job can attest later; the binary under test must not inherit that capability.
  unset ACTIONS_ID_TOKEN_REQUEST_URL ACTIONS_ID_TOKEN_REQUEST_TOKEN
  mkdir data
  export MWC_INSTALLATION_ID=demo MWC_LISTEN_ADDRESS=127.0.0.1:18080
  export MWC_DATABASE_URL='sqlite://data/control-plane.sqlite?mode=rwc'
  initial_key=$(openssl rand -hex 32)
  mwc=./bin/memeloop-workspace-control
  MWC_ADMIN_TOKEN="$initial_key" "$mwc" admin create-user --display-name Administrator --system-admin
  "$mwc" serve >/dev/null 2>&1 &
  pid=$!
  trap 'kill "$pid" 2>/dev/null || true; wait "$pid" || true' EXIT
  verify demo
)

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
for _ in {1..90}; do
  if docker exec "$cluster" /bin/k3s kubectl get node mwc-first-install --request-timeout=2s >/dev/null 2>&1; then break; fi
  sleep 1
done
docker cp "$cluster:/etc/rancher/k3s/k3s.yaml" "$KUBECONFIG"
kubectl wait --for=condition=Ready node/mwc-first-install --timeout=120s
kubectl create namespace "$ns"
k() { kubectl -n "$ns" "$@"; }
openssl rand -base64 32 | tr -d '\n' |
  k create secret generic mwc-encryption --from-file=encryption-key=/dev/stdin
openssl rand -hex 32 | tr -d '\n' |
  k create secret generic mwc-internal-auth --from-file=internal-auth-token=/dev/stdin
helm upgrade --install "$ns" "deploy/helm/$ns" --namespace "$ns" \
  --set installationId=example,mode=sqlite,jumpHost.enabled=false \
  --set "image.repository=$repo,image.digest=$digest,workspace.ttydImage=$repo-ttyd@$ttyd" \
  --set workspace.storageClassName=local-path,workspace.scratchStorageClassName=local-path \
  --set secrets.encryptionSecretName=mwc-encryption,secrets.internalAuthSecretName=mwc-internal-auth
k rollout status statefulset/mwc-example --timeout=4m
initial_key=$(openssl rand -hex 32)
printf '%s\n' "$initial_key" | k exec -i mwc-example-0 -c control-plane -- sh -ec '
  IFS= read -r MWC_ADMIN_TOKEN
  export MWC_ADMIN_TOKEN
  exec memeloop-workspace-control --installation-id example \
    admin create-user --display-name Administrator --system-admin
'
k port-forward svc/mwc-example 18080:8080 >/dev/null &
pid=$!
verify example
