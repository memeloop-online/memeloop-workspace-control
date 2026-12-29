# Upgrade and recovery rehearsal / 正常升级与失败恢复演练

## Frozen release pair — acceptance evidence

After freezing a main candidate, run [Frozen release-pair recovery](../../.github/workflows/frozen-recovery.yml)
from trusted `main` in Actions. The dispatch ref selects the **harness**, not the
binaries. Supply `previous_tag` from the accepted GitHub Release (for example
`v0.7.0` for the first `v0.8.0` candidate). Copy `candidate_sha` from `sha`,
and `run_id`, `attempt` and `manifest_sha256` directly from that candidate's
`stage.json`. Do not hash the Stage JSON itself. Example from the MWC checkout:

```sh
gh workflow run frozen-recovery.yml --ref main -f previous_tag=v0.7.0 \
  -f candidate_sha="$(jq -er .sha stage.json)" -f run_id="$(jq -er .run_id stage.json)" \
  -f attempt="$(jq -er .attempt stage.json)" \
  -f manifest_sha256="$(jq -er .manifest_sha256 stage.json)"
```

The read-only job uses the previous annotated tag's commit and `MWC-Candidate`
pin to check the published assets. It downloads `candidate-<sha>-<attempt>`
from the specified successful main push, not a PR, tag build or latest run.
For both sets it verifies the manifest and six image attestations, then uses
the archive bound by the manifest's `binary_sha256` and checksum companion.
The archive is not separately attested. No rebuild or mutable image tag fallback:
an expired candidate needs a new freeze. The prior chart comes from the exact
tagged Git tree, not an installed Helm release.

Record the dispatch URL and harness SHA, both logged version/SHA/run/attempt
and manifest/archive hashes, and **both successful database steps**. Each runs
the A/B/C checks below with the expected schema from each pinned revision.
For 35 → 35, A proves failure at listener bind and B proves matched recovery
with the previous executable, not a migration. Retain the separate 34 → 35
run for post-migration failure evidence. C verifies normal startup, a new key
and restart. This does not exercise a live database, real volumes, SSH, Helm
rollout, browser onboarding or Stage cutover. No private fixtures are uploaded.

## Historical migration — CI regression evidence

Run [Failed upgrade and old MWC recovery](../../.github/workflows/upgrade-recovery.yml)
in Actions (`workflow_dispatch`, also filtered PRs). No inputs, registry login,
deployment credentials or existing database. The disposable Ubuntu runner builds
both Dockerfiles locally, logs Git revisions and image digests, extracts the
executables and packages the old chart. SQLite and PostgreSQL run in separate
steps, each with new keys, local-only HTTP, Kubernetes disabled, and private
temporary storage. PostgreSQL uses Unix sockets only. No backup, database,
application logs, credentials or plaintext fixtures are uploaded.

在 Actions 手动运行上述工作流，或由匹配路径的 PR 触发。无需参数、仓库镜像登录、
部署凭据或已有数据库。一次性 Ubuntu runner 本地构建两版镜像，记录提交和镜像摘要，
提取可执行文件并打包旧 chart。双库分步执行，各自生成密钥，只监听回环地址，禁用
Kubernetes，使用私有临时目录。PostgreSQL 仅使用 Unix socket。不上传备份、数据库、
应用日志、凭据或明文样本。

Each backend restores **three independent targets from one encrypted point**.
Only A reserves the listener to force failure. C never starts from A or B.

每种数据库均从**同一个加密恢复点独立恢复三份副本**。只有 A 预占监听端口制造失败；
C 不复用 A 或 B 的数据库。

| Checkpoint / 检查点 | Required evidence / 通过条件 |
| --- | --- |
| Original / 原始库 | `1f47b8b6b8d58cb7ff6551a653885ac41e49f08b` creates schema 34 itself. CLI creates synthetic users; HTTP grants Member and verifies a second key works before revoking it. Seed workspace/job/settings rows and capture with [recovery.py](recovery.py). / 固定旧提交自行建库，CLI 创建合成用户，HTTP 授予成员角色并验证第二把 key 先可用再撤销。写入工作区、作业和设置样本后整包备份。 |
| Clone A / 升级副本 | Restore to a new target. Old CLI adds `AfterPoint`. Candidate `serve` must commit schema 35 **and** fail with `AddrInUse` on a reserved port. SQL then writes concurrency/CPU ratio `257/1001`, outside schema 34 constraints. / 新目标恢复后旧版新增用户；候选必须真实迁移后因端口占用退出。再写入超过旧约束的设置，证明迁移生效。 |
| Clone B / 恢复副本 | Restore the same package elsewhere. Compare release, chart, values, key bytes and volume inventory. Start old build with restored settings and keys, no bootstrap. Require `/readyz`, `/api/v1/me` with original member ID, non-admin and same organization/role; revoked key returns 401 and its revocation record exists. / 再次恢复到另一新目标，逐字节比对版本、chart、配置、密钥和卷清单。用恢复材料启动旧版，不重新初始化。核对就绪、成员登录、非管理员身份、组织角色及已撤销 key 的 401 和撤销记录。 |
| Divergence / 写入差异 | B has schema 34, original workspace UUID/short ID/owner/organization, failed job ID and three attempts, settings `7/12`, no `AfterPoint`. A still has schema 35, later user and changed settings. / B 保留原工作区标识和归属、失败作业及尝试次数、旧设置，不含新增用户。A 仍保留新版及后续写入。 |
| Clone C / 正常升级 | Start candidate `serve` on a fresh schema 34 restore without `AfterPoint`. Require schema 35, readiness and the original member checks. Issue one `read_workspace` key as that member and confirm its identity via `/api/v1/me`. / 候选正常启动，从不含 `AfterPoint` 的独立副本迁移到 35。就绪并通过原成员核验后，由成员新建一把只读工作区 key 并核对身份。 |
| Restart C / 重启验证 | Stop and start only the candidate process on the same database. No restore or reseed. Repeat the checks, use the new key to fetch the original workspace, and confirm schema 35 without A's write. / 仅重启候选进程，不还原、不重新造数。重复核验，新 key 须能读取原工作区，仍为 35 且无 A 的写入。 |

On B and both C starts, the original member must read the stopped workspace
through HTTP. Its Home binding must match the synthetic PVC in `volumes.json`.
The member must also recover the exact random UTF-8 value written by the old
build to a readable, encrypted user injection (`GET .../drill/value`). Each
start checks the revoked key's 401 **and** database record, failed job and
original settings. No sensitive-value read permission is needed.

B 和 C 的两次启动均要求原成员通过 HTTP 读取已停止的工作区，并将 Home 绑定与
`volumes.json` 中的合成 PVC 比对。通过用户配置注入的值接口读回旧版加密存储的
随机 UTF-8 样本并逐值比对；使用允许查看的普通配置，无需敏感值读取权限。
每次均核对撤销凭据的 401 和数据库记录、失败作业与原设置。

Evidence is the build records and the **two successful database steps** on the
same run. Checkpoint messages alone are not a pass. This is a pinned historical
build, not a claim about a published release tag. Revisit the pinned revision,
target schema and changed constraints together when the migration changes.

证据以同次运行的构建记录和**两个数据库步骤均成功**为准，单条进度日志不代表通过。
旧版指固定的真实历史构建，不声称对应已发布标签。迁移变化时一起复核基线、目标
schema 和约束差异。

This exercises executable startup and bearer-key login, not container entrypoint,
browser/SSO or Helm rollout. Values and keys are minimal drill inputs, not a
deployable installation. The injection proves decryption for that item only.
The workspace is seeded by SQL; no workspace provisioning, job execution or
volume data recovery is tested. The inventory references no real storage. No
cutover, WAL replay or reconciliation of later writes; see the separate
[operator drill](README.md#restore-and-rehearse).

本演练验证真实程序启动和 API key 登录，不覆盖容器入口、浏览器/SSO、Helm 发布。
配置与密钥是最小演练输入，不能直接部署。解密验证仅覆盖该配置样本。
工作区由 SQL 写入，卷引用均为合成数据，不覆盖工作区创建、作业执行或卷数据恢复。不做切流、WAL 重放
或恢复点后写入合并；另见[运维演练](README.zh-CN.md#恢复与演练)。
