# Failed upgrade rehearsal / 失败升级恢复演练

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

| Checkpoint / 检查点 | Required evidence / 通过条件 |
| --- | --- |
| Original / 原始库 | `1f47b8b6b8d58cb7ff6551a653885ac41e49f08b` creates schema 34 itself. CLI creates synthetic users; HTTP grants Member and verifies a second key works before revoking it. Seed workspace/job/settings rows and capture with [recovery.py](recovery.py). / 固定旧提交自行建库，CLI 创建合成用户，HTTP 授予成员角色并验证第二把 key 先可用再撤销。写入工作区、作业和设置样本后整包备份。 |
| Clone A / 升级副本 | Restore to a new target. Old CLI adds `AfterPoint`. Candidate `serve` must commit schema 35 **and** fail with `AddrInUse` on a reserved port. SQL then writes concurrency/CPU ratio `257/1001`, outside schema 34 constraints. / 新目标恢复后旧版新增用户；候选必须真实迁移后因端口占用退出。再写入超过旧约束的设置，证明迁移生效。 |
| Clone B / 恢复副本 | Restore the same package elsewhere. Compare release, chart, values, key bytes and volume inventory. Start old build with restored settings and keys, no bootstrap. Require `/readyz`, `/api/v1/me` with original member ID, non-admin and same organization/role; revoked key returns 401 and its revocation record exists. / 再次恢复到另一新目标，逐字节比对版本、chart、配置、密钥和卷清单。用恢复材料启动旧版，不重新初始化。核对就绪、成员登录、非管理员身份、组织角色及已撤销 key 的 401 和撤销记录。 |
| Divergence / 写入差异 | B has schema 34, original workspace UUID/short ID/owner/organization, failed job ID and three attempts, settings `7/12`, no `AfterPoint`. A still has schema 35, later user and changed settings. / B 保留原工作区标识和归属、失败作业及尝试次数、旧设置，不含新增用户。A 仍保留新版及后续写入。 |

Evidence is the build records and the **two successful database steps** on the
same run. Checkpoint messages alone are not a pass. This is a pinned historical
build, not a claim about a published release tag. Revisit the pinned revision,
target schema and changed constraints together when the migration changes.

证据以同次运行的构建记录和**两个数据库步骤均成功**为准，单条进度日志不代表通过。
旧版指固定的真实历史构建，不声称对应已发布标签。迁移变化时一起复核基线、目标
schema 和约束差异。

This exercises executable startup and bearer-key login, not container entrypoint,
browser/SSO or Helm rollout. Values and keys are minimal drill inputs, not a
deployable installation. Key equality and successful loading do not prove
application ciphertext decryption. SQL witnesses do not exercise workspace
creation, job execution or volume recovery (`volumes.json` is empty). No
cutover, WAL replay or reconciliation of later writes; see the separate
[operator drill](README.md#restore-and-rehearse).

本演练验证真实程序启动和 API key 登录，不覆盖容器入口、浏览器/SSO、Helm 发布。
配置与密钥是最小演练输入，不能直接部署。密钥一致且能加载不证明业务密文可解。
SQL 样本不覆盖工作区创建、作业执行或卷恢复（卷清单为空）。不做切流、WAL 重放
或恢复点后写入合并；另见[运维演练](README.zh-CN.md#恢复与演练)。
