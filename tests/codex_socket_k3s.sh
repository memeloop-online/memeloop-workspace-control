#!/usr/bin/env bash
# Disposable, synthetic fixture for K3s/containerd nested mounts.
set -Eeuo pipefail
test "${GITHUB_ACTIONS:-}" = true
test "${RUNNER_ENVIRONMENT:-}" = github-hosted
umask 077
dir=${1:?a dedicated runner directory is required}
image=docker.io/library/alpine@sha256:4bcff63911fcb4448bd4fdacec207030997caf25e9bea4045fa6c8c44de311d1
unit=mwc-codex-socket-ci
k3s=$dir/k3s
mkdir -p "$dir"
k() { sudo "$k3s" kubectl --kubeconfig "$dir/kubeconfig" --request-timeout=8s "$@"; }
mounts=()
cleanup() {
  local path
  sudo systemctl stop "$unit" 2>/dev/null || true
  for path in "${mounts[@]}"; do sudo umount "$path" 2>/dev/null || true; done
}
trap cleanup EXIT

curl -fsSL --retry 2 -o "$k3s" https://github.com/k3s-io/k3s/releases/download/v1.36.2%2Bk3s1/k3s
printf '%s  %s\n' 65a55ec56c24eab44383086166ec620a491952b7e23941a49ddca6e8a4c4b4de "$k3s" | sha256sum -c
chmod +x "$k3s"
sudo systemd-run --unit="$unit" --property=Delegate=yes "$k3s" server \
  --data-dir="$dir/data" --write-kubeconfig="$dir/kubeconfig" --node-name="$unit" \
  --prefer-bundled-bin --disable=coredns,local-storage,metrics-server,servicelb,traefik
for _ in {1..60}; do
  if k get node "$unit" >/dev/null 2>&1; then break; fi
  sleep 1
done
k wait --for=condition=Ready "node/$unit" --timeout=120s
k get node "$unit" -o json | jq -r '.status.nodeInfo | [.kubeletVersion,.containerRuntimeVersion] | join(" ")'

# A small static probe uses actual filesystem syscalls; no Codex binary or image build.
cat > "$dir/probe.c" <<'C'
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <grp.h>
#include <stdio.h>
#include <sys/file.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <unistd.h>

#define CHECK(expr) do { if (!(expr)) { fprintf(stderr, "%s failed (errno=%d)\n", #expr, errno); return 1; } } while (0)
int main(void) {
    const char *root = "/tmp/codex-daemon-1000";
    struct stat tmp, dir;
    struct sockaddr_un addr = {.sun_family = AF_UNIX, .sun_path = "/tmp/codex-daemon-1000/peer.sock"};
    if (getuid() == 0) {
        CHECK(setgroups(0, NULL) == 0);
        CHECK(setgid(1000) == 0);
        CHECK(setuid(1000) == 0);
    }
    CHECK(getuid() == 1000 && geteuid() == 1000);
    CHECK(access("/tmp/retained-canary", R_OK) == 0);
    CHECK(stat("/tmp", &tmp) == 0);
    CHECK(lstat(root, &dir) == 0 && S_ISDIR(dir.st_mode));
    CHECK(dir.st_uid == 1000 && (dir.st_mode & 07777) == 0700);
    CHECK(dir.st_dev != tmp.st_dev);
    CHECK(open("/tmp/must-not-create", O_WRONLY | O_CREAT | O_EXCL, 0600) == -1 && errno == ENOSPC);
    int lock = open("/tmp/codex-daemon-1000/service.lock", O_WRONLY | O_CREAT | O_EXCL, 0600);
    CHECK(lock >= 0 && flock(lock, LOCK_EX | LOCK_NB) == 0);
    int sock = socket(AF_UNIX, SOCK_STREAM, 0);
    CHECK(sock >= 0 && bind(sock, (struct sockaddr *)&addr, sizeof(addr)) == 0);
    CHECK(listen(sock, 1) == 0);
    puts("uid=1000 retained_tmp=ENOSPC separate_0700_mount=ok flock=ok AF_UNIX=ok");
    return 0;
}
C
cc -static -Os -Wall -Wextra -o "$dir/probe" "$dir/probe.c"
strip "$dir/probe"

fill_tmp() {
  sudo python3 - "$1" <<'PY'
import errno
import os
import sys

os.chdir(sys.argv[1])
for i in range(512):
    try:
        with open(f"inode-{i}", "xb"):
            pass
    except OSError as error:
        if error.errno != errno.ENOSPC or os.statvfs(".").f_favail != 0:
            raise
        print(f"backing tmpfs: ENOSPC after allocating {i} inodes")
        break
else:
    raise SystemExit("did not exhaust backing tmpfs inodes")
PY
}

wait_init_directory() {
  local path=$1
  for _ in {1..75}; do
    if [[ $(sudo stat -c '%u:%a' "$path" 2>/dev/null) == 1000:700 ]]; then return 0; fi
    sleep 1
  done
  return 1
}

outcome() {
  local ns=$1 expect=$2 phase events waiting mount_error
  for _ in {1..75}; do
    phase=$(k -n "$ns" get pod probe -o jsonpath='{.status.phase}')
    case "$phase" in
      Succeeded)
        k -n "$ns" logs probe -c probe
        echo "$ns: started; verified independent socket despite retained /tmp ENOSPC"
        return 0
        ;;
      Failed)
        k -n "$ns" logs probe -c probe --tail=8 || true
        k -n "$ns" logs probe -c prepare --tail=4 || true
        echo "$ns: Pod failed after start" >&2
        return 1
        ;;
    esac
    events=$(k -n "$ns" get events --field-selector involvedObject.kind=Pod,involvedObject.name=probe -o json |
      jq -r '.items[] | select(.type == "Warning") | [.reason,.message] | @tsv' | cut -c1-1800)
    waiting=$(k -n "$ns" get pod probe -o json |
      jq -r '.status.containerStatuses[]?.state.waiting.message // empty' | cut -c1-1800)
    mount_error=$(grep -F 'codex-daemon-1000' <<< "$events"$'\n'"$waiting" |
      grep -Ei '(mount|mkdir).*no space left on device' | tail -n 2 || true)
    if [[ -n $mount_error ]]; then
      printf '%s\n' "$mount_error"
      echo "$ns: runtime reported nested mount creation blocked by ENOSPC"
      [[ $expect == missing ]]
      return
    fi
    sleep 1
  done
  echo "$ns: timeout without socket proof or a matching Kubernetes ENOSPC mount event" >&2
  k -n "$ns" get pod probe -o json |
    jq -c '.status | {phase,init:[.initContainerStatuses[]?.state],main:[.containerStatuses[]?.state]}' |
    cut -c1-1500 >&2
  tail -n 3 <<< "${events:-}" >&2
  return 1
}

failed=0
for case_name in ordinary-existing ordinary-missing restricted-existing; do
  ns="socket-$case_name"
  backing="$dir/$case_name"
  mkdir -p "$backing"
  sudo mount -t tmpfs -o size=2m,nr_inodes=128,mode=1777 tmpfs "$backing"
  mounts+=("$backing")
  sudo touch "$backing/retained-canary"
  sudo chmod 0644 "$backing/retained-canary"
  k create namespace "$ns"
  k -n "$ns" wait --for=create serviceaccount/default --timeout=30s
  uid=0
  security='{}'
  pod_security='{}'
  precreate=':'
  expected=existing
  case "$case_name" in
    ordinary-existing) sudo install -d -m 0700 -o 1000 -g 1000 "$backing/codex-daemon-1000" ;;
    ordinary-missing) expected=missing; sudo test ! -e "$backing/codex-daemon-1000" ;;
    restricted-existing)
      k label namespace "$ns" pod-security.kubernetes.io/enforce=restricted pod-security.kubernetes.io/enforce-version=v1.36
      uid=1000
      security='{"allowPrivilegeEscalation":false,"capabilities":{"drop":["ALL"]},"runAsNonRoot":true}'
      pod_security='{"runAsNonRoot":true,"seccompProfile":{"type":"RuntimeDefault"},"fsGroup":1000,"fsGroupChangePolicy":"OnRootMismatch"}'
      precreate='mkdir -m 0700 /retained/codex-daemon-1000
        chmod g-s /retained/codex-daemon-1000
        for i in $(seq 1 100); do
          grep -qx full /retained/retained-canary && exit 0
          sleep 1
        done
        exit 1'
      ;;
  esac

  # A static local PV retains the same backing across starts; no Pod uses hostPath.
  k create -f - <<YAML
apiVersion: v1
kind: PersistentVolume
metadata:
  name: $ns
spec:
  capacity: {storage: 2Mi}
  accessModes: [ReadWriteOnce]
  persistentVolumeReclaimPolicy: Retain
  storageClassName: ""
  claimRef: {namespace: $ns, name: tmp}
  local: {path: "$backing"}
  nodeAffinity:
    required:
      nodeSelectorTerms:
        - matchExpressions:
            - {key: kubernetes.io/hostname, operator: In, values: [$unit]}
---
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: tmp
  namespace: $ns
spec:
  accessModes: [ReadWriteOnce]
  resources: {requests: {storage: 2Mi}}
  storageClassName: ""
  volumeName: $ns
YAML
  # Store the executable in a ConfigMap; Kubernetes projection uses the requested executable mode.
  k -n "$ns" create configmap probe --from-file=probe="$dir/probe"
  if (( uid == 0 )); then fill_tmp "$backing"; fi
  jq -n --arg ns "$ns" --arg image "$image" --argjson uid "$uid" \
    --argjson sc "$security" --argjson psc "$pod_security" --arg prepare "$precreate" '
    {apiVersion:"v1",kind:"Pod",metadata:{namespace:$ns,name:"probe"},
      spec:{restartPolicy:"Never",automountServiceAccountToken:false,securityContext:$psc,
        volumes:[{name:"tmp",persistentVolumeClaim:{claimName:"tmp"}},
          {name:"socket",emptyDir:{medium:"Memory",sizeLimit:"1Mi"}},
          {name:"probe",configMap:{name:"probe",defaultMode:365}}],
        initContainers:[{name:"prepare",image:$image,securityContext:($sc + {runAsUser:$uid,runAsGroup:$uid}),
          command:["/bin/sh","-ec",(
            (if $uid == 0 then "chown 1000:1000 /socket\nchmod 0700 /socket\n"
             else "mkdir -m 0700 /socket/socket\nchmod g-s /socket/socket\n" end) + $prepare)],
          volumeMounts:[{name:"tmp",mountPath:"/retained"},{name:"socket",mountPath:"/socket"}]}],
        containers:[{name:"probe",image:$image,securityContext:($sc + {runAsUser:$uid,runAsGroup:$uid}),
          command:["/probe/probe"],
          volumeMounts:[{name:"tmp",mountPath:"/tmp"},
            ({name:"socket",mountPath:"/tmp/codex-daemon-1000"} +
              (if $uid == 0 then {} else {subPath:"socket"} end)),
            {name:"probe",mountPath:"/probe",readOnly:true}]}]}}
  ' | k create -f -
  if (( uid == 1000 )); then
    if ! wait_init_directory "$backing/codex-daemon-1000"; then
      echo "$ns: nonroot init did not precreate a UID 1000 / 0700 directory" >&2
      k -n "$ns" get pods,pvc,events | tail -n 12 >&2
      failed=1
      continue
    fi
    fill_tmp "$backing"
    # Notify the init via an existing inode, after the runner has proved exhaustion.
    printf '%s\n' full | sudo tee "$backing/retained-canary" >/dev/null
  fi
  if ! outcome "$ns" "$expected"; then failed=1; fi
  if [[ $expected == missing ]]; then
    if sudo test -e "$backing/codex-daemon-1000"; then
      echo "$ns: runtime created the backing mountpoint"
    else
      echo "$ns: backing mountpoint is still absent"
    fi
  fi
done
exit "$failed"
