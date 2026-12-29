use crate::{
    auth::Permission,
    plugins::{WorkspaceCreateContext, WorkspaceCreatePlan},
    quota::Resources,
    storage::{
        AdmittedWorkspaceCreation, CreateWorkspace, WorkspacePlacementChoice, WorkspaceTemplate,
    },
    templates::WorkspaceTemplateSpec,
    workspaces::Workspace,
};

use super::super::workspace_creation::validate_inline_injections;
use super::{ApiError, AppState, CreateWorkspaceRequest};

fn single_volume_resources(
    template: &WorkspaceTemplateSpec,
    requested: Option<Resources>,
    extra: Option<u64>,
) -> Option<Resources> {
    // Explicit resources describe the whole disk. Two-field requests keep
    // their combined capacity without provisioning an independent scratch PVC.
    let extra = match (requested, extra) {
        (_, Some(gib)) => gib,
        (None, None) => template.storage_policy.temporary_storage_gib,
        (Some(_), None) => 0,
    };
    let mut resources = requested.unwrap_or(template.resources);
    resources.disk_gib = resources.disk_gib.checked_add(extra)?;
    (resources.disk_gib <= crate::workspaces::MAX_VOLUME_GIB).then_some(resources)
}

pub(super) async fn create_admitted_workspace(
    state: &AppState,
    actor: &crate::storage::Principal,
    request: &CreateWorkspaceRequest,
    template: &WorkspaceTemplate,
    now: i64,
) -> Result<Workspace, ApiError> {
    let mut command = request.workspace.clone();
    // Resolve the API default once for both plugin admission and the stored snapshot.
    let resources = single_volume_resources(
        &template.template,
        command.resources,
        command.temporary_storage_gib,
    )
    .ok_or(crate::storage::StorageError::InvalidWorkspace)?;
    command.resources = Some(resources);
    command.temporary_storage_gib = Some(0);
    let mut final_template = template.template.clone();
    let cpu_overcommit_ratio = match final_template.cpu_overcommit_ratio {
        Some(ratio) => ratio,
        None => state.database.cpu_overcommit_ratio().await?,
    };
    final_template.cpu_overcommit_ratio = Some(cpu_overcommit_ratio);
    final_template.resources = resources;
    final_template.storage_policy.temporary_storage_gib = 0;
    final_template.storage_policy.use_longhorn = command.use_longhorn;
    final_template
        .validate()
        .map_err(|_| crate::storage::StorageError::InvalidWorkspace)?;
    validate_inline_injections(
        state,
        &command,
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
            command,
            placement: WorkspacePlacementChoice {
                node_pool: request.node_pool.as_deref(),
                node_name: request.node_name.as_deref(),
                manual_only_nodes: &state.manual_only_workspace_nodes,
            },
            inline_injections: inline,
            admitted_template_yaml: &template.yaml,
            cpu_overcommit_ratio,
            allow_cluster_access: actor.may_manage_system() && state.workspace_cluster_access,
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

pub(in crate::api) async fn creation_template(
    state: &AppState,
    actor: &crate::storage::Principal,
    organization_id: uuid::Uuid,
    template_id: uuid::Uuid,
    owner_id: uuid::Uuid,
) -> Result<WorkspaceTemplate, ApiError> {
    if !actor.allows(Permission::CreateWorkspace, organization_id) {
        return Err(ApiError::Forbidden);
    }
    if !actor.may_use_template(template_id) {
        return Err(ApiError::Forbidden);
    }
    if owner_id != actor.user_id && !actor.allows(Permission::ManageMembers, organization_id) {
        return Err(ApiError::Forbidden);
    }
    let template = state.database.get_workspace_template(template_id).await?;
    if !template.enabled
        || template
            .organization_id
            .is_some_and(|id| id != organization_id)
    {
        return Err(crate::storage::StorageError::TemplateNotFound.into());
    }
    if template.template.cluster_access && !actor.may_manage_system() {
        return Err(ApiError::Forbidden);
    }
    Ok(template)
}

pub(super) async fn authorize_creation(
    state: &AppState,
    actor: &crate::storage::Principal,
    command: &CreateWorkspace,
) -> Result<WorkspaceTemplate, ApiError> {
    let template = creation_template(
        state,
        actor,
        command.organization_id,
        command.template_id,
        command.owner_id,
    )
    .await?;
    if actor.has_template_restriction()
        && (command.resources.is_some() || command.temporary_storage_gib.is_some())
    {
        // Only the layout may change. Compare the entire resource vector
        // against the admitted template's combined storage budget.
        let exact =
            single_volume_resources(&template.template, None, None).ok_or(ApiError::Forbidden)?;
        if single_volume_resources(
            &template.template,
            command.resources,
            command.temporary_storage_gib,
        ) != Some(exact)
        {
            return Err(ApiError::Forbidden);
        }
    }
    state.check_workspace_cluster_access(template.template.cluster_access)?;
    Ok(template)
}

#[cfg(test)]
mod tests {
    use std::{net::SocketAddr, sync::Arc};

    use futures::FutureExt;
    use tokio::sync::Notify;

    use super::*;
    use crate::{
        config::AppConfig,
        storage::{CreateOrganization, CreateWorkspaceTemplate, Database},
        templates::WorkspaceTemplateDocument,
        workspaces::AccessMode,
    };

    const TOKEN: &str = "creation-test-admin-00000000000000000000000000";

    #[tokio::test]
    async fn workspace_response_keeps_next_start_buildkit_separate_from_current() {
        let (state, actor, request, template, _) = setup().await;
        let mut workspace = create_admitted_workspace(&state, &actor, &request, &template, 10)
            .await
            .unwrap();
        assert_eq!(workspace.template.buildkit_on_start, None);
        for (current, next) in [(false, None), (true, Some(false)), (false, Some(true))] {
            workspace.template.buildkit = current;
            workspace.template.buildkit_on_start = next;
            let response = super::super::workspace_response(&state, workspace.clone(), false)
                .await
                .unwrap();
            let body = serde_json::to_value(response).unwrap();
            let fields = &body["workspace"];
            assert_eq!(fields["buildkit"], current);
            assert_eq!(
                fields.get("buildkit_on_start"),
                next.map(serde_json::Value::Bool).as_ref()
            );
        }
    }

    #[tokio::test]
    async fn creation_resolves_default_custom_and_split_storage_to_one_disk() {
        let (state, actor, mut request, template, _) = setup().await;
        let custom = Resources {
            disk_gib: 27,
            ..template.template.resources
        };
        for (name, resources, temporary, disk_gib) in [
            ("default", None, None, 15),
            ("explicit-resources", Some(custom), None, 27),
            ("explicit-single", None, Some(0), 5),
            ("explicit-split", None, Some(3), 8),
            ("split-client", Some(custom), Some(3), 30),
        ] {
            request.workspace.name = name.to_owned();
            request.workspace.resources = resources;
            request.workspace.temporary_storage_gib = temporary;
            let created = create_admitted_workspace(&state, &actor, &request, &template, 10)
                .await
                .unwrap();
            let stored = state.database.get_workspace(created.id).await.unwrap();
            assert_eq!(stored.template.resources.disk_gib, disk_gib, "{name}");
            assert_eq!(
                stored.template.storage_policy.temporary_storage_gib, 0,
                "{name}"
            );
        }
    }

    #[tokio::test]
    async fn creation_persists_the_cpu_and_storage_snapshot_and_wakes_one_worker() {
        let (mut state, actor, mut request, template, _) = setup().await;
        request.workspace.temporary_storage_gib = Some(2_049);
        request.workspace.use_longhorn = true;
        state
            .database
            .patch_runtime_settings(None, Some(20), 9)
            .await
            .unwrap();
        let wakeup = Arc::new(Notify::new());
        state.set_job_wakeup(wakeup.clone());
        let first = wakeup.notified();
        let second = wakeup.notified();
        tokio::pin!(first, second);
        first.as_mut().enable();
        second.as_mut().enable();

        let workspace = create_admitted_workspace(&state, &actor, &request, &template, 10)
            .await
            .unwrap();
        assert_eq!(
            usize::from(first.now_or_never().is_some())
                + usize::from(second.now_or_never().is_some()),
            1
        );
        state
            .database
            .patch_runtime_settings(None, Some(15), 11)
            .await
            .unwrap();
        assert_eq!(workspace.template.cpu_overcommit_ratio, Some(20));
        assert!(workspace.template.storage_policy.use_longhorn);
        assert_eq!(workspace.template.resources.disk_gib, 2_054);
        assert_eq!(workspace.template.storage_policy.temporary_storage_gib, 0);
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
    async fn creation_chooses_configured_pool_nodes() {
        let (mut state, actor, mut request, template, organization_id) = setup().await;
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

    async fn setup() -> (
        AppState,
        crate::storage::Principal,
        CreateWorkspaceRequest,
        WorkspaceTemplate,
        uuid::Uuid,
    ) {
        let installation_id = "create-workspace-ci"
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
                "Creation test administrator",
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
                    name: "Creation test organization".to_owned(),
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
                        "Creation test template",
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
                name: "workspace-create-test".to_owned(),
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
        let state = AppState::new(
            AppConfig {
                installation_id,
                listen_address: SocketAddr::from(([127, 0, 0, 1], 0)),
                database_url: "sqlite::memory:".to_owned(),
                replica_count: 1,
                instance_id: "test".to_owned(),
                ssh_public_host: None,
                internal_ssh_via_jump: false,
                internal_ssh_host: None,
                web_shell_public_origin: None,
                port_mapping_public_domain: None,
                prometheus_url: None,
                plugin_dir: None,
            },
            database,
        );
        (state, actor, request, template, organization.id)
    }
}
