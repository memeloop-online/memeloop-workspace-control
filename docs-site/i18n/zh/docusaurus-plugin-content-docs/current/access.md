---
id: access
title: 访问：SSH、网页终端、端口映射
sidebar_label: 访问（SSH / 终端 / 端口）
sidebar_position: 5
---

# 访问：SSH、网页终端、端口映射

就绪的工作区可提供 SSH、网页终端和 HTTPS 端口映射。实际显示的入口由所选
模板和部署的访问配置决定。

## SSH

内网部署可通过 `workspace.internalSshHost` 发布每个工作区的 SSH 端口；公网
部署可通过 `images/ssh-jump` 中的标准 OpenSSH 跳板机转发连接。认证使用
调用方自己的密钥对。从工作区页面复制连接信息：公网连接使用跳板机，内网连接
默认使用配置的主机和系统分配的工作区端口。管理员可以用 `workspace.internalSshNodeHosts`
为 Kubernetes 节点配置可直连的内网域名或地址。MWC 按运行中 Pod 的实际节点选择入口；
未配置的节点继续使用共享入口。端口和主机密钥不变。

将 `public.sshHost` 设为跳板机的小写域名或 IPv4 地址。只填 `ssh.example.com`
时由 OpenSSH 选择端口；要指定端口，可在地址后加 `:端口`（1–65535），
例如 `10.50.0.1:2222`。MWC 会将该地址写入 `-J` 和 `ProxyJump`，
工作区的目标端口（`-p` 或 `Port`）不变。

开启 `workspace.internalSshViaJump: true` 后，新旧内网工作区都会使用共享跳板机。
更新桌面端 SSH 配置时，保留原来的 `Host` 和 `HostKeyAlias`，分别核对跳板机和
工作区的主机公钥。管理员可以在迁移期间保留 `workspace.internalSshHost`，
让仍使用旧配置的客户端继续直连。

可用 `ssh_public_key` 类型的注入项向工作区注入额外公钥（见
[凭据与文件](./credentials-and-files.md)）。

### 跳板连接何时可用

跳板机通过 Kubernetes Service 连接工作区。创建、启动或重启工作区时，
Pod 可能已经就绪，Service 却还没发布新地址。MWC 会等到当前 Pod 的
TCP 2222 端点就绪，再将工作区标为就绪。例如，重启前后的 Pod 都叫
`w-example-0`，但 UID 不同，旧 Pod 的端点不会被当成新 Pod 的端点。

升级控制面时一并更新 Helm Chart。它会在工作区所在的命名空间中授予
`endpointslices.discovery.k8s.io` 的 `list` 权限。若集群没有提供此 API
或拒绝访问，MWC 沿用原有的 Pod 就绪检查。端点发布后，各节点更新转发规则
还需要一点时间。

## 网页终端

部署配置了网页终端入口且模板启用此访问方式时，控制台会显示基于 ttyd 的
网页终端：

1. 客户端通过 `POST /api/v1/workspaces/{workspace_id}/web-shell-tickets`
   申请一个短期、一次性票据。
2. 浏览器加载终端页面。打开 WebSocket 连接时，网关调用控制面的内部鉴权端点，
   校验并消费这张票据。

使用 MWC 的 ttyd 镜像时，首次连接才启动 ttyd。每个终端有独立的 SSH 会话，
关闭一个标签页不影响其他会话。最后一条连接关闭后，ttyd 会在短时间内退出。
再次打开终端不需要重启工作区，也不会中断端口映射。

进入工作区的一跳使用双向 TLS；ttyd 服务端构建会校验客户端证书，因此只有
平台代理能到达终端上游。票据快速过期且不可复用。

## 端口映射

部署配置端口映射域名后，可以把工作区内的应用端口发布为带鉴权的 HTTPS
URL：

- `POST /api/v1/workspaces/{workspace_id}/port-mappings` —— 创建映射，
  提交 `internal_port` 与可选的 `display_name`。
- `GET /api/v1/workspaces/{workspace_id}/port-mappings` —— 列出映射状态
  与稳定的 `https_url`。
- `POST /api/v1/workspaces/{workspace_id}/port-mappings/{mapping_id}/open`
  —— 签发一次性浏览器启动地址。
- `DELETE /api/v1/workspaces/{workspace_id}/port-mappings/{mapping_id}` ——
  删除映射并立即使已有票据与会话失效。

工作原理：

- 复制链接或收藏时使用稳定的 `https_url`。将 `MWC_OIDC_ORIGIN`（未启用 SSO 时使用 `MWC_PORT_LOGIN_ORIGIN`）设为
  MWC 控制台的 HTTPS 地址后，在另一浏览器打开链接会前往主站登录并检查访问权限，
  然后返回原端口页面，保留路径和查询参数。网关转发 `Accept` 和 Fetch Metadata
  请求头，用于区分页面访问和 API 请求。
- 每个映射获得独立主机名 `p-<subdomain>.<portMappingDomain>`，由 Higress
  网关路由到工作区前的 ClusterIP Service。映射不使用 NodePort 或 hostPort。
- 一次性启动地址只用于一次浏览器跳转，随后设置
  `__Host-mwc-port-session` cookie（`HttpOnly`、`Secure`、`SameSite=Lax`）。
  后续请求由网关的 external-auth 检查对控制面鉴权。
- 部署需要为 `*.<portMappingDomain>` 准备通配 DNS，并在 Higress
  `credentialConfig` 中集中配置通配证书（含 `fallbackForInvalidSecret`）。
  证书私钥不会复制到工作区 Namespace。
