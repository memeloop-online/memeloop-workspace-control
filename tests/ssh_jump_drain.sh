#!/usr/bin/env bash
# Disposable jump image only. Use a local key instead of the control-plane API.
set -euo pipefail
drain=/usr/local/bin/mwc-ssh-jump-drain
[[ -f /.dockerenv && -x $drain ]]
ssh-keygen -q -t ed25519 -N '' -f /etc/ssh/host-keys/ssh_host_ed25519_key
ssh-keygen -q -t ed25519 -N '' -f /run/client
useradd -M -p '*' -s /usr/sbin/nologin forwarder
printf 'restrict,port-forwarding,permitopen="127.0.0.1:4222" %s\n' \
  "$(< /run/client.pub)" >/etc/ssh/drain.keys
sed -e 's/^ListenAddress .*/ListenAddress 127.0.0.1\nListenAddress ::1/' \
    -e '/^AuthorizedKeysCommand/d' \
    -e 's|^AuthorizedKeysFile .*|AuthorizedKeysFile /etc/ssh/drain.keys|' \
    /etc/ssh/sshd_config >/run/test-sshd
/usr/sbin/sshd -e -f /run/test-sshd
socat TCP4-LISTEN:4222,bind=127.0.0.1,reuseaddr,fork EXEC:/bin/cat &

# Listeners alone must not consume the full budget.
SECONDS=0
timeout 12 "$drain" 30
(( SECONDS >= 5 ))

client=(ssh -F /dev/null -S /run/master-%h -i /run/client -p 2222 -l forwarder
        -o BatchMode=yes -o StrictHostKeyChecking=accept-new -o UserKnownHostsFile=/run/known
        -o ExitOnForwardFailure=yes)
forward() {
  "${client[@]}" -MNf -L 127.0.0.1:3222:127.0.0.1:4222 "$1"
  exec 3<>/dev/tcp/127.0.0.1/3222
}
check_forward() {
  local reply
  printf '%s\n' "$1" >&3
  IFS= read -r -t 3 reply <&3
  [[ $reply == "$1" ]]
}

# Both exchanges use the same socket and SSH direct-tcpip channel.
forward 127.0.0.1
check_forward before-drain
timeout 15 "$drain" 30 3>&- &
hook=$!
sleep 7
kill -0 "$hook"
check_forward after-propagation
exec 3>&-
"${client[@]}" -O exit 127.0.0.1
wait "$hook"

# IPv6 connection held beyond the budget: the hook must return on its own.
forward ::1
check_forward before-timeout
SECONDS=0
timeout 15 "$drain" 8
(( SECONDS >= 8 ))
check_forward after-timeout
exec 3>&-
"${client[@]}" -O exit ::1
