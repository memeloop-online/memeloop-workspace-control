#!/usr/bin/env bash
# Requires Docker and one argument: a locally built ttyd image tag.
set -euo pipefail

if [[ $# -ne 1 ]]; then
    printf '%s\n' 'usage: tests/ttyd_mtls.sh IMAGE_TAG' >&2
    exit 2
fi

image="$1"
container="ttyd-mtls-test-$$"
tmp_dir="$(mktemp -d)"

cleanup() {
    docker rm --force "${container}" >/dev/null 2>&1 || true
    rm -rf "${tmp_dir}"
}
trap cleanup EXIT

fail() {
    printf '%s\n' "ttyd mTLS test: $*" >&2
    docker logs "${container}" >&2 || true
    exit 1
}

openssl req -x509 -newkey rsa:2048 -nodes -days 1 \
    -keyout "${tmp_dir}/server-ca.key" -out "${tmp_dir}/server-ca.crt" \
    -addext 'keyUsage=critical,keyCertSign' \
    -subj '/CN=ttyd-test-server-ca' >/dev/null 2>&1
openssl req -x509 -newkey rsa:2048 -nodes -days 1 \
    -keyout "${tmp_dir}/client-ca.key" -out "${tmp_dir}/client-ca.crt" \
    -subj '/CN=ttyd-test-client-ca' >/dev/null 2>&1
openssl req -newkey rsa:2048 -nodes \
    -keyout "${tmp_dir}/server.key" -out "${tmp_dir}/server.csr" \
    -subj '/CN=localhost' >/dev/null 2>&1
printf '%s\n' 'subjectAltName=DNS:localhost,IP:127.0.0.1' > "${tmp_dir}/server.ext"
openssl x509 -req -days 1 -in "${tmp_dir}/server.csr" \
    -CA "${tmp_dir}/server-ca.crt" -CAkey "${tmp_dir}/server-ca.key" -CAcreateserial \
    -out "${tmp_dir}/server.crt" -extfile "${tmp_dir}/server.ext" >/dev/null 2>&1

make_client() {
    local name="$1"
    local ca_name="$2"
    openssl req -newkey rsa:2048 -nodes \
        -keyout "${tmp_dir}/${name}.key" -out "${tmp_dir}/${name}.csr" \
        -subj "/CN=${name}" >/dev/null 2>&1
    openssl x509 -req -days 1 -in "${tmp_dir}/${name}.csr" \
        -CA "${tmp_dir}/${ca_name}.crt" -CAkey "${tmp_dir}/${ca_name}.key" -CAcreateserial \
        -out "${tmp_dir}/${name}.crt" >/dev/null 2>&1
}

make_client client client-ca
openssl req -x509 -newkey rsa:2048 -nodes -days 1 \
    -keyout "${tmp_dir}/wrong-ca.key" -out "${tmp_dir}/wrong-ca.crt" \
    -subj '/CN=ttyd-wrong-ca' >/dev/null 2>&1
make_client wrong-client wrong-ca

shell_args=(--port 7681 --writable --base-path /shell/test)
mtls_args=(--ssl --ssl-cert /etc/mwc-ttyd-tls/tls.crt --ssl-key /etc/mwc-ttyd-tls/tls.key
    --ssl-ca /etc/mwc-ttyd-tls/ca.crt)
ssh_args=(/usr/bin/ssh -p 2222 -o StrictHostKeyChecking=yes
    -o UserKnownHostsFile=/etc/ssh/platform/known_hosts -o BatchMode=yes
    -i /etc/ssh/platform/ttyd_client_key workspace@127.0.0.1)
# Keep the exact platform argv in both tests, substituting a local shell only
# for the SSH client in these disposable containers.
printf '%s\n' '#!/bin/sh' 'exec /bin/sh' > "${tmp_dir}/ssh"
chmod 755 "${tmp_dir}/ssh"
ln -s server.crt "${tmp_dir}/tls.crt"
ln -s server.key "${tmp_dir}/tls.key"
ln -s client-ca.crt "${tmp_dir}/ca.crt"

wait_idle() {
    for _ in $(seq 1 60); do
        if docker exec "$container" sh -ec '
            for path in /proc/[0-9]*/comm; do
                read -r name < "$path" || continue
                case "$name" in
                    ttyd) exit 1 ;;
                    mwc-listen) listening=1 ;;
                esac
            done
            test "${listening:-}" = 1
        '; then
            return
        fi
        sleep 0.2
    done
    fail 'expected a listener and no idle ttyd process'
}

docker run --detach --rm --name "${container}" --publish 127.0.0.1::7681 \
    --volume "${tmp_dir}:/etc/mwc-ttyd-tls:ro" --volume "${tmp_dir}/ssh:/usr/bin/ssh:ro" \
    "${image}" "${shell_args[@]}" "${mtls_args[@]}" "${ssh_args[@]}" \
    >/dev/null

wait_idle
# This standalone container runs the listener directly as PID 1.
docker exec "$container" cat /proc/1/smaps_rollup | awk '/^Pss:/ {print "Idle listener PSS:", $2, $3}'
docker exec "$container" /usr/bin/ttyd "${shell_args[@]}" --version | grep -q 'ttyd version' \
    || fail 'custom ttyd arguments were intercepted by the workspace listener'
port="$(docker port "${container}" 7681/tcp | sed -n 's/.*:\([0-9][0-9]*\)$/\1/p')"

request() {
    local host="$1"
    shift
    local -a route=()
    if [[ "${host}" == 'localhost' ]]; then
        route=(--resolve "localhost:${port}:127.0.0.1")
    fi
    curl -q --noproxy '*' --silent --show-error --fail --max-time 10 \
        "${route[@]}" --cacert "${tmp_dir}/server-ca.crt" "$@" "https://${host}:${port}/shell/test/" -o /dev/null
}

expect_tls_rejection() {
    local host="$1"
    shift
    local code
    set +e
    request "${host}" "$@" >/dev/null 2>&1
    code=$?
    set -e
    case "${code}" in
        # CURLE_SSL_CONNECT_ERROR, CURLE_SEND_ERROR, CURLE_RECV_ERROR.
        35|55|56) return 0 ;;
        *) fail "expected TLS rejection for ${host}, got curl exit ${code}" ;;
    esac
}

request localhost --cert "${tmp_dir}/client.crt" --key "${tmp_dir}/client.key" \
    -w 'Cold mTLS terminal page: first byte %{time_starttransfer}s, total %{time_total}s\n'
wait_idle  # Loading the page without upgrading must not pin the worker.
expect_tls_rejection 127.0.0.1
wait_idle

# localhost sends SNI; an IP-literal URL deliberately does not.  The production
# bypass occurred only on the latter branch, so every case covers both.
for host in localhost 127.0.0.1; do
    for tls_mode in default tls12; do
        tls_args=()
        if [[ "${tls_mode}" == tls12 ]]; then
            tls_args=(--tlsv1.2 --tls-max 1.2)
        fi

        # This proves the server CA, SAN, host path, and selected TLS mode work
        # before and after each negative mTLS assertion.
        request "${host}" "${tls_args[@]}" \
            --cert "${tmp_dir}/client.crt" --key "${tmp_dir}/client.key"
        expect_tls_rejection "${host}" "${tls_args[@]}"
        request "${host}" "${tls_args[@]}" \
            --cert "${tmp_dir}/client.crt" --key "${tmp_dir}/client.key"
        expect_tls_rejection "${host}" "${tls_args[@]}" \
            --cert "${tmp_dir}/wrong-client.crt" --key "${tmp_dir}/wrong-client.key"
        request "${host}" "${tls_args[@]}" \
            --cert "${tmp_dir}/client.crt" --key "${tmp_dir}/client.key"
    done
done

curl -q --noproxy '*' --silent --show-error --fail --max-time 10 \
    --cacert "${tmp_dir}/server-ca.crt" --cert "${tmp_dir}/client.crt" --key "${tmp_dir}/client.key" \
    "https://127.0.0.1:${port}/shell/test/token" | grep -q '"token"' || fail 'missing ttyd token response'
wait_idle
python3 "$(dirname "$0")/ttyd_sessions.py" "$port" "$tmp_dir" || fail 'mTLS terminal session failed'
wait_idle
request localhost --cert "${tmp_dir}/client.crt" --key "${tmp_dir}/client.key"
printf '%s\n' 'ttyd on-demand mTLS image test passed'

# Reuse the disposable PKI and image; the existing cleanup trap owns both tests.
source "$(dirname "$0")/port_proxy_mtls.sh"
