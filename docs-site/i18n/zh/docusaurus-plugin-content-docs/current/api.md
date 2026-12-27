---
id: api
title: API 参考
sidebar_label: API
sidebar_position: 7
---

# API 参考

用工具或脚本调用 REST API，可以创建工作区、管理密钥、模板和组织。
接口位于 `/api/v1`，各实例的 OpenAPI 定义见 `GET /api/v1/openapi.json`。本页说明认证、分页、
事件与错误处理的方式。

## 认证

API 使用者使用个人 API 密钥认证：

```bash
curl "$BASE/api/v1/me" -H "Authorization: Bearer $API_KEY"
```

本人可在 **设置 → 个人 → API 密钥** 中管理密钥。获授权的管理员
可在 **设置 → 组织 → 用户与角色 → 凭据配置** 中管理其他用户的密钥。
对应的本人端点包括 `GET`/`POST /api/v1/me/api-keys`、
`GET /api/v1/me/api-keys/{key_id}/token` 与
`DELETE /api/v1/me/api-keys/{key_id}`。规则：

- 每个密钥至少携带一个细粒度 scope。
- 过期时间是最多 365 天内的 Unix 秒时间戳。
- 本人和获授权的管理员可以再次复制已保存的密钥。个人密钥列表返回元数据；
  管理其他用户的密钥请使用管理员端点。
- 密钥可选地限制到特定模板 ID：`null` 表示不额外限制，`[]` 表示该密钥
  不能使用任何模板创建工作区。

`GET /api/v1/me/api-keys/{key_id}/token` 取回调用者自己当前有效的密钥。调用
此端点需要 `manage_api_keys` 权限；读取工作区使用 `read_workspace` 权限。
成功响应为 `{"token":"..."}`，并带 `Cache-Control: no-store`。请将密钥保存到
密码管理器。密钥不存在、属于其他用户或安装、已吊销或已过期时返回 `404`。
仅保留哈希值的密钥返回 `409 api_key_token_unavailable`，请创建替代密钥，
更新使用方后再吊销旧密钥。认证失败返回 `401`，权限不足返回 `403`。
操作记录以密钥 ID 标识对应条目。

可用 scope：`create_workspace`、`read_workspace`、`connect_workspace`、
`change_workspace_state`、`delete_workspace`、`manage_organization`、
`manage_members`、`manage_locked_injections`、`manage_system`、
`manage_api_keys`。

## 分页

列表端点使用游标分页。请求接受 `limit`、`cursor`、`search`；响应返回
`items` 与可选的 `next_cursor`。游标由服务端生成，客户端按原值回传，
不依赖 offset：

- `GET /api/v1/workspaces?organization_id=<id>`
- `GET /api/v1/organizations`
- `GET /api/v1/admin/users`
- `GET /api/v1/organizations/{id}/members`

## 端点地图

| 领域 | 端点 |
| --- | --- |
| 身份 | `GET /api/v1/me`、`GET`/`PUT /api/v1/me/profile` |
| API 密钥 | `GET`/`POST /api/v1/me/api-keys`、`GET .../api-keys/{key_id}/token`、`DELETE .../api-keys/{key_id}` |
| 工作区 | `GET`/`POST /api/v1/workspaces`、`GET /api/v1/workspaces/{id}`、`POST .../actions/{action}` |
| 模板 | `GET`/`POST /api/v1/templates`、`PUT`/`DELETE .../{id}` |
| 注入 | `GET`/`PUT`/`DELETE /api/v1/injections/{scope}/{scope_id}[/{key}]`、`POST .../batch-delete`、`POST /api/v1/injections/preview` |
| 访问 | `POST .../web-shell-tickets`、`GET`/`POST`/`DELETE .../port-mappings[/{id}]`、`POST .../open` |
| 组织 | `GET`/`POST /api/v1/organizations`、`PUT`/`DELETE .../{id}`、成员、配额、usage-summary |
| 管理 | `GET`/`POST /api/v1/admin/users`、`GET`/`PUT /api/v1/admin/images`、`GET`/`PUT`/`DELETE /api/v1/admin/node-pools[/{name}]`、`GET /api/v1/audit`、`GET /api/v1/admin/scaling` |
| 插件 | `GET /api/v1/plugins`、检查、安装、配置 |
| Webhook | `GET`/`POST /api/v1/webhooks` |
| 事件 | `GET /api/v1/events`（SSE） |
| 系统 | `GET /api/v1/system/info`、`GET /api/v1/openapi.json`、`GET /livez`、`GET /readyz` |

## 创建工作区时的存储容量

新建或替换模板时，省略 `storage_policy` 或其中的 `temporary_storage_gib`，
`spec.resources.disk_gib: 20` 就是总计 20 GiB。显式另填 10 GiB 则只合计一次，
共 30 GiB，合计不能超过单卷上限。已有模板和工作区快照不会迁移。PUT 时，
若 `expected_yaml` 和新 YAML 均未填临时盘且 `disk_gib` 未变，保留原有效总量。
要指定新总量，请修改 `disk_gib`；若沿用相同数字但不再附加临时盘，请显式填写
`temporary_storage_gib: 0`。旧版本冲突仍返回 `409 template_update_conflict`。

调用 `POST /api/v1/workspaces` 时，如果 `resources` 和 `temporary_storage_gib`
两项都未指定（省略或传 `null`），API 与网页一样默认创建单卷。例如，模板中的
20 GiB Home 和 10 GiB 临时空间合并为 30 GiB，响应中的 `workspace.resources.disk_gib`
为 `30`，`workspace.storage_policy.temporary_storage_gib` 为 `0`。Home 和临时文件
共享这 30 GiB，磁盘配额只计一次。

自定义磁盘时，只需把总容量填入 `resources.disk_gib`。例如，填 `27` 就分配一块
27 GiB 的磁盘。旧客户端显式传入的 `temporary_storage_gib` 会加到 `resources.disk_gib`
上；省略 `resources` 时则加到模板的 Home 容量上。传 20 + 10 GiB 仍然只分配一块 30 GiB 的盘。

受模板限制的密钥也默认创建单卷。显式指定布局仍遵循原有授权规则：这类密钥只能请求
与模板总容量相同的共享单卷，且不能改变模板的 CPU、内存和 GPU 配置。

## 组织磁盘用量

`GET /api/v1/organizations/{organization_id}/usage-summary` 的
`coverage.total_workspaces` 包含当前密钥可见的所有未删除工作区，包括已停机的工作区。
已观测用量只统计 `Pending` 或 `Running` 的工作区 Pod 以 `workspace-data` 挂载、
且有用量样本的 Home 卷。Home 和临时目录共用一个卷时只计一次。迁移后保留的旧卷
不会仅凭 Home 标签计入。

例如，17 个工作区中有 16 个测得用量、1 个已停机，`coverage.observed_disk_workspaces`
为 `16`，`coverage.observed_disk_bytes` 为这 16 个工作区的用量之和。
此时 `actual.disk_bytes` 仍为 `null`，`availability.disk` 为 `unknown`。
全部覆盖时，已观测用量与总量相等。

没有样本时，已观测数量为 `0`，已观测字节数为 `null`；实测零用量才返回 `0` 字节。
若无法取得覆盖数量或数量与工作区计数矛盾，两个已观测字段均为 `null`。

## 事件与 Webhook

- **Server-sent events** —— `GET /api/v1/events` 推送工作区状态变化与平台
  事件，适合实时仪表盘。
- **Webhook** —— 向外部 HTTPS 端点投递，带签名以便接收方验证来源。

## 错误与幂等

错误返回带机器可读 code 与 message 的 JSON 体。在可能发生重试的变更端点
（创建、动作）上保证幂等，网络失败时客户端可安全重试。
