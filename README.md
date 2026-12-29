# Memeloop Workspace Control

**[简体中文](README.zh-CN.md)** · **[Documentation](https://memeloop-online.github.io/memeloop-workspace-control/)**

Memeloop Workspace Control (MWC) is an open-source cloud workspace for AI
agents. When you create a workspace, your coding agent — Codex CLI or
another — gets a Linux environment to work in: open a project, run commands,
install and use the tools the job needs. You can open a shell from a browser
terminal or over SSH whenever you want to step in, and everything in Home is
still there when you start the workspace again after a stop.

![Workspace resource overview](docs-site/static/img/screenshots/workspaces-desktop.png)

## Capabilities

- **Workspace lifecycle** — create a workspace from a reviewed template,
  choose a node pool or a specific node, and start, stop, restart or delete it.
  New workspaces share one disk across Home, `/tmp` and build caches.
  [Set the total capacity once](docs/workspaces.md).
- **Storage and migration** — resume a paused node move after fixing the
  cause, or choose manual rollback before cutover. After cutover, continue
  on the destination to preserve new writes. Older workspaces with separate
  volumes also support offline shrink. See [the storage guide](docs/storage-shrink.md).
- **Environment variables and files** — hand workspaces the API keys, config
  files, and SSH keys they need, scoped to an organization, a user, or one
  workspace. Administrators can lock organization-wide items.
- **Workspace access** — open a web terminal, connect over OpenSSH, or publish
  workspace ports through authenticated HTTPS mappings, enabled per deployment
  and template.
- **Unified Settings** — profile, appearance, API keys, image allowlist,
  templates, members, and quotas in one searchable tree, filtered to what you
  have permission to see. Operation records have a separate navigation entry.
- **REST API** — create and manage workspaces from scripts, with scoped API keys,
  cursor pagination, SSE events, signed webhooks, and an OpenAPI contract.
- **WebAssembly plugins** — add creation policies, API middleware, custom
  routes, and console surfaces through a versioned WIT interface.

![Settings overview](docs-site/static/img/screenshots/settings-desktop.png)

## Architecture

MWC runs as a single control-plane service backed by a SQL database. It drives
the Kubernetes API to provision an isolated environment per workspace from a
reviewed template and an allowlisted image, mounting a persistent home volume
and injecting credentials and files from encrypted storage at startup. User
traffic reaches workspaces over SSH, a browser terminal, or authenticated
port-mapping proxies. Every operation flows through the REST API, which the
web console, scoped API keys, and sandboxed WebAssembly plugins all build on.

## Quick start

[Sign in, create a workspace, and run your agent](docs/quickstart.md).
With OIDC enabled, use single sign-on for the console. API keys still
authenticate API requests and can confirm account linking, but cannot
sign you into the console directly.

- **Local console:** [Use a release binary or build from source, initialize
  SQLite and sign in as the first administrator](docs/quickstart.md#run-the-control-plane-locally).
  Provisioning workspaces also requires Kubernetes.
- **Kubernetes:** [Install the Helm chart and create the first administrator](deploy/helm/memeloop-workspace-control/README.md#install).
  For an existing installation, [prepare a recovery point before upgrading](deploy/helm/memeloop-workspace-control/README.md#upgrade-and-recovery).
  Rolling back the chart does not undo database migrations.

## Documentation

Full bilingual documentation is published at
<https://memeloop-online.github.io/memeloop-workspace-control/>.

- [Quick start](docs/quickstart.md)
- [Workspaces](docs/workspaces.md) · [Environment variables and files](docs/credentials-and-files.md) · [Access](docs/access.md)
- [Settings](docs/settings.md) · [Administration](docs/administration.md) · [API](docs/api.md) · [Plugin development](docs/plugin-development.md)
- [Security model](docs/security-model.md) · [FAQ](docs/faq.md)

## License

This project is licensed under the Apache License, Version 2.0. See [LICENSE](LICENSE)
and [NOTICE](NOTICE).
