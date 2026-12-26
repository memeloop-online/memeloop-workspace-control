use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use serde_json::json;

use super::fixture;
use crate::{kubernetes::ResolvedPlacement, templates::EgressPolicy};

const API: &str = "http://mwc-refresh-test-workspace-ports.memeloop-workspace-control.svc:8082/api/v1/self/port-mappings";

#[test]
fn port_api_projects_only_into_the_workspace_and_preserves_cluster_access() {
    let (mut builder, mut workspace) = fixture();
    builder.port_mapping_domain = Some("apps.example".to_owned());
    workspace.template.buildkit = true;
    let placement = ResolvedPlacement::default();
    for cluster_access in [false, true] {
        workspace.template.cluster_access = cluster_access;
        let baseline = builder
            .build_with_port_api(&workspace, &placement, None)
            .unwrap();
        let desired = builder
            .build_with_port_api(&workspace, &placement, Some(API))
            .unwrap();
        assert_eq!(desired.service_account, baseline.service_account);
        assert_eq!(desired.cluster_role_binding, baseline.cluster_role_binding);
        assert_eq!(desired.network_policy, baseline.network_policy);
        let template = desired.stateful_set.spec.unwrap().template;
        let annotations = template.metadata.unwrap().annotations.unwrap();
        assert_eq!(annotations["workspace.memeloop.dev/port-api-endpoint"], API);
        assert_eq!(
            annotations["workspace.memeloop.dev/port-api-guide"],
            include_str!("../assets/workspace-ports-guide.md")
        );
        let pod = template.spec.unwrap();
        assert_eq!(pod.automount_service_account_token, Some(cluster_access));
        assert_eq!(pod.service_account_name.is_some(), cluster_access);
        let volume = pod
            .volumes
            .unwrap()
            .into_iter()
            .find(|volume| volume.name == "mwc-ports")
            .unwrap();
        assert_eq!(
            json!(volume.projected),
            json!({
                "defaultMode": 0o444,
                "sources": [
                    {"serviceAccountToken": {
                        "audience": "mwc-workspace-ports", "expirationSeconds": 600, "path": "token"
                    }},
                    {"downwardAPI": {"items": [
                        {"path": "endpoint", "fieldRef": {"apiVersion": "v1",
                            "fieldPath": "metadata.annotations['workspace.memeloop.dev/port-api-endpoint']"}},
                        {"path": "guide.md", "fieldRef": {"apiVersion": "v1",
                            "fieldPath": "metadata.annotations['workspace.memeloop.dev/port-api-guide']"}}
                    ]}}
                ]
            })
        );
        let mounts = pod
            .containers
            .iter()
            .chain(pod.init_containers.iter().flatten())
            .flat_map(|container| {
                container
                    .volume_mounts
                    .iter()
                    .flatten()
                    .filter(|mount| mount.name == "mwc-ports")
                    .map(move |mount| {
                        (
                            container.name.as_str(),
                            mount.mount_path.as_str(),
                            mount.read_only,
                        )
                    })
            })
            .collect::<Vec<_>>();
        assert_eq!(mounts, [("workspace", "/var/run/mwc-ports", Some(true))]);
    }
}

#[test]
fn internet_only_adds_just_the_installed_control_plane_port() {
    let (mut builder, mut workspace) = fixture();
    builder.port_mapping_domain = Some("apps.example".to_owned());
    workspace.template.egress_policy = EgressPolicy::InternetOnly;
    let build = |api| {
        builder
            .build_with_port_api(&workspace, &ResolvedPlacement::default(), api)
            .unwrap()
            .network_policy
    };
    let mut policy = build(Some(API));
    let rules = policy.spec.as_mut().unwrap().egress.as_mut().unwrap();
    let rule = rules.pop().unwrap();
    assert_eq!(policy, build(None));
    assert_eq!(
        json!(rule),
        json!({
            "to": [{
                "namespaceSelector": {"matchLabels": {
                    "kubernetes.io/metadata.name": "memeloop-workspace-control"
                }},
                "podSelector": {"matchLabels": {
                    "app.kubernetes.io/name": "memeloop-workspace-control",
                    "app.kubernetes.io/instance": "mwc-refresh-test"
                }}
            }],
            "ports": [{"protocol": "TCP", "port": 8082}]
        })
    );
}

#[test]
fn disabled_or_unsupported_workspaces_get_no_projection_or_api_egress() {
    let (mut builder, mut workspace) = fixture();
    workspace.template.egress_policy = EgressPolicy::InternetOnly;
    for (domain, restricted, endpoint) in [
        (true, false, None),
        (false, false, Some(API)),
        (true, true, Some(API)),
    ] {
        builder.port_mapping_domain = domain.then(|| "apps.example".to_owned());
        workspace.template.restricted_ssh = restricted;
        let desired = builder
            .build_with_port_api(&workspace, &ResolvedPlacement::default(), endpoint)
            .unwrap();
        let template = desired.stateful_set.spec.unwrap().template;
        let annotations = template.metadata.unwrap().annotations.unwrap();
        assert!(!annotations.contains_key("workspace.memeloop.dev/port-api-endpoint"));
        assert!(!annotations.contains_key("workspace.memeloop.dev/port-api-guide"));
        let pod = template.spec.unwrap();
        assert!(pod.volumes.unwrap().iter().all(|v| v.name != "mwc-ports"));
        let rules = desired.network_policy.spec.unwrap().egress.unwrap();
        let mut ports = rules.iter().flat_map(|rule| rule.ports.iter().flatten());
        assert!(ports.all(|port| port.port != Some(IntOrString::Int(8082))));
    }
}
