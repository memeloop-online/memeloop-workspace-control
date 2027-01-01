---
id: quickstart
title: 快速开始
sidebar_label: 快速开始
sidebar_position: 2
---

# 快速开始

创建一个工作区，打开终端，在项目里运行你的编程智能体。

## 登录控制台

- **未启用 OIDC**：输入 API 密钥，点击 **登录**。
- **已启用 OIDC**：点击 **统一登录**。如果提示身份尚未绑定，选择 **绑定统一登录**，
  用具有该 MWC 账号完整权限的有效 API 密钥确认，再点击 **统一登录**。

![控制台登录方式](/img/screenshots/sign-in.png)

## 创建第一个工作区

1. 打开 **工作区**，选择 **新建工作区**。
2. 在 **工作区模板** 中选一个带有所需工具的模板，填写 **名称**。
3. 选择 **提交创建**，等工作区卡片显示 **就绪**。
4. 打开 **网页终端**，或者点 **添加 SSH 连接**，复制 SSH 命令。
5. 克隆项目，或在终端中进入已有的项目目录，然后运行你的编程智能体。
   如果模板已安装 Codex CLI，可以运行 `codex`。
6. 用完后 **停止** 工作区。Home 中的文件在停止和启动之间保留。

完整生命周期见[工作区](./workspaces.md)，SSH 细节和发布应用端口见
[访问](./access.md)。

## 管理员指南

### 本地运行控制面

**全新本地安装**任选一种方式获取可执行文件。使用 Linux amd64 发布包时，
先核对校验和，再解压，在解压目录执行 `mwc=./bin/memeloop-workspace-control`。
如果从源码构建，请准备 Node.js 24 和 Rust 1.98，在仓库根目录先构建控制台，再构建 Rust 程序：

```bash
(cd web && npm ci && npm run build)
cargo build --locked --bin memeloop-workspace-control
mwc=./target/debug/memeloop-workspace-control
```

用密码管理器生成并保存 API 密钥（例如将 32 个随机字节编码为十六进制）。
在同一 Bash 会话中初始化 SQLite 并创建首位管理员，**只执行一次**。
按提示粘贴密钥，输入不会回显：

```bash
mkdir -p data
export MWC_INSTALLATION_ID=demo
export MWC_DATABASE_URL='sqlite://data/control-plane.sqlite?mode=rwc'
export MWC_LISTEN_ADDRESS=127.0.0.1:8080
read -rs -p '初始管理员 API 密钥：' initial_key
printf '\n'
MWC_ADMIN_TOKEN="$initial_key" "$mwc" admin create-user --display-name Administrator --system-admin
unset initial_key
```

命令行确认创建成功后，在同一目录、同一终端启动服务：

```bash
"$mwc" serve
```

本地示例未启用 OIDC，打开 `http://127.0.0.1:8080/`，用保存的 API 密钥登录。
如果已启用 OIDC，请按上文的统一登录步骤操作，用保存的密钥确认绑定。
密钥默认有效期为 30 天，请在到期前轮换。后续启动请沿用同一安装 ID 和数据库，不要重复创建管理员。

### Kubernetes 安装与升级

按所用版本的 [Helm 指南](https://github.com/memeloop-online/memeloop-workspace-control/blob/main/deploy/helm/memeloop-workspace-control/README.md)
安装，并在部署所用的数据库中初始化首位管理员。升级前先停写、停控制面，配套备份
数据库、密钥和工作区卷。即使服务未就绪，启动过程也可能已迁移数据库，单独回退
Helm 版本不会撤销迁移。若旧版需要恢复到升级前的状态，先核对并处理恢复点之后的
写入，避免丢失，再恢复配套备份。验证登录和数据后再开放写入。

若旧版导出的 JSON 快照已将 `failed` 任务写成 `pending`，导入端无法还原原状态；
请在数据库 schema 版本相同的前提下，用修复版从源库重新导出，再导入新快照。

[单个工作区迁移](./storage-shrink.md)只有在切换前才能手动回滚。切换后应在目标卷
继续恢复，满足迁移条件后再发起回迁。两者都不需要回退控制面版本。

### 启用统一登录

在 Helm Chart 中设置 `oidc.origin`、`oidc.issuer`、`oidc.clientId` 和 `oidc.clientSecretName`。
Secret 中的键默认为 `client-secret`，可用 `oidc.clientSecretKey` 修改。再在身份
提供方的机密客户端中登记回调地址
`<origin>/api/v1/auth/oidc/callback`。

登录时控制台会请求 `mwc-session` 作用域。身份提供方需在签名的 ID 令牌中返回
`mwc_session_expires_at`（会话过期时间，UTC Unix 秒整数）和
`mwc_session_browser_only`（是否仅在浏览器会话内保留 Cookie，布尔值）。
启用统一登录后，API 请求仍可用 API 密钥鉴权，但不能用密钥直接登录控制台。

### 健康检查与 Kubernetes 访问

健康端点：

- `GET /livez` —— 进程存活。
- `GET /readyz` —— 数据库连通性检查。
- `GET /api/v1/system/info` —— 版本与安装元数据。

仅启动本地控制台不能调度工作区。启用 Kubernetes 时，通过密钥管理系统提供
`MWC_ENCRYPTION_KEY`（32 个随机字节的 Base64 编码）和独立的
`MWC_INTERNAL_AUTH_TOKEN`（至少 32 字节），重启时沿用原值。准备可用的
kubeconfig 或服务账户，并在**启动服务前**设置：

```bash
export MWC_KUBERNETES_ENABLED=true
# 先将 images/ttyd-ssh 构建并推送到节点可访问的镜像仓库。
export MWC_TTYD_IMAGE='registry.example.com/mwc/ttyd-ssh:1'
```

Home 与临时数据共享单卷时无需配置临时卷存储类。老双卷部署请保留原有的
`MWC_SCRATCH_STORAGE_CLASS_NAME`。未配置时，MWC 不会用 Home 或集群默认存储类创建独立临时卷。

### 通过 API 创建工作区

全新安装请先到 **设置 → 组织管理 → 创建组织**。另开一个 Bash 终端，用保存的
密钥核对当前身份。下面的函数通过标准输入传递鉴权头：

```bash
BASE='http://127.0.0.1:8080'
read -rs -p 'API 密钥：' api_key
printf '\n'
mwc_api() {
  printf 'Authorization: Bearer %s\n' "$api_key" | curl -H @- "$@"
}
mwc_api "$BASE/api/v1/me"
```

1. **放行镜像。** 工作区镜像默认拒绝（Image Contract v1）。系统管理员必须
   先通过管理控制台或 `PUT /api/v1/admin/images` 明确放行镜像。
2. **创建模板。** 模板描述一类工作区的镜像、资源、存储、网络出口策略与
   调度约束。可在控制台管理，或通过 `POST /api/v1/templates`。
3. **添加凭据。** 在组织、用户或工作区作用域定义环境变量、文件或 SSH
   公钥。见[凭据与文件](./credentials-and-files.md)。
4. **创建工作区。** 从控制台或相应 API 响应中复制组织、所有者和模板 ID，
   然后运行：

   ```bash
   export ORG_ID='<organization-id>'
   export OWNER_ID='<user-id>'
   export TEMPLATE_ID='<template-id>'

   mwc_api -X POST "$BASE/api/v1/workspaces" \
     -H "Idempotency-Key: workspace-$(date +%s)" \
     -H 'Content-Type: application/json' \
     -d "{\"organization_id\":\"$ORG_ID\",\"owner_id\":\"$OWNER_ID\",\"name\":\"my-workspace\",\"template_id\":\"$TEMPLATE_ID\"}"
   unset api_key
   ```

5. **连接。** 工作区就绪后，通过 SSH、浏览器终端连接，或发布应用端口。
   见[访问](./access.md)。

## 下一步

- [工作区](./workspaces.md) —— 生命周期、状态、存储、调度。
- [API 参考](./api.md) —— API 密钥、scope、分页、事件、Webhook。
- [安全模型](./security-model.md) —— 平台提供的保证。
