#!/bin/sh
set -eu

# Keep the listener (PID 1) alive for its forwarding children. Kubernetes
# withdraws the terminating endpoint from normal Service traffic.
connected() {
  for table in /proc/net/tcp /proc/net/tcp6; do
    [ -r "$table" ] || continue
    while read -r _ local_address _ state _; do
      # Local port 2222, ESTABLISHED. Ignore listeners and outbound forwards.
      case "$local_address/$state" in
        *:08AE/01) return 0 ;;
      esac
    done < "$table"
  done
  return 1
}

# Use monotonic uptime so clock corrections cannot extend the drain.
read -r start _ < /proc/uptime
deadline=$((${start%.*} + $1))
while :; do
  read -r now _ < /proc/uptime
  [ "${now%.*}" -lt "$deadline" ] || exit 0
  # Allow up to five seconds for endpoint updates, inside the same budget.
  if [ "$((${now%.*} - ${start%.*}))" -ge 5 ] && ! connected; then
    exit 0
  fi
  sleep 1
done
