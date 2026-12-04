#!/usr/bin/env bash
# Reuse the exact official K3s agent and ancillary programs inside a new CI-only asset.
set -euo pipefail
test "${RUNNER_ENVIRONMENT:-}" = github-hosted
source_dir=$1
bin=$RUNNER_TEMP/product-storage-bin
stage=$(mktemp -d "$RUNNER_TEMP/k3s-integrated-proof.XXXXXX")
stock=$stage/k3s
curl -fsSL --retry 2 'https://github.com/k3s-io/k3s/releases/download/v1.36.2%2Bk3s1/k3s' -o "$stock"
printf '%s  %s\n' 65a55ec56c24eab44383086166ec620a491952b7e23941a49ddca6e8a4c4b4de "$stock" | sha256sum -c -
chmod 0755 "$stock"
K3S_DATA_DIR="$stage/stock" "$stock" ctr version --help >/dev/null
asset=$(realpath -e "$stage/stock/data/current")
test "$(readlink "$asset/bin/containerd")" = k3s
# Retain all original payload bytes and symlink targets except containerd.
mv -- "$asset/bin/containerd" "$stage/original-link"
install -m 0755 "$bin/containerd-private-bundle-proof" "$asset/bin/containerd"
(
 cd "$asset/bin"
 sha256sum --strict -c .sha256sums
 sha256sum ./containerd >> .sha256sums
 sed -i '/^containerd /d' .links
)
archive=$stage/asset.tar.zst
tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner -C "$asset" -cf - ./bin ./etc | zstd -q -T0 -o "$archive"
sha=$(sha256sum "$archive" | cut -d ' ' -f1)
cd "$source_dir"
test "$(git rev-parse HEAD)" = 01b6f04aaa69e8b09303f0393d4b4f1811da23aa
install -m 0644 "$archive" "pkg/data/embed/$sha.tar.zst"
CGO_ENABLED=0 go build -tags urfave_cli_no_docs -buildvcs=false -trimpath \
 -ldflags '-X github.com/k3s-io/k3s/pkg/version.Version=v1.36.2+k3s1 -X github.com/k3s-io/k3s/pkg/version.GitCommit=01b6f04a -w -s' \
 -o "$bin/k3s-integrated-bundle-proof" ./cmd/k3s
K3S_DATA_DIR="$stage/candidate" "$bin/k3s-integrated-bundle-proof" ctr version --help >/dev/null
candidate=$(realpath -e "$stage/candidate/data/current")
cmp "$candidate/bin/containerd" "$bin/containerd-private-bundle-proof"
cmp "$candidate/bin/k3s" "$asset/bin/k3s"
diff -rq --no-dereference "$candidate/bin" "$asset/bin"
