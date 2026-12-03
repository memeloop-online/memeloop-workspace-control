---
id: intro
title: 文档
sidebar_label: 概览
sidebar_position: 1
slug: /
---

# Memeloop Workspace Control 文档

Memeloop Workspace Control（MWC）是一个面向 AI 智能体的开源云工作区。
创建一个工作区，你的编程智能体（比如 Codex CLI）就有了自己的 Linux 环境：
打开项目、运行命令、按任务需要安装和使用工具。需要自己动手时，随时通过
浏览器终端或 SSH 连进去；工作区停止后，Home 目录里的文件会保留。

MWC 在 Kubernetes 上按经过评审的模板创建工作区，并在启动时注入你设置的凭据与文件。

从哪里开始，取决于你想做什么：

- **使用工作区** —— 登录、创建并连接工作区：从 [快速开始](./quickstart.md)
  开始，然后阅读 [工作区](./workspaces.md)、[环境变量与文件](./credentials-and-files.md)
  和 [访问：SSH、网页终端、端口映射](./access.md)。个人 MWC API 密钥在
  [设置](./settings.md) 中管理。
- **为团队运维 MWC** —— 管理镜像、模板、用户、组织、配额与节点池：见
  [设置中的管理功能](./administration.md)。
- **自动化与集成** —— 使用带 scope 的 API 密钥认证，通过 REST API 集成：见
  [API 参考](./api.md)。
- **扩展 MWC** —— 基于 WIT 接口构建 WebAssembly 策略与界面插件：见
  [插件开发](./plugin-development.md)。

跨领域主题：

- [安全模型](./security-model.md) —— 隔离、认证与数据保护保证。
- [常见问题](./faq.md) —— 常见的运维与使用问题。

权威的机器可读 API 契约由每个部署在 `GET /api/v1/openapi.json` 提供。
