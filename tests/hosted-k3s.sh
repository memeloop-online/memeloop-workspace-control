#!/usr/bin/env bash
# The caller owns the temporary directory and stops the systemd unit on exit.
set -euo pipefail
[[ ${GITHUB_ACTIONS:-} == true && ${RUNNER_ENVIRONMENT:-} == github-hosted ]]
umask 077
dir=$1
unit=$2
export KUBECONFIG="$dir/kubeconfig"
curl -fsSL --retry 2 -o "$dir/k3s" https://github.com/k3s-io/k3s/releases/download/v1.36.2%2Bk3s1/k3s
printf '%s  %s\n' 65a55ec56c24eab44383086166ec620a491952b7e23941a49ddca6e8a4c4b4de "$dir/k3s" | sha256sum -c -
chmod 700 "$dir/k3s"
sudo systemd-run --unit="$unit" --property=Delegate=yes "$dir/k3s" server \
  --data-dir="$dir/data" --write-kubeconfig="$dir/root-config" --node-name="$unit" \
  --default-local-storage-path="$dir/storage" --disable=traefik,servicelb,metrics-server --prefer-bundled-bin

# Probe with the same unprivileged kubeconfig used by Helm.
probe_cluster() {
  stage=kubeconfig
  sudo install -m 600 -o "$(id -u)" "$dir/root-config" "$KUBECONFIG" || return 1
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
  kubectl --request-timeout=2s get node "$unit"
}
wait_for_cluster() {
  stage=service
  for _ in {1..90}; do
    systemctl is-active --quiet "$unit" || break
    if probe_cluster; then
      stage=node-Ready
      kubectl wait --for=condition=Ready "node/$unit" --timeout=120s
      return
    fi
    sleep 1
  done
  return 1
}
if ! wait_for_cluster >/dev/null 2>&1; then
  echo "K3s not ready: $stage" >&2
  systemctl show "$unit" -p ActiveState -p SubState -p Result -p ExecMainCode -p ExecMainStatus >&2
  exit 1
fi
