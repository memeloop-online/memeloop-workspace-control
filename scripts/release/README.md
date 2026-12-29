# Freeze and promote an MWC candidate

Use Python 3.11+ and authenticated `gh` with access to the repository and its
GHCR images. The versioned final
merge must align Cargo.toml, Cargo.lock, web/package.json, both package-lock
root versions, and Chart.yaml version/appVersion. Include the version PR in
the milestone. Close the milestone with no open items.

1. Find the successful **push** run, not a PR, tag or manual build:

   ```sh
   gh run list --workflow ci.yml --event push --branch main --commit "$SHA"
   python3 scripts/release/milestone.py "$MILESTONE" "$SHA" "$RUN_ID" > stage.json
   ```

   Use the full merge SHA. The script reads files at that SHA via GitHub,
   checks merged PR ancestry and verifies provenance for the manifest and all
   six image digests from `candidate-<sha>-<attempt>` before printing the Stage
   manifest. Use `--attempt N` to reselect an earlier successful attempt.
   Each `images` key is a full repository; append `@` and its `digest`.
   `provenance` links to that image's attestation. `manifest_sha256` hashes
   the exact signed `manifest.json` bytes, **not** `stage.json`.

2. Exercise those six digests and the candidate archive in Stage. Keep
   `stage.json`, evidence, archive, checksum, manifest and chart at the
   target SHA. Do not resolve `latest` or `sha-xxxxxxx` for acceptance.
   Actions retention applies: if no candidate exists (including pre-change
   CI), never infer it from registry tags. Prepare a new versioned main
   candidate and repeat Stage. Reopen the milestone for fixes.

3. Only after approval, a release maintainer creates an **annotated** tag
   named `version`, targeting `sha`, with `tag_message` from the accepted
   JSON on its own line (`MWC-Candidate: RUN_ID/ATTEMPT/MANIFEST_SHA256`).
   Push only that tag with an identity authorized to trigger tag CI. Do not
   use a workflow's default `GITHUB_TOKEN` to push it. Protect `v*` from
   unauthorized creation, updates and deletion. The script never pushes.

4. Tag CI repeats verification, downloads that exact main push attempt,
   checks the pin, archive and seven attestations, then copies the six
   digests to `vX.Y.Z` and `X.Y.Z` without rebuilding. The release job
   publishes the original archive, checksum and manifest after readback.
   Treat the published manifest as the set boundary, not any single tag.

On matrix or first-install failure, rerun failed jobs. Completed parts from
the same run remain available. The `candidate` job assembles the new attempt's
`release-assets`, tests that archive and the digest-pinned Helm installation
on disposable K3s, then attests, logs in, verifies the complete set and updates
aliases. Both installations exercise first login, account linking and logout
in Chromium with a test OIDC issuer. Installation
failure stops publication; there is no separate install job to rerun. Use the
successful attempt's `candidate-<sha>-<attempt>` for Stage. GHCR cannot
atomically update six repositories. If promotion is interrupted, rerun the
failed tag jobs with the same pin. Matching tags are skipped, conflicting
digests stop promotion before writes. Draft uploads resume without replacing
existing assets. Do not move a tag or overwrite a published release to retry.

## Rehearse the exact upgrade and restore

Use the previous published tag and the frozen `stage.json` from step 1:

```sh
gh workflow run frozen-recovery.yml --ref main \
  -f previous_tag=v0.8.0 \
  -f candidate_sha="$(jq -r .sha stage.json)" \
  -f run_id="$(jq -r .run_id stage.json)" \
  -f attempt="$(jq -r .attempt stage.json)" \
  -f manifest_sha256="$(jq -r .manifest_sha256 stage.json)"
```

The workflow verifies both builds, exercises SQLite and PostgreSQL recovery,
and runs a separate Helm rehearsal on disposable K3s. It upgrades a working
SQLite installation, then starts the predecessor against a **fresh** control
claim restored from the pre-upgrade backup. The original workspace claim
stays in place. A new workspace Pod must accept the original SSH key and
present the same host key and file contents. The candidate-only setting must
disappear. This checks control-plane recovery with retained workspace storage;
recovering lost workspace volumes needs a separate volume backup and test.
