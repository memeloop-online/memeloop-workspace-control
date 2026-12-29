# MWC offline recovery · #348

[中文](README.zh-CN.md) · [Helm upgrade contract](../../deploy/helm/memeloop-workspace-control/README.md#upgrade-and-recovery)

One encrypted package per installation and recovery point. This tool does not
contact Kubernetes, start MWC, switch traffic, or back up volume bytes. Use an
authorized, isolated Linux runner as a non-root account. Use Python 3.11+, age
CLI, and either sqlite3 or matching PostgreSQL server and client binaries on
`PATH` (including `initdb` and `pg_ctl`). Keep the source PostgreSQL major
version, encoding (this drill uses UTF8) and locale requirements on record.
The local PostgreSQL rehearsal uses C locale, not a replica of server settings.

Before publishing a backup and before writing `RESTORED`, the CLI compares
`release.json` → `installationId` with `installation_metadata.installation_id`
for `singleton = 1` in the captured and restored databases respectively.
A missing or mismatched ID fails the operation. PostgreSQL capture uses
`pg_restore` to inspect the metadata table in the actual dump.

## Capture

1. Drain storage jobs, fence writes and stop **all** controllers/workers,
   including autoscaled replicas. Separately quiesce workspace writers, create
   durable storage backups and check their restore handles. Keep the freeze
   through capture. The UTC start/end in the manifest bound the database copy,
   not a distributed snapshot or PITR timestamp.
2. In a private directory outside Git, stage these five files from that same
   release. The operator verifies the correspondence; the CLI does not query
   Helm, inspect secret values or test external handles.

| File | Required content |
| --- | --- |
| `release.json` | `{"installationId":"drill","version":"<exact MWC build>","imageDigest":"sha256:<digest>","mode":"sqlite"}` or mode `postgresql`. Also record chart version, helper image digests, database version/locale and snapshot time. Retain pinned images in the registry. |
| `chart.tgz` | Exact installed chart package |
| `values.yaml` | Effective Helm values including overrides and plugin references |
| `secrets.yaml` | Actual original envelope key, internal token and applicable SSH host, OIDC, TLS and DB Secrets from the authorized secret store, not names alone. Include any required external configuration or retain its immutable version. |
| `volumes.json` | Map workspace ID, home/scratch/plugin PVC, PV, storage class, node, volume handle and independent backup ID/time; `[]` only if none. |

3. Set `TMPDIR` to an existing private directory on encrypted storage. Backup
   stages plaintext there and fails if `TMPDIR` is unset, empty or unusable;
   it never falls back to system temp. Allow space for plaintext files, tar
   and ciphertext. Use a protected output directory and no shell
   tracing. Keep the age identity separate from the archive. `recipients.txt`
   contains approved public recipients. Pick **one** source:

```bash
umask 077
tool=scripts/backup/recovery.py
export TMPDIR=/secure/tmp
python3 "$tool" backup --inputs /secure/inputs --recipients /secure/recipients.txt \
  --sqlite /var/lib/mwc/control-plane.sqlite --output /secure/point.age
# Alternatively:
python3 "$tool" backup --inputs /secure/inputs --recipients /secure/recipients.txt \
  --pg-service /secure/pg_service.conf --output /secure/point.age
```

SQLite uses read-only `.backup`; keep its WAL and SHM accessible. PostgreSQL
uses `pg_dump -Fc` for **one database**. Supply `[mwc]` with host, port, dbname,
user, applicable TLS settings and an absolute `passfile` path (0600) in the
private service file. Neither file is collected automatically. Never put a DSN,
password or key material in arguments or logs. Native diagnostics are suppressed.
Retain the SHA-256 printed on success in an authenticated record **separate**
from the ciphertext. Anyone with the public recipient can encrypt a package;
only restore trusted dumps, which can execute SQL. Replicate the ciphertext
off-host and verify it against the record. Never use partial outputs.

## Restore and rehearse

On a disconnected host without live credentials in its environment, use the
authorized identity file and the digest from that record. Use a short, private,
existing parent directory for the Unix socket; `r1` must **not exist**.
Restore stages decrypted files in a private temporary directory under that
parent, not `TMPDIR`. Reserve protected space there for both copies.

```bash
python3 scripts/backup/recovery.py restore --bundle /secure/point.age \
  --sha256 "$APPROVED_SHA256" --identity /secure/identity --target /secure/r1
```

The CLI checks the ciphertext and file hashes, creates a private directory and
returns the five inputs plus `manifest.json` and the database. SQLite verifies
`control-plane.sqlite` with `integrity_check`. PostgreSQL retains `database.dump`
and uses single-transaction `pg_restore` into `mwc` in fresh `pgdata`, then
stops it. No destination DSN. No source tablespaces, roles, grants or original ownership are
restored. For inspection use `pg_ctl -D /secure/r1/pgdata -w start`, then
`psql -X -h /secure/r1/pgdata -U postgres -d mwc`, then stop with
`pg_ctl -D /secure/r1/pgdata -w stop`. Local trust inside the private directory
is for rehearsal only; TCP is off. `RESTORED` records the observed schema, not
application acceptance. On failure or interruption quarantine partial plaintext,
check for a remaining private server, stop it and retry at a new path.

| Drill | Procedure and evidence |
| --- | --- |
| Clean installation | In a disposable cluster install the exact chart with test Secrets, bootstrap once, create a user, workspace, encrypted credential and known file. Capture, then restore to empty isolated infrastructure. Clone volume backups to **new** storage, reconcile bindings and retain the installation ID. Replace live database, route, identity and integration endpoints with isolated equivalents before starting the pinned build; never blindly apply archived Secrets or values. Verify schema, `/readyz`, sign-in, credential use without printing it, and file checksum. Do not bootstrap again. |
| Failed upgrade | On another isolated clone, migrate with the candidate, write a marker and simulate failed readiness. Fence it, preserve the failed state and compare records, revocations and volume changes since capture. Restore the original bundle into **another new target** with matching old release and volume clones. Verify the marker is absent and repeat clean checks. Record build digests, recovery window, elapsed time, differences and disposition without secrets. |

Helm rollback cannot undo migrations. `database export` is an unencrypted
logical JSON migration snapshot requiring a matching schema, not this package.
Even the native PostgreSQL dump is logical, not WAL replay. Later writes are
absent; deleted data or revoked access may return. Reconcile or explicitly
approve losses and reapply security changes before any separately authorized
cutover. No automatic replay or production operation is included.

## CI

Run `bash scripts/backup/ci.sh` as an unprivileged user with **both** engines,
GNU tar, age/age-keygen and the tools above. On Debian runners prepend the
selected PostgreSQL bin directory to `PATH`. No service container or live
credentials needed. Synthetic fixtures exercise both CLIs, installation ID
mismatches at capture and restore, wrong age identity,
tampering, refusal to overwrite, private input markers and post-point divergence.
They do not test MWC migrations, Kubernetes, storage providers or browser flows.
