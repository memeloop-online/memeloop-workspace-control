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
    -v "$root/scratch/$lock_sub_path:/run/lock" \
    -v "$root/home:/workspace" -v "$root/config:/etc/workspace-platform:ro" \
    -v "$root/identity:/etc/ssh/platform:ro" \
    -v "$root/injections/config:/var/run/workspace-injections/config:ro" \
    -v "$root/injections/secret:/var/run/workspace-injections/secret:ro" \
    -v "$root/scratch/workspace-cache:/var/lib/mwc/build-scratch" \
    -v "$root/scratch/codex-session-scratch:/var/lib/mwc/codex-scratch" \
    "${buildkit_mount[@]}" "${codex_mount[@]}" --entrypoint /etc/workspace-platform/mwc-workspace-bootstrap \
    "$image" serve >/dev/null
}

refill_retained_tmp() {
  local phase=$1
  # Container teardown and bootstrap can release blocks and inodes. Keep the
  # same synthetic files and restore the pressure at both test boundaries.
  if sudo env LC_ALL=C dd if=/dev/zero of="$root/scratch/$lock_sub_path/capacity-fill" \
    oflag=append conv=notrunc bs=1M count=256 2>"$root/tmp-refill.stderr"; then
    echo "retained TMP did not fill (buildkit=$enabled, phase=$phase)" >&2
    exit 1
  fi
  if ! grep -q 'No space left on device' "$root/tmp-refill.stderr"; then
    cat "$root/tmp-refill.stderr" >&2
    exit 1
  fi
  sudo sh -eu -c '
    tmp=$1 phase=$2 enabled=$3
    i=0
    while ( : > "$tmp/inode-fill/$phase-$i" ) 2>/dev/null; do i=$((i + 1)); done
    blocks=$(df -Pk "$tmp" | awk "NR == 2 {print \$4}")
    inodes=$(df -Pi "$tmp" | awk "NR == 2 {print \$4}")
    printf "retained TMP (buildkit=%s, phase=%s): available KiB=%s, free inodes=%s, refilled=%s\n" \
      "$enabled" "$phase" "$blocks" "$inodes" "$i"
    test "$blocks:$inodes" = 0:0
  ' sh "$root/scratch/tmp" "$phase" "$enabled"
}

for enabled in false true; do
  fixture="$fixtures/buildkit-$enabled.json"
  root="$fixture_root/$enabled"
  workspace_container="mwc-cold-start-$$-$enabled"
  buildkit_container="mwc-cold-buildkit-$$-$enabled"
  mkdir -p "$root/home" "$root/scratch" "$root/config" "$root/identity" \
    "$root/injections/config" "$root/injections/secret"
  sudo mount -t tmpfs -o size=128m,nr_inodes=512,mode=0755 tmpfs "$root/scratch"
  scratch_mounts+=("$root/scratch")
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

  # Seed durable data, not layout. Both cases enter serve without prepare-layout or prepare.
  docker run --rm --network none --entrypoint sh \
    -v "$root/home:/workspace" -v "$root/identity:/etc/ssh/platform" \
    "$image" -ec '
      install -d -m 0700 -o workspace -g workspace \
        /workspace/.codex /workspace/.codex/sessions /workspace/.cache /workspace/.cargo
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
  codex_mount=()
  if [ "$enabled" = true ]; then
    # Start the workspace with the prepared mount but no BuildKit daemon or client.
    # A real, pinned SSH connection must work before starting the sidecar.
    buildkit_mount=(-v "$root/scratch/build-cache:/run/mwc-buildkit")
  fi
  if [ -n "${MWC_CODEX_PRESSURE_PACKAGE:-}" ]; then
    # Reserve just the version-pinned daemon socket path, on its own bounded mount.
    # Create the mount point while TMP still has inodes, as on a fresh workspace.
    sudo install -d -m 0700 -o 1000 -g 1000 "$root/scratch/tmp/codex-daemon-1000"
    codex_mount=(-v "$MWC_CODEX_PRESSURE_PACKAGE:/opt/mwc-ci-codex:ro")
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
  if [ "${#codex_mount[@]}" -ne 0 ]; then
    node tests/workspace_codex_handshake.mjs "$workspace_container" /run/mwc-ssh/known_hosts "fresh buildkit=$enabled"
    docker exec --user 1000:1000 "$workspace_container" \
      timeout 20 /opt/mwc-ci-codex/bin/codex app-server daemon stop
  fi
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
    mapfile -t buildkit_env < <(jq -r '.pod.containers[] | select(.name == "buildkitd") | .env[] | "-e", (.name + "=" + .value)' "$fixture")
    setup=$(jq -er '.pod.containers[] | select(.name == "buildkitd") | .args[0]' "$fixture")
    containers+=("$buildkit_container")
    docker run --detach --name "$buildkit_container" --network "container:$workspace_container" \
      --privileged --read-only --user 1000:1000 "${buildkit_env[@]}" \
      -v "$root/scratch/build-cache:/var/lib/mwc-buildkit" \
      -v "$root/scratch/build-cache:/home/user/.local/share/buildkit" \
      -v "$root/scratch/build-cache/tmp:/tmp" \
      --entrypoint sh "$buildkit_image" -c "$setup" >/dev/null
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
    docker exec "$buildkit_container" sh -ec 'test "$(id -u)" = 1000'
  fi
  docker exec --user 1000:1000 "$workspace_container" sh -ec '
    rmdir /var/lib/mwc/build-scratch/cargo-target
    if [ -x /opt/mwc-ci-codex/bin/codex ]; then
      # The stopped fixture daemon leaves disposable data under its .tmp link.
      rm -rf -- /var/lib/mwc/codex-scratch/dot-tmp
    else
      rm /var/lib/mwc/codex-scratch/dot-tmp/write-check
      rmdir /var/lib/mwc/codex-scratch/dot-tmp
    fi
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
    'printf "%s\n" home-still-writable > "$HOME/tmp-capacity-home"'
  # Replace the container holding the same Home and still-full TMP, with the original host pin.
  # Exhaust inodes too so an absent cache directory cannot be recreated before SSH.
  docker exec --user 1000:1000 "$workspace_container" sh -ec '
    mkdir /tmp/inode-fill
    i=0
    while ( : > "/tmp/inode-fill/$i" ) 2>/dev/null; do i=$((i + 1)); done
    test "$(df -Pi /tmp | awk "NR == 2 {print \$4}")" = 0
  '
  docker exec "$workspace_container" cat /run/mwc-ssh/known_hosts > "$root/config/known_hosts.before"
  original_id=$(docker inspect --format '{{.Id}}' "$workspace_container")
  if [ "$enabled" = true ]; then docker rm --force "$buildkit_container" >/dev/null; fi
  docker rm --force "$workspace_container" >/dev/null
  refill_retained_tmp post-teardown
  if [ "${#codex_mount[@]}" -ne 0 ]; then
    # Match the K3s fixture: bind an independently mounted tmpfs at the existing
    # target. Keep both parent and child in Docker's destination-ordered bind list.
    mkdir "$root/socket"
    sudo mount -t tmpfs -o size=1m,nosuid,nodev,noexec,mode=0700,uid=1000,gid=1000 tmpfs "$root/socket"
    scratch_mounts+=("$root/socket")
    codex_mount+=(-v "$root/socket:/tmp/codex-daemon-1000")
  fi
  start_workspace
  test "$(docker inspect --format '{{.Id}}' "$workspace_container")" != "$original_id" || {
    echo "workspace container was not replaced (buildkit=$enabled)" >&2
    exit 1
  }
  replacement_ssh=(docker exec "$workspace_container" ssh -p 2222
    -o BatchMode=yes -o IdentitiesOnly=yes -o ConnectTimeout=1 -o StrictHostKeyChecking=yes
    -o UserKnownHostsFile=/etc/workspace-platform/known_hosts.before
    -i /run/mwc-ssh/ttyd_client_key workspace@127.0.0.1)
  ready=false
  for _attempt in $(seq 1 30); do
    if "${replacement_ssh[@]}" true; then
      ready=true
      break
    fi
    sleep 1
  done
  test "$ready" = true || { echo "strict SSH did not recover (buildkit=$enabled)" >&2; exit 1; }
  printf 'replacement accepted strict SSH (buildkit=%s)\n' "$enabled"
  # shellcheck disable=SC2016 # Expand HOME in the remote SSH session.
  "${replacement_ssh[@]}" '
    test -s /run/lock/capacity-fill || { echo "TMP fill file was lost" >&2; exit 1; }
    test ! -d /var/lib/mwc/build-scratch/cargo-target || { echo "bootstrap recreated cargo-target during inode exhaustion" >&2; exit 1; }
    test "$(readlink "$HOME/.codex/.tmp")" = /var/lib/mwc/codex-scratch/dot-tmp || { echo "Codex TMP link was lost" >&2; exit 1; }
    test "$(cat "$HOME/tmp-capacity-home")" = home-still-writable || { echo "Home write did not survive replacement" >&2; exit 1; }
    test "$(cat "$HOME/.codex/sessions/keep")" = keep-session || { echo "Codex Home marker did not survive replacement" >&2; exit 1; }
  '
  docker exec "$workspace_container" test ! -e /run/mwc-ssh/home-degraded || {
    echo "bootstrap degraded Home under TMP pressure (buildkit=$enabled)" >&2
    exit 1
  }
  refill_retained_tmp post-start
  if [ "${#codex_mount[@]}" -ne 0 ]; then
    docker exec --user 1000:1000 "$workspace_container" sh -ec '
      socket_dir=/tmp/codex-daemon-1000
      owner_mode=$(stat -c "%u:%a" "$socket_dir")
      socket_device=$(stat -c %d "$socket_dir")
      tmp_device=$(stat -c %d /tmp)
      tmp_free_blocks=$(df -Pk /tmp | awk "NR == 2 {print \$4}")
      tmp_free_inodes=$(df -Pi /tmp | awk "NR == 2 {print \$4}")
      printf "native replacement: socket owner:mode=%s socket device=%s TMP device=%s TMP free KiB:inodes=%s:%s\n" \
        "$owner_mode" "$socket_device" "$tmp_device" "$tmp_free_blocks" "$tmp_free_inodes"
      test "$tmp_free_blocks:$tmp_free_inodes" = 0:0 || {
        echo "ordinary TMP pressure changed before the Codex handshake" >&2; exit 1;
      }
      test "$owner_mode" = 1000:700 || { echo "socket UID or mode mismatch" >&2; exit 1; }
      test "$socket_device" != "$tmp_device" || { echo "socket mount did not reach the container" >&2; exit 1; }
      : > "$socket_dir/synthetic-writable"
      rm "$socket_dir/synthetic-writable"
    '
    node tests/workspace_codex_handshake.mjs "$workspace_container" \
      /etc/workspace-platform/known_hosts.before "retained-full-socket-tmpfs buildkit=$enabled"
    docker exec --user 1000:1000 "$workspace_container" sh -ec '
      control="$HOME/.codex/app-server-control/app-server-control.sock"
      case "$(readlink "$control")" in
        /tmp/codex-daemon-1000/*)
          test -S "$control" || { echo "Codex control socket is missing" >&2; exit 1; } ;;
        *) echo "Codex control socket was not published on the independent mount" >&2; exit 1 ;;
      esac
      blocks=$(df -Pk /tmp | awk "NR == 2 {print \$4}")
      inodes=$(df -Pi /tmp | awk "NR == 2 {print \$4}")
      test "$blocks:$inodes" = 0:0 || {
        echo "ordinary TMP pressure changed during the Codex handshake" >&2; exit 1;
      }
    '
  fi
  docker exec --user 1000:1000 "$workspace_container" sh -ec '
    export LC_ALL=C
    if error=$( (printf x > /var/lib/mwc/build-scratch/cache/tmp-capacity-full) 2>&1); then
      echo "temporary storage is no longer full after container replacement" >&2
      exit 1
    fi
    case "$error" in
      *"No space left on device"*) ;;
      *) printf "expected ENOSPC for an ordinary TMP write, got: %s\n" "$error" >&2; exit 1 ;;
    esac
    rm -rf /tmp/inode-fill
    rm /run/lock/capacity-fill
    printf "%s\n" recovered > /tmp/tmp-capacity-recovered
    test "$(cat /var/tmp/tmp-capacity-recovered)" = recovered
    test "$(cat /workspace/tmp-capacity-home)" = home-still-writable
  '
  echo "cold start and replacement with full TMP preserved strict SSH and Home (buildkit=$enabled)"
done
success=true
