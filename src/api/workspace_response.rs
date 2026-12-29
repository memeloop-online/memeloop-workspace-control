use axum::{http::StatusCode, response::Response};

use crate::{
    injections::{
        InjectionSelection, ResolvedInjectionSummary, filter_injection_refs, resolve_injections,
        select_injections,
    },
    workspace_runtime::WorkspaceRuntimeNames,
    workspaces::{Workspace, WorkspaceState},
};

use super::{
    ApiError, AppState,
    idempotency::json_response,
    workspaces::{
        SshPortStrategy, WorkspaceAppSshConnection, WorkspaceDesktopConnection, WorkspaceResponse,
        WorkspaceSshConnection,
    },
};

pub(super) async fn complete_workspace_response(
    state: &AppState,
    scope: &str,
    key: &str,
    request_hash: &str,
    status: StatusCode,
    workspace: Workspace,
    expose_connection: bool,
) -> Result<Response, ApiError> {
    let response_json =
        serde_json::to_string(&workspace_response(state, workspace, expose_connection).await?)
            .map_err(|_| ApiError::BadRequest("response serialization failed"))?;
    state
        .database
        .finish_idempotency(scope, key, request_hash, status.as_u16(), &response_json)
        .await?;
    json_response(status, response_json)
}

pub(super) async fn workspace_response(
    state: &AppState,
    workspace: Workspace,
    expose_connection: bool,
) -> Result<WorkspaceResponse, ApiError> {
    let runtime_names = WorkspaceRuntimeNames::for_workspace(
        &state.config.installation_id,
        &workspace.runtime,
        &workspace.short_id,
    )
    .map_err(|_| ApiError::BadRequest("workspace runtime identity is invalid"))?;
    let connectable = expose_connection && workspace.state == WorkspaceState::Ready;
    let via_jump = state.config.ssh_via_jump(workspace.template.access_mode);
    let (endpoint, desktop) = tokio::join!(
        ssh_endpoint(state, &workspace, &runtime_names, connectable, via_jump),
        desktop_connection(state, &workspace, connectable),
    );
    let endpoint = endpoint?;
    let web_shell_url = (connectable && !workspace.template.restricted_ssh)
        .then(|| {
            state
                .config
                .web_shell_public_origin
                .as_ref()
                .map(|origin| format!("{origin}{}", runtime_names.web_shell_path()))
        })
        .flatten();
    let injection_sources = injection_sources(state, &workspace).await?;
    let (ssh_connection, workspace_host_key) = if connectable {
        let alias = crate::ssh_connection::alias(&workspace.name, &workspace.short_id);
        let mut key = state
            .database
            .workspace_ssh_public_identity(workspace.id)
            .await?;
        if let Some(key) = key.as_mut() {
            key.public_key =
                crate::ssh_connection::public_key_with_comment(&key.public_key, &alias)
                    .ok_or(ApiError::BadRequest("workspace host key is invalid"))?;
        }
        let connection = build_ssh_connection(
            &workspace,
            endpoint.as_ref(),
            via_jump,
            state.config.ssh_public_host.as_deref(),
            alias,
            key.as_ref(),
        );
        (connection, key)
    } else {
        (None, None)
    };
    let ssh_command = ssh_connection
        .as_ref()
        .map(|connection| connection.command.clone());
    let ssh_config = ssh_connection
        .as_ref()
        .map(|connection| connection.config.clone());
    let jump_host_key = (connectable && via_jump)
        .then(|| state.jump_host_public_key.clone())
        .flatten();
    let desktop = desktop?;
    Ok(WorkspaceResponse {
        workspace,
        namespace: runtime_names.namespace,
        live_memory_resize_supported: state.workspace_live_memory_resize_supported(),
        ssh_connection,
        ssh_host: endpoint.as_ref().map(|(host, _)| host.clone()),
        ssh_port: endpoint.map(|(_, port)| port),
        ssh_command,
        ssh_config,
        web_shell_url,
        injection_sources,
        workspace_host_key,
        jump_host_key,
        desktop,
        storage_move: None,
    })
}

async fn desktop_connection(
    state: &AppState,
    workspace: &Workspace,
    connectable: bool,
) -> Result<Option<WorkspaceDesktopConnection>, ApiError> {
    let Some(endpoint) = workspace.template.desktop.as_ref() else {
        return Ok(None);
    };
    let mappings = state.database.list_port_mappings(workspace.id).await?;
    let Some(mapping) = mappings
        .iter()
        .find(|mapping| mapping.internal_port == endpoint.internal_port)
    else {
        return Ok(None);
    };
    let status = if workspace_desktop_is_connectable(workspace.state) {
        super::port_mappings::mapping_status(state, workspace, mapping).await
    } else {
        workspace.state.as_str()
    };
    Ok(Some(WorkspaceDesktopConnection {
        mapping_id: mapping.id,
        display_name: mapping
            .display_name
            .clone()
            .unwrap_or_else(|| "Browser desktop".to_owned()),
        status,
        https_url: if desktop_mapping_is_connectable(connectable, status) {
            Some(super::port_mappings::mapping_https_url(state, mapping)?)
        } else {
            None
        },
    }))
}

fn desktop_mapping_is_connectable(workspace_connectable: bool, mapping_status: &str) -> bool {
    workspace_connectable && mapping_status == "ready"
}

fn workspace_desktop_is_connectable(state: WorkspaceState) -> bool {
    state == WorkspaceState::Ready
}

async fn ssh_endpoint(
    state: &AppState,
    workspace: &Workspace,
    runtime_names: &WorkspaceRuntimeNames,
    connectable: bool,
    via_jump: bool,
) -> Result<Option<(String, u16)>, ApiError> {
    if !connectable {
        return Ok(None);
    }
    let (false, Some(host)) = (via_jump, state.config.internal_ssh_host.as_ref()) else {
        return Ok(Some(super::ssh::cluster_ssh_endpoint(runtime_names)));
    };
    let client = state
        .kubernetes_client
        .clone()
        .ok_or(ApiError::KubernetesUnavailable)?;
    let entry =
        crate::kubernetes::workspace_ssh_entry(client, &state.config.installation_id, workspace)
            .await
            .map_err(ApiError::Kubernetes)?;
    Ok(entry.map(|(port, pinned)| {
        let selected = state
            .ssh_node_hosts
            .as_ref()
            .map_or(host.as_str(), |routes| {
                internal_ssh_entry_host(host, &routes.hosts, pinned, || {
                    routes.observations.ready_workspace_node(workspace.id)
                })
            });
        (selected.to_owned(), port)
    }))
}

fn internal_ssh_entry_host<'a>(
    default: &'a str,
    hosts: &'a std::collections::BTreeMap<String, String>,
    pinned: Option<String>,
    current: impl FnOnce() -> Option<String>,
) -> &'a str {
    // An unmapped source used the default entry, even if the destination has a route.
    pinned
        .or_else(current)
        .and_then(|node| hosts.get(&node))
        .map(String::as_str)
        .unwrap_or(default)
}

fn build_ssh_connection(
    workspace: &Workspace,
    endpoint: Option<&(String, u16)>,
    via_jump: bool,
    jump_address: Option<&str>,
    alias: String,
    host_key: Option<&crate::storage::WorkspaceSshPublicIdentity>,
) -> Option<WorkspaceSshConnection> {
    let (host, port) = endpoint?;
    let user = workspace.template.workspace_user.as_str();
    let (command, config) = if via_jump {
        let address = jump_address?;
        let short = workspace.short_id.as_str();
        let jump_login = format!("access+{short}@{address}");
        (
            format!("ssh -o HostKeyAlias={alias} -J {jump_login} -p {port} {user}@{host}"),
            format!(
                "Host {alias}\n  HostName {host}\n  Port {port}\n  User {user}\n  ProxyJump {jump_login}\n  HostKeyAlias {alias}\n"
            ),
        )
    } else {
        (
            format!("ssh -o HostKeyAlias={alias} -p {port} {user}@{host}"),
            format!(
                "Host {alias}\n  HostName {host}\n  Port {port}\n  User {user}\n  HostKeyAlias {alias}\n"
            ),
        )
    };
    Some(WorkspaceSshConnection {
        display_name: workspace.name.clone(),
        alias: alias.clone(),
        host_key_alias: alias.clone(),
        known_hosts_entry: host_key.map(|key| format!("{alias} {}", key.public_key)),
        hostname: host.clone(),
        port: *port,
        user: user.to_owned(),
        command,
        config,
        app: WorkspaceAppSshConnection {
            display_name: workspace.name.clone(),
            hostname: alias,
            ssh_port: None,
            port_strategy: SshPortStrategy::SshConfig,
        },
    })
}

async fn injection_sources(
    state: &AppState,
    workspace: &Workspace,
) -> Result<Vec<ResolvedInjectionSummary>, ApiError> {
    let Some(cipher) = state.cipher.as_ref() else {
        return Ok(Vec::new());
    };
    let [organization, user, workspace_items] = state
        .database
        .load_workspace_injection_scopes(
            cipher,
            workspace.organization_id,
            workspace.owner_id,
            Some(workspace.id),
        )
        .await?;
    let selection = InjectionSelection {
        workspace_id: Some(workspace.id),
        organization_id: workspace.organization_id,
        owner_id: workspace.owner_id,
        template_id: workspace.template_id,
        image: &workspace.template.image,
        access_mode: workspace.template.access_mode,
    };
    let refs = state
        .database
        .workspace_injection_refs(workspace.id)
        .await?;
    Ok(resolve_injections(
        &filter_injection_refs(
            &select_injections(&organization, selection),
            refs.organization.as_deref(),
            true,
        ),
        &filter_injection_refs(
            &select_injections(&user, selection),
            refs.user.as_deref(),
            false,
        ),
        &select_injections(&workspace_items, selection),
    )?
    .into_iter()
    .map(|item| item.summary())
    .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspaces::AccessMode;

    fn ssh_workspace(access_mode: AccessMode) -> Workspace {
        use crate::{
            quota::Resources, templates::WorkspaceTemplateSpec,
            workspace_runtime::WorkspaceRuntimeIdentity,
        };
        use uuid::Uuid;

        Workspace {
            id: Uuid::now_v7(),
            short_id: "8000000000000001".into(),
            organization_id: Uuid::now_v7(),
            owner_id: Uuid::now_v7(),
            name: "dev".into(),
            template_id: None,
            home_volume_binding: None,
            scratch_volume_binding: None,
            node_pool: "default".into(),
            node_name: None,
            runtime: WorkspaceRuntimeIdentity,
            template: WorkspaceTemplateSpec::standard(
                "example/workspace:1",
                access_mode,
                Resources {
                    cpu_millis: 1000,
                    memory_mib: 1024,
                    gpu_count: 0,
                    disk_gib: 10,
                },
            ),
            state: WorkspaceState::Ready,
            generation: 1,
            created_at: 1,
            updated_at: 1,
        }
    }

    #[test]
    fn public_ssh_uses_the_jump_port_only_in_jump_arguments() {
        let ws = ssh_workspace(AccessMode::Public);
        let endpoint = ("dev.svc.cluster.local".to_owned(), 2222);
        let connection =
            |jump| build_ssh_connection(&ws, Some(&endpoint), true, jump, "dev".into(), None);
        assert!(connection(None).is_none());
        for address in ["ssh.example.com", "10.50.0.1:2201"] {
            let ssh = connection(Some(address)).unwrap();
            let login = format!("access+8000000000000001@{address}");
            assert_eq!(ssh.hostname, endpoint.0);
            assert_eq!(ssh.port, endpoint.1);
            assert_eq!(
                ssh.command,
                format!(
                    "ssh -o HostKeyAlias=dev -J {login} -p 2222 workspace@dev.svc.cluster.local"
                )
            );
            assert_eq!(
                ssh.config,
                format!(
                    "Host dev\n  HostName dev.svc.cluster.local\n  Port 2222\n  User workspace\n  ProxyJump {login}\n  HostKeyAlias dev\n"
                )
            );
        }
    }

    #[tokio::test]
    async fn internal_jump_preserves_host_identity_and_skips_nodeport_lookup() {
        let mut state = crate::api::tests::test_state().await;
        let ws = ssh_workspace(AccessMode::Internal);
        let cipher = crate::crypto::EnvelopeCipher::from_base64(
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
        )
        .unwrap();
        let identity = state
            .database
            .ensure_workspace_ssh_identity(&cipher, ws.id, 1)
            .await
            .unwrap();
        let jump_key =
            ssh_key::PrivateKey::random(&mut rand_core::OsRng, ssh_key::Algorithm::Ed25519)
                .unwrap()
                .public_key()
                .to_openssh()
                .unwrap();
        state.set_jump_host_public_key(&jump_key).unwrap();
        state.config.ssh_public_host = Some("jump.example.com:2201".into());
        let direct = workspace_response(&state, ws.clone(), true).await.unwrap();
        let original = direct.ssh_connection.unwrap();
        assert!(!original.config.contains("ProxyJump"));
        assert!(direct.jump_host_key.is_none());

        // A direct entry would require a Kubernetes client, which this state lacks.
        state.config.internal_ssh_host = Some("100.64.0.3".into());
        state.config.internal_ssh_via_jump = true;
        let response = workspace_response(&state, ws.clone(), true).await.unwrap();
        let ssh = response.ssh_connection.unwrap();
        let names = WorkspaceRuntimeNames::for_workspace(
            &state.config.installation_id,
            &ws.runtime,
            &ws.short_id,
        )
        .unwrap();
        let host = format!(
            "{}.{}.svc.cluster.local",
            names.resources.service, names.namespace
        );
        let login = format!("access+{}@jump.example.com:2201", ws.short_id);
        assert_eq!(
            response.workspace.template.access_mode,
            AccessMode::Internal
        );
        assert_eq!(response.ssh_host.as_deref(), Some(host.as_str()));
        assert_eq!(response.ssh_port, Some(2222));
        assert_eq!(ssh.hostname, host);
        assert_eq!(ssh.port, 2222);
        assert_eq!(ssh.alias, original.alias);
        assert_eq!(ssh.host_key_alias, original.alias);
        assert_eq!(ssh.app.hostname, original.alias);
        assert_eq!(ssh.known_hosts_entry, original.known_hosts_entry);
        let key = response.workspace_host_key.unwrap();
        assert_eq!(key.fingerprint, identity.public.fingerprint);
        assert_eq!(
            ssh.known_hosts_entry,
            Some(format!("{} {}", original.alias, key.public_key))
        );
        assert_eq!(
            key.public_key,
            direct.workspace_host_key.unwrap().public_key
        );
        assert_eq!(response.jump_host_key.unwrap().public_key, jump_key);
        assert!(ssh.config.contains(&format!("  ProxyJump {login}\n")));
        assert!(
            ssh.command
                .contains(&format!(" -J {login} -p 2222 workspace@{host}"))
        );
        assert_eq!(response.ssh_config, Some(ssh.config));
        assert_eq!(response.ssh_command, Some(ssh.command));

        let hidden = workspace_response(&state, ws, false).await.unwrap();
        assert!(hidden.ssh_connection.is_none());
        assert!(hidden.ssh_host.is_none() && hidden.ssh_port.is_none());
        assert!(hidden.workspace_host_key.is_none() && hidden.jump_host_key.is_none());
    }

    #[test]
    fn internal_ssh_connection_survives_moves_from_default_and_direct_nodes() {
        let ws = ssh_workspace(AccessMode::Internal);
        let key = crate::storage::WorkspaceSshPublicIdentity {
            algorithm: "ssh-ed25519",
            public_key: "ssh-ed25519 test".into(),
            fingerprint: "test".into(),
        };
        let default = "100.64.0.3".to_owned();
        let hosts = std::collections::BTreeMap::from([
            ("chenhouse".into(), "100.64.0.25".into()),
            ("haixia".into(), "100.64.0.7".into()),
        ]);
        let connection = |pinned: Option<&str>, current: &str| {
            let host = internal_ssh_entry_host(&default, &hosts, pinned.map(str::to_owned), || {
                Some(current.into())
            });
            let alias = crate::ssh_connection::alias(&ws.name, &ws.short_id);
            let ssh = build_ssh_connection(
                &ws,
                Some(&(host.to_owned(), 31422)),
                false,
                None,
                alias,
                Some(&key),
            )
            .unwrap();
            serde_json::to_value(ssh).unwrap()
        };
        for (source, expected) in [("original", "100.64.0.3"), ("haixia", "100.64.0.7")] {
            let before = connection(None, source);
            assert_eq!(before["hostname"], expected);
            assert_eq!(connection(Some(source), "chenhouse"), before);
        }
        assert_eq!(connection(None, "chenhouse")["hostname"], "100.64.0.25");
        assert_eq!(
            connection(Some("evil.example"), "chenhouse")["hostname"],
            default
        );
    }

    #[test]
    fn ssh_alias_includes_safe_workspace_name_and_stable_short_id() {
        assert_eq!(
            crate::ssh_connection::alias("tidgi-app-dev", "a53b69fc"),
            "mwc-tidgi-app-dev-a53b69fc"
        );
        assert_eq!(
            crate::ssh_connection::alias("知识库 项目", "a53b69fc"),
            "mwc-知识库-项目-a53b69fc"
        );
        assert_eq!(
            crate::ssh_connection::alias("bad\nHost *\nProxyCommand evil", "a53b69fc"),
            "mwc-bad-Host-ProxyCommand-evil-a53b69fc"
        );
        assert_eq!(
            crate::ssh_connection::alias("  /  ", "a53b69fc"),
            "mwc-a53b69fc"
        );
    }

    #[test]
    fn a_stopped_workspace_never_advertises_its_desktop_as_connectable() {
        assert!(workspace_desktop_is_connectable(WorkspaceState::Ready));
        for state in [
            WorkspaceState::Provisioning,
            WorkspaceState::Stopping,
            WorkspaceState::Stopped,
            WorkspaceState::Starting,
            WorkspaceState::Restarting,
            WorkspaceState::Deleting,
            WorkspaceState::Deleted,
            WorkspaceState::Failed,
        ] {
            assert!(!workspace_desktop_is_connectable(state), "{state:?}");
        }
    }

    #[test]
    fn a_desktop_url_requires_both_workspace_and_mapping_readiness() {
        assert!(desktop_mapping_is_connectable(true, "ready"));
        assert!(!desktop_mapping_is_connectable(true, "provisioning"));
        assert!(!desktop_mapping_is_connectable(true, "failed"));
        assert!(!desktop_mapping_is_connectable(false, "ready"));
    }
}
