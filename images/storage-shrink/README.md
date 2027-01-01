# Storage shrink helper

Build this dedicated helper only in the image CI pipeline. `BASE_IMAGE` defaults
to a reviewed digest-pinned Debian base (see "Base image verification" below).
Review the resulting image and configure its immutable digest as
`MWC_STORAGE_SHRINK_IMAGE` on the control plane. The workspace image is never
used as a fallback. No dependencies are installed and no network downloads
occur in a migration Pod.

## Base image verification

`BASE_IMAGE` pins `debian@sha256:a4672c0cb26fbdde88e38fa2dfb6c681942306680e41e4378b28770b6e79ee91`,
the `linux/amd64` child manifest digest of `debian:bookworm-slim`. On
2026-10-13 two independent registry mirrors of the official Docker Hub
`library/debian` repository returned the same digest for this tag, and the
amd64 manifest was re-fetched by digest with its SHA-256 content hash
recomputed to match. Direct Docker Hub API access was unavailable from the
review environment, so no direct Hub verification has succeeded yet; the final
acceptance source is the CI image build itself, where buildx pulls this exact
digest from the official `docker.io` registry and a mismatch fails the build.
Re-verify the amd64 digest through the official Docker Hub registry read-only
API (`/v2/library/debian/manifests/bookworm-slim`) before bumping the pin.

`ci-preflight.sh` runs inside the image in CI (against the local build in the
verify job and against the published digest in the publish job). It executes the
actual runtime preflight, measure, copy and verify scripts with networking disabled
and the migration capability set. Fixtures cover user xattrs, access/default POSIX
ACLs, numeric ownership, nanosecond mtime, sparse files, hardlinks and symlinks.
This validates the scripts and toolchain, not isolated CSI mounts or the complete
workspace stop/recovery flow; live disposable-volume acceptance is still required.

The helper includes Bash, GNU tar, Zstandard, Python 3 and coreutils. It receives
no injected workspace credentials and no service-account token. It copies a read-only source
claim to an exclusive destination claim, then verifies file SHA-256, POSIX metadata,
symlinks, visible supported xattrs and hardlink equivalence.

Only POSIX ACLs and `user.*` extended attributes are supported. The administrator
must explicitly set `MWC_STORAGE_SHRINK_XATTR_POLICY=posix-user` after verifying that
the platform does not use unsupported xattr namespaces. Visible unsupported
attributes cause verification to fail; `trusted.*` attributes cannot be certified
without elevated capabilities and must not be present under this policy. The
helper deliberately receives no `SYS_ADMIN` capability. This is not a generic
full-filesystem backup tool for arbitrary security/xattr configurations.

Cross-node moves use the same pinned image with the `storage_move.py` helper.
The two Pods exchange Home and, if present, temporary storage over a direct
mutual TLS connection on port 7443. Each receives only its role's certificate
and the operation CA. The exporter mounts the original claims read-only; the
importer writes fresh destination claims. The TLS stream carries bounded frames of
Zstandard-compressed tar and metadata for offline UNIX socket nodes that GNU tar
skips. Transfer progress counts compressed archive bytes before TLS overhead.
No archive is staged on disk. Each Pod independently computes a canonical filesystem
SHA-256 and entry count; the controller compares both proofs before switching
bindings. No paths or raw subprocess errors appear in status or helper logs.

For a running workspace, the destination is seeded from independent TopoLVM
clones while the original workspace remains online. The seed does not
count as the final proof. After the workspace has stopped, `storage_delta.py`
updates each selected volume from its original claim. Both sides bind their mTLS session to the
operation, Home or TMP, and the expected source and destination claim UIDs. The
receiver can only run rsync against that fixed local root. The source must be
immutable or fenced and mounted read-only, and the seeded destination must be
exclusive. The helper reconciles stale hard links. For an online project move,
`storage_delta.py` negotiates the snapshot copy mode before starting rsync.
The importer checks its exclusive root on each attempt. An empty root needs
no `--checksum` pre-read: every file is transferred and rsync still checks
transferred data. Any entry (even a hidden file) keeps `--checksum` so retries
repair stale files with identical sizes and timestamps. The `MWC-DELTA-SEED-2`
probe and data connections both use mTLS and the same volume and claim identities.
The data connection must echo the negotiated mode; mixed seed versions fail closed.
Both sides independently compute proofs of paths, sizes, metadata and links,
with the receiver syncing before its proof. The helper does not
reread all file contents to compute a second SHA-256. These `seed_metadata`
receipts can never authorize cutover. Without `MWC_MOVE_SEED=1`, or with an
older helper that ignores it, this copy retains the full proof. Both ends must
agree on the seed proof kind, entry count and digest.

Only after a verified online project seed, `MWC_DELTA_QUICK=1` uses rsync
`--delete` with size and nanosecond mtime checks and normal transfer checksums.
During hard-link preparation the source also selects files and subtrees with
ctime since operation creation (UUIDv7, allowing five minutes of clock skew).
For a matching size and mtime the receiver invalidates only the target mtime
so rsync still uses the existing basis and restores the source timestamp.
Both helpers independently hash the exporter-to-importer rsync stream. The
`seeded_transfer` receipt carries `transfer_sha256` after successful rsync
and receiver sync, not a filesystem digest or entry count. There is no second
offline tree walk. The original remains read-only and retained for later
verification. This relies on synchronized clocks and exclusive target ownership;
silent corruption of unchanged target payloads is not detected at cutover.
Other delta copies use checksum mode and full payload proofs. The controller accepts cutover only
after both sides agree for every selected volume. Slow transfers keep their progress;
only an explicit rollback request abandons a paused move before cutover.

The existing GitHub Actions helper verification steps also exercise the direct
transport on an isolated Docker network. They reject a client certificate with
the wrong role, verify both volume proofs and filesystem metadata, and confirm
that a same-size content change with unchanged mtime changes only the affected
volume's proof. This does not replace the disposable workspace canary.

See `docs/storage-shrink.md` for the API, retained-volume confirmation and recovery.
