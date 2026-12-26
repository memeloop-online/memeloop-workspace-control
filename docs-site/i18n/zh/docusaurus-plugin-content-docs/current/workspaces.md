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
| `buildkit` | 启用工作区内 BuildKit 守护进程用于镜像构建。 |
| `storage_policy.temporary_storage_gib` | 临时存储容量（GiB）。`0` 表示与 Home 共享单卷；默认是独立的 10 GiB 临时 PVC。 |
| `cluster_access` | 工作区是否获得 Kubernetes API 凭据。 |
| `egress_policy` | 网络出口策略：`unrestricted` 或 `internet_only`。 |
| `runtime_class_name` | 可选的 Kubernetes RuntimeClass（例如沙箱运行时）。 |
| `placement` | `allowed_node_pools` 与 `default_node_pool` 调度约束。 |
| `desktop` | 可选的浏览器桌面端点。 |

通过 `PUT /api/v1/templates/{template_id}` 更新模板。没有工作区引用的模板可以直接删除。

## 存储

单盘创建页会把模板中的两项容量相加。例如，20 GiB 主目录和 10 GiB 临时空间合并为
一块 30 GiB 磁盘。通过 API 创建时，将 `resources.disk_gib` 设为总容量，
`temporary_storage_gib` 设为 `0`。同时省略 `resources` 和 `temporary_storage_gib`
时，API 也会默认将模板中的两项容量合并为单卷。

- **持久 Home** —— 挂载在模板 `workspace_home` 的持久卷。它在停止/启动后
  保留。
- **临时存储** —— 配置临时 StorageClass 后，`temporary_storage_gib` 成为
  独立临时卷的容量请求，供 `TMPDIR`、
  `/tmp`、`/var/tmp`、`/run/lock`、构建产物和跨构建共享的构建缓存使用。
  默认策略申请独立的 10 GiB PVC；设为 `0` 则改为 Home 与临时数据共享
  同一个卷，分别以 `home/` 和 `temporary/` 子目录隔离，共享卷在用量
  汇总和配额中只计量一次。容量由存储类硬性约束。存储类支持扩容时，可在
  工作区存储设置中不重启扩容。缩容会暂停运行中的工作区复制数据，然后
  重新启动。额外容量为零的新工作区不能使用双卷缩容和迁移流程。
  已显式绑定同一源卷的存量工作区支持仅迁移 Home 到项目配额目录。

在标准容器 runtime 上，卷外写入和容器日志占用节点存储。主容器另有独立的
本地 `ephemeral-storage` request（512 MiB）和 limit（2 GiB）；可选的
BuildKit sidecar 有自己的 request（256 MiB）和 limit（1 GiB）。即使 Home
还有空间，超过本地存储上限也可能导致 kubelet 驱逐 Pod。内存超限则可能
导致进程被终止（OOM）。在配置为 `mwc-native` 或
`mwc-runsc` 的节点上，工作区可写层和日志改写到其临时盘，容器固定上限
随之移除。写满该盘的写入只会收到文件系统错误，盘满本身不会驱逐 Pod；
但节点自身压力（例如镜像文件系统写满）仍可能导致 Kubernetes 驱逐。

后续版本计划移除主容器和 BuildKit 的固定 2 GiB/1 GiB `ephemeral-storage`
limit，request 仅用于调度。在该版本发布前，上述上限仍然有效；无论变更
与否，节点磁盘压力都可能驱逐 Pod。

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

## 更新镜像

工作区镜像可通过 `PUT /api/v1/workspaces/{workspace_id}/image` 原地更新，
同样受 Image Contract v1 白名单约束。已停止的工作区会在下次启动时使用新镜像。
就绪的工作区须传入 `restart: true` 和当前 `expected_generation`。系统会重启 Pod，
保留当前挂载的 Home 和临时盘。运行中的进程和 SSH 会话会中断；工作区重新就绪后可使用新镜像。

## 运行时观测

- `GET /api/v1/workspaces/{workspace_id}` —— 权威工作区状态。
- `GET /api/v1/workspaces/{workspace_id}/runtime` —— 实时运行详情、近期事件及最近一次内存调整失败原因。
- `GET /api/v1/workspace-runtimes` —— 可见工作区的运行状态和资源用量。
