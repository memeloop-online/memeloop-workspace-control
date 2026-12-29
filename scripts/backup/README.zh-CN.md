# MWC 离线整包恢复 · #348

[English](README.md) · [Helm 升级约定](../../deploy/helm/memeloop-workspace-control/README.md#upgrade-and-recovery)

每个安装、每个恢复点对应一个加密包。工具不访问 Kubernetes、不启动 MWC、不切流，也不复制卷内容。使用获得授权的隔离 Linux 主机和非 root 账号。需要 Python 3.11+、age CLI，以及 sqlite3 或与源库匹配的 PostgreSQL 服务端和客户端工具（`PATH` 包含 `initdb`、`pg_ctl` 等）。本地 PostgreSQL 演练实例使用 UTF8 和 C locale，不复刻服务器配置。

生成备份包前和写入 `RESTORED` 前，工具分别从备份副本和恢复出的数据库读取 `installation_metadata` 中 `singleton = 1` 的 `installation_id`，与 `release.json` 的 `installationId` 比较。缺失或不匹配即失败。PostgreSQL 备份时用 `pg_restore` 直接读取 dump 中的元数据表。

## 备份

1. 等存储任务结束，暂停写入，停掉全部控制器和后台任务，注意自动扩容。另行冻结工作区写入，完成存储系统的独立备份，确认恢复引用可用。保持冻结直到采集结束。清单中的 UTC 起止时间只框定数据库复制窗口，不是跨系统原子快照或 PITR 时间点。
2. 从同一次部署准备下列五个文件，放在仓库外的私有目录。操作人负责核对版本、密钥和卷的对应关系；工具不查询 Helm、不验证密钥内容或外部快照可用性。

| 文件 | 内容 |
| --- | --- |
| `release.json` | `{"installationId":"drill","version":"<准确构建版本>","imageDigest":"sha256:<摘要>","mode":"sqlite"}`，或模式 `postgresql`。另记 chart 版本、辅助镜像摘要、数据库版本、编码、locale 和快照时间。镜像仓库须保留对应镜像。 |
| `chart.tgz` | 实际安装的 chart 包 |
| `values.yaml` | 生效的 Helm values，包括覆盖项及插件引用 |
| `secrets.yaml` | 从授权密钥库取得原始信封加密密钥、内部令牌及适用的 SSH 主机、OIDC、TLS、数据库 Secret，不能只记名称。外部配置一并保存或保留不可变版本。 |
| `volumes.json` | 工作区 ID、Home/临时卷/插件 PVC、PV、存储类、节点、卷句柄与独立备份 ID、时间的对应表。确实无卷时用 `[]`。 |

3. 将 `TMPDIR` 设为加密存储上已有的私有目录，用于暂存备份明文。未设置、为空或目录不可用时，备份会失败，不会回退到系统临时目录。预留明文文件、tar 和密文空间，保护输出目录，禁用 shell 跟踪。`recipients.txt` 放获批的 age 公钥，私钥与备份分开保管。以下来源二选一：

```bash
umask 077
tool=scripts/backup/recovery.py
export TMPDIR=/secure/tmp
python3 "$tool" backup --inputs /secure/inputs --recipients /secure/recipients.txt \
  --sqlite /var/lib/mwc/control-plane.sqlite --output /secure/point.age
# 或：
python3 "$tool" backup --inputs /secure/inputs --recipients /secure/recipients.txt \
  --pg-service /secure/pg_service.conf --output /secure/point.age
```

SQLite 使用只读 `.backup`，需能访问配套 WAL 和 SHM。PostgreSQL 使用 `pg_dump -Fc` 导出单库。私有连接文件的 `[mwc]` 段提供 host、port、dbname、user、适用的 TLS 配置和 `passfile` 绝对路径（密码文件权限 0600）。工具不会自动打包这两个文件。不要把连接串、密码或密钥内容写进参数或日志；工具隐藏原生命令诊断。

成功后把输出的 SHA-256 存入独立、可信的审批记录，异地保存密文并核对摘要。持有公钥的人都能加密新包；恢复可能执行 SQL，只接受来源可信的备份。失败残包不可用。

## 恢复与演练

在断开线上访问、环境中不带线上凭据的主机，使用获批的私钥文件和记录中的摘要。使用已有、私有、路径短的父目录以容纳 Unix socket；`r1` 必须不存在。恢复时解密文件暂存在该父目录下的私有临时目录，不使用 `TMPDIR`，请为临时副本和恢复结果预留受保护的空间。PostgreSQL 恢复忽略源表空间映射（`--no-tablespaces`）。

```bash
python3 scripts/backup/recovery.py restore --bundle /secure/point.age \
  --sha256 "$APPROVED_SHA256" --identity /secure/identity --target /secure/r1
```

工具核对密文和包内文件摘要，新建私有目录，输出五项输入、`manifest.json` 和数据库。SQLite 对 `control-plane.sqlite` 执行 `integrity_check`。PostgreSQL 保留 `database.dump`，在新建的 `pgdata` 中用 `pg_restore` 单事务恢复到 `mwc` 库，随后停库。不接受目标连接串，不恢复原角色、授权或所有权。检查时用 `pg_ctl -D /secure/r1/pgdata -w start` 启动，`psql -X -h /secure/r1/pgdata -U postgres -d mwc` 连接，最后 `pg_ctl -D /secure/r1/pgdata -w stop`。关闭 TCP，私有目录内本地信任仅供演练。`RESTORED` 记录读出的 schema，不代表应用验收通过。失败或中断后隔离明文残留，检查并停止残留的私有实例，换新路径重试。

| 演练 | 步骤与证据 |
| --- | --- |
| 干净安装 | 在一次性集群用指定 chart 和测试密钥全新安装，仅首次初始化管理员，创建用户、工作区、加密凭据和已知文件。备份后在空白隔离环境恢复。把卷备份克隆到**新存储**，核对绑定，保持安装 ID。替换数据库、路由、身份和集成端点为隔离地址后再启动对应镜像，禁止直接套用归档 Secret 和 values。核对 schema、`/readyz`、登录、凭据可用性（不打印明文）和文件摘要，不再初始化管理员。 |
| 失败升级 | 在另一个隔离副本让候选版本迁移，写入标记并模拟就绪失败。停写并保留失败现场，比对恢复点后的记录、权限撤销和卷变化。在**另一个全新目标**恢复升级前的包，配套旧版本和对应卷克隆。确认标记不存在，重复上述验收。记录版本摘要、恢复窗口、耗时、差异和处理结论，不记录秘密。 |

Helm 回滚不能降级 schema。`database export` 是未加密、要求 schema 匹配的 JSON 逻辑迁移文件，不能替代整包。原生 PostgreSQL dump 也是逻辑备份，不会重放 WAL。恢复点后的新增写入不存在，删除的数据、撤销的权限可能重新出现。任何另行授权的切流前须补齐差异或明确批准损失，重新落实安全变更。工具不自动追写，不操作生产。

## CI

非 root 用户执行 `bash scripts/backup/ci.sh`，需同时具备两种数据库工具、GNU tar、age/age-keygen 及上述依赖。Debian runner 将所选 PostgreSQL 的 bin 目录放到 `PATH` 最前。无需服务容器或线上凭据。合成数据覆盖双库备份和恢复时的安装 ID 错配、错误私钥、篡改、拒绝覆盖、日志敏感标记与恢复点后差异；不覆盖真实 MWC 迁移、Kubernetes、存储系统和浏览器流程。
