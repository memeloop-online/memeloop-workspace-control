---
id: intro
title: Documentation
sidebar_label: Overview
sidebar_position: 1
slug: /
---

# Memeloop Workspace Control documentation

Memeloop Workspace Control (MWC) is an open-source cloud workspace for AI
agents. Create a workspace, and your coding agent — Codex CLI or another —
gets its own Linux environment: open a project, run commands, install and use
the tools the job needs. You can open a shell through a browser terminal or
SSH whenever you want to step in, and files in Home stay put when the
workspace is stopped.

MWC builds each workspace on Kubernetes from a reviewed
template and injects the credentials and files you define at start.

Where to start depends on what you want to do:

- **Use workspaces** — sign in, create a workspace, and connect to it: start
  with [Quick start](./quickstart.md), then [Workspaces](./workspaces.md),
  [Environment variables and files](./credentials-and-files.md), and
  [Access: SSH, web terminal, port mappings](./access.md). Manage personal
  MWC API keys in [Settings](./settings.md).
- **Run MWC for a team** — manage images, templates, users, organizations,
  quotas, and node pools: see [Administration](./administration.md).
- **Automate and integrate** — authenticate with scoped API keys and work
  through the REST API: see [API reference](./api.md).
- **Extend MWC** — build WebAssembly policy and UI plugins against the WIT
  interface: see [Plugin development](./plugin-development.md).

Cross-cutting topics:

- [Security model](./security-model.md) — isolation, authentication, and data
  protection guarantees.
- [FAQ](./faq.md) — common operational and usage questions.

The authoritative machine-readable API contract is served by each deployment at
`GET /api/v1/openapi.json`.

## License

Memeloop Workspace Control is available under the
[Apache License 2.0](https://github.com/memeloop-online/memeloop-workspace-control/blob/main/LICENSE).
Attribution details are listed in the repository [NOTICE](https://github.com/memeloop-online/memeloop-workspace-control/blob/main/NOTICE).
