#!/usr/bin/env bash
# Bind the exact installer and every rehearsal input by digest without redistributing vendor binaries.
set -euo pipefail
umask 077
test "${RUNNER_ENVIRONMENT:-}" = github-hosted
: "${GITHUB_SHA:?}" "${GITHUB_RUN_ID:?}" "${GITHUB_RUN_ATTEMPT:?}" "${RUNNER_TEMP:?}" "${MWC_PRODUCT_STORAGE_INPUTS:?}"
evidence="$PWD/artifacts/integrated-worker/evidence"
compiled=input-bundle
proof=$1
stage=$(mktemp -d "$RUNNER_TEMP/haixia-installer-stage.XXXXXX")
out="$RUNNER_TEMP/haixia-installer-archive"
jq -e '.integrated_agent and .same_installer_and_watchdog_executed and .without_system_jq_or_hostname and .stock_ids_and_volumes_preserved
    and .stock_csi_pods_preserved and .service_and_cri_rollback
    and .stable_package_links_reverted and .new_stock_after_rollback' "$evidence/receipt.json" >/dev/null
jq -e --arg sha "$GITHUB_SHA" --arg run "$GITHUB_RUN_ID" --arg attempt "$GITHUB_RUN_ATTEMPT" '
    .renderer_sha==$sha and .harness_sha==$sha and .run_id==$run and .run_attempt==$attempt
' "$compiled/source-shas.json" >/dev/null
jq -e --arg kernel '7.0.12-arch1-1' '
    .kernel==$kernel and .kill_mode=="process"
' "$evidence/worker-after-restart.json" >/dev/null

install -d "$stage/payload" "$stage/licenses" "$stage/receipts" "$out"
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
# Keep the small manifest and installer only. Vendor binaries stay at their
# original release URLs; the verified jq bytes become part of host staging.
jq -n --arg run "$GITHUB_RUN_ID" --arg attempt "$GITHUB_RUN_ATTEMPT" --arg sha "$GITHUB_SHA" \
 --arg compiled "product-storage-inputs-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT" \
 --arg gvisor 'https://github.com/gvisor/gvisor/releases/download/release-20261116.0/gvisor-x86_64.tar.bz2' \
 --slurpfile jq "$proof/jq-origin.json" '
 {github_run:$run,github_attempt:$attempt,source_commit:$sha,compiled_artifact:$compiled,
  compiled_paths:["bin/k3s-integrated-bundle-proof","bin/mwc-runtime-wrapper","bin/mwc-runsc-wrapper"],gvisor_url:$gvisor,jq:$jq[0]}
' > "$stage/input-origins.json"
rm -- "$payload/"{k3s-integrated-bundle-proof,mwc-runtime-wrapper,mwc-runsc-wrapper,gvisor.tar.bz2,jq-linux-amd64}
install -m 0644 {LICENSE,NOTICE} "$stage/licenses/"
install -m 0644 "$proof/"{jq-COPYING,oniguruma-COPYING} "$stage/licenses/"
install -m 0644 "$proof/jq-attestation.json" "$stage/receipts/"
install -m 0644 "$compiled/source-shas.json" "$evidence/"{receipt.json,worker-after-restart.json,installer-inputs.sha256} "$stage/receipts/"
tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner -C "$stage" -cf - payload input-origins.json licenses receipts \
 | gzip -n > "$out/mwc-haixia-online-$GITHUB_SHA.tar.gz"
