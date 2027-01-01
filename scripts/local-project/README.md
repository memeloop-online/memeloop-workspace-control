# Local PV：共享项目配额

仅由管理员在目标节点上执行。需要 Python 3.9+、util-linux、e2fsprogs 和支持
`repquota -P -O csv` 的 quota 工具。挂载点必须是已启用 `prjquota` 的读写
ext4 或 XFS 文件系统根目录，不能是系统 `/` 或子目录。从 `/` 到挂载点的每一级
都必须为 root 所有、非符号链接、组和其他人不可写（含带 sticky bit 的 `/tmp`）。
工具不格式化、挂载、修改文件系统特性或访问 Kubernetes。

**交付前提：所有租户写入进程必须位于非初始用户命名空间。** 在宿主初始
用户命名空间中，即使 UID 1000 不带任何 capability，文件所有者也可能清掉
子目录的 `+P` 或把文件改到项目 0，绕过计费。只保护顶层目录不够。
[Linux VFS](https://github.com/torvalds/linux/blob/v6.12/fs/ioctl.c) 会拒绝非初始
用户命名空间对这两个属性的变更。`--tenant-userns` 是管理员对使用条件的确认，
不是运行时隔离开关。必须在调度/准入侧强制输出中的 `requiredPodSpec`
（`hostUsers: false`），包括辅助、迁移和调试容器，并验证运行时和该卷支持
用户命名空间及 UID/GID 映射。禁止其他宿主身份写入；无法保证时不要交付此卷。

先为该文件系统独占保留一段非零 project ID（含两端），排除其他分配器和
管理员并发改动。首次执行会新建 `.mwc-projects`，绑定文件系统 UUID 和范围。
分配时在挂载点加锁，跳过已有记录或内核报告有用量、软限额或硬限额的 ID。
不会接管已有卷、递归改写数据、回收 ID 或自动修复已交付卷的漂移。

```bash
cd scripts/local-project
args=(--tenant-userns --mount /srv/workspaces --range 20000 29999 \
      --workspace 4975e189-4555-4732-b765-8c57324a9a8a)
sudo python3 -I project.py apply  "${args[@]}" --kib 67108864 --inodes 500000
sudo python3 -I project.py verify "${args[@]}" --kib 67108864 --inodes 500000
# 增长到 96 GiB，保持 inode 限额不变
sudo python3 -I project.py apply  "${args[@]}" --kib 100663296 --inodes 500000
```

成功时 stdout 只有一行 JSON。核对节点和 `filesystemUUID`，在该节点将
`relativePath` 拼到已核验的挂载点下，作为**一个**静态 PV 的 `local.path`；
另行设置节点亲和性和 `Retain`。用 `workspaceUUID`、`projectID`、
`capacityKiB`、`inodeLimit` 对账。不要把上级目录或记录交给租户。
`volume` 根目录规范化为 `root:1000`、模式 `02770`，使 kubelet 的
`fsGroup: 1000`/`OnRootMismatch` 检查根目录后跳过递归；`home` 和 `temporary`
初始归 `1000:1000`，三个目录共用两个硬限额。发布后，两个子目录可保留迁移源的属主和权限；
校验、扩容和回收按文件系统、已登记的目录 inode、项目号和继承标记识别它们。
`.mwc-projects` 和工作区槽位
保持 root 所有且组/其他不可写。`verify` 兼容旧版 `root:root 0755` 与 kubelet
改过的 `root:1000 02775`；显式 `apply` 会幂等规范化为 `root:1000 02770`，
不改变 inode、配额或父目录权限。工作负载应以非特权身份使用这两个 subPath，
不授予更改项目属性或绕过配额的权限。

中断后以相同参数重跑 `apply`；仅在成功后交付卷。`verify` 只读检查记录、
三个目录的身份和继承标志，以及项目计费与限额；不遍历租户文件，也不能发现
交付后其他管理员在别处复用同一个 ID。发生漂移时先检查挂载、记录及
`repquota -Pnv`，不要删除记录重建。配额是上限，不预留物理空间。

## 一条命令预配静态 local PV/PVC

`provision.py` 只由管理员在目标节点上以 root 执行，需要同目录的
`project.py`、`iproute2` 的 `ip`、`kubectl`、可用的 `KUBECONFIG`，以及已挂载的 ext4 或 XFS `prjquota`
文件系统。它在分配前核对文件系统 UUID，分配时记录 namespace UID，
发布 PV 前用 `project.py bind` 锁定 PVC UID。即便删除 PV 和 PVC，也不会
把保留数据自动交给新 PVC。已由旧工具手动创建的目录不自动接管。
节点名须与 Kubernetes Node 的 hostname 标签一致，本机接口地址须匹配
Node 的一个 `InternalIP`，因此也支持
K3s `--node-name` 与宿主 hostname 不同的情况。

```bash
sudo env KUBECONFIG=/etc/rancher/k3s/k3s.yaml \
  PATH=/usr/local/bin:/usr/bin:/bin \
  python3 -I scripts/local-project/provision.py \
  --node mwc-quota-ci --namespace default \
  --mount /srv/workspaces \
  --filesystem-uuid 00000000-0000-0000-0000-000000000000 \
  --range 20000 29999 \
  --workspace 4975e189-4555-4732-b765-8c57324a9a8a \
  --gib 1 --inodes 10000 --tenant-userns
```

工具默认在指定 namespace 中创建名为 `mwc-project-<workspace>` 的 PVC
和集群级 `mwc-project-pv-<workspace>` 的 PV；`--gib` 同时精确设置项目
KiB 配额、PV capacity 和 PVC request（`<gib>Gi`）。PV 使用 `Retain`、
`ReadWriteOnce`、`Filesystem`、`local.path`（项目 `volume` 目录）、
`local.fsType` 使用挂载点的实际类型（`ext4` 或 `xfs`），并以 `kubernetes.io/hostname=<node>` 做节点亲和性。
双向预绑定由 PVC 的 `volumeName` 和 PV 的 `claimRef`（显式
`namespace`、`name`、真实 PVC `uid`）完成。

同一工作区在另一文件系统预配第二套静态卷时，指定目标 `--mount` 和
`--filesystem-uuid`，并加 `--filesystem-suffix`。PVC 和 PV 默认名后都会
追加 `.<目标文件系统 UUID 的 32 位小写 hex>`（无连字符），以点号分隔
两个 DNS 标签。重试时保留该选项，迁移使用输出中的实际名称和 UID。
该选项不能与 `--existing-claim` 同用，也不会在同一文件系统分配第二个项目。

工具只用 `kubectl create` 创建缺失对象，不 patch/apply Kubernetes 资源。
已有 PVC/PV 必须逐项匹配当前参数（含真实 UID、namespace、容量、路径、
`Retain` 和节点亲和性）；任一漂移都会在修改任何资源前拒绝。中断后以相同
参数重跑可为未绑定的 PVC 补建 PV，并等待 PV/PVC 都为 `Bound`。

成功时 stdout 只有一行 JSON，补充源卷 `source_home_uid` 和
`source_temporary_uid` 后供 `move_to.local_project` 使用：

```json
{"claim_name":"mwc-project-<workspace>","claim_uid":"<actual-pvc-uid>","pv_name":"mwc-project-pv-<workspace>","pv_uid":"<actual-pv-uid>","path":"<mount>/.mwc-projects/<workspace>/volume"}
```

`Retain` 不会在删除 PVC/PV 时清理项目目录或配额记录；本工具也不删除或
回收已有资源。仍须在调度/准入侧强制工作负载使用 `hostUsers: false`。

## 绑定已有的 WaitForFirstConsumer Home PVC

这是调度后在选中节点上执行的**一次性命令**，不安装监听器、不创建
StorageClass，也不改变默认存储类。沿用上面的节点、文件系统、ID 范围和
用户命名空间要求。调用方须从可信的工作区和 PVC 事件取得参数，重试时固定
原 PVC UID，不要按名称重新取 UID。权限只需读取 Node、Namespace、StatefulSet、
StorageClass、PVC、PV 及创建 PV，不需要创建、修改或删除 PVC。
同一请求只由调度选中的节点供应。最后一次读取 PVC 与发布 PV 不是原子操作，
发布期间不要并发修改该 PVC 的选中节点。

```bash
sudo env KUBECONFIG="$KUBECONFIG" python3 -I scripts/local-project/provision.py \
  --node mwc-quota-ci --namespace default --installation-id mwc-quota-ci \
  --mount /srv/workspaces --filesystem-uuid "$FS_UUID" --range 20000 29999 \
  --workspace 4975e189-4555-4732-b765-8c57324a9a8b --gib 30 --inodes 500000 \
  --tenant-userns --existing-claim workspace-data-w-b7658c57324a9a8b-0 \
  --claim-uid "$PVC_UID" --storage-class mwc-local-project
```

后三个参数必须同时提供。指定的类须为 `workspace.memeloop.dev/local-project`
供应器、`WaitForFirstConsumer`、`Retain`。待绑定 PVC 须为 `Pending`，调度器的
`volume.kubernetes.io/selected-node` 与 `--node` 一致，模式为 `ReadWriteOnce`
和 `Filesystem`，请求容量与 `--gib` 相符，且 `workspace.memeloop.dev/` 下的
`owner-installation`、`workspace-id`、`storage-role: home` 标签匹配。

`project.py allocate` 在同一把挂载点锁内，将 namespace UID 和 PVC UID 一起
写入首次分配记录，再设置配额与目录继承。发布前重新核对存储类和 PVC；
只创建 `pvc-<PVC UID>`，以 `claimRef.uid` 预绑定，让 Kubernetes 填写
PVC 的 `volumeName`。确认双方 `Bound` 后返回与静态模式相同的 JSON。

中断、超时或并发创建时以原参数重试：未完成的分配继续执行，已完成的只校验，
不会借重试扩容。已有 PV 必须与记录、路径、节点和绑定一致。原 PVC 被替换、
节点改选或身份不符时停止，不把保留目录交给新请求。未发布的分配也不会自动
清理；若原请求已取消，保留记录和配额供管理员核查，不能直接删除记录复用 ID。

## 节点自动供应（可选）

`supply.py` 只处理选中本节点的待绑定 Home PVC。给节点身份授予工作区命名空间内
PVC 的 `get/list/watch` 权限。程序从列表的 `resourceVersion` 开始监听 Home PVC，
收到变更后立即重新扫描并核对归属。无事件时每 15 秒补扫；旧角色缺少 `watch`
权限时仍按原间隔扫描。先按 `mwc-project-supply.service`
中的权限说明准备节点专用凭据及 PV 准入规则，限定卷路径、节点、存储类、命名空间、
绑定身份和 Retain 策略。使用实际挂载 UUID、预留项目 ID 区间和 inode 密度替换示例值。
将三个 Python 脚本置于示例指定的 root 管理目录，配置并启动服务。

`storage-class.example.yaml` 不会改动集群默认类。先验证测试工作区的供应、重试和
额度，再通过 `workspace.sharedStorageClassByNodePool` 仅为已部署供应器的节点池选择
`mwc-local-project`。同池所有可调度节点均须能供应该类。存量卷和停机工作区不自动回收。

## 显式回收一个已删除测试工作区的动态项目卷

`Retain` 不变。只在管理员已确认 MWC 中的测试工作区**已永久删除**、无需恢复时使用。
不要用于停止、迁移、备份、静态卷或未发布 PV 的分配。事先保存工作区 UUID、原 PVC
的 `metadata.uid` 和 PV **自身**的 `metadata.uid`，不要根据同名新对象猜测。
命令不查 MWC 数据库，`--deleted-workspace` 是管理员对删除状态的确认。

在实际节点的宿主机上以 root 运行，须能读取完整的宿主 `/proc`。使用已有管理员
`KUBECONFIG`（读取 Node、Namespace、StorageClass、StatefulSet，列出该命名空间的
Pod 和全局 PVC/PV；执行时还需删除、观察目标 PV）。不要给 `supply.py` 增权。
把 `reclaim.py` 和同版本的 `project.py`、`provision.py` 放在同一个 root 管理目录。
检查到执行结束期间，禁止其他管理员更改相关对象、挂载或访问目录。
宿主机挂载命名空间仍禁止项目盘的整盘别名，以免漏掉其他 PV。其他挂载命名空间
可以挂载整盘（例如监控 Pod 的 `/host/srv/mwc-projects`）。任一命名空间中与目标卷
重叠的子路径 bind，或按设备号和 inode 确认的目标卷进程引用（cwd、root、exe、fd、
内存映射），都会阻止回收。目录树的去重 inode 数与项目计数一致只是交叉检查，不能单独证明
每个 inode 都属于该项目；仍须独占项目号并保持项目继承和写入隔离。

```bash
# 在脚本目录运行，替换为本节点实际配置及之前保存的三个 UID。
args=(--node "$NODE" --namespace "$NAMESPACE" --installation-id "$INSTALLATION_ID"
      --mount "$MOUNT" --filesystem-uuid "$FS_UUID" --range "$FIRST_ID" "$LAST_ID"
      --storage-class mwc-local-project --deleted-workspace "$WORKSPACE_UUID"
      --claim-uid "$PVC_UID" --pv-uid "$PV_UID")
sudo env KUBECONFIG="$KUBECONFIG" python3 -I reclaim.py "${args[@]}"
# 只有核对 checked 结果后才执行；数据删除不可撤销。
sudo env KUBECONFIG="$KUBECONFIG" python3 -I reclaim.py "${args[@]}" --execute
```

首次必须有匹配的 `Released`、`Retain`、`pvc-<PVC UID>`，且原工作区和 PVC 无存活引用。
检查挂载、分配记录、目录身份和配额后，执行模式先将 PV UID 写入 `record.reclaimPV`，
再按 UID 和资源版本删除这个 PV。首次执行和中断续跑都会先复查 PV 已消失且无集群引用，
再检查挂载、采集进程引用，最后重新遍历目录，按当前 inode 比对后才删除该槽位的 `volume`。
确认块和 inode 用量都为零后清除限额。保留 `record` 永久占用原项目号；不要手工删除记录。
中断时排除报错原因，按**相同参数**重试。未写回收标记的记录缺少 PV 时拒绝执行；
已经完成的重复执行仍返回 `reclaimed`。

## Retire a static project after permanent workspace deletion

Use `--static` only for a classless pair created by `provision.py`. Without it,
reclaim expects a dynamic WFFC volume. Never use either mode for a stopped
workspace, a move, or data that may still need recovery.

1. Save the workspace UUID and the original `claim_uid` and `pv_uid` from
   provisioning. Confirm permanent deletion in MWC yourself; the command does
   not query MWC. Wait for the StatefulSet and consumers to disappear. If the
   claim remains, verify its UID and arrange its separately approved deletion.
   Leave the original `pv_name` intact, `Released` and `Retain`, referencing
   the original `claim_name` in the original namespace.
2. Use the same exclusive host access, root-managed scripts and administrator
   kubeconfig as above. Static mode needs no StorageClass lookup. The namespace
   must retain its installation owner and recorded UID. Keep the original
   mount, filesystem UUID, project range and allocation record.

```bash
args=(--static --node "$NODE" --namespace "$NAMESPACE" --installation-id "$INSTALLATION_ID"
      --mount "$MOUNT" --filesystem-uuid "$FS_UUID" --range "$FIRST_ID" "$LAST_ID"
      --deleted-workspace "$WORKSPACE_UUID" --claim-uid "$PVC_UID" --pv-uid "$PV_UID")
# Only if provisioned with --filesystem-suffix, uncomment for checks, execution and retries:
# args+=(--filesystem-suffix)
sudo env KUBECONFIG="$KUBECONFIG" python3 -I reclaim.py "${args[@]}"
# Only after reviewing the checked result and confirming irreversible data loss:
sudo env KUBECONFIG="$KUBECONFIG" python3 -I reclaim.py "${args[@]}" --execute
```

Execution records `reclaimPV`, `reclaimStatic` and, for suffixed names,
`reclaimFilesystemSuffix` before deleting the PV
with UID and resource-version preconditions. If interrupted, resolve the error
and repeat both steps with identical arguments. A missing PV without the
matching marker is not recoverable this way. The shared checks still guard
volume removal and quota clearing. Keep the record permanently; the project
number stays reserved.
