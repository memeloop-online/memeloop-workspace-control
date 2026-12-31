#!/bin/sh
# Disposable workspace image with no network. All values below are synthetic.
set -eu
test -f /.dockerenv
config=/var/run/workspace-injections/config
secret=/var/run/workspace-injections/secret
mkdir -p "$config/c" "$secret/s" "$secret/next" /run/mwc-ssh-peers /run/mwc
ln -s c "$config/..data"
ln -s s "$secret/..data"
printf layout > "$config/c/injection-layout"
printf layout > "$secret/s/injection-layout"
printf 'one' > "$secret/s/file-0001"
printf 'two\n' > "$config/c/file-0003"
printf 'one\ntwo\n\n' > /tmp/expected

# An old projection must produce exactly the same bytes as the indexed one.
cat > "$config/c/workspace-files.json" <<'EOF'
{"files":[{"kind":"ssh_public_key","object":"secret","data_key":"file-0001"},
          {"kind":"config_file","object":"config_map","data_key":"file-0002"},
          {"kind":"ssh_public_key","object":"config_map","data_key":"file-0003"}]}
EOF
sh /restricted gateway-keys > /tmp/keys
cmp /tmp/keys /tmp/expected
printf 'secret\tfile-0001\nconfig_map\tfile-0003\n' > "$config/c/ssh-key-slots"
ln -s /bin/false /tmp/jq
PATH="/tmp:$PATH" sh /restricted gateway-keys > /tmp/keys
cmp /tmp/keys /tmp/expected

printf rotated > "$secret/next/file-0001"
printf different > "$secret/next/injection-layout"
ln -sfn next "$secret/..data"
if sh /restricted gateway-keys > /tmp/keys; then exit 1; fi
test ! -s /tmp/keys
printf layout > "$secret/next/injection-layout"
sh /restricted gateway-keys > /tmp/keys
printf 'rotated\ntwo\n\n' | cmp - /tmp/keys

# A new ConfigMap epoch without the index must not reuse a previously authorized slot.
mkdir "$config/revoked"
printf empty > "$config/revoked/injection-layout"
printf '{"files":[]}' > "$config/revoked/workspace-files.json"
ln -sfn revoked "$config/..data"
if sh /restricted gateway-keys > /tmp/keys; then exit 1; fi
test ! -s /tmp/keys
printf empty > "$secret/next/injection-layout"
sh /restricted gateway-keys > /tmp/keys
test ! -s /tmp/keys

printf 'peer comment\n' > /run/mwc-ssh-peers/workspace_client.pub
sh /restricted workspace-keys | cmp - /run/mwc-ssh-peers/workspace_client.pub

# Stand in for curl to check what each invocation would send, including EOF without LF.
ln -s /bin/echo /tmp/curl
for suffix in '' '\n'; do
    printf 'http://test%b' "$suffix" > /run/mwc/control-plane-url
    printf 'sample%b' "$suffix" > /run/mwc/token
    args=$(PATH="/tmp:$PATH" sh /authorized access+test type blob)
    case "$args" in
        *"Authorization: Bearer sample "*"http://test/api/v1/internal/ssh/authorized-key") ;;
        *) exit 1 ;;
    esac
done
