#!/usr/bin/env bash
# Reconstruct the exact integrated candidate locally from the official stock release.
set -euo pipefail
umask 022
daemon=$(realpath -e "${1:?daemon path required}")
source_dir=$(realpath -e "${2:?clean pinned K3s checkout required}")
install -d "${3:?output directory required}"
bin=$(realpath -e "$3")
patch=$(realpath -e "${4:?private bundle patch required}")
: "${CONTAINERD_BASE_SHA:?}" "${CONTAINERD_CLEANUP_SHA:?}"
export CGO_ENABLED=0 GOOS=linux GOARCH=amd64 GOAMD64=v1 GOFLAGS= GOENV=off GOTOOLCHAIN=local GOWORK=off LC_ALL=C
test "$(go env GOVERSION)" = go1.26.4
stage=$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/k3s-integrated-proof.XXXXXX")
trap 'rm -rf -- "$stage"' EXIT
stock=$stage/k3s
stock_sha=65a55ec56c24eab44383086166ec620a491952b7e23941a49ddca6e8a4c4b4de
source_sha=01b6f04aaa69e8b09303f0393d4b4f1811da23aa
curl -fsSL --retry 2 'https://github.com/k3s-io/k3s/releases/download/v1.36.2%2Bk3s1/k3s' -o "$stock"
printf '%s  %s\n' "$stock_sha" "$stock" | sha256sum -c -
chmod 0755 "$stock"
K3S_DATA_DIR="$stage/stock" "$stock" ctr version --help >/dev/null
asset=$(realpath -e "$stage/stock/data/current")
test "$(readlink "$asset/bin/containerd")" = k3s
# Retain all original payload bytes and symlink targets except containerd.
mv -- "$asset/bin/containerd" "$stage/original-link"
install -m 0755 "$daemon" "$asset/bin/containerd"
(
 cd "$asset/bin"
 sha256sum --strict -c .sha256sums
 sha256sum ./containerd >> .sha256sums
 sed -i '/^containerd /d' .links
)
archive=$stage/asset.tar.zst
tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner -C "$asset" -cf - ./bin ./etc | zstd -q -T1 -o "$archive"
sha=$(sha256sum "$archive" | cut -d ' ' -f1)
test "$(git -C "$source_dir" rev-parse HEAD)" = "$source_sha"
test -z "$(git -C "$source_dir" status --porcelain --untracked-files=all)"
mkdir "$stage/source"
git -C "$source_dir" archive HEAD | tar -xf - -C "$stage/source"
cd "$stage/source"
mkdir -p pkg/data/embed
install -m 0644 "$archive" "pkg/data/embed/$sha.tar.zst"
go build -tags urfave_cli_no_docs -buildvcs=false -trimpath \
 -ldflags '-X github.com/k3s-io/k3s/pkg/version.Version=v1.36.2+k3s1 -X github.com/k3s-io/k3s/pkg/version.GitCommit=01b6f04a -w -s' \
 -o "$bin/k3s-integrated-bundle-proof" ./cmd/k3s
K3S_DATA_DIR="$stage/candidate" "$bin/k3s-integrated-bundle-proof" ctr version --help >/dev/null
candidate=$(realpath -e "$stage/candidate/data/current")
cmp "$candidate/bin/containerd" "$daemon"
cmp "$candidate/bin/k3s" "$asset/bin/k3s"
diff -rq --no-dereference "$candidate/bin" "$asset/bin"
diff -rq --no-dereference "$candidate/etc" "$asset/etc"
sum() { sha256sum "$1" | cut -d ' ' -f 1; }
jq -n --arg stock "$stock_sha" --arg stock_asset "${asset##*/}" --arg src "$source_sha" --arg archive "$sha" \
 --arg containerd_base "$CONTAINERD_BASE_SHA" --arg cleanup "$CONTAINERD_CLEANUP_SHA" \
 --arg patch "$(sum "$patch")" \
 --arg launcher "$(sum "$bin/k3s-integrated-bundle-proof")" --arg daemon "$(sum "$candidate/bin/containerd")" \
 --arg worker "$(sum "$candidate/bin/k3s")" --arg cni "$(sum "$candidate/bin/cni")" \
 --arg git "$(git --version)" --arg go "$(go version)" --arg zstd "$(zstd --version)" --arg tar "$(tar --version | sed -n '1p')" \
 '{k3s_source_sha:$src,stock_release_sha256:$stock,stock_asset_sha256:$stock_asset,candidate_asset_sha256:$archive,
   containerd_source_sha:$containerd_base,containerd_cleanup_commit:$cleanup,private_bundle_patch_sha256:$patch,
   candidate_launcher_sha256:$launcher,candidate_daemon_sha256:$daemon,stock_worker_sha256:$worker,cni_sha256:$cni,
   git:$git,go:$go,zstd:$zstd,tar:$tar}' > "$bin/integrated-packaging.json"
