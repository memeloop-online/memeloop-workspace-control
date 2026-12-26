#!/bin/sh
# Match only the two argv layouts emitted by workload_ttyd.rs. Function-local
# shifts leave the original arguments intact for either exec below.
workspace_command() {
    for arg in --port 7681 --writable --base-path; do
        [ "${1-}" = "$arg" ] || return 1
        shift
    done
    case "${1-}" in /shell/?*) shift ;; *) return 1 ;; esac
    if [ "${1-}" = --ssl ]; then
        for arg in --ssl --ssl-cert /etc/mwc-ttyd-tls/tls.crt \
            --ssl-key /etc/mwc-ttyd-tls/tls.key --ssl-ca /etc/mwc-ttyd-tls/ca.crt; do
            [ "${1-}" = "$arg" ] || return 1
            shift
        done
    fi
    for arg in /usr/bin/ssh -p 2222 -o StrictHostKeyChecking=yes \
        -o UserKnownHostsFile=/etc/ssh/platform/known_hosts -o BatchMode=yes \
        -i /etc/ssh/platform/ttyd_client_key; do
        [ "${1-}" = "$arg" ] || return 1
        shift
    done
    [ "$#" -eq 1 ] || return 1
    case "$1" in ?*@127.0.0.1) return 0 ;; *) return 1 ;; esac
}

if workspace_command "$@"; then
    exec /usr/local/bin/mwc-listen /usr/libexec/ttyd "$@"
fi
exec /usr/libexec/ttyd "$@"
