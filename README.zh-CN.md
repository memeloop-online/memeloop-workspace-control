# Memeloop Workspace Control

**[English](README.md)** · **[文档站点](https://memeloop-online.github.io/memeloop-workspace-control/)**

Memeloop Workspace Control（MWC）是一个面向 AI 智能体的开源云工作区。
创建一个工作区，你的编程智能体（比如 Codex CLI）就有了一个 Linux 工作环境：
打开项目、运行命令、按任务需要安装和使用工具。需要自己动手时，随时通过
网页终端或 SSH 连进去；工作区停止后，Home 目录里的文件原样保留，下次启动
还在。

![工作区资源总览](docs-site/static/img/screenshots/workspaces-desktop.png)

## 功能

- **工作区生命周期** —— 从管理员评审过的模板创建工作区，选择节点池或指定
  节点，按需启动、停止、重启和删除。新工作区的 Home、`/tmp` 和构建缓存
  共用一块磁盘，[只需设置一次总容量](docs/workspaces.md)。
- **存储与迁移** —— 跨节点迁移暂停后，修复故障即可继续原任务。切换前也可
  手动回滚；切换后在目标卷上继续，保留新写入的数据。使用独立卷的旧工作区
  还支持离线缩容。参见[存储指南](docs/storage-shrink.md)。
- **环境变量与文件** —— 把工作区需要的 API 密钥、配置文件和 SSH 密钥交给
  它，可按组织、用户或单个工作区设置，管理员可锁定组织级条目。
- **工作区访问** —— 打开网页终端、用 OpenSSH 连接，或通过带鉴权的 HTTPS
  端口映射发布工作区端口，按部署与模板启用。
- **统一设置** —— 个人资料、外观、API 密钥、镜像白名单、模板、成员与配额
  都可以在设置里搜索。操作记录有独立入口。
- **REST API** —— 用脚本创建和管理工作区，支持带权限范围的 API
  密钥、游标分页、SSE 事件、签名 Webhook 和 OpenAPI 契约。
- **WebAssembly 插件** —— 通过版本化 WIT 接口添加创建策略、API 中间件、
  自定义路由和控制台页面。

![设置总览](docs-site/static/img/screenshots/settings-desktop.png)

## 架构

MWC 以单一控制面服务的形式运行，由 SQL 数据库支撑。它调用 Kubernetes
API，基于经过评审的模板和白名单镜像为每个工作区创建隔离环境，挂载持久
Home 卷，并在启动时从加密存储注入凭据与文件。用户流量经 SSH、浏览器
终端或鉴权端口映射代理进入工作区。所有操作都通过 REST API 完成，网页
控制台、带 scope 的 API 密钥以及沙箱化的 WebAssembly 插件均构建于其上。

## 快速开始

[登录、创建工作区并运行你的智能体](docs/quickstart.md)。

### 本地运行

```bash
cargo run -- \
  --installation-id demo \
  --listen-address 127.0.0.1:8080 \
  --database-url 'sqlite://data/control-plane.sqlite?mode=rwc' \
  --instance-id local
```

Kubernetes 部署请使用 `deploy/helm/memeloop-workspace-control` 中的
Helm Chart。加密注入与 Webhook 需要 `MWC_ENCRYPTION_KEY` 和
`MWC_INTERNAL_AUTH_TOKEN`（从 Secret 注入）。详见
[快速开始文档](docs/quickstart.md)。

## 文档

完整的中英双语文档发布于
<https://memeloop-online.github.io/memeloop-workspace-control/>。

- [快速开始](docs/quickstart.md)
- [工作区](docs/workspaces.md) · [环境变量与文件](docs/credentials-and-files.md) · [访问](docs/access.md)
- [设置](docs/settings.md) · [管理](docs/administration.md) · [API](docs/api.md) · [插件开发](docs/plugin-development.md)
- [安全模型](docs/security-model.md) · [常见问题](docs/faq.md)

## 许可证

本项目采用 Apache License 2.0 许可协议，详见 [LICENSE](LICENSE) 和
[NOTICE](NOTICE)。
