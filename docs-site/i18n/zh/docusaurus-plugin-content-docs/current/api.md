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

## 普通服务成员发布预览

在测试组织 A 使用独立的非管理员 **Member** 服务身份。选择支持 HTTP 映射、
非 SSH 专用且不要求集群访问的模板。部署需已配置发布域名和网关。每轮为工作区
和子域名换一个唯一后缀。以下路径均以 `/api/v1` 为前缀，Bearer 凭据只发给
MWC，JSON 请求使用 `Content-Type: application/json`。创建工作区、创建映射及
每个工作区动作分别使用不同的 `Idempotency-Key`；请求中断时用原键和原请求重试。

1. 签发子密钥前，用有 `read_workspace` 范围的服务身份父密钥调用 `GET /me`，
   在 `memberships` 中找到 A 的 `organization_id`。调用
   `GET /templates?organization_id=ORG_UUID`，按 `name` 在返回数组中找到
   `enabled: true` 的模板，排除 `restricted_ssh: true` 或 `cluster_access: true`
   的条目。复制该行的 `id` 作为 `TEMPLATE_UUID`。找不到时先核对组织和父密钥模板范围。
   用该服务身份自己的密钥管理凭据调用 `POST /me/api-keys`。将下例中的模板 ID
   换成真实 UUID，`0` 换成不晚于父密钥到期时间的未来 Unix 秒数。保存响应中的
   `id` 供撤销，保密存放 `token`。后续成员操作只使用这把子密钥。

   ```json
   {
     "name": "preview-run",
     "scopes": ["read_workspace", "create_workspace", "connect_workspace", "change_workspace_state"],
     "allowed_template_ids": ["TEMPLATE_UUID"],
     "expires_at": 0
   }
   ```

2. 调用 `GET /me` 核对 `system_admin: false`、组织成员角色、权限和模板范围。
   从 `GET /templates?organization_id=ORG_UUID` 选择已启用模板，使用服务身份
   自己的 `user_id` 作为 `owner_id` 调用 `POST /workspaces`：

   ```json
   {"organization_id":"ORG_UUID","owner_id":"USER_UUID","name":"preview-RUN","template_id":"TEMPLATE_UUID"}
   ```

3. 从 `201` 响应保存 `workspace.id`。下文 `W` 表示 `/workspaces/{id}`。
   轮询 `GET W` 至 `workspace.state` 为 `ready`。若启动失败，先查看原因，
   避免重复创建。在带 Python 3 的工作区终端执行以下命令，只发布含本轮唯一标记的
   新临时目录，不要发布 Home。保持终端打开：

   ```sh
   preview_dir=$(mktemp -d) || exit 1
   printf 'Preview %s\n' "${preview_dir##*/}" > "$preview_dir/index.html"
   python3 -m http.server 3000 --bind 0.0.0.0 --directory "$preview_dir"
   ```

   在工作区另开终端运行 `curl --noproxy '*' -fsS http://127.0.0.1:3000/`，
   确认返回本轮标记。若端口已占用，换一个空闲应用端口，同步修改服务、检查和映射。
4. 调用 `POST W/port-mappings`，提交
   `{"internal_port":3000,"display_name":"Preview","subdomain":"preview-RUN"}`。
   从 `201` 响应保存 `id` 和 `https_url`。子域名用唯一 DNS 标签，不加 `p-`；
   MWC 会自动添加，如 `https://p-preview-347.apps.example.test`。使用返回的
   地址，不要用控制面域名自行拼接。轮询 `GET W/port-mappings`，等对应 ID 的
   `status` 从 `provisioning` 变为 `ready`。
5. 下文 `P` 表示 `W/port-mappings/{mapping_id}`。无请求体调用 `POST P/open`，
   在 `expires_at` 前立即让目标浏览器导航到返回的 `bootstrap_url`。一次性票据
   换取当前主机的会话后重定向至 `/`。不要记录、分享或截图该链接、密钥或 Cookie。
   确认稳定地址 `https_url` 能显示本轮标记，刷新后仍可见。无权访问的干净浏览器
   不应看到标记，可能跳转到登录页。
6. 用只属于测试组织 B 的另一身份请求 `GET W`、`GET W/port-mappings`、
   `POST P/open` 和 `DELETE P`，均应返回 `403`。不要把票据交给 B。
   A 的服务密钥列举 B 的工作区也应返回 `403`。
7. 即使中途失败，也只清理本轮记录的资源。A 成员调用 `DELETE P`（`204`），
   确认旧会话无法再访问；此时 W 仍就绪，`POST P/open` 应返回 `404`。
   用 Ctrl+C 停止 HTTP 服务，再调用 `POST W/actions/stop`（`202`），等到 `stopped`。普通成员删除 W 应
   返回 `403`。由另一个有 `delete_workspace` 权限的管理员调用
   `POST W/actions/delete`（`202`）并确认删除完成。最后用原管理凭据调用
   `DELETE /me/api-keys/{key_id}`（`204`），确认子密钥请求 `GET /me` 返回 `401`。

遇到 `403`，核对 `GET /me` 的组织角色、`api_key_scopes`、`allowed_template_ids`
与工作区模板。遇到 `409 subdomain_conflict`，换新后缀和新幂等键。为轮询设置本轮
截止时间；工作区失败或长期未就绪时查看工作区事件，映射未就绪时检查发布域名和网关。
映射 `ready` 只说明路由就绪，遇到 `502` 仍需检查本地标记、监听地址和端口。
票据过期或已用时重新调用 `POST P/open`。失败后仍按第 7 步清理；子密钥过期时请
有权限的操作员收尾。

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
