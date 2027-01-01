---
id: workspaces
title: 工作区
sidebar_label: 工作区
sidebar_position: 3
---

# 工作区

工作区页面汇总实时资源用量、生命周期操作和访问入口。

![工作区列表、运行状态与资源用量](/img/screenshots/workspaces-desktop.png)

窄屏布局保留相同的资源信息和操作能力：

![移动端工作区导航](/img/screenshots/workspaces-mobile.png)

工作区是从经过评审的模板创建的、隔离的按用户分配的 Kubernetes 工作负载。
控制面拥有其完整生命周期：供给、凭据注入、状态转换、协调与拆除。

## 工作区诊断

在 **工作区** 列表的卡片工具栏点 **诊断与修复**，无需登录 SSH 即可刷新运行数据。
**事件日志** 是同一排的独立按钮。展开 **环境详情** 可查看 **工作区短 ID**。

点磁盘告警旁的 **调整容量**，直接打开 **调整存储** 弹窗，只调整容量。
如需清理建议，可按下方步骤交给工作区智能体分析。

工作区显示 **运行中** 但 SSH 连不上时，可查看 SSH 服务是否返回标识。
响应超时、内存占用达到容器上限的 95% 和磁盘告警是不同的排查线索。

1. 在 **诊断与修复** 面板内点 **查看高占用进程**。每次采样按常驻内存（RSS）列出最多
   5 个进程。核对名称和 PID，注意共享内存可能被重复计算。
2. 确认是自己要停止的任务后，在该行点 **结束进程 → 确认结束**。未保存的工作可能丢失。
   MWC 向该进程发送 `SIGTERM`，随后自动重新采样。**已发送结束请求** 不代表进程已经退出。
3. 采样失败、进程信息过期或发送结果不确定时，点 **重新采样**，核对新列表。
   备用采样仅供查看，可再次点 **查看高占用进程** 获取新样本。

**没有「查看高占用进程」？** 工作区须处于运行中、未启用受限 SSH，管理员已开放采样，且你有
读取和连接权限。可在面板内点 **刷新运行数据**，或在卡片工具栏点 **事件日志**。

**没有「结束进程」？** 管理员还需启用 `workspace.processTermination`。只有具备上述权限的工作区
所有者、组织管理员或系统管理员，才能结束符合条件的工作区用户进程。若容器拒绝发送信号，
列表仅供查看。**重启** 需要更改工作区状态的权限，会中断 **所有程序和终端**。

`GET /api/v1/workspaces/{workspace_id}/runtime?processes=true` 在采样成功时返回 `top_processes`。
符合条件的进程行可包含一次性 `termination_token`，有效期为 60 秒。

### 让智能体分析可清理的文件

1. 在 **诊断与修复** 面板展开 **让智能体分析可清理的文件**，点 **复制给智能体**。
   将请求发给已获该工作区授权的智能体，保持面板打开。
2. 将智能体回复的 JSON 粘贴回面板，逐项核对清理对象、原因、预计释放空间和恢复方法。
   `items` 为空表示智能体没有清理建议。
3. 只勾选同意清理的项目，确认生成清单。核对后点 **复制授权清单**，发回同一智能体的原对话。
   处理后点 **刷新运行数据** 查看结果。

MWC 不会自动联系智能体或执行清理。关闭面板、切换到 **事件日志** 或离开列表会丢弃草稿。
**重新生成请求** 会更新数据和提案 ID，旧回复不再匹配。

### 管理员配置

常规诊断无需 exec 权限。Helm 默认使用 `workspace.processInspectionMode: named`。
在 `named` 模式下，`workspace.processInspectionPods` 为空时不开启采样；填入精确 Pod 名即授予控制器对
**该 Pod 内所有容器** 的 exec 权限。如需自动覆盖，请按[急救模式运维说明](https://github.com/memeloop-online/memeloop-workspace-control/blob/main/deploy/guarded-rescue/README.md)
独立保护并验证准入策略及其绑定，再授予整个命名空间的 exec 权限并启用 `guarded`。

## 生命周期

工作区支持四种动作，可在控制台操作，或通过
`POST /api/v1/workspaces/{workspace_id}/actions/{action}`：

- `start` —— 供给工作区工作负载并注入解析后的凭据。
- `stop` —— 停止工作负载，保留持久数据。
- `restart` —— 先停止再启动。
- `delete` —— 移除工作负载及其临时资源。

工作区状态变化通过 SSE 端点 `GET /api/v1/events` 实时推送给客户端。

## 模板

模板定义一类工作区。`spec` 的关键字段：

| 字段 | 作用 |
| --- | --- |
| `image` | OCI 镜像引用；必须在白名单内（Image Contract v1）。 |
| `access_mode` | 用户访问工作区的方式。 |
| `resources` / `pod_requests` | CPU、内存、GPU 与磁盘配额。 |
| `workspace_user` / `workspace_home` | 容器内用户与 Home 路径。 |
| `prepull_image` | 系统管理员可开启。提前下载模板镜像和更新，范围由模板允许的节点池决定。 |
| `buildkit` | 启用工作区内 BuildKit 守护进程用于镜像构建。 |
| `storage_policy.temporary_storage_gib` | 旧模板的附加容量，创建时计入总容量。新模板填 `0`，总容量填在 `resources.disk_gib`。 |
| `cluster_access` | 工作区是否获得 Kubernetes API 凭据。 |
| `egress_policy` | 网络出口策略：`unrestricted` 或 `internet_only`。 |
| `runtime_class_name` | 可选的 Kubernetes RuntimeClass（例如沙箱运行时）。 |
| `placement` | `allowed_node_pools` 与 `default_node_pool` 调度约束。 |
| `desktop` | 可选的浏览器桌面端点。 |

通过 `PUT /api/v1/templates/{template_id}` 更新模板。没有工作区引用的模板可以直接删除。

系统管理员可在模板编辑页开启**预拉取镜像**。MWC 提前下载工作区和网页终端镜像，
启用镜像构建时还会下载 BuildKit。默认只覆盖可自动调度的节点。如果某个允许的池
通过主机名或主机列表只指定了手选节点，这些节点也会下载镜像。两种条件同时设置时取交集。

例如，通用池包含自动节点 A 和手选节点 B，只有 A 预拉取。给模板再选一个仅包含 B 的专用池，
B 也会预拉取。创建工作区时仍需手动选择 B。

升级后，已经开启预拉取的模板会自动采用新范围。更新镜像时，请把模板里的镜像标签或摘要
换成新值。仅覆盖仓库里的同名标签不会触发预拉取。MWC 随模板和节点池变更清理过期任务，
保留其他模板仍在使用的镜像预拉取任务。

在工作区设置中切换 **构建服务 → 镜像构建**。工作区运行时保存，下次停止再启动时生效，
当前 SSH 会话和构建会继续运行。改回当前值并保存即可取消预约。已停止的工作区可直接修改。
只通过 CI 构建镜像时，可以关闭工作区内的 BuildKit。受限 SSH 工作区不支持 BuildKit。

调用 `PUT /api/v1/workspaces/{workspace_id}/settings` 时，运行中用 `buildkit_on_start`
预约变更，已停止时用 `buildkit` 直接修改。工作区响应中的 `buildkit` 表示当前值，
`buildkit_on_start` 表示待生效的值。仅修改其他设置时，省略这两个字段即可。

## 存储

新建工作区只分配一块磁盘。主目录、`/tmp` 和构建缓存共享容量，用量和配额都只算一次。
停止再启动后主目录仍然保留。存储类支持扩容时，可以在工作区的存储设置中在线扩容。

调用 `POST /api/v1/workspaces` 时，把总容量填在 `resources.disk_gib` 即可。
沿用模板默认值时，旧模板中的 20 GiB 主目录和 10 GiB 临时空间会合成一块 30 GiB 磁盘。
旧客户端明确传入的 `temporary_storage_gib` 会加到同一块磁盘。已有工作区在
[迁移](storage-shrink.md)前保持原有布局。

### 运行中扩容主目录

工作区处于 `ready` 状态时，工作区所有者、所属组织管理员或系统管理员可以原地扩容
主目录。填写扩容后的**总容量**（整数 GiB），例如从 30 GiB 扩到 45 GiB，填 `45`，
不是 `15`。

MWC 仅接受启用 `allowVolumeExpansion: true` 且 CSI 驱动为 TopoLVM（`topolvm.io`）
或 Longhorn（`driver.longhorn.io`）的存储类。其他驱动的请求会在入队前返回
`422 workspace_storage_growth_unavailable`。允许扩容不代表支持在线扩容，挂载的文件系统
也须支持在线扩容。MWC 不会重启工作区来重新挂载卷，因此如果扩容需要重新挂载，
任务可能一直等待 PVC 的 `FileSystemResizePending` 状态解除。

任务入队时，MWC 按新总容量预扣工作区所有者和所属组织已配置的配额。模板容量是
创建时的默认值，不是扩容上限。配额不足时，调低目标容量或申请增加配额。
扩容完成后，工作区才会显示新容量。

调用 `POST /api/v1/workspaces/{workspace_id}/storage-growth` 时，携带 `Idempotency-Key`，
请求体示例为 `{"volume":"home","capacity_gib":45,"expected_generation":3}`，
其中版本号使用工作区当前的 `generation`。`202` 表示已排队，通过同一路径的 `GET`
查询最近一次任务。提交需要 `change_workspace_state`，查询需要 `read_workspace`，
密钥还须允许访问该工作区的模板。
系统管理员也可使用无模板限制的 `manage_system` 密钥提交和查询主目录或旧版独立临时卷的
扩容任务。对其他有权查询主目录的用户，如果没有任务或最近一次任务属于独立临时卷，
接口返回 `null`。

### 工作区写满后会发生什么

以 30 GiB 工作区为例，容量限制由具体的存储后端执行：

| 存储后端 | 限制范围 | 写满后的表现 |
| --- | --- | --- |
| 本地 ext4 项目卷 | 共享文件系统内启用项目配额的目录树 | 容量或 inode 配额用尽时返回 `EDQUOT` |
| TopoLVM 或 Longhorn 文件系统卷 | 工作区独享的块卷文件系统 | 文件系统空间或 inode 用尽时通常返回 `ENOSPC` |

清理工作区内的文件即可释放空间。这两种写入错误本身都不会要求 Kubernetes 驱逐 Pod。
如果先耗尽的是底层磁盘或 LVM 精简池，同一存储上的其他工作区也可能受到影响。

本地存储可以按节点池或“节点池/指定节点”选择存储类。例如，只配置 `development/chenhouse`
时，选择 `development` 自动调度的工作区即使最终落在 `chenhouse`，也不会匹配这一项。
已有卷保留原存储类。选择 Longhorn 时使用单独的节点池映射。

### 节点存储

在标准容器运行时上，卷外写入和容器日志占用节点存储。MWC 为主容器和 BuildKit
保留 `ephemeral-storage` 调度请求，已移除固定上限。调度请求不扣减工作区磁盘
容量。已有 Pod 在替换前仍沿用原配置。

节点整体磁盘压力仍可能导致 Kubernetes
驱逐 Pod；内存超限可能导致进程被终止（OOM）。

## 调度与节点池

模板决定哪些节点池可用。在 **新建工作区 → 运行位置** 中，保留 **自动（模板默认）**
即可使用模板的默认节点池。可以按池名或节点名搜索，展开节点池查看成员。选择整个池
时由 Kubernetes 调度节点，也可以选择一台具体节点。创建工作区时，标记为
**仅手动选择** 的节点必须直接选中。

`GET /api/v1/node-pools` 列出已启用的节点池、能否按整个池选择，以及可单独选择的
节点。调用创建 API 时，省略 `node_pool` 即使用模板默认值；指定具体节点时，同时
发送 `node_pool` 和 `node_name`。工作区记录中的 `node_name` 是请求的主机名，
实际运行节点以运行时接口为准。

管理员可以在已停止的工作区中选择 **更改工作区位置**，或调用
`PUT /api/v1/workspaces/{workspace_id}/placement`。如果 Home 或保留的临时卷绑定到
某个节点，新位置必须包含该节点。更改运行位置不会移动存储。

工作区处于 `ready` 时，系统管理员可用同一接口换池。带上 `Idempotency-Key`
请求头，请求体例如 `{"node_pool":"unified","expected_generation":4}`。
省略 `node_name` 会保留自动选点或原有的指定节点。目标池必须已启用、在当前模板
允许范围内，并且与实际运行节点及其标签匹配。MWC 需要能读取 Pod 和 Node。
换池会增加工作区版本号，不会重建 Pod 或修改 PVC；下次 MWC 重新部署工作负载时
使用新池。收到 409 时，请等进行中的变更完成，刷新版本后重试。要改选节点，请先停机。

## 申请 GPU

选择包含所需软件的普通模板，选定节点池并填写 GPU 数量（例如 `1`）。
如果池内有多种 GPU，需要指定设备时可手选**主机名**。
已有工作区需先停机，编辑参数后再启动。申请设备不会更换镜像，
也不会自动安装驱动或应用依赖。

调用 `POST /api/v1/workspaces` 时传入 `node_pool`，`node_name` 可选。省略
`resources` 可沿用模板的 GPU 数量；自定义时提交完整的 `resources` 对象，
包括 `cpu_millis`、`memory_mib`、`disk_gib` 和 `gpu_count`。受模板限制的
密钥不能改变模板的 GPU 数量。

GPU 数量大于零时，MWC 优先用手选主机名查询 Helm `workspace.gpuByNode`；
未手选时，使用节点池选择器指定的 `kubernetes.io/hostname`。两者都没有时，
如果节点池硬性限定了主机列表，排除仅可手选的节点后仍有主机，且它们的设备资源名
和可选运行时配置完全一致，MWC 就使用这份配置。仅有主机偏好、配置不一致或缺失时，
沿用 `nvidia.com/gpu`，不覆盖运行时。模板明确指定的 `runtime_class_name` 优先。
GPU 数量为零时忽略映射。

## 更新镜像

工作区镜像可通过 `PUT /api/v1/workspaces/{workspace_id}/image` 原地更新，
同样受 Image Contract v1 白名单约束。已停止的工作区会在下次启动时使用新镜像。
就绪的工作区须传入 `restart: true` 和当前 `expected_generation`。系统会重启 Pod，
保留当前挂载的 Home 和临时盘。运行中的进程和 SSH 会话会中断；工作区重新就绪后可使用新镜像。

## 运行时观测

- `GET /api/v1/workspaces/{workspace_id}` —— 权威工作区状态。
- `GET /api/v1/workspaces/{workspace_id}/runtime` —— 实时运行详情、近期事件及最近一次内存调整失败原因。
- `GET /api/v1/workspace-runtimes` —— 可见工作区的运行状态和资源用量。
