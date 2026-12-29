use super::*;
use crate::kubernetes::observations::seed_ready_workspace;

fn policies(items: &[NetworkPolicy]) -> (u16, Value) {
    (
        200,
        json!({"apiVersion":"networking.k8s.io/v1","kind":"NetworkPolicyList","metadata":{},"items":items}),
    )
}

fn services(items: &[Service], cursor: &str) -> (u16, Value) {
    (
        200,
        json!({"apiVersion":"v1","kind":"ServiceList","metadata":{"continue":cursor},"items":items}),
    )
}

#[tokio::test]
async fn ssh_cleanup_accepts_absence_but_never_blindly_deletes_a_replacement() {
    let (mut builder, mut workspace) = fixture();
    workspace.template.access_mode = AccessMode::Internal;
    builder.internal_ssh_node_port_enabled = true;
    let mut ssh = builder
        .build(&workspace)
        .unwrap()
        .internal_ssh_service
        .unwrap();
    let (coordinator, _, calls) = mock(builder, vec![(404, status(404)), (409, status(409))]);
    let api = Api::namespaced(coordinator.client.clone(), WORKSPACE_NAMESPACE);
    assert!(
        coordinator
            .delete_ssh_node_port(&api, &ssh, workspace.id)
            .await
            .is_err()
    );
    ssh.metadata.uid = Some("original".into());
    ssh.metadata.resource_version = Some("42".into());
    assert!(matches!(
        coordinator
            .delete_ssh_node_port(&api, &ssh, Uuid::now_v7())
            .await,
        Err(ReconcileError::Ownership(_))
    ));
    assert!(calls.lock().unwrap().is_empty());
    coordinator
        .delete_ssh_node_port(&api, &ssh, workspace.id)
        .await
        .unwrap();
    assert!(matches!(
        coordinator.delete_ssh_node_port(&api, &ssh, workspace.id).await,
        Err(ReconcileError::Kubernetes(kube::Error::Api(error))) if error.code == 409
    ));
    assert_eq!(calls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn rollback_restores_missing_node_port_without_overwriting_existing_services() {
    let (mut builder, _) = fixture();
    let database = Database::connect("sqlite::memory:", builder.installation_id.clone())
        .await
        .unwrap();
    let workspace = seed_ready_workspace(&database, false).await;
    builder.internal_ssh_via_jump = true;
    let main = builder.build(&workspace).unwrap().service;
    builder.internal_ssh_node_port_enabled = true;
    let ssh = builder
        .build(&workspace)
        .unwrap()
        .internal_ssh_service
        .unwrap();
    let mut replacement = ssh.clone();
    replacement.metadata.uid = Some("replacement".into());
    replacement.spec.as_mut().unwrap().type_ = Some("ClusterIP".into());
    let (mut coordinator, _, calls) = mock(
        builder,
        vec![
            services(std::slice::from_ref(&main), ""),
            (200, json!(ssh)),
            services(std::slice::from_ref(&main), "next"),
            services(std::slice::from_ref(&ssh), ""),
            services(std::slice::from_ref(&main), ""),
            (409, status(409)),
            services(&[main, replacement], ""),
            services(&[], ""),
        ],
    );
    coordinator.reconcile_ssh_services(&database).await.unwrap();
    coordinator.reconcile_ssh_services(&database).await.unwrap();
    coordinator.builder.internal_ssh_via_jump = false;
    for _ in 0..3 {
        coordinator.reconcile_ssh_services(&database).await.unwrap();
    }
    let calls = calls.lock().unwrap();
    assert_eq!(
        calls.iter().map(|c| c.0.as_str()).collect::<Vec<_>>(),
        ["GET", "POST", "GET", "GET", "GET", "POST", "GET", "GET"]
    );
    assert_eq!(calls[1].2, json!(ssh));
    assert_eq!(calls[5].2, json!(ssh));
}

#[tokio::test]
async fn restoration_requires_an_active_internal_workspace_and_its_main_service() {
    let (mut builder, mut workspace) = fixture();
    builder.internal_ssh_node_port_enabled = true;
    let name = builder.runtime_names(&workspace).unwrap().resources.service;
    let (coordinator, _, calls) = mock(builder, vec![]);
    let api = Api::namespaced(coordinator.client.clone(), WORKSPACE_NAMESPACE);
    let mains = BTreeMap::from([(name, workspace.id)]);
    coordinator
        .restore_ssh_node_port(&api, &workspace, &mains)
        .await
        .unwrap();
    workspace.template.access_mode = AccessMode::Internal;
    coordinator
        .restore_ssh_node_port(&api, &workspace, &BTreeMap::new())
        .await
        .unwrap();
    for state in [
        WorkspaceState::Stopping,
        WorkspaceState::Stopped,
        WorkspaceState::Deleting,
        WorkspaceState::Deleted,
        WorkspaceState::Failed,
    ] {
        workspace.state = state;
        coordinator
            .restore_ssh_node_port(&api, &workspace, &mains)
            .await
            .unwrap();
    }
    assert!(calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn jump_only_refresh_patches_ingress_then_retires_only_the_owned_ssh_node_port() {
    let (mut builder, _) = fixture();
    let database = Database::connect("sqlite::memory:", builder.installation_id.clone())
        .await
        .unwrap();
    let workspace = seed_ready_workspace(&database, false).await;
    builder.internal_ssh_node_port_enabled = true;
    let direct = builder.build(&workspace).unwrap();
    let mut old_policy = direct.network_policy;
    old_policy.metadata.resource_version = Some("7".into());
    let mut old_ssh = direct.internal_ssh_service.unwrap();
    let ssh_name = old_ssh.metadata.name.clone().unwrap();
    old_ssh.metadata.uid = Some("original".into());
    old_ssh.metadata.resource_version = Some("42".into());
    old_ssh.spec.as_mut().unwrap().ports.as_mut().unwrap()[0].node_port = Some(31222);

    builder.internal_ssh_via_jump = true;
    let (dual, _, calls) = mock(
        builder.clone(),
        vec![policies(std::slice::from_ref(&old_policy))],
    );
    assert_eq!(dual.refresh_network_policies(&database).await.unwrap(), 0);
    assert_eq!(calls.lock().unwrap().len(), 1);

    builder.internal_ssh_node_port_enabled = false;
    let desired = builder.build(&workspace).unwrap().network_policy;
    let mut other = old_ssh.clone();
    other.metadata.name = Some("another-nodeport".into());
    let mut foreign = old_ssh.clone();
    foreign
        .metadata
        .labels
        .as_mut()
        .unwrap()
        .insert(WORKSPACE_ID_LABEL.into(), Uuid::now_v7().to_string());
    let mut wrong_type = old_ssh.clone();
    wrong_type.spec.as_mut().unwrap().type_ = Some("ClusterIP".into());
    let mut latest = old_ssh.clone();
    latest.metadata.resource_version = Some("43".into());
    let (jump, _, calls) = mock(
        builder,
        vec![
            policies(&[old_policy]),
            (200, json!(desired)),
            services(
                &[direct.service.clone(), other, foreign, wrong_type],
                "next",
            ),
            services(std::slice::from_ref(&old_ssh), ""),
            (409, status(409)),
            services(std::slice::from_ref(&latest), ""),
            (200, json!(latest)),
            policies(&[desired]),
            services(&[direct.service], ""),
        ],
    );
    assert_eq!(jump.refresh_network_policies(&database).await.unwrap(), 1);
    jump.reconcile_ssh_services(&database).await.unwrap();
    jump.reconcile_ssh_services(&database).await.unwrap();
    assert_eq!(jump.refresh_network_policies(&database).await.unwrap(), 0);
    jump.reconcile_ssh_services(&database).await.unwrap();
    let calls = calls.lock().unwrap();
    assert_eq!(
        calls.iter().map(|c| c.0.as_str()).collect::<Vec<_>>(),
        [
            "GET", "PATCH", "GET", "GET", "DELETE", "GET", "DELETE", "GET", "GET"
        ]
    );
    assert!(calls[1].1.contains("/networkpolicies/"));
    let ingress = &calls[1].2["spec"]["ingress"];
    assert_eq!(ingress[1]["ports"][0]["port"], 2222);
    assert_eq!(
        ingress[1]["from"],
        json!([{
            "namespaceSelector":{"matchLabels":{"kubernetes.io/metadata.name":"access"}},
            "podSelector":{"matchLabels":{
                "app.kubernetes.io/name":"mwc-ssh-jump",
                "app.kubernetes.io/instance":"mwc-refresh-test"
            }}
        }, {
            "namespaceSelector":{"matchLabels":{"kubernetes.io/metadata.name":WORKSPACE_NAMESPACE}},
            "podSelector":{"matchLabels":{
                "app.kubernetes.io/name":"memeloop-workspace-control",
                "app.kubernetes.io/instance":"mwc-refresh-test"
            }}
        }])
    );
    assert!(calls[2].1.contains("/services?"));
    assert!(calls[2].1.contains("refresh-test"));
    assert!(calls[3].1.contains("continue=next"));
    assert!(calls[4].1.contains(&format!("/services/{ssh_name}")));
    assert_eq!(
        calls[4].2["preconditions"],
        json!({"uid":"original","resourceVersion":"42"})
    );
    assert_eq!(calls[6].2["preconditions"]["resourceVersion"], "43");
}
