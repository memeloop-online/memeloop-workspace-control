# Hosted workspace startup

Use **Two-node online workspace move → Run workflow → mode: startup**.
`baseline` (1, 2, 4 concurrent creates), `8`, `ramp` / `jump-ramp` (5, 10, 20),
`jump-hot` / `jump-hot-standard` (2, 5, 10, 20), `jump-worker-*` and
`native-poll-*` (20 each) use native K3s. `16`, `poll-ab`
and `poll-ba` use two kind workers (8 creates per worker).
`startup_storage_controller` still selects `released` or `upstream`.
These are disposable GitHub-hosted fixtures, not commands for Stage.

To compare three concurrency levels on the same K3s runner:

```bash
gh workflow run online-workspace-move.yml --ref main \
  -f mode=startup -f startup_wave=ramp -f startup_rounds=1 \
  -f startup_database=sqlite -f startup_storage_controller=released
```

The ramp warms one worker once, then creates 5, 10 and 20 workspaces in
separate batches. Each batch must finish and release its claims and volumes
before the next one starts. The fixture checks the admitted warmup Pod's
requests at each concurrency level. Its 12 GiB test pool advertises up to
48 GiB at 4× thin provisioning; the 20 claims request 40 GiB in total.
This measures startup of empty workspaces, not sustained write capacity.
Use `wave_summary` to compare batches. The 16-workspace kind run uses a
different topology and is not an intermediate point on this curve.

## Shared OpenSSH jump host

Set `startup_wave=jump-ramp` in the command above. The job builds the jump
image locally and runs one Helm-configured jump host behind a K3s ClusterIP.
One ordinary Member creates and reads all workspaces and registers one user
key for dynamic jump authorization. A separate inline key authenticates to
the workspaces. Each sample uses the MWC alias and SSH config, pins both
hosts and runs one fresh OpenSSH command at the first observed MWC Ready.
There is no port-forward, preflight connection or retry. A failed connection
fails the wave. The fixture admin deletes only identified samples; cleanup
also checks that each workspace Service disappears.

After one warmup, `5-jump-shared`, `10-jump-shared` and `20-jump-shared`
each use one shared Pod/PVC snapshot loop (`snapshot-polling.jsonl`).
On create, `ssh_attempt.details` keeps `result=ssh_error` and `exit_code`
for nonzero exits and adds the same `ssh_error_kind` labels as hot starts
below (wrapper exit 124 means `timeout`). When present, `ssh_stage` is the
furthest milestone on either hop: `remote_protocol_seen` alone cannot
identify a failed hop or distinguish a forwarding refusal from other errors.

`ramp` retains per-sample polling and retrying port-forwards, so differences
are not just jump latency. Check for 36 samples at one round and no failures:

```bash
jq -s 'map(select(.event=="startup_sample")) |
  {count:length, problems:map(select(.ssh_attempts!=1 or .success!=true or .cleanup!="deleted_pod_claims_and_pvs"))}' summary.jsonl
```

### Optional first-connection evidence

For a manual disposable K3s run, use `-f mode=startup -f startup_wave=jump-hot-standard
-f startup_jump_observe=true` (also works with `jump-hot` or `jump-ramp`).
Only **creates** at concurrency 2 or 5 are observed; the existing plan, single
SSH attempt, hot cycles and cleanup are unchanged. Leave this off for benchmarks.

Join `jump-path-<wave>.jsonl` by `wave` and `sample`. Compare each read's
`elapsed_ms`–`end_ms` with `ssh_attempt.details.started_ms`–`ssh_attempt.elapsed_ms`
in the sample log, relative to the same POST (10 ms shell clock resolution).
One background observer reuses the shared Pod snapshot and checks the Pod's
IPv4 SSH listener via procfs on a 50 ms loop. It shares `iptables-save -c`
reads across samples on Pod discovery, observed Ready, Ready +150 ms and
attempt completion (at most four per sample). `jump_observer` reports actual
duration, CPU including child processes, listener samples and rule reads.

For `forward_connection_refused`, increasing `reject_packets` with `listening=true`
supports a stale no-endpoints REJECT (`route_ready=false`). Increasing
`dnat_packets` on a complete Service→current Pod chain (`route_ready=true`)
with `listening=false` suggests a missing listener. Neither is packet tracing:
reads can miss transitions and rule replacement can reset counters. Zero is a
real count; `null`, missing reads or `jump_observer_unavailable` are inconclusive.
No port probes, rule changes or raw socket, firewall or SSH logs are collected
as evidence. Observer failure does not fail the wave.

## Stop/start the same jump workspaces

Set `startup_wave=jump-hot` and `startup_rounds=2` in the example above for
two stop/start cycles per batch, **not** two sets of creates. After one warmup,
each of 2/5/10/20 creates once, then the same Member stops the whole batch,
waits for Stopped and Pod removal, and starts it together. Each action gets
one POST. At the first observed Ready, run `id -u` once with the original
two-hop pins and config. Shared boundary snapshots verify membership, new
Pod UIDs and unchanged Home PVC/PV UIDs. Failure stops the ramp and uses
the original cleanup; check `wave_finished.passed` and `summary.jsonl` cleanup.

Each `hot-<wave>.jsonl` has `hot_begin`, `hot_sample` and `hot_summary` per
cycle/action. Expect 37 stops and 37 starts per cycle, excluding warmup.
Successful samples use nearest-rank ms from each POST (`post_response`,
`stopped` or `ready`, `first_strict_ssh`); `ready_to_ssh` and optional
`node_publish` are durations. API reads sleep 500 ms between polls; unlike
create, no kubectl/jq runs on the hot path. Compare controller phases under
`<wave>-c<cycle>-<action>`; the initial `queue` only measures creation.

`hot_sample.post_wall_ms` records runner Unix epoch milliseconds at each
start POST, even on failure. Nonzero SSH exits retain `failure=ssh_error`
and `ssh_exit`; `ssh_error_kind` reports only `forward_connection_refused`,
`connection_refused`, `auth`, `host_pin`, `timeout` or `other`. The command
deadline remains `failure=TimeoutExpired` with kind `timeout`. Only an
explicit channel-open refusal identifies forwarding; stderr is never exported.

For successful starts, align `hot_sample.post_wall_ms` (runner Unix epoch
milliseconds at POST) with `hot_sample.pod` from the verified post-SSH
snapshot. As in `observed_objects.details.pod`, `created_at`, `init_finished`,
`container_started` (workspace and ssh-gateway or ttyd) and `conditions` (status
`True`, including `PodScheduled`, `PodReadyToStartContainers` and `Ready`)
use raw Kubernetes UTC timestamps. Missing observations are absent or null.
These second-resolution times are for coarse alignment, not millisecond
durations or a replacement for the monotonic `ms` measurements.

Each start batch also records one `runner_psi` in `hot-<wave>.jsonl` (four
per cycle across the ramp). Match by wave, cycle and `action=start`. The
runner VM's CPU and I/O counters cover barrier release through completion
of all start probes, excluding stop, verification snapshots, CSI log reads
and cleanup. Create PSI stays in `node-phases-<wave>.jsonl`. For either
window, `delta_us.cpu.some / (10 * duration_ms)` gives CPU stall percent;
use `io.some` for I/O. Missing or reset counters have no delta, not zero.

### Standard vs Restricted SSH

Dispatch `startup_wave=jump-hot-standard` separately at the same commit,
round count, database and storage settings as `jump-hot`. Compare matching
waves (e.g. `10-jump-hot-standard-shared` vs `10-jump-hot-shared`) and
cycles, not the warmup. The two runs use different disposable runners.

Only the standard run uses Baseline admission in its fresh workspace
namespace: the stock bootstrap needs root capabilities inside the Pod user
namespace to prepare Home and start sshd. Both runs keep `hostUsers: false`,
cluster access disabled, the same pinned Rust image, one 2 GiB Home, no
BuildKit, and the same Member and pinned ProxyJump checks (`workspace`,
UID 1000). This measures SSH, not browser terminal readiness.

`profile.jsonl` records `startup_wave`, `restricted_ssh`, `pod_security`
and both image pins. Standard `image_cache` is warm only if `present.workspace`
and `present.ttyd` are both true. The shared snapshots after measured creates
and starts require exactly the pinned `workspace` and `ttyd` containers with
no init containers. `container_started[].image_id` records runtime IDs, which
can differ from the manifest digests in the Pod spec.

## Compare MWC job workers with the same jump host

Use `mode=startup`, `startup_wave=jump-worker-abba` (32/4/4/32) or
`jump-worker-baab` (4/32/32/4), `startup_rounds=1`. After one warmup at
the original setting, each wave starts 20 fresh workspaces together on the
same runner. Both arms use the same Member, shared snapshot, one-shot
ProxyJump and full cleanup as above. Expect 81 samples including warmup.
The setting limits concurrent MWC jobs, not Pods: readiness jobs can park.

Before timing each wave the fixture admin changes only `job_worker_concurrency`
via `/api/v1/admin/scaling`, waits two seconds for the one-second pool refresh
and verifies the setting by GET. `jump_worker_config` records the original,
requested, PUT and GET values, not live thread occupancy. Check all four
records and `restore` on exit (including failures). A failed restore fails
the run; forced runner termination can interrupt the exit handler.

```bash
jq 'select(.event=="jump_worker_baseline" or .event=="jump_worker_config")' profile.jsonl
jq 'select(.event=="wave_summary" or .event=="scenario_summary")' summary.jsonl
```

Compare `20-jump-32-shared` and `20-jump-4-shared` (second appearances
use `-r2`). Check queue, runner PSI, storage and Ready timings alongside
first command latency: a shorter downstream wait may just shift time into
the queue. Cleanup is measured separately under the current arm.

## Compare polling overhead on one native K3s runner

```bash
gh workflow run online-workspace-move.yml --ref main \
  -f mode=startup -f startup_wave=native-poll-ab -f startup_rounds=1 \
  -f startup_database=sqlite -f startup_storage_controller=released
```

One warmup precedes all rounds. Each round runs `20-per-sample` (A) then
`20-shared` (B); choose `native-poll-ba` to reverse the order. Round 2 adds
`-r2` to both wave names. Each batch uses the ramp's single worker, 12 GiB
Home pool and admitted warmup Pod capacity check. The two batches never
overlap: each creates 20 new workspaces with independent MWC reads, pinned
SSH commands and cleanup. Only Pod/PVC polling differs.

- A runs `kubectl get` for each sample's named objects. B polls `pods,pvc`
  once per shared iteration and filters a private snapshot for each sample.
  `snapshot-polling.jsonl` records `list_iterations` (combined kubectl calls,
  not individual HTTP requests), `published_snapshots` and `list_elapsed_ms`.
- In `<wave>-<sample>.jsonl`, `startup_probe_count.details.object_reads`
  counts poll attempts (local snapshot reads in B). `ssh_attempt.details`
  records poll/decode times and, in B, `k_snapshot_age_ms`.
- Match `runner_psi` in `node-phases-<wave>.jsonl` to `wave_summary` by the
  full wave name. Compare `ready_committed`, `mwc_ready` and `first_strict_ssh`:
  polling can affect both runner load and when readiness is observed.

## Rounds and results

The existing `bash tests/online-workspace-move/startup.sh` invocation runs
one round. To repeat measured waves, set `startup_rounds` on dispatch or
`MWC_CI_STARTUP_ROUNDS` in the step's environment. For example, after the
workflow's cluster setup:

```bash
MWC_CI_STARTUP_WAVE=8 MWC_CI_STARTUP_ROUNDS=3 bash tests/online-workspace-move/startup.sh
```

This creates one warmup and **24 independent workspaces**, in batches `8`,
`8-r2`, `8-r3`. Each sample has a new name and idempotency key, posts once
and keeps its workspace alive until all probes in that batch finish.
`poll-ab` repeats per-sample then shared reads; `poll-ba` reverses that order.
Both `jump-worker-*` and `node-workers-ab` use fixed plans (one round).
Budget for the workflow's 22-minute startup timeout and 30-minute controller
credential; only `node-workers-ab` has separate limits.

Download `hosted-topolvm-startup-*` and inspect `summary.jsonl`:

```bash
jq 'select(.event=="scenario_summary")' summary.jsonl
jq 'select(.event=="startup_sample" and (.success==false or .cleanup!="deleted_pod_claims_and_pvs"))' summary.jsonl
```

- `startup_sample` records the requested, admitted and observed placement,
  SSH attempts, startup outcome and cleanup separately. `created` requires
  a 201 and a new workspace ID. Lost responses are never counted as successes;
  cleanup can recover the exact request from the private fixture DB.
- `wave_summary` covers a single batch. `scenario_summary` pools individual
  samples across rounds by scenario and pre-wave target-node image digest
  presence (`warm`, `cold`, `unknown`). Warmups stay separate. No image
  eviction is forced; `cold` does not imply all image layers were absent.
- `ms` uses nearest-rank P50/P95/P99 with a separate `n` for each metric.
  Only unique creates contribute, including completed stages of later failures.
  Missing spans are null, not zero. Check `failed` and `cleanup_unconfirmed`
  alongside the percentiles; small samples do not establish tail performance.
- `queue` measures the time from the first pending reconcile INSERT to that
  job's first running UPDATE. Both SQLite and PostgreSQL record these timestamps
  with triggers in the active database. For PostgreSQL, `project_postgres`
  copies the timestamps into a private SQLite database for reporting only.
  The interval includes time before commit, and the triggers add instrumentation
  cost. `node_publish` measures a
  single ordered CSI NodePublishVolume log pair joined by volume and Pod UID;
  PVC binding (`home_bound`) is a separate milestone.
- `scheduled`, `home_bound`, `pod_ready`, `mwc_ready`, `first_strict_ssh`
  and `post_response` are elapsed from POST on the runner's monotonic clock.
  Poll observations are upper bounds; `pod_to_scheduled_observed` is the
  difference of two observations, not scheduler CPU time. SSH requires
  pinned host verification and a real `id -u` returning 1000 via loopback
  port-forward or, for `jump-*`, ProxyJump. `ready_committed` uses
  controller wall time; `cleanup` is a separate duration.

`profile.jsonl` includes wave outcomes, image probes and available internal
job gauges before/after each wave. Controller, scheduler, runner PSI and
node evidence is best effort. Only upload the evidence JSONL files, never
the private `startup/` directory. A failed wave stops further creates after
attempting cleanup and verifying Pod, claims and PV disappearance. Forced
runner termination may interrupt cleanup or final reporting.

## Optional publish timings

Dispatch `mode=startup`, `startup_wave=baseline`, `startup_publish_phases=true`
to diagnose fresh Home volume publication. The same switch works for `ramp`,
`jump-*`, `8`, `16` and both kind and native polling pairs. The separate `node-workers-ab` comparison
owns its driver and ignores this switch. It is off by default and has no
effect on pull requests or moves.

The hosted job checks out the same pinned TopoLVM revision as the node build,
applies `independent-operations.patch` and then the fixture-only
`publish-phases.patch`. It uses the existing Dockerfile without publishing
the image. Only `topolvm-node` switches to the runner-local image; the
controller selection (default `released`), lvmd and sidecars are unchanged.
`storage-controller.jsonl` describes cluster setup; look for `publish_driver`
in `profile.jsonl` for the verified override used for measurement. This is
not a timing-only comparison against the stock upstream node driver.

```bash
jq 'select(.event=="startup_sample") | {wave,sample,outer_ms:.ms.node_publish,publish_us}' summary.jsonl
jq 'select(.event=="scenario_summary") | {scenario,cache,publish_us}' summary.jsonl
```

`publish_us` uses integer microseconds between successive Go monotonic
timestamps, after the volume/path lock and request validation:

- `get_volume` (indexed lookup with API fallback), `get_lv_list` (lvmd and
  selection), `prepare_target`, `detect_filesystem` (blkid), `check_mount`.
- `wipefs` and `format_and_mount` for an unformatted device **or** `mount`
  for a formatted one. Already mounted volumes skip both paths.
- `chmod` after mounting, `need_resize` and, only if needed, `resize`.

These are consecutive stages, not individual syscall durations. Sum neither
the outer log interval nor its percentiles into the per-stage values. New
workspaces are not a hot-remount benchmark. Only the successful filesystem
record supplies timings; missing, ambiguous or reversed pairs do not count.
Skipped or missing stages are `null` (`n: 0` without observations); a measured
zero is valid. The log projection joins node, PV/claim, handle and Pod UID
before cleanup and exports only fixed timing keys alongside the existing
sample metadata. It never exports raw driver logs.

Independent CI regression step (Python 3.11+, standard library and jq, no cluster):

```bash
python3 -m unittest discover -s tests/online-workspace-move -p 'test_startup*.py'
```

If a Pod misses the startup deadline, check `observed_objects.details.pod_timeout`
for the last observed container waiting reasons and restart counts. Match the Pod UID
to `scheduler-*.jsonl` to distinguish, for example, a sandbox `sysfs_mount` failure
from an image pull error. A missing observation is not evidence that a container
started. On timeout, mount-related waiting messages and failure events also
report `mount.target`, `mount.source` and `mount.operation`. For example,
`kind_product_hook` with `exec` points to the kind hook, not the scratch PVC.
These are message clues, not syscall traces. Unknowns are `other`; no raw
messages, mount paths or options are exported.
