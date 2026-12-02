#!/usr/bin/env bash
set -euo pipefail
bundle=/run/k3s/containerd/io.containerd.runtime.v2.task/k8s.io
logs=/var/log/pods
service=k3s.service
if [[ ${MWC_BOOT_MODE:-ordinary} == agent ]]; then
  service=k3s-agent.service
  export KUBECONFIG=/var/lib/mwc-ci-server/k3s.yaml
fi
drop_in=/etc/systemd/system/$service.d/30-mwc-scratch-mounts.conf
template=/var/lib/rancher/k3s/agent/etc/containerd/config-v3.toml.tmpl
agent_node=mwc-ci-worker

install_agent_units() {
  install -d -m 0700 /var/lib/mwc-ci-server
  install -m 0600 /dev/null /var/lib/mwc-ci-server/join-token
  head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n' > /var/lib/mwc-ci-server/join-token
  cat > /etc/systemd/system/mwc-ci-control-plane.service <<'UNIT'
[Unit]
Wants=network-online.target
After=network-online.target

[Service]
Type=notify
KillMode=process
Delegate=yes
ExecStart=/usr/local/bin/k3s server --disable-agent --data-dir=/var/lib/mwc-ci-server --write-kubeconfig=/var/lib/mwc-ci-server/k3s.yaml --token-file=/var/lib/mwc-ci-server/join-token --egress-selector-mode=cluster --disable=traefik,servicelb,metrics-server,local-storage,coredns

[Install]
WantedBy=multi-user.target
UNIT
  cat > /etc/systemd/system/k3s-agent.service <<'UNIT'
[Unit]
Requires=mwc-ci-control-plane.service
After=mwc-ci-control-plane.service

[Service]
Type=notify
KillMode=process
Delegate=yes
TimeoutStartSec=0
ExecStart=/usr/local/bin/k3s agent --server=https://127.0.0.1:6443 --lb-server-port=16444 --token-file=/var/lib/mwc-ci-server/join-token --prefer-bundled-bin --node-name=mwc-ci-worker

[Install]
WantedBy=multi-user.target
UNIT
  install -d -m 0700 "$(dirname "$template")"
  cat > "$template" <<'TOML'
{{ template "base" . }}
[plugins.'io.containerd.cri.v1.runtime'.containerd.runtimes.ci-native]
  runtime_type = 'io.containerd.runc.v2'
TOML
  # K3s waits for a fresh Ready heartbeat before notifying systemd. Its
  # five-minute report interval for an unchanged Node exceeds our CI wait.
  local kubelet_config=/var/lib/rancher/k3s/agent/etc/kubelet.conf.d
  install -d -m 0700 "$kubelet_config"
  cat > "$kubelet_config/90-ci-node-status.conf" <<'YAML'
apiVersion: kubelet.config.k8s.io/v1beta1
kind: KubeletConfiguration
nodeStatusReportFrequency: 5s
YAML
}

case $1 in
  diagnostics)
    systemctl show "$service" -p ActiveState -p SubState -p Result -p ExecMainStatus
    journalctl -b -u "$service" -u mwc-ci-control-plane.service -u mwc-scratch-mounts.service -n 180 --no-pager
    timeout 8s k3s kubectl get nodes,pods -A -o wide >&2 || true
    timeout 8s k3s kubectl get node "$agent_node" -o jsonpath='{.status.conditions[?(@.type=="Ready")]}{"\n"}' >&2 || true
    exit
    ;;
  install)
    src=/home/ubuntu/mwc-ci
    install -m 0755 "$src/k3s" /usr/local/bin/k3s
    install -Dm 0755 "$src/mwc-scratch-mounts.sh" /usr/local/libexec/mwc-scratch-mounts.sh
    install -Dm 0644 "$src/mwc-scratch-mounts.service" /etc/systemd/system/mwc-scratch-mounts.service
    install -Dm 0644 "$src/30-mwc-scratch-mounts.conf" "$drop_in"
    install -d -m 0750 "$logs"
    stat -c '%d:%i' "$logs" > /var/lib/mwc-ci-original-log-inode
    if [[ $service == k3s-agent.service ]]; then
      install_agent_units
    else
      cat > /etc/systemd/system/k3s.service <<'UNIT'
[Unit]
Wants=network-online.target
After=network-online.target

[Service]
Type=notify
KillMode=process
Delegate=yes
ExecStart=/usr/local/bin/k3s server --prefer-bundled-bin --disable=traefik,servicelb,metrics-server,local-storage,coredns

[Install]
WantedBy=multi-user.target
UNIT
    fi
    systemctl daemon-reload
    if [[ $service == k3s-agent.service ]]; then
      systemctl enable --now --no-block "$service"
    else
      systemctl enable --now "$service"
    fi
    exit
    ;;
  rollback)
    k3s kubectl delete pod ordinary-before-reboot --ignore-not-found --timeout=60s
    rm -f "$drop_in"
    if [[ $service == k3s-agent.service ]]; then
      rm -f "$template"
    fi
    exit
    ;;
  mounted|unmounted) ;;
  *) exit 2 ;;
esac

k() { k3s kubectl "$@"; }
for _ in {1..75}; do
  if k get node --request-timeout=2s >/dev/null 2>&1; then break; fi
  sleep 1
done
if [[ $service == k3s-agent.service ]]; then
  k wait --for=create "node/$agent_node" --timeout=90s >&2
  # The API retains the worker's prior Ready condition across cold reboot.
  timeout 90s bash -c 'until systemctl is-active --quiet "$1"; do sleep 1; done' _ "$service"
  k wait --for=condition=Ready "node/$agent_node" --timeout=90s >&2
else
  k wait --for=condition=Ready nodes --all --timeout=90s >&2
fi
# Kubelet owns the directory contents and may collect loose entries at boot.
# Preserve the real directory inode and prove an ordinary Pod can log to it.
test "$(stat -c '%d:%i' "$logs")" = "$(cat /var/lib/mwc-ci-original-log-inode)"
if [[ $1 == mounted ]]; then
  test "$(findmnt -n -M "$bundle" -o PROPAGATION)" = private
  test "$(findmnt -n -M "$logs" -o TARGET)" = "$logs"
  active=$(systemctl show -p ActiveEnterTimestampMonotonic --value mwc-scratch-mounts.service)
  started=$(systemctl show -p ExecMainStartTimestampMonotonic --value "$service")
  ((active > 0 && active < started))
else
  if mountpoint -q "$bundle" || mountpoint -q "$logs" || systemctl is-active --quiet mwc-scratch-mounts.service; then
    echo 'The cold rollback retained an MWC mount or active boot unit' >&2
    exit 1
  fi
fi

pod=$2
prior_container=${3:-}
image=docker.io/library/alpine@sha256:4bcff63911fcb4448bd4fdacec207030997caf25e9bea4045fa6c8c44de311d1
if ! k get pod "$pod" >/dev/null 2>&1; then
  k wait --for=create serviceaccount/default --timeout=45s >&2
  k run "$pod" --restart=Always --image="$image" --overrides='{"spec":{"automountServiceAccountToken":false}}' \
    --command -- sh -ec 'echo ordinary-container-log; exec sleep 3600' >&2
fi
k wait --for=condition=Ready "pod/$pod" --timeout=100s >&2
# The API can retain pre-reboot Pod status after the kubelet proxy comes back.
# Prove a newly running container and its real logs and exec, not stale Ready.
candidate_ready=false
for _ in {1..60}; do
  container=$(k --request-timeout=3s get pod "$pod" -o jsonpath='{.status.containerStatuses[?(@.ready==true)].containerID}') || container=
  if [[ -n $container && $container != "$prior_container" ]] && \
     logs_output=$(k --request-timeout=5s logs "$pod" 2>/dev/null) && [[ $logs_output == ordinary-container-log ]] && \
     exec_output=$(timeout 7 k3s kubectl --request-timeout=5s exec "$pod" -- printf ordinary-exec 2>/dev/null) && \
     [[ $exec_output == ordinary-exec ]]; then
    candidate_ready=true
    break
  fi
  sleep 1
done
if [[ $candidate_ready != true ]]; then
  k get pod "$pod" -o wide >&2 || true
  k logs "$pod" >&2 || true
  journalctl -u "$service" -n 25 --no-pager >&2 || true
  exit 1
fi
node_uid=
node_name=
agent_config_present=false
if [[ $service == k3s-agent.service ]]; then
  test "$(k get node -o name)" = "node/$agent_node"
  node_name=$(k get pod "$pod" -o jsonpath='{.spec.nodeName}')
  test "$node_name" = "$agent_node"
  node_uid=$(k get node "$agent_node" -o jsonpath='{.metadata.uid}')
  runtime_names=$(k3s crictl info | jq -ce '.config.containerd.runtimes | keys')
  if jq -e 'index("ci-native") != null' <<< "$runtime_names" >/dev/null; then
    agent_config_present=true
  fi
  if [[ $1 == mounted ]]; then test "$agent_config_present" = true; else test "$agent_config_present" = false; fi
fi
python3 - "$1" "$pod" "$(k get pod "$pod" -o jsonpath='{.metadata.uid}')" "$container" \
    "$service" "$node_name" "$node_uid" "$agent_config_present" <<'PY'
import json, pathlib, sys
print(json.dumps({'boot_id':pathlib.Path('/proc/sys/kernel/random/boot_id').read_text().strip(),
                  'mount_state':sys.argv[1],'pod':sys.argv[2],'pod_uid':sys.argv[3],'container_id':sys.argv[4],
                  'original_log_inode_retained':True,'ordinary_log_and_exec':True,
                  'service':sys.argv[5],'node_name':sys.argv[6],'node_uid':sys.argv[7],
                  'agent_config_present':sys.argv[8]=='true'}))
PY
