#!/bin/sh
set -eu
unset RUSTUP_HOME

install -d /etc/ssh/platform /etc/workspace-platform /workspace/.mwc
printf '[]\n' > /etc/workspace-platform/port-mappings.json
install -d -m 0750 -o workspace -g workspace /workspace/.codex /workspace/.codex/sessions /workspace/.codex/logs
install -d -m 0750 -o root -g root /workspace/.codex/.tmp
install -d -m 0750 -o root -g root /workspace/.codex/tmp/arg0/stale-root-owned
install -d -m 0755 -o root -g root /workspace/.codex/skills/user-skill
printf '%s\n' keep > /workspace/.codex/skills/user-skill/SKILL.md
printf '%s\n' stale > /workspace/.codex/.tmp/stale
printf '%s\n' stale > /workspace/.codex/tmp/arg0/stale-root-owned/lock
printf '%s\n' keep > /workspace/.codex/sessions/keep
printf '%s\n' keep > /workspace/.codex/logs/keep
printf '%s\n' keep > /workspace/.codex/logs_2.sqlite
printf '%s\n' keep > /workspace/.codex/logs_2.sqlite-shm
printf '%s\n' keep > /workspace/.codex/logs_2.sqlite-wal
printf '%s\n' keep > /workspace/.codex/session_index.jsonl
printf '%s\n' keep > /workspace/.codex/config.toml
printf '%s\n' keep > /workspace/.codex/auth.json
ssh-keygen -q -t ed25519 -N '' -f /etc/ssh/platform/ssh_host_ed25519_key
# Exercise the common Debian service-account state that previously rejected public keys before
# AuthorizedKeysFile was consulted.
usermod -p '!locked' workspace
cat > /etc/workspace-platform/sshd_config <<'EOF'
Port 2222
HostKey /run/mwc-ssh/ssh_host_ed25519_key
AuthorizedKeysFile /run/mwc-ssh/authorized_keys
PidFile /run/mwc-ssh/sshd.pid
PasswordAuthentication no
EOF

# The reserve is the only Home object that the platform may remove under critical pressure.
fallocate -l 1M /workspace/.mwc/storage-reserve
dd if=/dev/zero of=/workspace/fill bs=1M count=64 2>/dev/null || true
test "$(df -P /workspace | awk 'NR == 2 {print $5}')" = "100%"

MWC_WORKSPACE_USER=workspace \
MWC_WORKSPACE_HOME=/workspace \
MWC_HOME_RESERVE_MIB=1 \
  /usr/local/bin/mwc-workspace-bootstrap prepare

test -s /run/mwc-ssh/authorized_keys
test -s /run/mwc-ssh/ttyd_client_key
test -s /run/mwc-ssh/ssh_host_ed25519_key
test -s /run/mwc-ssh/known_hosts
test -s /run/mwc-ssh/sshd_config
/usr/sbin/sshd -t -f /run/mwc-ssh/sshd_config
test "$(getent shadow workspace | cut -d: -f2)" = "NP"
test "$(stat -c %a /run/mwc-ssh)" = "710"
test "$(stat -c %U:%G /run/mwc-ssh)" = "root:workspace"
su -s /bin/sh workspace -c 'test -r /run/mwc-ssh/authorized_keys'
test "$(stat -c %a /workspace)" = "750"
test "$(stat -c %U:%G /workspace)" = "workspace:workspace"
test -e /run/mwc-ssh/reserve-released
test ! -e /workspace/.mwc/storage-reserve
test "$(df -P /workspace | awk 'NR == 2 {print $5}')" != "100%"
test -s /run/mwc-ssh/storage-banner
test -L /workspace/.codex/.tmp
test "$(readlink /workspace/.codex/.tmp)" = /var/lib/mwc/codex-scratch/dot-tmp
test -L /workspace/.codex/tmp
test "$(readlink /workspace/.codex/tmp)" = /var/lib/mwc/codex-scratch/tmp
test ! -e /var/lib/mwc/codex-scratch/dot-tmp/stale
test ! -e /var/lib/mwc/codex-scratch/tmp/arg0
test -s /workspace/.codex/sessions/keep
test -s /workspace/.codex/logs/keep
test -s /workspace/.codex/logs_2.sqlite
test -s /workspace/.codex/logs_2.sqlite-shm
test -s /workspace/.codex/logs_2.sqlite-wal
test -s /workspace/.codex/session_index.jsonl
test -s /workspace/.codex/config.toml
test -s /workspace/.codex/auth.json
test "$(stat -c %U:%G /workspace/.codex/skills)" = workspace:workspace
su -s /bin/sh workspace -c 'mkdir /workspace/.codex/skills/.system; printf installed > /workspace/.codex/skills/.system/marker'
test "$(cat /workspace/.codex/skills/user-skill/SKILL.md)" = keep
test "$(stat -c %U:%G /workspace/.codex/skills/user-skill/SKILL.md)" = root:root

# SSH keys remain available through file injection failures, and failed files retry in place.
# All data below belongs to this isolated fixture.
rm -f /workspace/fill
injection_config=/var/run/workspace-injections/config
injection_secret=/var/run/workspace-injections/secret
install -d "$injection_config" "$injection_secret"
printf '%s' fixture-layout > "$injection_config/injection-layout"
cp "$injection_config/injection-layout" "$injection_secret/injection-layout"
printf '%s\n' old > "$injection_config/recovery-file"
cp /etc/ssh/platform/ssh_host_ed25519_key.pub "$injection_config/recovery-key"
cat > "$injection_config/workspace-files.json" <<'EOF'
{"files":[
  {"object":"config_map","data_key":"recovery-file","target":"/workspace/recovery-file","kind":"file","mode":416},
  {"object":"config_map","data_key":"recovery-key","target":"/workspace/.ssh/authorized_keys","kind":"ssh_public_key"}
]}
EOF
prepare_recovery_fixture() {
    MWC_WORKSPACE_USER=workspace MWC_WORKSPACE_HOME=/workspace MWC_HOME_RESERVE_MIB=1 \
        /usr/local/bin/mwc-workspace-bootstrap prepare
    /usr/sbin/sshd -t -f /run/mwc-ssh/sshd_config
    test -s /run/mwc-ssh/authorized_keys
    test -s /run/mwc-ssh/ttyd_client_key
}
prepare_recovery_fixture
test ! -e /run/mwc-ssh/injection-failed
test "$(cat /workspace/recovery-file)" = old
test "$(stat -c %a /workspace/recovery-file)" = 640
test "$(stat -c %U:%G /workspace/recovery-file)" = workspace:workspace
cp /run/mwc-ssh/authorized_keys /tmp/expected-authorized-keys

# Unchanged injected files keep their inode/mtime, avoiding repeated skill reloads.
injected_identity=$(stat -c '%i:%y' /workspace/recovery-file)
prepare_recovery_fixture
test "$(stat -c '%i:%y' /workspace/recovery-file)" = "$injected_identity"
chmod 0600 /workspace/recovery-file
prepare_recovery_fixture
test "$(stat -c %a /workspace/recovery-file)" = 640
chown root:root /workspace/recovery-file
prepare_recovery_fixture
test "$(stat -c %U:%G /workspace/recovery-file)" = workspace:workspace
# A same-content symlink must still be replaced by an independent regular file.
rm /workspace/recovery-file
ln -s "$injection_config/recovery-file" /workspace/recovery-file
prepare_recovery_fixture
test ! -L /workspace/recovery-file
test "$(stat -c %a /workspace/recovery-file)" = 640

# A real directory is not a file target. Repeated sync must leave no temporary
# copies in the directory or its parent, and must keep SSH working.
rm /workspace/recovery-file
mkdir /workspace/recovery-file
printf '%s\n' keep > /workspace/recovery-file/marker
for _ in 1 2; do
    prepare_recovery_fixture
    test -e /run/mwc-ssh/injection-failed
    grep -q '文件注入未能完全更新' /run/mwc-ssh/storage-banner
    test "$(cat /workspace/recovery-file/marker)" = keep
    test -z "$(find /workspace -maxdepth 2 -name '.mwc-injection.*' -print -quit)"
    cmp /tmp/expected-authorized-keys /run/mwc-ssh/authorized_keys
done

# A final symlink to a directory is replaced just like a symlink to a file.
# The referenced directory and its contents are not injection destinations.
mv /workspace/recovery-file /workspace/recovery-directory
ln -s /workspace/recovery-directory /workspace/recovery-file
prepare_recovery_fixture
test ! -e /run/mwc-ssh/injection-failed
test ! -L /workspace/recovery-file
test -f /workspace/recovery-file
cmp "$injection_config/recovery-file" /workspace/recovery-file
test "$(cat /workspace/recovery-directory/marker)" = keep
test -z "$(find /workspace/recovery-directory -mindepth 1 ! -name marker -print -quit)"

# A regular file in place of a parent directory forces a persistent injection failure.
printf '%s\n' keep > /workspace/blocked-parent
printf '%s\n' new > "$injection_config/recovery-file"
jq '.files += [{"object":"config_map","data_key":"recovery-file","target":"/workspace/blocked-parent/config","kind":"file"}]' \
    "$injection_config/workspace-files.json" > /tmp/recovery-manifest
cp /tmp/recovery-manifest "$injection_config/workspace-files.json"
prepare_recovery_fixture
test -e /run/mwc-ssh/injection-failed
grep -q '文件注入未能完全更新' /run/mwc-ssh/storage-banner
test "$(cat /workspace/blocked-parent)" = keep
cmp /tmp/expected-authorized-keys /run/mwc-ssh/authorized_keys

rm /workspace/blocked-parent
mkdir /workspace/blocked-parent
prepare_recovery_fixture
test ! -e /run/mwc-ssh/injection-failed
test "$(cat /workspace/recovery-file)" = new
test "$(cat /workspace/blocked-parent/config)" = new
! grep -q '文件注入未能完全更新' /run/mwc-ssh/storage-banner
cmp /tmp/expected-authorized-keys /run/mwc-ssh/authorized_keys

# Rotate the authorized key while an unrelated file cannot be written to a full Home.
ssh-keygen -q -t ed25519 -N '' -f /tmp/enospc-client
cp /tmp/enospc-client.pub "$injection_config/recovery-key"
rm /workspace/blocked-parent/config
if LC_ALL=C dd if=/dev/zero of=/workspace/fill bs=1M count=64 2>/tmp/injection-fill.stderr; then
    echo 'fixture Home unexpectedly accepted the capacity filler' >&2
    exit 1
fi
grep -q 'No space left on device' /tmp/injection-fill.stderr
LC_ALL=C prepare_recovery_fixture 2>/tmp/injection-prepare.stderr
grep -q 'No space left on device' /tmp/injection-prepare.stderr
{
    cat /run/mwc-ssh/ttyd_client_key.pub /tmp/enospc-client.pub
    printf '\n'
} > /tmp/expected-authorized-keys
cmp /tmp/expected-authorized-keys /run/mwc-ssh/authorized_keys

# A newly created Pod has no previous authorized_keys file to fall back to.
rm /run/mwc-ssh/authorized_keys
prepare_recovery_fixture
cmp /tmp/expected-authorized-keys /run/mwc-ssh/authorized_keys
test -e /run/mwc-ssh/injection-failed
grep -q '文件注入未能完全更新' /run/mwc-ssh/storage-banner
test ! -e /workspace/blocked-parent/config
rm /workspace/fill
prepare_recovery_fixture
test ! -e /run/mwc-ssh/injection-failed
test "$(cat /workspace/blocked-parent/config)" = new

# Parse failures, invalid modes and missing SSH sources must never clear the warning or
# replace working authorized keys with a partial key set. Every case must recover in place.
cp "$injection_config/workspace-files.json" /tmp/good-injection-manifest
for failure in malformed non_array invalid_metadata invalid_mode missing_key; do
    cp /etc/ssh/platform/ssh_host_ed25519_key.pub "$injection_config/recovery-key"
    case "$failure" in
        malformed) printf '{' > "$injection_config/workspace-files.json" ;;
        non_array) printf '{"files":null}' > "$injection_config/workspace-files.json" ;;
        invalid_metadata)
            jq '.files[0].owner = [] | .files += [{
                object:"config_map",data_key:"recovery-file",target:"/workspace/after-invalid-row",kind:"file"
            }]' /tmp/good-injection-manifest > "$injection_config/workspace-files.json"
            ;;
        invalid_mode) jq '.files[0].mode = "invalid"' /tmp/good-injection-manifest > "$injection_config/workspace-files.json" ;;
        missing_key) jq '.files[1].data_key = "missing-key"' /tmp/good-injection-manifest > "$injection_config/workspace-files.json" ;;
    esac
    prepare_recovery_fixture
    test -e /run/mwc-ssh/injection-failed
    cmp /tmp/expected-authorized-keys /run/mwc-ssh/authorized_keys
    test "$(cat /workspace/recovery-file)" = new
    if [ "$failure" = invalid_metadata ]; then
        cmp "$injection_config/recovery-file" /workspace/after-invalid-row
    fi
    cp /tmp/enospc-client.pub "$injection_config/recovery-key"
    cp /tmp/good-injection-manifest "$injection_config/workspace-files.json"
    prepare_recovery_fixture
    test ! -e /run/mwc-ssh/injection-failed
    cmp /tmp/expected-authorized-keys /run/mwc-ssh/authorized_keys
done
test -z "$(find /run/mwc-ssh -maxdepth 1 -name '.injection-sync.*' -print -quit)"

# File metadata is data even when a target contains shell syntax or embedded newlines.
special_target=$(cat <<'EOF'
/workspace/metadata space 'single' "double" \backslash
line $(touch /tmp/mwc-files-command-substitution-ran) `touch /tmp/mwc-files-backtick-ran` end
EOF
)
test ! -e /tmp/mwc-files-command-substitution-ran
test ! -e /tmp/mwc-files-backtick-ran
printf '%s' 'exact metadata payload' > "$injection_config/metadata-file"
jq --arg target "$special_target" '.files += [{
    object:"config_map",data_key:"metadata-file",target:$target,kind:"config_file",
    mode:416,owner:"workspace",group:"workspace"
}]' /tmp/good-injection-manifest > "$injection_config/workspace-files.json"
prepare_recovery_fixture
test ! -e /run/mwc-ssh/injection-failed
cmp "$injection_config/metadata-file" "$special_target"
test "$(stat -c %a "$special_target")" = 640
test "$(stat -c %U:%G "$special_target")" = workspace:workspace
test ! -e /tmp/mwc-files-command-substitution-ran
test ! -e /tmp/mwc-files-backtick-ran
cmp /tmp/expected-authorized-keys /run/mwc-ssh/authorized_keys
cp /tmp/good-injection-manifest "$injection_config/workspace-files.json"

# Parse environment metadata together while reading each actual value from its original
# Secret/ConfigMap file. Reserved fields must be skipped before their sources are opened.
install -d /var/run/workspace-injections/secret
environment_secret=/var/run/workspace-injections/secret
config_value=$(cat <<'EOF'
配置 "双引号" \path with spaces
EOF
)
secret_value=$(cat <<'EOF'
秘密 '单引号' "double" \path $HOME
EOF
)
printf '%s' "$config_value" > "$injection_config/metadata-config"
printf '%s' "$secret_value" > "$environment_secret/metadata-secret"
cat > "$injection_config/workspace-environment.json" <<'EOF'
{"environment":[
  {"name":"MWC_METADATA_CONFIG","object":"config_map","data_key":"metadata-config"},
  {"name":"PATH","object":"config_map","data_key":"reserved-missing"},
  {"name":"MWC_METADATA_SECRET","object":"secret","data_key":"metadata-secret"},
  {"name":"CARGO_HOME","object":"config_map","data_key":"reserved-missing"},
  {"name":"RUSTUP_HOME","object":"secret","data_key":"reserved-missing"},
  {"name":"NPM_CONFIG_CACHE","object":"secret","data_key":"reserved-missing"},
  {"name":"HOME","object":"secret","data_key":"reserved-missing"}
]}
EOF
prepare_recovery_fixture
cat > /tmp/expected-metadata-setenv <<'EOF'
SetEnv "MWC_METADATA_CONFIG=配置 \"双引号\" \\path with spaces" "MWC_METADATA_SECRET=秘密 '单引号' \"double\" \\path $HOME"
EOF
while IFS= read -r expected_line; do
    grep -F "${expected_line#SetEnv }" /run/mwc-ssh/sshd_config
done < /tmp/expected-metadata-setenv
test "$(grep -c '^SetEnv ' /run/mwc-ssh/sshd_config)" = 1
test -z "$(find /run/mwc-ssh -maxdepth 1 -name '.environment-metadata.*' -print -quit)"
cp "$injection_config/workspace-environment.json" /tmp/good-environment-manifest
cp /run/mwc-ssh/sshd_config /tmp/good-runtime-sshd-config
for failure in malformed non_array missing_value invalid_object; do
    case "$failure" in
        malformed) printf '{' > "$injection_config/workspace-environment.json" ;;
        non_array) printf '{"environment":null}' > "$injection_config/workspace-environment.json" ;;
        missing_value) jq '.environment[0].data_key = "missing-value"' /tmp/good-environment-manifest > "$injection_config/workspace-environment.json" ;;
        invalid_object) jq '.environment[0].object = "unknown"' /tmp/good-environment-manifest > "$injection_config/workspace-environment.json" ;;
    esac
    if MWC_WORKSPACE_USER=workspace MWC_WORKSPACE_HOME=/workspace MWC_HOME_RESERVE_MIB=1 \
        /usr/local/bin/mwc-workspace-bootstrap prepare; then
        echo "invalid environment metadata unexpectedly succeeded: $failure" >&2
        exit 1
    fi
    cmp /tmp/good-runtime-sshd-config /run/mwc-ssh/sshd_config
    test -z "$(find /run/mwc-ssh -maxdepth 1 -name '.environment-metadata.*' -print -quit)"
    cp /tmp/good-environment-manifest "$injection_config/workspace-environment.json"
    prepare_recovery_fixture
    test "$(grep -c '^SetEnv ' /run/mwc-ssh/sshd_config)" = 1
done
rm "$injection_config/workspace-environment.json"

# Image-provided Rustup paths use the same SSH quoting as injected values. Empty or absent
# image values must not create a platform default, and injected values cannot replace them.
RUSTUP_HOME='/workspace/toolchains "quoted" \path' prepare_recovery_fixture
grep -F '"RUSTUP_HOME=/workspace/toolchains \"quoted\" \\path"' /run/mwc-ssh/sshd_config
RUSTUP_HOME= prepare_recovery_fixture
! grep -q 'RUSTUP_HOME=' /run/mwc-ssh/sshd_config
unset RUSTUP_HOME
prepare_recovery_fixture
! grep -q 'RUSTUP_HOME=' /run/mwc-ssh/sshd_config

# Dictionary transport must restore exact bytes, including Unicode, CRLF, escaped newlines
# and the absence of a final newline. A failed decode must preserve the last good file.
printf '中文🦀 "quotes"\r\n literal\\nnext\n' > /tmp/dictionary-chunk
printf 'no trailing newline' > /tmp/dictionary-tail
cat /tmp/dictionary-chunk /tmp/dictionary-chunk /tmp/dictionary-tail > /tmp/dictionary-expected
jq -nc --rawfile chunk /tmp/dictionary-chunk --rawfile tail /tmp/dictionary-tail \
    '{version:1,chunks:[$chunk,$tail],order:[0,0,1]}' > /tmp/good-dictionary
jq --argjson bytes "$(wc -c < /tmp/dictionary-expected)" '.files += [{
    object:"config_map",data_key:"dictionary-file",target:"/workspace/dictionary-file",
    kind:"config_file",encoding:"dictionary_v1",decoded_bytes:$bytes,mode:416,
    owner:"workspace",group:"workspace"
}]' /tmp/good-injection-manifest > /tmp/dictionary-manifest
cp /tmp/dictionary-manifest "$injection_config/workspace-files.json"
cp /tmp/good-dictionary "$injection_config/dictionary-file"
prepare_recovery_fixture
test ! -e /run/mwc-ssh/injection-failed
cmp /tmp/dictionary-expected /workspace/dictionary-file
test "$(stat -c %a /workspace/dictionary-file)" = 640
test "$(stat -c %U:%G /workspace/dictionary-file)" = workspace:workspace
cmp /tmp/expected-authorized-keys /run/mwc-ssh/authorized_keys
for failure in bad_index fractional_index non_string wrong_version truncated size unknown_encoding encoded_ssh encoded_secret; do
    case "$failure" in
        bad_index) jq '.order = [0,99]' /tmp/good-dictionary > "$injection_config/dictionary-file" ;;
        fractional_index) jq '.order = [0,0.5]' /tmp/good-dictionary > "$injection_config/dictionary-file" ;;
        non_string) jq '.chunks[0] = null' /tmp/good-dictionary > "$injection_config/dictionary-file" ;;
        wrong_version) jq '.version = 2' /tmp/good-dictionary > "$injection_config/dictionary-file" ;;
        truncated) printf '{' > "$injection_config/dictionary-file" ;;
        size) jq '.files[-1].decoded_bytes += 1' /tmp/dictionary-manifest > "$injection_config/workspace-files.json" ;;
        unknown_encoding) jq '.files[-1].encoding = "unknown"' /tmp/dictionary-manifest > "$injection_config/workspace-files.json" ;;
        encoded_ssh) jq '.files[-1].kind = "ssh_public_key"' /tmp/dictionary-manifest > "$injection_config/workspace-files.json" ;;
        encoded_secret) jq '.files[-1].object = "secret"' /tmp/dictionary-manifest > "$injection_config/workspace-files.json" ;;
    esac
    prepare_recovery_fixture
    test -e /run/mwc-ssh/injection-failed
    cmp /tmp/dictionary-expected /workspace/dictionary-file
    cmp /tmp/expected-authorized-keys /run/mwc-ssh/authorized_keys
    cp /tmp/good-dictionary "$injection_config/dictionary-file"
    cp /tmp/dictionary-manifest "$injection_config/workspace-files.json"
    prepare_recovery_fixture
    test ! -e /run/mwc-ssh/injection-failed
    cmp /tmp/dictionary-expected /workspace/dictionary-file
    cmp /tmp/expected-authorized-keys /run/mwc-ssh/authorized_keys
done
test -z "$(find /run/mwc-ssh -maxdepth 1 -name '.injection-sync.*' -print -quit)"
test -z "$(find /workspace -name '.mwc-injection.*' -print -quit)"
cp /tmp/good-injection-manifest "$injection_config/workspace-files.json"

# A stale symlink or regular file must be removed without following it, while the durable
# session directory remains untouched.
rm -f /workspace/.codex/.tmp
ln -s /workspace/.codex/sessions /workspace/.codex/.tmp
MWC_WORKSPACE_USER=workspace \
MWC_WORKSPACE_HOME=/workspace \
MWC_HOME_RESERVE_MIB=1 \
  /usr/local/bin/mwc-workspace-bootstrap prepare
test -L /workspace/.codex/.tmp
test "$(readlink /workspace/.codex/.tmp)" = /var/lib/mwc/codex-scratch/dot-tmp
test -s /workspace/.codex/sessions/keep
test -s /workspace/.codex/logs/keep
test -s /workspace/.codex/logs_2.sqlite
test -s /workspace/.codex/logs_2.sqlite-shm
test -s /workspace/.codex/logs_2.sqlite-wal
test -s /workspace/.codex/session_index.jsonl
test -s /workspace/.codex/config.toml
test -s /workspace/.codex/auth.json

rm -f /workspace/.codex/.tmp
printf '%s\n' stale-file > /workspace/.codex/.tmp
MWC_WORKSPACE_USER=workspace \
MWC_WORKSPACE_HOME=/workspace \
MWC_HOME_RESERVE_MIB=1 \
  /usr/local/bin/mwc-workspace-bootstrap prepare
test -L /workspace/.codex/.tmp
test "$(readlink /workspace/.codex/.tmp)" = /var/lib/mwc/codex-scratch/dot-tmp
test -s /workspace/.codex/sessions/keep
test -s /workspace/.codex/logs/keep
test -s /workspace/.codex/logs_2.sqlite
test -s /workspace/.codex/logs_2.sqlite-shm
test -s /workspace/.codex/logs_2.sqlite-wal
test -s /workspace/.codex/session_index.jsonl
test -s /workspace/.codex/config.toml
test -s /workspace/.codex/auth.json

# Exercise the real serve monitor and listener: unchanged polls preserve the configuration
# inode and never HUP, environment changes reach new sessions, and key updates are hot-read.
test -e /run/mwc-ssh/reserve-released
test ! -e /workspace/.mwc/storage-reserve
printf '%s' before-reload > "$injection_config/reload-value"
cat > "$injection_config/workspace-environment.json" <<'EOF'
{"environment":[{"name":"MWC_RELOAD_VALUE","object":"config_map","data_key":"reload-value"}]}
EOF
MWC_WORKSPACE_USER=workspace MWC_WORKSPACE_HOME=/workspace MWC_HOME_RESERVE_MIB=1 \
    /usr/local/bin/mwc-workspace-bootstrap serve > /tmp/sshd-reload.log 2>&1 &
serve_pid=$!
trap 'kill "$serve_pid" 2>/dev/null || true' EXIT

reload_ssh() {
    ssh -i "$1" -o IdentitiesOnly=yes -o BatchMode=yes -o ConnectTimeout=2 \
        -o StrictHostKeyChecking=yes -o HostKeyAlias=localhost \
        -o UserKnownHostsFile=/run/mwc-ssh/known_hosts \
        -p 2222 workspace@localhost 'printf "%s" "$MWC_RELOAD_VALUE"'
}
wait_for_reload_value() {
    for attempt in $(seq 1 "${3:-25}"); do
        if [ "$(reload_ssh "$1" 2>/dev/null)" = "$2" ]; then return; fi
        sleep 1
    done
    cat /tmp/sshd-reload.log >&2
    return 1
}
wait_for_reload_value /run/mwc-ssh/ttyd_client_key before-reload
# When there is enough free space again, the serve monitor re-arms the released reserve.
for attempt in $(seq 1 10); do
    if [ ! -e /run/mwc-ssh/reserve-released ]; then break; fi
    sleep 1
done
test ! -e /run/mwc-ssh/reserve-released
test "$(stat -c '%s:%a' /workspace/.mwc/storage-reserve)" = 1048576:0
test "$(df -P /workspace | awk 'NR == 2 {gsub(/%/, "", $5); print $5}')" -lt 80
test -s /workspace/.codex/sessions/keep
config_inode=$(stat -c %i /run/mwc-ssh/sshd_config)
injected_identity=$(stat -c '%i:%y' /workspace/recovery-file)
sleep 16
test "$(stat -c %i /run/mwc-ssh/sshd_config)" = "$config_inode"
test "$(stat -c '%i:%y' /workspace/recovery-file)" = "$injected_identity"
! grep -q 'Received SIGHUP' /tmp/sshd-reload.log

printf '%s' after-reload > "$injection_config/reload-value"
wait_for_reload_value /run/mwc-ssh/ttyd_client_key after-reload
test "$(grep -c 'Received SIGHUP' /tmp/sshd-reload.log)" = 1
config_inode=$(stat -c %i /run/mwc-ssh/sshd_config)
ssh-keygen -q -t ed25519 -N '' -f /tmp/reload-client
cp /tmp/reload-client.pub "$injection_config/recovery-key"
wait_for_reload_value /tmp/reload-client after-reload
test "$(stat -c %i /run/mwc-ssh/sshd_config)" = "$config_inode"
test "$(grep -c 'Received SIGHUP' /tmp/sshd-reload.log)" = 1

# Failed file refreshes retain both the previous keys and warning until a successful retry.
cp /run/mwc-ssh/authorized_keys /tmp/reload-authorized-keys
printf '{' > "$injection_config/workspace-files.json"
sleep 16
test -e /run/mwc-ssh/injection-failed
cmp /tmp/reload-authorized-keys /run/mwc-ssh/authorized_keys
wait_for_reload_value /tmp/reload-client after-reload
cp /tmp/good-injection-manifest "$injection_config/workspace-files.json"
for attempt in $(seq 1 25); do
    if [ ! -e /run/mwc-ssh/injection-failed ]; then break; fi
    sleep 1
done
test ! -e /run/mwc-ssh/injection-failed
test "$(stat -c %i /run/mwc-ssh/sshd_config)" = "$config_inode"
test "$(grep -c 'Received SIGHUP' /tmp/sshd-reload.log)" = 1

# Mapping discovery updates through the existing projection/monitor, without Pod replacement.
# New logins receive a snapshot; a file pointer is authoritative for existing agents.
rotate_projection() {
    ln -s "$2" "$1/..data.next"
    mv -Tf "$1/..data.next" "$1/..data"
}
platform=/etc/workspace-platform
mkdir "$platform/..empty" "$platform/..mapped"
cp "$platform/sshd_config" "$platform/..empty/sshd_config"
cp "$platform/sshd_config" "$platform/..mapped/sshd_config"
printf '[]\n' > "$platform/..empty/port-mappings.json"
cat > "$platform/..mapped/port-mappings.json" <<'EOF_MAPPING'
[{"id":"fixture","internal_port":9000,"display_name":"中文 \"quoted\" \\path $HOME","https_url":"https://short.apps.example","status":"configured","managed":false}]
EOF_MAPPING
rotate_projection "$platform" ..mapped
ln -sfn ..data/sshd_config "$platform/sshd_config"
ln -sfn ..data/port-mappings.json "$platform/port-mappings.json"
expected_mappings=$(jq -c . /etc/workspace-platform/port-mappings.json)
for attempt in $(seq 1 7); do
    observed=$(ssh -i /tmp/reload-client -o IdentitiesOnly=yes -o BatchMode=yes -o ConnectTimeout=2 \
        -o StrictHostKeyChecking=yes -o HostKeyAlias=localhost \
        -o UserKnownHostsFile=/run/mwc-ssh/known_hosts -p 2222 workspace@localhost \
        'test "$MWC_PORT_MAPPINGS_FILE" = /etc/workspace-platform/port-mappings.json; printf "%s" "$MWC_PORT_MAPPINGS_JSON"' 2>/dev/null) || observed=
    if [ "$observed" = "$expected_mappings" ]; then break; fi
    sleep 1
done
test "$observed" = "$expected_mappings"
test "$(grep -c '^SetEnv ' /run/mwc-ssh/sshd_config)" = 1
metadata_inode=$(stat -c %i /run/mwc-ssh/sshd_config)
metadata_hups=$(grep -c 'Received SIGHUP' /tmp/sshd-reload.log)
sleep 16
test "$(stat -c %i /run/mwc-ssh/sshd_config)" = "$metadata_inode"
test "$(grep -c 'Received SIGHUP' /tmp/sshd-reload.log)" = "$metadata_hups"

rotate_projection "$platform" ..empty
for attempt in $(seq 1 7); do
    observed=$(ssh -i /tmp/reload-client -o IdentitiesOnly=yes -o BatchMode=yes -o ConnectTimeout=2 \
        -o StrictHostKeyChecking=yes -o HostKeyAlias=localhost \
        -o UserKnownHostsFile=/run/mwc-ssh/known_hosts -p 2222 workspace@localhost \
        'test "$(cat "$MWC_PORT_MAPPINGS_FILE")" = "[]"; printf "%s" "$MWC_PORT_MAPPINGS_JSON"' 2>/dev/null) || observed=
    if [ "$observed" = '[]' ]; then break; fi
    sleep 1
done
test "$observed" = '[]'

# The same numbered Secret slot belongs to a different variable in the next layout.
# Rotate the two ..data links separately, as kubelet does.
for epoch in ..old ..new; do
    mkdir "$injection_config/$epoch" "$injection_secret/$epoch"
    cp "$injection_config/recovery-file" "$injection_config/recovery-key" \
        "$injection_config/workspace-files.json" "$injection_config/$epoch/"
    printf '%s' "$epoch" > "$injection_config/$epoch/injection-layout"
    cp "$injection_config/$epoch/injection-layout" "$injection_secret/$epoch/injection-layout"
done
printf '%s' after-reload > "$injection_secret/..old/env-0000"
printf '%s' other-variable > "$injection_secret/..old/env-0001"
cat > "$injection_config/..old/workspace-environment.json" <<'EOF'
{"environment":[{"name":"MWC_RELOAD_VALUE","object":"secret","data_key":"env-0000"},
                {"name":"MWC_OTHER_VALUE","object":"secret","data_key":"env-0001"}]}
EOF
sed 's/env-0000/slot/; s/env-0001/env-0000/; s/slot/env-0001/' \
    "$injection_config/..old/workspace-environment.json" > "$injection_config/..new/workspace-environment.json"
rotate_projection "$injection_config" ..old
rotate_projection "$injection_secret" ..old
for attempt in $(seq 1 7); do
    if grep -q 'MWC_OTHER_VALUE=other-variable' /run/mwc-ssh/sshd_config; then break; fi
    sleep 1
done
grep -q 'MWC_OTHER_VALUE=other-variable' /run/mwc-ssh/sshd_config
wait_for_reload_value /tmp/reload-client after-reload 7
cp /run/mwc-ssh/sshd_config /tmp/matched-sshd-config
timeout 30 ssh -i /tmp/reload-client -o IdentitiesOnly=yes -o BatchMode=yes \
    -o StrictHostKeyChecking=yes -o HostKeyAlias=localhost \
    -o UserKnownHostsFile=/run/mwc-ssh/known_hosts -p 2222 workspace@localhost \
    'echo "$MWC_RELOAD_VALUE"; while [ ! -e /tmp/resume-held-ssh ]; do sleep 1; done; echo "$MWC_RELOAD_VALUE"' \
    > /tmp/held-ssh-output &
held_ssh=$!
for attempt in $(seq 1 7); do
    if grep -qx after-reload /tmp/held-ssh-output; then break; fi
    sleep 1
done
grep -qx after-reload /tmp/held-ssh-output
rotate_projection "$injection_config" ..new
sleep 2
cmp /tmp/matched-sshd-config /run/mwc-ssh/sshd_config
test "$(reload_ssh /tmp/reload-client)" = after-reload

# Even a failed render must keep serving and let the next projection wake the monitor.
printf '%s' second-variable > "$injection_secret/..new/env-0000"
rotate_projection "$injection_secret" ..new
for attempt in $(seq 1 7); do
    if grep -Fq '/..new/env-0001:' /tmp/sshd-reload.log; then break; fi
    sleep 1
done
grep -Fq '/..new/env-0001:' /tmp/sshd-reload.log
cmp /tmp/matched-sshd-config /run/mwc-ssh/sshd_config
cp -a "$injection_secret/..new" "$injection_secret/..complete"
printf '%s' paired-value > "$injection_secret/..complete/env-0001"
rotate_projection "$injection_secret" ..complete
wait_for_reload_value /tmp/reload-client paired-value 7
touch /tmp/resume-held-ssh
wait "$held_ssh"
test "$(grep -cx after-reload /tmp/held-ssh-output)" = 2
