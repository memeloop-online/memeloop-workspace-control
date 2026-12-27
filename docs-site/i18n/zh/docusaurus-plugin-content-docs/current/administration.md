---
id: administration
title: 设置中的管理功能
sidebar_label: 管理功能
sidebar_position: 6
---

# 设置中的管理功能

本页面向为团队搭建 AI 工作区的管理员：定义成员创建工作区所用的模板、
放行模板引用的镜像、分配角色与配额，并查看变更记录。这些功能都在控制台
的 **设置** 中，分为“组织”和“系统”两类。导航方式与个人设置参见[设置指南](./settings.md)。
所有管理操作也可通过 REST API 完成。

## 角色

MWC 有三种角色：

- **系统管理员** —— 完全控制镜像、用户、组织、节点池与平台设置；操作记录使用独立导航入口。
- **组织管理员** —— 管理本组织的成员、配额、锁定注入项与工作区。
- **成员** —— 为自己创建工作区，管理个人凭据。成员不能删除工作区，包括自己的工作区。

**同一组织内的成员共享工作区访问权限。** 邀请成员加入组织，可能让对方访问其他成员
已有的工作区，而不只是某个预览。以下 API 密钥权限也适用于同组织内他人拥有的工作区：

- `read_workspace` —— 列出和查看工作区。
- `change_workspace_state` —— 启动、停止和重启工作区。
- `connect_workspace` —— 连接工作区，管理用户创建的[端口映射](./access.md)。

上述操作仍受模板限制、工作区状态及访问设置约束。只有具备相应权限的工作区所有者、
组织管理员或系统管理员才能终止进程或[缩减存储容量](./storage-shrink.md)。

## 镜像白名单（Image Contract v1）

工作区镜像默认拒绝。系统管理员必须先显式放行镜像，模板才能引用它：

- `GET /api/v1/admin/images` —— 列出已放行镜像。
- `PUT /api/v1/admin/images` —— 放行或更新镜像条目。

可放行平台标准镜像或经过评审的第三方 OCI 镜像。从白名单移除镜像不会停止
运行中的工作区，但会阻止新工作区引用它。

## 模板

模板是用户创建工作区的单元（见[工作区](./workspaces.md)）。管理员可创建、更新和删除模板。没有工作区引用的模板可以直接删除：

- `GET /api/v1/templates` / `POST /api/v1/templates`
- `PUT /api/v1/templates/{template_id}` / `DELETE /api/v1/templates/{template_id}`

## 用户与组织

- 用户：`GET /api/v1/admin/users`、`POST /api/v1/admin/users`、
  `PUT /api/v1/admin/users/{user_id}`。管理员还可在编辑用户表单的 **API 密钥**
  标签页中创建、复制、列出和吊销该用户的 API 密钥。
- 组织：`GET /api/v1/organizations`、`POST /api/v1/organizations`、
  `PUT`/`DELETE /api/v1/organizations/{organization_id}`。
- 成员：`GET /api/v1/organizations/{organization_id}/members`、
  `PUT`/`DELETE .../members/{user_id}`。
- 用量：`GET /api/v1/organizations/{organization_id}/usage-summary`。

列表端点使用游标分页（`limit`、`cursor`、`search`），返回 `items` 与可选的
`next_cursor`。

## 数据库快照

`database export` 写入的是**未加密的 JSON 文件**。请将整个文件作为机密保管，
限制访问，使用加密存储和安全的传输渠道。

- 如果 MWC 保留了 API 密钥原文，`user_api_keys.token` 会以**明文**导出该密钥，
  即使密钥已过期或已吊销。仅存哈希的密钥没有原文可导出。
- 账户信息、OIDC 身份信息、插件配置（`plugin_configurations.value_json`）和
  Webhook 地址（`webhook_subscriptions.url`）也无需解密即可读取。
- 注入值（`injection_items`）、Webhook 签名密钥（`webhook_subscriptions`）和工作区 SSH 私钥
  （`workspace_ssh_identities`）仍以密文保存在各表的 `ciphertext` 字段中。
  请单独保管原有的 `MWC_ENCRYPTION_KEY`，以便迁移后解密这些字段。它不会加密整个快照。

## 配额

配额在两个层级限制资源消耗：

- 组织：`GET`/`PUT /api/v1/organizations/{organization_id}/quota`。
- 用户：`GET`/`PUT /api/v1/admin/users/{user_id}/quota`。

## 运行位置与扩缩容

在 **设置 → 系统 → 运行位置** 管理模板和工作区使用的节点池。位置 ID 创建后不可修改。
必选主机名限制可调度的节点；首选主机名会影响调度，但节点需要有空余资源。这些设置
都不会预留容量。停用一个位置后，已有工作区保留其分配，新建工作区时无法再选它。

![系统设置中的运行位置](/img/screenshots/run-locations-desktop.png)

![位置编辑器中的必选和首选主机名](/img/screenshots/run-location-editor.png)

- `GET`/`PUT`/`DELETE /api/v1/admin/node-pools[/{name}]` —— 管理模板与调度
  约束引用的节点池。
- `GET /api/v1/admin/scaling` —— 容量与扩缩容概览。

## 操作记录与可观测性

- **操作记录**保留控制台独立导航入口，不属于可搜索的设置区块。
- `GET /api/v1/audit` —— 特权操作的操作记录；API 路径保留历史命名。
- `GET /api/v1/events` —— 工作区与平台事件的 SSE 流。
- `GET /livez` / `GET /readyz` —— 两个监听器上的探针端点。
- `GET /metrics` —— 仅内部监听器提供的 Prometheus 指标。

## Webhook

签名出站 Webhook 将平台事件通知外部系统：

- `GET /api/v1/webhooks` / `POST /api/v1/webhooks` —— 列出与创建订阅。

投递带有签名，接收方可验证来源真实性。
