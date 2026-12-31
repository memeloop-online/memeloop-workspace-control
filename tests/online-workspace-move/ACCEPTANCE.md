# Offline workspace acceptance receipts

Use one JSONL stream per frozen batch. Run from the repository root:

```sh
python3 tests/online-workspace-move/acceptance_report.py < receipts.jsonl
```

Exit `0` means every planned first command and all cleanup checks passed.
Exit `1` prints a non-passing JSON report, including incomplete batches. Exit
`2` means invalid input. The reporter never contacts a cluster or deletes anything.

## Synthetic example

One workspace, one initial connection, one stop/start and one final cleanup:

```jsonl
{"event":"plan","scenario":"hot","route":"proxyjump","waves":1,"samples":1,"cycles":1}
{"event":"round","wave":1,"sample":1,"cycle":0,"route":"proxyjump","attempts":1,"ssh_ok":true,"ack_ms":20,"ready_ms":900,"command_ms":1200}
{"event":"round","wave":1,"sample":1,"cycle":1,"route":"proxyjump","attempts":1,"ssh_ok":true,"stop_ms":500,"ack_ms":15,"ready_ms":700,"command_ms":950}
{"event":"cleanup","wave":1,"sample":1,"objects":true,"volumes":true}
{"event":"wave_end","wave":1,"complete":true,"credentials":true,"baseline":true}
```

- Write `plan` **before** collecting results. Waves and samples are numbered
  from 1. `samples` is concurrent workspaces per wave, not a count of users.
  `lifecycle` allows zero or more stop/start cycles; `hot` requires at least
  one and keeps the original volumes. Keep pilots, routes and independent
  scenarios in separate batches. Four waves of five are not twenty concurrent.
- One `round` per `(wave, sample, cycle)`. Cycle 0 is creation. Later cycles
  measure start after a confirmed stop (`stop_ms`, measured from stop POST).
  ACK, first API Ready and command completion are cumulative milliseconds
  from the create/start POST on the same monotonic clock. Use the actual
  `proxyjump` or `pod_forward` route. `ssh_ok` requires verified host keys,
  exit zero and the exact expected command output. Record failed attempts,
  including zero attempts and null times for unreached stages. Never replace
  a failure with a retry. Only a single successful attempt on the planned
  route with ordered timings counts toward `first_ssh` and timing statistics.
- One `cleanup` per `(wave, sample)` **after all cycles**. `objects` means
  the workspace API and all owned temporary objects (including secrets)
  are confirmed absent. `volumes` means claims, bound volumes and backing
  storage are confirmed gone. Unknown bindings are not proof of deletion.
- One `wave_end` after all of that wave's cleanup receipts. Different
  samples may interleave. `complete` requires a final execution receipt
  with no outstanding lifecycle or identity errors. `credentials` confirms
  removal of temporary SSH access and revocation of temporary API credentials
  (including rejection of the old credentials). `baseline` confirms the
  pre-run resource baseline was restored. Only literal `true` is affirmative.

`expected` and `actual` count records. `rounds` reports unique receipts and
first-command successes by wave and cycle. Missing or duplicate slots are never
credited. `problems` and `cleanup_unconfirmed` identify the event, indices in
the order above, then the reason. `cleanup_verified` is separate from SSH.
`timings` separates create and start; Ready-to-command is computed per sample.
The median averages the middle pair for even `n`; P95 is nearest rank
(`ceil(0.95 * n)`). No observations means `n: 0` with null statistics.
The [hosted fixture](STARTUP.md) keeps its existing nearest-rank P50.

Adapters must verify identity and storage continuity in private before assigning
indices. Keep version pins, resource identifiers, node placement, cache evidence,
credentials and raw logs outside the repository. Export only the fields above.
