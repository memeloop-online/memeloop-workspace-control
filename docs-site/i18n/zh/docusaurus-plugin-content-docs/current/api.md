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
| 模板 | `GET`/`POST /api/v1/templates`、`PUT`/`DELETE .../{id}`、`PUT .../enabled` |
| 注入 | `GET`/`PUT`/`DELETE /api/v1/injections/{scope}/{scope_id}[/{key}]`、`POST .../batch-delete`、`POST /api/v1/injections/preview` |
| 访问 | `POST .../web-shell-tickets`、`GET`/`POST`/`DELETE .../port-mappings[/{id}]`、`POST .../open` |
| 组织 | `GET`/`POST /api/v1/organizations`、`PUT`/`DELETE .../{id}`、成员、配额、usage-summary |
| 管理 | `GET`/`POST /api/v1/admin/users`、`GET`/`PUT /api/v1/admin/images`、`GET`/`PUT`/`DELETE /api/v1/admin/node-pools[/{name}]`、`GET /api/v1/audit`、`GET /api/v1/admin/scaling` |
| 插件 | `GET /api/v1/plugins`、检查、安装、配置 |
| Webhook | `GET`/`POST /api/v1/webhooks` |
| 事件 | `GET /api/v1/events`（SSE） |
| 系统 | `GET /api/v1/system/info`、`GET /api/v1/openapi.json`、`GET /livez`、`GET /readyz` |

## 事件与 Webhook

- **Server-sent events** —— `GET /api/v1/events` 推送工作区状态变化与平台
  事件，适合实时仪表盘。
- **Webhook** —— 向外部 HTTPS 端点投递，带签名以便接收方验证来源。

## 错误与幂等

错误返回带机器可读 code 与 message 的 JSON 体。在可能发生重试的变更端点
（创建、动作）上保证幂等，网络失败时客户端可安全重试。
