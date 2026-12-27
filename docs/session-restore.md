# Recover one Codex rollout by original thread UUID

`mwc-session-restore` is an offline workspace tool, not an SSH reconnect or
a control-plane restore. Use it as the workspace user, with an authorized,
trusted, read-only directory of **extracted rollouts** separate from your
Codex home. Do not supply a whole Home, credentials or a live session tree.
Keep Codex and other writers idle during import and rollback. The tool locks
out other imports, not the desktop or unrelated filesystem writers.

The updated base workspace image includes this tool. Existing images pinned to
an older base can use [the same standalone script](https://github.com/memeloop-online/memeloop-workspace-control/blob/main/images/workspace-base/mwc-session-restore)
with Python 3.11 or later. Opening a recovered thread requires a separate
Codex CLI installation. Only canonical rollout filenames are considered;
backup suffixes such as `.jsonl.bak` are ignored.

```sh
archive=/mnt/recovery/sessions
id=12345678-1234-4123-8123-123456789abc
mwc-session-restore inspect "$archive" "$id"
mwc-session-restore import "$archive" "$id"
```

Each command selects exactly one UUID. `inspect` writes nothing. `import`
rechecks the input itself; no prior inspection or model is required. The
destination is `$CODEX_HOME` (default `$HOME/.codex`), never an archive-supplied
path. Use the same environment for all commands. Keep the `operation` UUID
from the `imported` response. To undo before opening the thread:

```sh
mwc-session-restore rollback "$operation"
```

Set `operation` to the operation UUID, **not** the thread UUID.
Rollback checks the private `.mwc-restores` receipt against the file's device,
inode, change time and SHA-256. It removes only that unchanged rollout and
its receipt. `changed` means the file was left alone. It cannot undo indexing,
database migration or subsequent work. Publication uses a no-replace hard link;
file publication and receipt creation are not a crash-atomic transaction.

Otherwise, use `codex resume "$id"` in the same environment when ready to
open the session. This is a normal interactive Codex command; it may display
history. The restore tool itself never launches Codex or prints message bodies.

## Interpreting results

- `ready` means the JSONL structure, first `session_meta`, matching `payload.id`
  and presence of an event or response passed basic checks. It does not prove
  that every turn is present or the client can open it.
- `imported` means one private file was published under `sessions/YYYY/MM/DD/`
  using its original `rollout-YYYY-MM-DDThh-mm-ss-<uuid>.jsonl` filename.
  `already_present` skips byte-identical matches, including archived ones;
  it does not unarchive them. `conflict` preserves differing local rollouts
  for that UUID even if their dates differ.
- `missing_record`, `missing_metadata`, `missing_history`, `invalid_record`
  or `id_mismatch`: obtain the matching original. `ambiguous_source`: select
  a narrower archive directory. `unsafe_path`: use real files and directories,
  not symlinks. `io_error` includes the OS error code when available.
  Only `ready`, `imported`, `already_present` and `rolled_back` exit zero.

This first step only compares rollout files in `sessions` and `archived_sessions`.
It does not detect database-only threads; do not use it to merge into an
unknown or conflicting database. It does not edit indexes, SQLite, authentication
or account ownership. Compressed logs, database-only history, dependent
fork reconstruction, goals, full pagination and desktop reconnect are not
covered. Native `migrate-rollouts --apply` publishes a separate migration that
file rollback cannot undo, so this tool does not run it.

## Offline CI verification

After the existing workspace image build, supply a pinned, checksum-verified
standalone Linux Codex CLI **0.180.0** binary matching the runner architecture
as `CODEX_BIN` (absolute path, executable by the workspace user). No user
mounts, API keys, model or network required. Run on changes to
`images/workspace-base/**` or `tests/workspace_session_restore.py`.

```sh
docker run --rm --network none --user workspace --entrypoint /usr/bin/python3 \
  --mount "type=bind,src=$CODEX_BIN,dst=/usr/local/bin/codex,readonly" \
  --mount "type=bind,src=$PWD/tests/workspace_session_restore.py,dst=/restore.py,readonly" \
  mwc-workspace-enospc -I /restore.py
```

The test exercises selection, failures, duplicates, conflicts and rollback
using synthetic rollouts in a disposable Home. After the final import, it
checks the restored file byte for byte and starts three native app-server
processes in sequence, each using the same disposable `CODEX_HOME`:

1. Read the imported thread with `thread/read` and `includeTurns: true`.
2. Start a new server and call `thread/resume` with only the original `threadId`.
3. After the resume server exits, reconnect over stdio to a fresh server and
   repeat `thread/read` with `includeTurns: true`.

Each response must identify the same non-ephemeral thread and contain the
original synthetic user-message marker. No rollout path or history is passed
to the server. The test never sends `turn/start` or calls a model.

This verifies reopening by UUID across local app-server processes on the
pinned CLI version. It does **not** exercise Codex Desktop, SSH reconnection,
sidebar visibility or goal recovery. Desktop acceptance requires a separate
test in an isolated client and workspace.

Upstream references: [synthetic rollout fixture](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/app-server/tests/common/rollout.rs),
[native read tests](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/app-server/tests/suite/v2/thread_read.rs),
[resume parameters](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/app-server-protocol/schema/json/v2/ThreadResumeParams.json).
