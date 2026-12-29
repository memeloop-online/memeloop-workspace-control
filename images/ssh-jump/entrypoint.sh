#!/bin/sh
set -eu

: "${MWC_CONTROL_PLANE_URL:?}"
: "${MWC_INTERNAL_AUTH_TOKEN_FILE:?}"

# Use the kubelet's Service address for both account sync and key checks.
# Service links may be absent on first install or disabled by the cluster.
if [ -n "${MWC_AUTH_SERVICE_HOST_ENV:-}" ]; then
  auth_ip=$(printenv "$MWC_AUTH_SERVICE_HOST_ENV" || :)
  case "$auth_ip" in
    *:*) MWC_CONTROL_PLANE_URL="http://[$auth_ip]:8081" ;;
    ?*) MWC_CONTROL_PLANE_URL="http://$auth_ip:8081" ;;
  esac
fi

# fsGroup makes the Secret group-readable. Keep both copies under a root-only directory.
test -s /etc/ssh/host-keys/source/ssh_host_ed25519_key
install -m 0600 /etc/ssh/host-keys/source/ssh_host_ed25519_key /etc/ssh/host-keys/ssh_host_ed25519_key

# AuthorizedKeysCommand runs with a clean environment. Share only the URL and token path.
printf '%s\n' "$MWC_CONTROL_PLANE_URL" > /run/mwc/control-plane-url
ln -sfn "$MWC_INTERNAL_AUTH_TOKEN_FILE" /run/mwc/token
cp /etc/passwd /run/mwc/passwd.base
cp /etc/group /run/mwc/group
printf 'mwc-workspaces:x:20000:\n' >> /run/mwc/group

sync_users() {
  token=$(cat "$MWC_INTERNAL_AUTH_TOKEN_FILE")
  if ! curl --fail --silent --show-error --max-time 3 \
    --header "Authorization: Bearer ${token}" \
    "${MWC_CONTROL_PLANE_URL}/api/v1/internal/ssh/login-users" \
    > /run/mwc/logins.next; then
    return
  fi
  cp /run/mwc/passwd.base /run/mwc/passwd.next
  uid=20000
  grep -E '^access\+[a-z0-9]+$' /run/mwc/logins.next | while IFS= read -r login; do
    printf '%s::%s:20000:Workspace SSH proxy:/nonexistent:/usr/sbin/nologin\n' \
      "$login" "$uid"
    uid=$((uid + 1))
  done >> /run/mwc/passwd.next
  mv /run/mwc/passwd.next /run/mwc/passwd
}

until [ -s /run/mwc/passwd ]; do
  sync_users
  [ -s /run/mwc/passwd ] || sleep 2
done
(
  while :; do
    sleep 5
    sync_users
  done
) &

export LD_PRELOAD=/usr/local/lib/libnss_wrapper.so
export NSS_WRAPPER_PASSWD=/run/mwc/passwd
export NSS_WRAPPER_GROUP=/run/mwc/group

exec /usr/sbin/sshd -D -e -f /etc/ssh/sshd_config
