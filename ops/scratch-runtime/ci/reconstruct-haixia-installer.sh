#!/usr/bin/env bash
# After verifying the release's attestation, run this on Linux amd64 with a
# clean checkout of the pinned k3s-io/k3s commit, Go 1.26.4, and GNU tools.
set -euo pipefail
umask 022
pkg=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)
source_dir=$(realpath -e "${1:?clean pinned K3s checkout required}")
out="${2:?new installer directory required}"
manifest="$pkg/payload/integrated-packaging.json"
origins="$pkg/input-origins.json"
scratch=$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/haixia-rebuild.XXXXXX")
trap 'rm -rf -- "$scratch"' EXIT
check() {
    printf '%s  %s\n' "$1" "$2" | sha256sum --strict -c -
}
fetch() {
    curl -fLsS --retry 2 --proto '=https' "$1" -o "$3"
    check "$2" "$3"
}
export CONTAINERD_BASE_SHA CONTAINERD_CLEANUP_SHA
CONTAINERD_BASE_SHA=$(jq -er .containerd_source_sha "$manifest")
CONTAINERD_CLEANUP_SHA=$(jq -er .containerd_cleanup_commit "$manifest")
daemon="$pkg/reconstruction/containerd-private-bundle-proof"
patch="$pkg/reconstruction/containerd-private-bundle.patch"
check "$(jq -er .candidate_daemon_sha256 "$manifest")" "$daemon"
check "$(jq -er .private_bundle_patch_sha256 "$manifest")" "$patch"
bash "$pkg/reconstruction/package-integrated-proof.sh" "$daemon" "$source_dir" "$scratch" "$patch"
cmp "$scratch/integrated-packaging.json" "$manifest"
for file in switch mwc-runtime-wrapper mwc-runsc-wrapper integrated-packaging.json SHA256SUMS; do
    cp -- "$pkg/payload/$file" "$scratch/"
done
fetch "$(jq -er .gvisor.url "$origins")" "$(jq -er .gvisor.sha256 "$origins")" "$scratch/gvisor.tar.bz2"
fetch "$(jq -er .jq.binary_url "$origins")" "$(jq -er .jq.binary_sha256 "$origins")" "$scratch/jq-linux-amd64"
if [[ "${RUNNER_ENVIRONMENT:-}" == github-hosted ]]; then
    gh attestation verify "$scratch/jq-linux-amd64" --bundle "$pkg/receipts/jq-attestation.json" \
        --repo jqlang/jq --signer-workflow jqlang/jq/.github/workflows/ci.yml \
        --source-digest "$(jq -er .jq.source_commit "$origins")" --deny-self-hosted-runners
fi
(
    cd "$scratch"
    sha256sum --strict -c SHA256SUMS
    sha256sum --strict -c "$pkg/receipts/installer-inputs.sha256"
)
mkdir -- "$out"
cp -- "$scratch/"* "$out/"
