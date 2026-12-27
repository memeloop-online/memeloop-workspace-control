#!/usr/bin/env bash
set -euo pipefail

image=${1:?usage: workspace_cold_start.sh IMAGE FIXTURE_DIR BUILDKIT_IMAGE}
fixtures=${2:?missing generated fixture directory}
buildkit_image=${3:?missing pinned BuildKit image}
fixture_root=$(mktemp -d)
containers=()
scratch_mounts=()
success=false
cleanup() {
  for ((index=${#containers[@]}-1; index>=0; index--)); do
    container=${containers[index]}
    if [ "$success" != true ]; then
      docker logs "$container" 2>&1 || true
    fi
    docker rm --force "$container" >/dev/null 2>&1 || true
  done
  for scratch_mount in "${scratch_mounts[@]}"; do
    sudo umount "$scratch_mount"
  done
  sudo rm -rf -- "$fixture_root"
}
trap cleanup EXIT

start_workspace() {
  docker run --detach --name "$workspace_container" --network none \
    "${workspace_env[@]}" -e MWC_HOME_RESERVE_MIB=0 -e RUSTUP_HOME="$rustup_home" \
    --tmpfs /run/mwc-ssh:mode=0700 \
    -v "$root/scratch/tmp:/tmp" -v "$root/scratch/tmp:/var/tmp" \
    -v "$root/codex-socket:$socket_dir" \
    -v "$root/scratch/$lock_sub_path:/run/lock" \
    -v "$root/home:/workspace" -v "$root/config:/etc/workspace-platform:ro" \
    -v "$root/identity:/etc/ssh/platform:ro" \
    -v "$root/injections/config:/var/run/workspace-injections/config:ro" \
    -v "$root/injections/secret:/var/run/workspace-injections/secret:ro" \
    -v "$root/scratch/workspace-cache:/var/lib/mwc/build-scratch" \
    -v "$root/scratch/codex-session-scratch:/var/lib/mwc/codex-scratch" \
    "${buildkit_mount[@]}" --entrypoint /etc/workspace-platform/mwc-workspace-bootstrap \
    "$image" serve >/dev/null
}

start_buildkit() {
  docker run --detach --name "$buildkit_container" --network "container:$workspace_container" \
    --privileged --read-only --user 1000:1000 "${buildkit_env[@]}" \
    -v "$root/scratch/build-cache:/var/lib/mwc-buildkit" \
    -v "$root/scratch/build-cache:/home/user/.local/share/buildkit" \
    -v "$root/scratch/build-cache/tmp:/tmp" \
    -v "$root/config:$buildkit_config_mount:ro" "$@" \
    --entrypoint sh "$buildkit_image" -c "$setup" >/dev/null
}

# Pass single-quoted commands through unchanged for expansion by the remote shell.
reconnect() {
  docker exec "$workspace_container" ssh -p 2222 \
    -o BatchMode=yes -o IdentitiesOnly=yes -o ConnectTimeout=5 -o StrictHostKeyChecking=yes \
    -o UserKnownHostsFile=/etc/workspace-platform/known_hosts.before \
    -i /run/mwc-ssh/ttyd_client_key workspace@127.0.0.1 "$@"
}

for enabled in false true; do
  fixture="$fixtures/buildkit-$enabled.json"
  root="$fixture_root/$enabled"
  workspace_container="mwc-cold-start-$$-$enabled"
  buildkit_container="mwc-cold-buildkit-$$-$enabled"
  mkdir -p "$root/home" "$root/scratch" "$root/config" "$root/identity" "$root/codex-socket" \
    "$root/injections/config" "$root/injections/secret"
  sudo mount -t tmpfs -o size=128m,nr_inodes=512,mode=0755 tmpfs "$root/scratch"
  sudo mount -t tmpfs -o size=1m,mode=0700 tmpfs "$root/codex-socket"
  scratch_mounts+=("$root/scratch" "$root/codex-socket")
  if [ "$enabled" = false ]; then
    # Isolated filesystem on the CI runner only. Two tenants share the same UID.
    truncate -s 256M "$root/quota.img"
    mkfs.ext4 -q -O project,quota -E quotatype=prjquota "$root/quota.img"
    mkdir "$root/tenants"
    sudo mount -o loop,prjquota "$root/quota.img" "$root/tenants"
    scratch_mounts+=("$root/tenants")
    for project in 101 102; do
      sudo mkdir "$root/tenants/$project"
      sudo chattr -p "$project" +P "$root/tenants/$project"
      sudo setquota -P "$project" 0 65536 0 4096 "$root/tenants"
      sudo chown 1000:1000 "$root/tenants/$project"
    done
    sudo mount --bind "$root/tenants/101" "$root/home"
    scratch_mounts=("$root/home" "${scratch_mounts[@]}")
  fi
  socket_dir=$(jq -er '.pod.containers[] | select(.name == "workspace") |
    .volumeMounts[] | select(.name == "codex-daemon") | .mountPath' "$fixture")
  jq -er '.config["mwc-workspace-bootstrap"]' "$fixture" > "$root/config/mwc-workspace-bootstrap"
  jq -er '.config.sshd_config' "$fixture" > "$root/config/sshd_config"
  chmod 0555 "$root/config/mwc-workspace-bootstrap"
  printf '%s' 'config value with spaces' > "$root/injections/config/session-config"
  printf '%s' 'secret-value' > "$root/injections/secret/session-secret"
  printf '%s' cold-layout > "$root/injections/config/injection-layout"
  cp "$root/injections/config/injection-layout" "$root/injections/secret/injection-layout"
  cat > "$root/injections/config/workspace-environment.json" <<'EOF'
{"environment":[
  {"name":"MWC_COLD_CONFIG","object":"config_map","data_key":"session-config"},
  {"name":"MWC_COLD_SECRET","object":"secret","data_key":"session-secret"}
]}
EOF
  if [ "$enabled" = true ]; then
    mapfile -t scratch_env < <(jq -r '.pod.initContainers[] | select(.name == "workspace-scratch-init") | .env[] | "-e", (.name + "=" + .value)' "$fixture")
    scratch_script=$(jq -er '.pod.initContainers[] | select(.name == "workspace-scratch-init") | .args[0]' "$fixture")
    docker run --rm --network none --entrypoint sh \
      "${scratch_env[@]}" \
      -v "$root/scratch:/var/lib/mwc/workspace-scratch" \
      "$image" -c "$scratch_script"
  else
    # A stale template variable must not grant access to an ordinary directory
    # under /tmp when the Pod does not have the dedicated volume.
    docker run --rm --network none --entrypoint sh -e MWC_CODEX_DAEMON_UID=1000 \
      -v "$root/config/mwc-workspace-bootstrap:/bootstrap:ro" "$image" -ec '
        mkdir -m 0755 /tmp/codex-daemon-1000
        /bootstrap prepare-layout
        test "$(stat -c %u:%a /tmp/codex-daemon-1000)" = 0:755
      '
    # Kubelet creates missing subPath directories before starting the root workspace container.
    # Leave them empty and root-owned; serve must prepare ownership and children itself.
    docker run --rm --network none --entrypoint sh \
      -v "$root/scratch:/var/lib/mwc/workspace-scratch" \
      "$image" -ec '
        install -d -m 0755 -o root -g root \
          /var/lib/mwc/workspace-scratch/workspace-cache \
          /var/lib/mwc/workspace-scratch/codex-session-scratch
      '
  fi
  # Kubelet creates missing subPaths before launching the main container.
  lock_sub_path=$(jq -er '.pod.containers[] | select(.name == "workspace") |
    .volumeMounts[] | select(.mountPath == "/run/lock") | .subPath' "$fixture")
  sudo mkdir -p "$root/scratch/tmp" "$root/scratch/$lock_sub_path"
  sudo mkdir -p "$root/scratch/tmp/${socket_dir##*/}"

  # Seed durable data, not layout. Both cases enter serve without prepare-layout or prepare.
  docker run --rm --network none --entrypoint sh \
    -v "$root/home:/workspace" -v "$root/identity:/etc/ssh/platform" \
    "$image" -ec '
      install -d -m 0700 -o workspace -g workspace /workspace/.codex/sessions /workspace/.cache /workspace/.cargo
      printf "%s\n" keep-session > /workspace/.codex/sessions/keep
      printf "%s\n" keep-sqlite > /workspace/.codex/state.sqlite
      printf "%s\n" keep-cache > /workspace/.cache/keep
      printf "%s\n" keep-cargo-config > /workspace/.cargo/config.toml
      printf "%s\n" keep-npm-config > /workspace/.npmrc
      chown workspace:workspace /workspace/.codex/sessions/keep /workspace/.codex/state.sqlite /workspace/.cache/keep
      chown workspace:workspace /workspace/.cargo/config.toml /workspace/.npmrc
      chmod 0600 /workspace/.codex/sessions/keep /workspace/.codex/state.sqlite /workspace/.cache/keep
      chown root:root /workspace
      chmod 0777 /workspace
      ssh-keygen -q -t ed25519 -N "" -f /etc/ssh/platform/ssh_host_ed25519_key
    '

  buildkit_mount=()
  if [ "$enabled" = true ]; then
    # Start the workspace with the prepared mount but no BuildKit daemon or client.
    # A real, pinned SSH connection must work before starting the sidecar.
    buildkit_mount=(-v "$root/scratch/build-cache:/run/mwc-buildkit")
  fi

  mapfile -t workspace_env < <(jq -r '.pod.containers[] | select(.name == "workspace") | .env[] | select(has("value")) | "-e", (.name + "=" + .value)' "$fixture")
  # Model both image-provided Rustup locations; the controller must not override either one.
  rustup_home=/usr/local/rustup
  if [ "$enabled" = true ]; then rustup_home=/workspace/.rustup; fi
  containers+=("$workspace_container")
  start_workspace

  ready=false
  for _attempt in $(seq 1 30); do
    if docker exec "$workspace_container" ssh -p 2222 \
      -o BatchMode=yes -o IdentitiesOnly=yes -o ConnectTimeout=1 -o StrictHostKeyChecking=yes \
      -o UserKnownHostsFile=/run/mwc-ssh/known_hosts \
      -i /run/mwc-ssh/ttyd_client_key workspace@127.0.0.1 'test "$(id -u)" = 1000'; then
      ready=true
      break
    fi
    sleep 1
  done
  test "$ready" = true
  docker exec "$workspace_container" sh -ec '
    test "$(stat -c %U:%G /workspace)" = workspace:workspace
    test "$(stat -c %a /workspace)" = 750
    test "$(stat -c %a /run/mwc-ssh)" = 710
    test "$(stat -c %a /run/mwc-ssh/ssh_host_ed25519_key)" = 600
    test "$(cat /workspace/.codex/sessions/keep)" = keep-session
    test "$(cat /workspace/.codex/state.sqlite)" = keep-sqlite
    test "$(cat /workspace/.cache/keep)" = keep-cache
    test "$(cat /workspace/.cargo/config.toml)" = keep-cargo-config
    test "$(cat /workspace/.npmrc)" = keep-npm-config
    test "$(stat -c %a /workspace/.codex/state.sqlite)" = 600
    test "$(readlink /workspace/.codex/tmp)" = /var/lib/mwc/codex-scratch/tmp
    test "$(readlink /workspace/.codex/.tmp)" = /var/lib/mwc/codex-scratch/dot-tmp
    test "$(stat -c %U:%G /var/lib/mwc/build-scratch)" = workspace:workspace
    test "$(stat -c %U:%G /var/lib/mwc/codex-scratch)" = workspace:workspace
    test "$(stat -c %a /tmp)" = 1777
    test "$(stat -c %a /var/tmp)" = 1777
    test "$(stat -c %d /tmp)" = "$(stat -c %d /var/lib/mwc/build-scratch)"
    test "$(stat -c %d /var/tmp)" = "$(stat -c %d /tmp)"
    test "$(stat -c %d /run/lock)" = "$(stat -c %d /tmp)"
    test "$(stat -c %d /workspace)" != "$(stat -c %d /tmp)"
  '
  # The container and non-login SSH sessions must use the same writable tool locations,
  # independently of a development image's inherited package-manager environment.
  # shellcheck disable=SC2016 # Expand these variables inside each tested session.
  tool_environment='test "$CARGO_HOME" = "$HOME/.cargo" &&
    test "$NPM_CONFIG_CACHE" = /var/lib/mwc/build-scratch/cache/npm &&
    test "$(readlink -f "$CARGO_HOME/registry")" = /var/lib/mwc/build-scratch/cargo-registry &&
    test "$(readlink -f "$CARGO_HOME/git")" = /var/lib/mwc/build-scratch/cargo-git &&
    mkdir -p "$NPM_CONFIG_CACHE" &&
    touch "$CARGO_HOME/registry/write-check" "$NPM_CONFIG_CACHE/write-check" \
      "$HOME/.codex/tmp/write-check" "$HOME/.codex/.tmp/write-check"'
  docker exec --user 1000:1000 "$workspace_container" sh -ec "$tool_environment"
  docker exec "$workspace_container" ssh -p 2222 \
    -o BatchMode=yes -o IdentitiesOnly=yes -o ConnectTimeout=1 -o StrictHostKeyChecking=yes \
    -o UserKnownHostsFile=/run/mwc-ssh/known_hosts \
    -i /run/mwc-ssh/ttyd_client_key workspace@127.0.0.1 "$tool_environment"
  test "$(docker exec --user 1000:1000 "$workspace_container" printenv RUSTUP_HOME)" = "$rustup_home"
  printf -v expected_environment '%s\n%s\n%s' "$rustup_home" 'config value with spaces' 'secret-value'
  # shellcheck disable=SC2016 # Expand the image environment in the non-login SSH session.
  test "$(docker exec "$workspace_container" ssh -p 2222 \
    -o BatchMode=yes -o IdentitiesOnly=yes -o ConnectTimeout=1 -o StrictHostKeyChecking=yes \
    -o UserKnownHostsFile=/run/mwc-ssh/known_hosts \
    -i /run/mwc-ssh/ttyd_client_key workspace@127.0.0.1 \
    'printf "%s\n" "$RUSTUP_HOME" "$MWC_COLD_CONFIG" "$MWC_COLD_SECRET"')" = "$expected_environment"
  if [ "$enabled" = true ]; then
    docker exec "$workspace_container" sh -ec 'test ! -e /run/mwc-buildkit/bin/buildctl'
    jq -er '.config["buildkitd.toml"]' "$fixture" > "$root/config/buildkitd.toml"
    mapfile -t buildkit_env < <(jq -r '.pod.containers[] | select(.name == "buildkitd") | .env[] | "-e", (.name + "=" + .value)' "$fixture")
    setup=$(jq -er '.pod.containers[] | select(.name == "buildkitd") | .args[0]' "$fixture")
    buildkit_config_mount=$(jq -er '.pod.containers[] | select(.name == "buildkitd") |
      .volumeMounts[] | select(.name == "workspace-config" and .readOnly) | .mountPath' "$fixture")
    containers+=("$buildkit_container")
    start_buildkit
    ready=false
    for _attempt in $(seq 1 30); do
      if docker exec --user 1000:1000 "$workspace_container" \
        /run/mwc-buildkit/bin/buildctl --addr tcp://127.0.0.1:1234 debug workers | grep -q linux; then
        ready=true
        break
      fi
      sleep 1
    done
    test "$ready" = true
    docker exec "$buildkit_container" sh -ec '
      test "$(id -u)" = 1000
      test ! -e /var/lib/mwc-buildkit/config
    '
    # This phase keeps the BuildKit configuration but tests the workspace on its own.
    # End other TMP writes before filling the shared filesystem.
    docker rm --force "$buildkit_container" >/dev/null
    docker exec --user 1000:1000 "$workspace_container" sh -ec '
      rm /run/mwc-buildkit/bin/buildctl
      rmdir /run/mwc-buildkit/bin
    '
  fi
  docker exec --user 1000:1000 "$workspace_container" sh -ec '
    rmdir /var/lib/mwc/build-scratch/cargo-target
    # Bootstrap clears both scratch targets on restart. Leave no probe inode to free.
    rm /var/lib/mwc/codex-scratch/tmp/write-check /var/lib/mwc/codex-scratch/dot-tmp/write-check
    rmdir /var/lib/mwc/codex-scratch/dot-tmp
    mkdir /tmp/inode-fill
  '
  # A full temporary filesystem rejects ordinary writes without consuming Home or stopping SSH.
  if docker exec --user 1000:1000 "$workspace_container" \
    env LC_ALL=C dd if=/dev/zero of=/run/lock/capacity-fill bs=1M count=256 \
    2>"$root/tmp-full.stderr"; then
    echo "temporary storage unexpectedly exceeded its filesystem capacity" >&2
    exit 1
  fi
  grep -q 'No space left on device' "$root/tmp-full.stderr"
  docker exec "$workspace_container" ssh -p 2222 \
    -o BatchMode=yes -o IdentitiesOnly=yes -o ConnectTimeout=1 -o StrictHostKeyChecking=yes \
    -o UserKnownHostsFile=/run/mwc-ssh/known_hosts \
    -i /run/mwc-ssh/ttyd_client_key workspace@127.0.0.1 \
    'set -e
      test "$(df --output=avail /tmp | tail -1)" -eq 0
      test "$(df --output=iavail /tmp | tail -1)" -gt 0
      printf "%s\n" home-still-writable > "$HOME/tmp-capacity-home"'
  # Replace the container holding the same Home and still-full TMP, with the original host pin.
  # Exhaust inodes too so an absent cache directory cannot be recreated before SSH.
  docker exec --user 1000:1000 "$workspace_container" sh -ec '
    i=0
    while ( : > "/tmp/inode-fill/$i" ) 2>/dev/null; do i=$((i + 1)); done
    test "$(df -Pi /tmp | awk "NR == 2 {print \$4}")" = 0
  '
  if [ "$enabled" = true ]; then
    # With no free inodes, the missing client cache directory cannot be recreated.
    # Observe the launch attempt independently of whether the real daemon can
    # initialize on a full filesystem. The real startup was checked above.
    cat > "$root/config/rootlesskit-probe" <<'EOF'
#!/bin/sh
printf '%s\n' 'BuildKit daemon launch attempted'
EOF
    chmod 0555 "$root/config/rootlesskit-probe"
    start_buildkit -v "$root/config/rootlesskit-probe:/usr/bin/rootlesskit:ro"
    test "$(docker wait "$buildkit_container")" = 0
    docker logs "$buildkit_container" 2>&1 | grep -F 'BuildKit daemon launch attempted'
    docker exec "$workspace_container" test ! -e /run/mwc-buildkit/bin
    docker rm "$buildkit_container" >/dev/null
  fi
  docker exec "$workspace_container" cat /run/mwc-ssh/known_hosts > "$root/config/known_hosts.before"
  original_id=$(docker inspect --format '{{.Id}}' "$workspace_container")
  docker rm --force "$workspace_container" >/dev/null
  start_workspace
  test "$(docker inspect --format '{{.Id}}' "$workspace_container")" != "$original_id"
  ready=false
  for _attempt in $(seq 1 30); do
    # shellcheck disable=SC2016
    if reconnect 'test "$(id -u)" = 1000'; then
      ready=true
      break
    fi
    sleep 1
  done
  test "$ready" = true
  # shellcheck disable=SC2016
  reconnect 'set -ex
      test -s /run/lock/capacity-fill
      test ! -d /var/lib/mwc/build-scratch/cargo-target
      test "$(readlink "$HOME/.codex/.tmp")" = /var/lib/mwc/codex-scratch/dot-tmp
      test "$(cat "$HOME/tmp-capacity-home")" = home-still-writable
      test "$(cat "$HOME/.codex/sessions/keep")" = keep-session
      socket_dir=/tmp/codex-daemon-$(id -u)
      test "$(stat -c %u:%a "$socket_dir")" = 1000:700
      test "$(stat -c %d "$socket_dir")" != "$(stat -c %d /tmp)"
      touch "$socket_dir/mwc-ci-write"'
  docker exec "$workspace_container" test ! -e /run/mwc-ssh/home-degraded
  # Release blocks, but not the inode. An existing file is writable while a
  # new file still fails with ENOSPC. Recover through SSH as the workspace user.
  # shellcheck disable=SC2016
  reconnect 'set -ex
    test "$(df --output=avail /tmp | tail -1)" -eq 0
    printf x > /run/lock/capacity-fill
    test "$(df --output=avail /tmp | tail -1)" -gt 0
    test "$(df --output=iavail /tmp | tail -1)" -eq 0
    if message=$(LC_ALL=C touch /tmp/tmp-capacity-recovered 2>&1); then exit 1; fi
    printf "%s\n" "$message" | grep -F "No space left on device"
    set +x
    rm /tmp/inode-fill/[0-9]*
    rmdir /tmp/inode-fill
    rm /run/lock/capacity-fill'
  # shellcheck disable=SC2016
  reconnect 'set -ex
    test "$(df --output=iavail /tmp | tail -1)" -gt 0
    printf "%s\n" recovered > /tmp/tmp-capacity-recovered
    test "$(cat /var/tmp/tmp-capacity-recovered)" = recovered
    test "$(cat /workspace/tmp-capacity-home)" = home-still-writable
  '
  echo "cold start and replacement with full TMP preserved strict SSH and Home (buildkit=$enabled)"
  if [ "$enabled" = false ]; then
    started=$(docker inspect --format '{{.State.StartedAt}}' "$workspace_container")
    docker exec --user 1000:1000 "$workspace_container" sh -ec '
      mkdir /workspace/quota-test
      if error=$(LC_ALL=C dd if=/dev/zero of=/workspace/quota-test/fill bs=1M count=80 conv=fsync 2>&1); then
        exit 1
      fi
      echo "$error" | grep -F "Disk quota exceeded"
    '
    (cd "$root/tenants/102" && sudo -u '#1000' sh -ec 'echo neighbor > check')
    # shellcheck disable=SC2016
    reconnect 'set -e
        rm /workspace/quota-test/fill
        echo recovered > /workspace/quota-test/check
        test "$(cat /workspace/.codex/sessions/keep)" = keep-session'
    # shellcheck disable=SC2016
    reconnect 'test "$(cat /workspace/quota-test/check)" = recovered'
    test "$started" = "$(docker inspect --format '{{.State.StartedAt}}' "$workspace_container")"
    echo "ext4 project quota isolated writes; SSH cleanup succeeded without container restart"
  fi
done
success=true
