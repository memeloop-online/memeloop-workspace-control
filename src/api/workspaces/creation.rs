use crate::{
    auth::Permission,
    kubernetes::{OWNER_INSTALLATION_LABEL, WORKSPACE_ID_LABEL},
    plugins::{WorkspaceCreateContext, WorkspaceCreatePlan},
    storage::{
        AdmittedWorkspaceCreation, CreateWorkspace, WorkspacePlacementChoice, WorkspaceTemplate,
    },
    workspaces::Workspace,
};

use super::super::workspace_creation::validate_inline_injections;
use super::{ApiError, AppState, CreateWorkspaceRequest};

pub(super) async fn create_admitted_workspace(
    state: &AppState,
    actor: &crate::storage::Principal,
    request: &CreateWorkspaceRequest,
    template: &WorkspaceTemplate,
    now: i64,
) -> Result<Workspace, ApiError> {
    let command = &request.workspace;
    let mut final_template = template.template.clone();
    let cpu_overcommit_ratio = match final_template.cpu_overcommit_ratio {
        Some(ratio) => ratio,
        None => state.database.cpu_overcommit_ratio().await?,
    };
    final_template.cpu_overcommit_ratio = Some(cpu_overcommit_ratio);
    if let Some(resources) = command.resources {
        final_template.resources = resources;
    }
    if let Some(temporary_storage_gib) = command.temporary_storage_gib {
        final_template.storage_policy.temporary_storage_gib = temporary_storage_gib;
    }
    final_template.storage_policy.use_longhorn = command.use_longhorn;
    final_template
        .validate()
        .map_err(|_| crate::storage::StorageError::InvalidWorkspace)?;
    preflight_product_namespace(state).await?;
    validate_inline_injections(
        state,
        command,
        template,
        &request.inline_workspace_injections,
    )
    .await?;
    state
        .plugins
        .admit_workspace_create(
            WorkspaceCreateContext {
                installation_id: state.config.installation_id.to_string(),
                actor_user_id: actor.user_id,
                organization_id: command.organization_id,
                owner_id: command.owner_id,
                template_id: command.template_id,
            },
            WorkspaceCreatePlan::from_template(&command.name, &final_template),
        )
        .await?;
    let inline = if request.inline_workspace_injections.is_empty() {
        None
    } else {
        Some((
            state
                .cipher
                .as_ref()
                .ok_or(ApiError::EncryptionUnavailable)?,
            request.inline_workspace_injections.as_slice(),
        ))
    };
    let workspace = state
        .database
        .create_workspace_with_admitted_template(AdmittedWorkspaceCreation {
            command: command.clone(),
            placement: WorkspacePlacementChoice {
                node_pool: request.node_pool.as_deref(),
                node_name: request.node_name.as_deref(),
                manual_only_nodes: &state.manual_only_workspace_nodes,
            },
            inline_injections: inline,
            admitted_template_yaml: &template.yaml,
            cpu_overcommit_ratio,
            allow_cluster_access: actor.may_manage_system(),
            actor_user_id: actor.user_id,
            now,
        })
        .await?;
    if let Some(wakeup) = &state.job_wakeup {
        // The job is committed. Wake one idle worker and keep polling as a fallback.
        wakeup.notify_one();
    }
    Ok(workspace)
}

async fn preflight_product_namespace(state: &AppState) -> Result<(), ApiError> {
    let Some(client) = state.kubernetes_client.clone() else {
        return Ok(());
    };
    let namespace = crate::workspace_runtime::WORKSPACE_NAMESPACE;
    let namespaces = kube::Api::<k8s_openapi::api::core::v1::Namespace>::all(client);
    let Some(existing) = namespaces
        .get_opt(namespace)
        .await
        .map_err(ApiError::Kubernetes)?
    else {
        return Ok(());
    };
    let compatible = existing.metadata.deletion_timestamp.is_none()
        && existing.metadata.labels.as_ref().is_some_and(|labels| {
            labels.get(OWNER_INSTALLATION_LABEL).map(String::as_str)
                == Some(state.config.installation_id.as_str())
                && !labels.contains_key(WORKSPACE_ID_LABEL)
        });
    if !compatible {
        return Err(ApiError::ProductNamespaceConflict);
    }
    Ok(())
}

pub(super) async fn authorize_creation(
    state: &AppState,
    actor: &crate::storage::Principal,
    command: &CreateWorkspace,
) -> Result<WorkspaceTemplate, ApiError> {
    if !actor.allows(Permission::CreateWorkspace, command.organization_id) {
        return Err(ApiError::Forbidden);
    }
    if !actor.may_use_template(command.template_id)
        || actor.has_template_restriction()
            && (command.resources.is_some() || command.temporary_storage_gib.is_some())
    {
        return Err(ApiError::Forbidden);
    }
    if command.owner_id != actor.user_id
        && !actor.allows(Permission::ManageMembers, command.organization_id)
    {
        return Err(ApiError::Forbidden);
    }
    let template = state
        .database
        .get_workspace_template(command.template_id)
        .await?;
    if !template.enabled
        || template
            .organization_id
            .is_some_and(|id| id != command.organization_id)
    {
        return Err(crate::storage::StorageError::TemplateNotFound.into());
    }
    if template.template.cluster_access && !actor.may_manage_system() {
        return Err(ApiError::Forbidden);
    }
    Ok(template)
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, convert::Infallible, net::SocketAddr};

    use axum::{
        body::Body,
        http::{Method, Request, Response, StatusCode},
    };
    use futures::FutureExt;
    use std::sync::Arc;
    use tokio::sync::Notify;
    use tower::service_fn;

    use super::*;
    use crate::{
        config::AppConfig,
        quota::Resources,
        storage::{CreateOrganization, CreateWorkspaceTemplate, Database},
        templates::{WorkspaceTemplateDocument, WorkspaceTemplateSpec},
        workspaces::AccessMode,
    };

    const TOKEN: &str = "namespace-preflight-admin-000000000000000000000";

    #[derive(Clone, Copy, Debug)]
    enum NamespaceFixture {
        Absent,
        Owned,
        WrongOwner,
        WorkspaceLabel,
        Terminating,
    }

    #[tokio::test]
    async fn product_namespace_preflight_is_fail_closed_before_workspace_insert() {
        for fixture in [
            NamespaceFixture::Absent,
            NamespaceFixture::Owned,
            NamespaceFixture::WrongOwner,
            NamespaceFixture::WorkspaceLabel,
            NamespaceFixture::Terminating,
        ] {
            let (mut state, actor, request, template, organization_id) = setup(fixture).await;
            let wakeup = Arc::new(Notify::new());
            state.set_job_wakeup(wakeup.clone());
            let first = wakeup.notified();
            let second = wakeup.notified();
            tokio::pin!(first, second);
            first.as_mut().enable();
            second.as_mut().enable();
            let result = create_admitted_workspace(&state, &actor, &request, &template, 10).await;
            let allowed = matches!(fixture, NamespaceFixture::Absent | NamespaceFixture::Owned);
            let awakened = usize::from(first.now_or_never().is_some())
                + usize::from(second.now_or_never().is_some());
            assert_eq!(awakened, usize::from(allowed), "fixture {fixture:?}");
            if allowed {
                assert!(result.is_ok(), "fixture {fixture:?} should be accepted");
            } else {
                assert!(
                    matches!(result, Err(ApiError::ProductNamespaceConflict)),
                    "fixture {fixture:?} should fail with a namespace ownership conflict"
                );
            }
            assert_eq!(
                state
                    .database
                    .list_workspaces(organization_id)
                    .await
                    .unwrap()
                    .len(),
                usize::from(allowed),
                "fixture {fixture:?} persisted an unexpected workspace count"
            );
        }
    }

    #[tokio::test]
    async fn creation_freezes_cpu_ratio_before_preflight_and_plugin_admission() {
        let (mut state, actor, mut request, template, _) = setup(NamespaceFixture::Owned).await;
        request.workspace.temporary_storage_gib = Some(2_048);
        request.workspace.use_longhorn = true;
        let database = state.database.clone();
        state.set_kubernetes_client(kube::Client::new(
            service_fn(move |_request: Request<kube::client::Body>| {
                let database = database.clone();
                async move {
                    database
                        .patch_runtime_settings(None, Some(20), 9)
                        .await
                        .unwrap();
                    Ok::<_, Infallible>(namespace_response(NamespaceFixture::Owned))
                }
            }),
            "default",
        ));
        let workspace = create_admitted_workspace(&state, &actor, &request, &template, 10)
            .await
            .unwrap();
        assert_eq!(state.database.cpu_overcommit_ratio().await.unwrap(), 20);
        assert_eq!(workspace.template.cpu_overcommit_ratio, Some(10));
        assert!(workspace.template.storage_policy.use_longhorn);
        assert_eq!(
            workspace.template.storage_policy.temporary_storage_gib,
            2_048
        );
        assert_eq!(
            state
                .database
                .get_workspace(workspace.id)
                .await
                .unwrap()
                .template,
            workspace.template
        );
    }

    #[tokio::test]
    async fn creation_chooses_configured_pool_nodes_without_discovering_kubernetes_nodes() {
        let (mut state, actor, mut request, template, organization_id) =
            setup(NamespaceFixture::Owned).await;
        let before_policy = create_admitted_workspace(&state, &actor, &request, &template, 3)
            .await
            .unwrap();
        assert!(before_policy.template.automatic_excluded_hosts.is_empty());
        assert!(
            serde_json::to_value(&before_policy)
                .unwrap()
                .get("automatic_excluded_hosts")
                .is_none()
        );
        request.workspace.name.push_str("-after-policy");
        state.set_manual_only_workspace_nodes(Arc::new(vec!["westlake".to_owned()]));
        state
            .database
            .put_node_pool(
                "default",
                &crate::storage::PutNodePool {
                    display_name: "Development".to_owned(),
                    placement: crate::workspaces::ResolvedPlacement {
                        required_hosts: vec!["westlake".to_owned(), "haixia".to_owned()],
                        ..Default::default()
                    },
                    enabled: true,
                },
                4,
            )
            .await
            .unwrap();
        let pools = state
            .database
            .list_available_node_pools(&state.manual_only_workspace_nodes)
            .await
            .unwrap();
        let pool = pools.iter().find(|pool| pool.name == "default").unwrap();
        assert!(pool.selectable);
        assert_eq!(
            pool.nodes
                .iter()
                .map(|node| (node.name.as_str(), node.manual_only))
                .collect::<Vec<_>>(),
            [("haixia", false), ("westlake", true)]
        );

        request.node_name = Some("westlake".to_owned());
        assert!(matches!(
            create_admitted_workspace(&state, &actor, &request, &template, 10).await,
            Err(ApiError::Storage(
                crate::storage::StorageError::WorkspaceNodeNotAllowed
            ))
        ));
        request.node_pool = Some("default".to_owned());
        request.node_name = Some("unknown".to_owned());
        assert!(matches!(
            create_admitted_workspace(&state, &actor, &request, &template, 10).await,
            Err(ApiError::Storage(
                crate::storage::StorageError::WorkspaceNodeNotAllowed
            ))
        ));
        assert_eq!(
            state
                .database
                .list_workspaces(organization_id)
                .await
                .unwrap(),
            [before_policy]
        );
        request.node_pool = None;
        request.node_name = None;
        let automatic = create_admitted_workspace(&state, &actor, &request, &template, 10)
            .await
            .unwrap();
        assert!(automatic.node_name.is_none());
        assert_eq!(automatic.template.automatic_excluded_hosts, ["westlake"]);

        request.workspace.name.push_str("-explicit");
        request.node_pool = Some("default".to_owned());
        request.node_name = Some("westlake".to_owned());
        let explicit = create_admitted_workspace(&state, &actor, &request, &template, 10)
            .await
            .unwrap();
        assert_eq!(explicit.node_name.as_deref(), Some("westlake"));

        state.set_manual_only_workspace_nodes(Arc::default());
        for created in [automatic, explicit] {
            assert_eq!(created.template.automatic_excluded_hosts, ["westlake"]);
            assert_eq!(
                state.database.get_workspace(created.id).await.unwrap(),
                created
            );
        }
    }

    async fn setup(
        fixture: NamespaceFixture,
    ) -> (
        AppState,
        crate::storage::Principal,
        CreateWorkspaceRequest,
        WorkspaceTemplate,
        uuid::Uuid,
    ) {
        let installation_id = "preflight-a"
            .parse::<crate::config::InstallationId>()
            .unwrap();
        let database = Database::connect("sqlite::memory:", installation_id.clone())
            .await
            .unwrap();
        database.migrate().await.unwrap();
        database
            .upsert_image_policy("registry.example/workspace:1", true, 1)
            .await
            .unwrap();
        let key_now = crate::api::idempotency::unix_timestamp().unwrap();
        let user = database
            .create_user_with_initial_key(
                "Preflight Admin",
                TOKEN,
                true,
                crate::auth::ApiKeyScope::initial_key_defaults(true),
                key_now + 86_400,
                key_now,
            )
            .await
            .unwrap();
        let organization = database
            .create_organization(
                CreateOrganization {
                    name: "Preflight Org".to_owned(),
                    owner_user_id: user.user_id,
                },
                2,
            )
            .await
            .unwrap();
        let template = database
            .create_workspace_template(
                CreateWorkspaceTemplate {
                    organization_id: Some(organization.id),
                    yaml: WorkspaceTemplateDocument::new(
                        "Preflight template",
                        WorkspaceTemplateSpec::standard(
                            "registry.example/workspace:1",
                            AccessMode::Internal,
                            Resources {
                                cpu_millis: 500,
                                memory_mib: 512,
                                gpu_count: 0,
                                disk_gib: 5,
                            },
                        ),
                    )
                    .to_yaml()
                    .unwrap(),
                },
                false,
                3,
            )
            .await
            .unwrap();
        let actor = database.authenticate(TOKEN).await.unwrap().unwrap();
        let request = CreateWorkspaceRequest {
            workspace: CreateWorkspace {
                organization_id: organization.id,
                owner_id: user.user_id,
                name: format!("preflight-{fixture:?}"),
                template_id: template.id,
                resources: None,
                temporary_storage_gib: None,
                use_longhorn: false,
                organization_injection_refs: None,
                user_injection_refs: None,
            },
            node_pool: None,
            node_name: None,
            inline_workspace_injections: Vec::new(),
        };
        let mut state = AppState::new(
            AppConfig {
                installation_id,
                listen_address: SocketAddr::from(([127, 0, 0, 1], 0)),
                database_url: "sqlite::memory:".to_owned(),
                replica_count: 1,
                instance_id: "test".to_owned(),
                ssh_public_host: None,
                internal_ssh_host: None,
                web_shell_public_origin: None,
                port_mapping_public_domain: None,
                prometheus_url: None,
                plugin_dir: None,
            },
            database,
        );
        state.set_kubernetes_client(fake_kubernetes_client(fixture));
        (state, actor, request, template, organization.id)
    }

    fn fake_kubernetes_client(fixture: NamespaceFixture) -> kube::Client {
        let service = service_fn(move |request: Request<kube::client::Body>| async move {
            assert_eq!(request.method(), Method::GET);
            assert_eq!(
                request.uri().path(),
                "/api/v1/namespaces/memeloop-workspace-control"
            );
            Ok::<_, Infallible>(namespace_response(fixture))
        });
        kube::Client::new(service, "default")
    }

    fn namespace_response(fixture: NamespaceFixture) -> Response<Body> {
        if matches!(fixture, NamespaceFixture::Absent) {
            return json_response(
                StatusCode::NOT_FOUND,
                serde_json::json!({
                    "apiVersion": "v1",
                    "kind": "Status",
                    "status": "Failure",
                    "reason": "NotFound",
                    "message": "not found",
                    "code": 404,
                }),
            );
        }
        let owner = if matches!(fixture, NamespaceFixture::WrongOwner) {
            "other"
        } else {
            "preflight-a"
        };
        let mut labels = BTreeMap::from([(OWNER_INSTALLATION_LABEL.to_owned(), owner.to_owned())]);
        if matches!(fixture, NamespaceFixture::WorkspaceLabel) {
            labels.insert(WORKSPACE_ID_LABEL.to_owned(), uuid::Uuid::nil().to_string());
        }
        let deletion_timestamp =
            matches!(fixture, NamespaceFixture::Terminating).then_some("2026-09-06T00:00:00Z");
        json_response(
            StatusCode::OK,
            serde_json::json!({
                "apiVersion": "v1",
                "kind": "Namespace",
                "metadata": {
                    "name": "memeloop-workspace-control",
                    "labels": labels,
                    "deletionTimestamp": deletion_timestamp,
                },
            }),
        )
    }

    fn json_response(status: StatusCode, value: serde_json::Value) -> Response<Body> {
        Response::builder()
            .status(status)
            .header("content-type", "application/json")
            .body(Body::from(value.to_string()))
            .unwrap()
    }
}
