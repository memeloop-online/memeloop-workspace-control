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

工作区显示 **运行中**，但 SSH 连不上时，在 **工作区** 列表找到对应卡片，点 **诊断**。
这会刷新运行数据，无需登录 SSH。控制器探测的是 SSH 服务能否返回标识。
响应超时、内存占用达到容器上限的 95% 和磁盘告警是独立的排查线索，不能直接确定原因。

1. 在诊断区或内存告警旁点 **查看高占用进程**。每次采样按常驻内存（RSS）列出最多
   5 个进程。核对名称和 PID，注意共享内存可能被重复计算。
2. 确认是自己要停止的任务后，在该行点 **结束进程 → 确认结束**。未保存的工作可能丢失。
   MWC 向该进程发送 `SIGTERM`，随后自动重新采样。**已发送结束请求** 不代表进程已经退出。
3. 采样失败、进程信息过期或发送结果不确定时，点 **重新采样**，核对新列表。
   备用采样仅供查看，可再次点 **查看高占用进程** 获取新样本。

**没有「查看高占用进程」？** 工作区须处于运行中、未启用受限 SSH，管理员已开放采样，且你有
读取和连接权限。可点 **诊断 → 查看事件** 或 **刷新运行数据**。内存告警旁也可能显示 **查看资源设置**。

**没有「结束进程」？** 管理员还需启用 `workspace.processTermination`。只有具备上述权限的工作区
所有者、组织管理员或系统管理员，才能结束符合条件的工作区用户进程。若容器拒绝发送信号，
列表仅供查看。**重启** 需要更改工作区状态的权限，会中断 **所有程序和终端**。

`GET /api/v1/workspaces/{workspace_id}/runtime?processes=true` 在采样成功时返回 `top_processes`。
符合条件的进程行可包含一次性 `termination_token`，有效期为 60 秒。

**管理员配置：** 常规诊断无需 exec 权限。Helm 默认使用 `workspace.processInspectionMode: named`。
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

在标准容器运行时上，卷外写入和容器日志占用节点存储。MWC 为主容器和 BuildKit
保留 `ephemeral-storage` 调度请求，已移除固定上限。调度请求不扣减工作区磁盘
容量。已有 Pod 在替换前仍沿用原配置。

ext4 项目容量或 inode 配额用尽时，向该项目写入会返回 `EDQUOT`。清理工作区内
的文件、腾出空间或 inode 后即可继续写入。节点整体磁盘压力仍可能导致 Kubernetes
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
