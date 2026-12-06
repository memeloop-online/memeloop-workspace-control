#!/usr/bin/env bash
# Package the rehearsed installer. Standalone vendor downloads stay at their upstream URLs.
set -euo pipefail
umask 022
test "${RUNNER_ENVIRONMENT:-}" = github-hosted
: "${GITHUB_SHA:?}" "${GITHUB_RUN_ID:?}" "${GITHUB_RUN_ATTEMPT:?}" "${RUNNER_TEMP:?}" "${MWC_PRODUCT_STORAGE_INPUTS:?}"
evidence="$PWD/artifacts/integrated-worker/evidence"
compiled=input-bundle
proof=$1
source_commit=${2:-$GITHUB_SHA}
stage=$(mktemp -d "$RUNNER_TEMP/haixia-installer-stage.XXXXXX")
trap 'rm -rf -- "$stage"' EXIT
out="$RUNNER_TEMP/haixia-installer-archive"
jq -e '.integrated_agent and .same_installer_and_watchdog_executed and .without_system_jq_or_hostname and .stock_ids_and_volumes_preserved
    and .stock_csi_pods_preserved and .service_and_cri_rollback
    and .stable_package_links_reverted and .new_stock_after_rollback
    and .capacity_after_confirm and .explicit_rollback_after_capacity' "$evidence/receipt.json" >/dev/null
for runtime in mwc-native mwc-runsc; do
 test "$(cat "$evidence/$runtime-full-disk/no-evictions.json")" = true
done
jq -e --arg sha "$source_commit" --arg run "$GITHUB_RUN_ID" --arg attempt "$GITHUB_RUN_ATTEMPT" '
    .renderer_sha==$sha and .harness_sha==$sha and .run_id==$run and .run_attempt==$attempt
' "$compiled/source-shas.json" >/dev/null
jq -e --arg kernel '7.0.12-arch1-1' '
    .kernel==$kernel and .kill_mode=="process"
' "$evidence/worker-after-restart.json" >/dev/null

install -d "$stage/payload" "$stage/licenses" "$stage/receipts" "$stage/reconstruction" "$out"
payload="$stage/payload"
install -m 0755 ops/scratch-runtime/online/haixia-k3s.sh "$payload/switch"
install -m 0755 "$compiled/bin/"{k3s-integrated-bundle-proof,mwc-runtime-wrapper,mwc-runsc-wrapper} "$payload/"
install -m 0644 "$compiled/bin/integrated-packaging.json" "$MWC_PRODUCT_STORAGE_INPUTS/gvisor.tar.bz2" "$payload/"
install -m 0644 "$proof/jq-linux-amd64" "$payload/"
(
 cd "$payload"
 sha256sum k3s-integrated-bundle-proof integrated-packaging.json mwc-runtime-wrapper mwc-runsc-wrapper gvisor.tar.bz2 jq-linux-amd64 > SHA256SUMS
 sha256sum --strict -c "$evidence/installer-inputs.sha256"
)
test "$(sha256sum "$payload/jq-linux-amd64" | cut -d ' ' -f 1)" = "$(jq -er .binary_sha256 "$proof/jq-origin.json")"
cmp "$payload/integrated-packaging.json" "$evidence/integrated-packaging.json"
jq -e --slurpfile worker "$evidence/worker-after-restart.json" '
    .candidate_daemon_sha256==$worker[0].daemon_sha256 and .stock_worker_sha256==$worker[0].worker_sha256
' "$payload/integrated-packaging.json" >/dev/null
# The receipt binds the complete staged installer; the distributed archive
# includes only the independently built daemon, our wrappers and reconstruction inputs.
jq -n --arg run "$GITHUB_RUN_ID" --arg attempt "$GITHUB_RUN_ATTEMPT" --arg sha "$source_commit" \
 --arg stock_release 'https://github.com/k3s-io/k3s/releases/download/v1.36.2%2Bk3s1/k3s' \
 --arg gvisor 'https://github.com/gvisor/gvisor/releases/download/release-20261116.0/gvisor-x86_64.tar.bz2' \
 --arg gvisor_sha 'e22638939473759a8602e80f2b96a9b67e4afcdf58f2c51db52b1a8e9031ea45' \
 --slurpfile jq "$proof/jq-origin.json" '
 {github_run:$run,github_attempt:$attempt,source_commit:$sha,k3s_stock_url:$stock_release,
  gvisor:{url:$gvisor,sha256:$gvisor_sha},jq:$jq[0],
  sources:{wrappers:("https://github.com/" + env.GITHUB_REPOSITORY),
    containerd:"https://github.com/k3s-io/containerd",cleanup:"https://github.com/containerd/containerd",
    k3s:"https://github.com/k3s-io/k3s"}}
' > "$stage/input-origins.json"
rm -- "$payload/"{k3s-integrated-bundle-proof,gvisor.tar.bz2,jq-linux-amd64}
install -m 0755 "$compiled/bin/containerd-private-bundle-proof" "$stage/reconstruction/"
install -m 0755 ops/scratch-runtime/ci/{package-integrated-proof,reconstruct-haixia-installer}.sh "$stage/reconstruction/"
install -m 0644 ops/scratch-runtime/ci/containerd-private-bundle.patch "$stage/reconstruction/"
cp -a "$compiled/containerd-distribution/." "$stage/reconstruction/"
install -m 0644 {LICENSE,NOTICE} "$stage/licenses/"
install -m 0644 "$proof/jq-attestation.json" "$stage/receipts/"
install -m 0644 "$compiled/source-shas.json" "$evidence/"{receipt.json,worker-after-restart.json,installer-inputs.sha256,watchdog-timer.txt,watchdog-journal.txt,worker-capacity-confirmed.json,worker-after-capacity-rollback.json} "$stage/receipts/"
cp -r "$evidence/"{mwc-native,mwc-runsc}-full-disk "$stage/receipts/"
tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner -C "$stage" -cf - payload reconstruction input-origins.json licenses receipts \
 | gzip -n > "$out/mwc-haixia-online-$source_commit.tar.gz"
