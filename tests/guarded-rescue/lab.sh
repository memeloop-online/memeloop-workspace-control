#!/usr/bin/env bash
# Disposable hosted runner only. No ambient cluster credentials.
set -Eeuo pipefail
test "${CI:-}" = true
test "${GITHUB_ACTIONS:-}" = true
test "${RUNNER_ENVIRONMENT:-}" = github-hosted
umask 077
dir=$(mktemp -d "$RUNNER_TEMP/guarded-rescue.XXXXXXXX")
unit=mwc-guarded-ci
ns=memeloop-workspace-control
installation=guard-ci
sa=mwc-$installation
export KUBECONFIG=$dir/admin
k() { kubectl --kubeconfig "$KUBECONFIG" -n "$ns" "$@"; }
render() { python3 deploy/guarded-rescue/render.py "$1" "$installation" "${@:2}"; }
chart() {
  "$dir/linux-amd64/helm" template rescue deploy/helm/memeloop-workspace-control \
    --namespace "$ns" --set "installationId=$installation" \
    --set 'secrets.encryptionSecretName=enc,secrets.internalAuthSecretName=auth' \
    --set 'serviceAccount.rbacScope=namespace,workspace.clusterAccess=false' \
    --set 'workspace.ttydImage=unused.invalid/ttyd:ci,jumpHost.enabled=false' "$@"
}

curl -fsSL --retry 2 -o "$dir/helm.tgz" https://get.helm.sh/helm-v4.2.4-linux-amd64.tar.gz
printf '%s  %s\n' c306b46f719b0a4da32d0f78ee21bf90ce8d602f15b22ab753f0674d1670a7f3 "$dir/helm.tgz" | sha256sum -c -
tar -xzf "$dir/helm.tgz" -C "$dir" linux-amd64/helm
mode=workspace.processInspectionMode=guarded
chart --set "$mode,workspace.processTermination=true" > "$dir/guarded.yaml"
grep -Fq 'MWC_PROCESS_INSPECTION_GUARDED' "$dir/guarded.yaml"
grep -Fq 'MWC_PROCESS_TERMINATION' "$dir/guarded.yaml"
if grep -Eq 'pods/exec|MWC_PROCESS_INSPECTION_PODS' "$dir/guarded.yaml"; then exit 1; fi
if chart --set "$mode" --set 'workspace.processInspectionPods[0]=w-example-0' >/dev/null; then exit 1; fi

curl -fsSL --retry 2 -o "$dir/k3s" https://github.com/k3s-io/k3s/releases/download/v1.36.2%2Bk3s1/k3s
printf '%s  %s\n' 65a55ec56c24eab44383086166ec620a491952b7e23941a49ddca6e8a4c4b4de "$dir/k3s" | sha256sum -c -
chmod +x "$dir/k3s"
sudo systemd-run --unit="$unit" --property=Delegate=yes "$dir/k3s" server \
  --data-dir="$dir/data" --write-kubeconfig="$dir/root-config" --node-name="$unit" \
  --disable=coredns,traefik,servicelb,local-storage,metrics-server --prefer-bundled-bin
trap 'sudo systemctl stop "$unit"' EXIT
for _ in {1..90}; do
  if sudo "$dir/k3s" kubectl --kubeconfig "$dir/root-config" --request-timeout=2s \
    get node "$unit" >/dev/null 2>&1; then break; fi
  sleep 1
done
sudo install -m 600 -o "$(id -u)" "$dir/root-config" "$KUBECONFIG"
k wait --for=condition=Ready "node/$unit" --timeout=120s
k create namespace "$ns"
chart --set "$mode" --show-only templates/serviceaccount-rbac.yaml | k create -f -

pod=w-8000000000000042-0
as_controller="system:serviceaccount:$ns:$sa"
expect_access() {
  local expected=$1 verb
  for verb in get create; do
    for _ in {1..20}; do
      k --as="$as_controller" auth can-i "$verb" "pods/$pod" --subresource=exec > "$dir/access" || true
      if grep -qx "$expected" "$dir/access"; then break; fi
      sleep 1
    done
    grep -qx "$expected" "$dir/access"
  done
}
verified_grant() {
  # Informers need time to observe both the policy and the binding.
  for _ in {1..20}; do
    if render grant --kubeconfig "$KUBECONFIG" "$@" > "$dir/grant.json"; then return; fi
    sleep 1
  done
  return 1
}

render policy > "$dir/policy.json"
k apply -f "$dir/policy.json"
expect_access no
verified_grant
# A guard for read-only sampling must not unlock the termination configuration.
if render grant --termination --kubeconfig "$KUBECONFIG" > "$dir/unexpected"; then exit 1; fi
test ! -s "$dir/unexpected"
render policy --termination > "$dir/policy.json"
k apply -f "$dir/policy.json"
verified_grant --termination
expect_access no
k create -f "$dir/grant.json"
expect_access yes

# The chart's controller SA, not the admin or impersonator, runs the real exec.
k create token "$sa" --duration=15m > "$dir/token"
k config view --raw --minify --flatten -o json |
  jq --rawfile token "$dir/token" '
    .contexts[0].context.user = "controller" |
    .users = [{name:"controller",user:{token:($token | rtrimstr("\n"))}}]
  ' > "$dir/controller"
image=docker.io/library/mwc-guarded-rescue:ci
docker build -t "$image" images/workspace-base
docker save -o "$dir/image.tar" "$image"
sudo env K3S_DATA_DIR="$dir/data" "$dir/k3s" ctr --namespace k8s.io images import "$dir/image.tar"
for instance in first replacement; do
  # Each comm fits Linux's 15-byte limit. Only this Pod's PID 1 can attest wait status.
  nonce=$(openssl rand -hex 7)
  # No sshd, no agent, and no controller token in the fixture.
  pod_uid=$(k create -o jsonpath='{.metadata.uid}' -f - <<EOF
apiVersion: v1
kind: Pod
metadata:
  name: $pod
  labels: {guarded-rescue: "ci-$nonce"}
spec:
  restartPolicy: Never
  terminationGracePeriodSeconds: 1
  automountServiceAccountToken: false
  containers:
    - name: workspace
      image: $image
      imagePullPolicy: Never
      command: ["python3", "-IB", "-c"]
      args:
        - |
          import os, signal, socket, subprocess
          from pathlib import Path
          if os.getpid() != 1 or socket.gethostname() != "$pod":
              raise SystemExit("unexpected rescue fixture")
          def sleeper(role):
              path = Path("/tmp") / (role + "$nonce")
              path.symlink_to("/bin/sleep")
              return subprocess.Popen([path, "infinity"], user="workspace", group="workspace", extra_groups=[])
          target = sleeper("t")
          control = sleeper("c")
          comm = Path("/proc/self/comm")
          comm.write_text("p$nonce")
          if target.wait() != -signal.SIGTERM or control.poll() is not None:
              raise SystemExit("unexpected child exit")
          comm.write_text("d$nonce")
          control.wait()
      env: [{name: MWC_WORKSPACE_USER, value: workspace}]
EOF
  )
  k wait --for=condition=Ready "pod/$pod" --timeout=120s
  # The namespace's other callers must not be subject to the controller guard.
  k exec "$pod" -c workspace -- /bin/true
  echo "Controller vectors on $instance Pod"
  MWC_GUARDED_CI_KUBECONFIG="$dir/controller" MWC_GUARDED_CI_NONCE="$nonce" \
    MWC_GUARDED_CI_POD_UID="$pod_uid" cargo test --locked --lib \
    api::runtime::processes::tests::guarded_connect_vectors -- --ignored --exact |
    tee "$dir/test.log"
  grep -Fq 'test result: ok. 1 passed;' "$dir/test.log"
  k delete pod "$pod" --wait=true
done

k delete -f "$dir/grant.json"
expect_access no
k delete -f "$dir/policy.json"
