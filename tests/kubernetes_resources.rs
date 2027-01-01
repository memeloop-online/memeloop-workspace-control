use memeloop_workspace_control::{
    injections::{InjectionItem, InjectionKind, InjectionValue, resolve_injections},
    kubernetes::{
        BuildError, InternetEgressConfig, ORGANIZATION_ID_LABEL, OWNER_INSTALLATION_LABEL,
        OWNER_USER_ID_LABEL, OwnershipError, ResolvedPlacement, ResourceBuilder,
        STORAGE_ROLE_LABEL, TEMPLATE_ID_LABEL, TtydMtlsConfig, WORKSPACE_ID_LABEL,
    },
    quota::Resources,
    templates::{EgressPolicy, WorkspaceTemplateSpec},
    workspace_runtime::{WorkspaceRuntimeIdentity, WorkspaceRuntimeNames},
    workspaces::{AccessMode, Workspace, WorkspaceHomeVolumeBinding, WorkspaceState},
};
use std::collections::BTreeMap;
use uuid::Uuid;

#[path = "kubernetes_resources/gpu.rs"]
mod gpu;

fn builder() -> ResourceBuilder {
    ResourceBuilder {
        installation_id: "public-a".parse().unwrap(),
        ttyd_image: "tsl0922/ttyd:1.7.7".to_owned(),
        buildkit_image: "moby/buildkit:test".to_owned(),
        gpu_by_node: Default::default(),
        ttyd_mtls: None,
        higress_namespace: "higress-system".to_owned(),
        higress_pod_labels: std::collections::BTreeMap::from([(
            "app.kubernetes.io/name".to_owned(),
            "higress-gateway".to_owned(),
        )]),
        higress_source_cidrs: vec!["192.0.2.6/31".to_owned()],
        internet_egress: Some(
            InternetEgressConfig::new(
                "kube-system".to_owned(),
                BTreeMap::from([("k8s-app".to_owned(), "kube-dns".to_owned())]),
                Vec::new(),
            )
            .unwrap(),
        ),
        jump_host_namespace: "workspace-access".to_owned(),
        jump_host_pod_labels: std::collections::BTreeMap::from([(
            "app.kubernetes.io/name".to_owned(),
            "mwc-ssh-jump".to_owned(),
        )]),
        storage_class_name: Some("managed-delete".to_owned()),
        scratch_storage_class_name: Some("local-nvme-scratch".to_owned()),
        web_shell_domain: Some("shell.example.com".to_owned()),
        port_mapping_domain: Some("ports.example.com".to_owned()),
        higress_gateway_name: "higress-gateway".to_owned(),
        higress_https_section_name: "https".to_owned(),
        internal_ssh_node_port_enabled: false,
        internal_ssh_via_jump: false,
    }
}

fn workspace(state: WorkspaceState) -> Workspace {
    let id = Uuid::parse_str("00000000-0000-7000-8000-00000001abcd").unwrap();
    let short_id = "800000000001abcd".to_owned();
    Workspace {
        id,
        short_id: short_id.clone(),
        organization_id: Uuid::now_v7(),
        owner_id: Uuid::now_v7(),
        name: "test-workspace".to_owned(),
        template_id: Some(Uuid::now_v7()),
        home_volume_binding: None,
        scratch_volume_binding: None,
        node_pool: "default".to_owned(),
        node_name: None,
        runtime: WorkspaceRuntimeIdentity::new(id, &short_id).unwrap(),
        template: WorkspaceTemplateSpec::standard(
            "registry.example/workspace:1",
            AccessMode::Public,
            Resources {
                cpu_millis: 2_000,
                memory_mib: 4_096,
                gpu_count: 0,
                disk_gib: 50,
            },
        ),
        state,
        generation: 1,
        created_at: 1,
        updated_at: 1,
    }
}

#[test]
fn restricted_ssh_init_and_gateway_can_burst_without_increasing_requests() {
    let mut workspace = workspace(WorkspaceState::Ready);
    workspace.template.restricted_ssh = true;
    workspace.template.cpu_overcommit_ratio = Some(2);
    let rendered = builder().build(&workspace).unwrap();
    let pod = rendered.stateful_set.spec.unwrap().template.spec.unwrap();
    let init = &pod.init_containers.as_ref().unwrap()[0];
    let gateway = &pod.containers[1];
    assert_eq!(init.name, "workspace-scratch-init");
    assert_eq!(gateway.name, "ssh-gateway");
    for container in [init, gateway] {
        let resources = container.resources.as_ref().unwrap();
        let requests = resources.requests.as_ref().unwrap();
        let limits = resources.limits.as_ref().unwrap();
        assert_eq!(requests["cpu"].0, "5m");
        assert_eq!(requests["memory"].0, "16Mi");
        assert_eq!(limits["cpu"].0, "500m");
        assert_eq!(limits["memory"].0, "64Mi");
    }
}

#[test]
fn restricted_ssh_keeps_the_platform_host_key_outside_the_login_container() {
    let mut workspace = workspace(WorkspaceState::Ready);
    workspace.template.restricted_ssh = true;
    let rendered = builder().build(&workspace).unwrap();
    assert!(rendered.web_shell_ingress.is_none());
    assert_eq!(rendered.service.spec.unwrap().ports.unwrap().len(), 1);

    let pod = rendered.stateful_set.spec.unwrap().template.spec.unwrap();
    let security = pod.security_context.as_ref().unwrap();
    assert_eq!(security.run_as_non_root, Some(true));
    assert_eq!(security.fs_group, Some(1000));
    assert_eq!(
        security.seccomp_profile.as_ref().unwrap().type_,
        "RuntimeDefault"
    );
    assert_eq!(pod.automount_service_account_token, Some(false));
    assert_ne!(pod.share_process_namespace, Some(true));
    let mounts = |container: &k8s_openapi::api::core::v1::Container, name: &str| {
        container
            .volume_mounts
            .iter()
            .flatten()
            .any(|mount| mount.name == name)
    };
    assert!(mounts(&pod.containers[1], "ssh-identity"));
    assert!(!mounts(&pod.containers[1], "runtime-ssh"));
    assert!(!mounts(&pod.containers[0], "ssh-identity"));
    assert!(!mounts(&pod.containers[0], "restricted-ssh-gateway"));
    assert!(
        pod.containers[0]
            .volume_mounts
            .iter()
            .flatten()
            .any(|mount| {
                mount.mount_path == "/run/lock"
                    && mount.name == "workspace-scratch"
                    && mount.sub_path.as_deref() == Some("run-lock")
            })
    );
    assert!(
        !pod.containers[1]
            .volume_mounts
            .iter()
            .flatten()
            .any(|mount| { mount.mount_path == "/run/lock" })
    );
    for container in pod
        .containers
        .iter()
        .chain(pod.init_containers.iter().flatten())
    {
        let security = container.security_context.as_ref().unwrap();
        assert_eq!(security.allow_privilege_escalation, Some(false));
        assert_eq!(
            security
                .capabilities
                .as_ref()
                .unwrap()
                .drop
                .as_ref()
                .unwrap()[0],
            "ALL"
        );
    }
}

#[test]
fn export_regular_root_fixture() {
    let Some(path) = std::env::var_os("MWC_RESTRICTED_SSH_ROOT_FIXTURE") else {
        return;
    };
    let mut workspace = workspace(WorkspaceState::Ready);
    workspace.template.image = std::env::var("MWC_RESTRICTED_SSH_IMAGE").unwrap();
    let regular = builder().build(&workspace).unwrap();
    std::fs::write(path, serde_json::to_vec(&regular.stateful_set).unwrap()).unwrap();
}

fn second_workspace(short_id: &str, id: Uuid) -> Workspace {
    let mut workspace = workspace(WorkspaceState::Ready);
    workspace.id = id;
    workspace.short_id = short_id.to_owned();
    workspace.runtime = WorkspaceRuntimeIdentity::new(id, short_id).unwrap();
    workspace.template.access_mode = AccessMode::Internal;
    workspace.template.cluster_access = true;
    workspace
}

fn runtime_names(workspace: &Workspace) -> WorkspaceRuntimeNames {
    WorkspaceRuntimeNames::for_workspace(
        &"public-a".parse().unwrap(),
        &workspace.runtime,
        &workspace.short_id,
    )
    .unwrap()
}

fn metadata_name(metadata: &k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta) -> &str {
    metadata.name.as_deref().unwrap()
}

#[test]
fn manual_only_hosts_apply_to_new_workspaces_without_changing_existing_placement() {
    let mut workspace = workspace(WorkspaceState::Ready);
    let builder = builder();
    let pool = ResolvedPlacement {
        selector: BTreeMap::from([("workspace-pool".to_owned(), "dev".to_owned())]),
        required_hosts: vec!["haixia".to_owned(), "westlake".to_owned()],
        preferred_hosts: vec!["haixia".to_owned()],
    };
    let render = |workspace: &Workspace, placement: &ResolvedPlacement| {
        let pod = builder
            .build_with_placement(workspace, placement)
            .unwrap()
            .stateful_set
            .spec
            .unwrap()
            .template
            .spec
            .unwrap();
        // The scheduler must still place the Pod and bind its local PVCs.
        assert!(pod.node_name.is_none());
        serde_json::to_value(pod).unwrap()
    };
    let required = |pod: serde_json::Value| {
        pod["affinity"]["nodeAffinity"]["requiredDuringSchedulingIgnoredDuringExecution"]
            ["nodeSelectorTerms"]
            .clone()
    };
    let westlake_pool = ResolvedPlacement {
        required_hosts: vec!["westlake".to_owned()],
        ..Default::default()
    };
    assert_eq!(
        required(render(&workspace, &westlake_pool)),
        serde_json::json!([{"matchExpressions": [
            {"key": "kubernetes.io/hostname", "operator": "In", "values": ["westlake"]}
        ]}])
    );
    workspace.template.automatic_excluded_hosts = vec!["westlake".to_owned()];
    let pool_pod = render(&workspace, &pool);
    assert_eq!(pool_pod["nodeSelector"], serde_json::json!(pool.selector));
    assert_eq!(
        required(pool_pod),
        serde_json::json!([{"matchExpressions": [
            {"key": "kubernetes.io/hostname", "operator": "In", "values": ["haixia", "westlake"]},
            {"key": "kubernetes.io/hostname", "operator": "NotIn", "values": ["westlake"]}
        ]}])
    );
    assert_eq!(
        required(render(&workspace, &ResolvedPlacement::default())),
        serde_json::json!([{"matchExpressions": [
            {"key": "kubernetes.io/hostname", "operator": "NotIn", "values": ["westlake"]}
        ]}])
    );

    workspace.node_name = Some("westlake".to_owned());
    let node_pod = render(&workspace, &pool);
    assert_eq!(node_pod["nodeSelector"], serde_json::json!(pool.selector));
    assert_eq!(
        required(node_pod),
        serde_json::json!([{"matchExpressions": [
            {"key": "kubernetes.io/hostname", "operator": "In", "values": ["haixia", "westlake"]},
            {"key": "kubernetes.io/hostname", "operator": "In", "values": ["westlake"]}
        ]}])
    );
}

#[test]
fn longhorn_opt_in_changes_only_the_unbound_home_storage_class() {
    let mut workspace = workspace(WorkspaceState::Ready);
    let local = builder().build(&workspace).unwrap().stateful_set;
    let local_spec = local.spec.as_ref().unwrap();
    assert_eq!(
        local_spec.volume_claim_templates.as_ref().unwrap()[0]
            .spec
            .as_ref()
            .unwrap()
            .storage_class_name
            .as_deref(),
        Some("managed-delete")
    );

    workspace.template.storage_policy.use_longhorn = true;
    let mut replicated = builder().build(&workspace).unwrap().stateful_set;
    let replicated_claim = &mut replicated
        .spec
        .as_mut()
        .unwrap()
        .volume_claim_templates
        .as_mut()
        .unwrap()[0];
    assert_eq!(
        replicated_claim
            .spec
            .as_ref()
            .unwrap()
            .storage_class_name
            .as_deref(),
        Some("longhorn")
    );
    // Every other resource, including the local scratch claim, is identical.
    replicated_claim.spec.as_mut().unwrap().storage_class_name = Some("managed-delete".to_owned());
    assert_eq!(replicated, local);
}

#[test]
fn bound_home_uses_only_the_persisted_claim_and_preserves_scratch() {
    let builder = builder();
    let mut workspace = workspace(WorkspaceState::Ready);
    workspace.template.resources.disk_gib = 20;
    let unbound = builder
        .build(&workspace)
        .unwrap()
        .stateful_set
        .spec
        .unwrap();
    let unbound_volumes = unbound.template.spec.unwrap().volumes.unwrap();
    workspace.template.storage_policy.use_longhorn = true;
    workspace.home_volume_binding = Some(WorkspaceHomeVolumeBinding {
        namespace: workspace.runtime.namespace().to_owned(),
        claim_name: "existing-home-20gi".to_owned(),
        claim_uid: "persistent-home-uid".to_owned(),
        capacity_gib: 20,
    });
    for state in [
        WorkspaceState::Ready,
        WorkspaceState::Starting,
        WorkspaceState::Restarting,
        WorkspaceState::Stopped,
    ] {
        workspace.state = state;
        let spec = builder
            .build(&workspace)
            .unwrap()
            .stateful_set
            .spec
            .unwrap();
        assert!(spec.volume_claim_templates.is_none());
        let pod = spec.template.spec.unwrap();
        let mut volumes = pod.volumes.unwrap();
        let home_index = volumes
            .iter()
            .position(|volume| volume.name == "workspace-data")
            .unwrap();
        let home = volumes.remove(home_index);
        assert_eq!(home.name, "workspace-data");
        assert_eq!(
            home.persistent_volume_claim.unwrap().claim_name,
            "existing-home-20gi"
        );
        assert_eq!(volumes, unbound_volumes);
        let mounts = pod.containers[0].volume_mounts.as_ref().unwrap();
        assert!(mounts.iter().any(|mount| {
            mount.mount_path == "/workspace"
                && mount.name == "workspace-data"
                && mount.sub_path.is_none()
        }));
        assert!(mounts.iter().any(|mount| {
            mount.mount_path == "/tmp"
                && mount.name == "workspace-scratch"
                && mount.sub_path.as_deref() == Some("tmp")
        }));
    }
}

#[test]
fn invalid_home_binding_never_renders_a_generated_claim_template() {
    let builder = builder();
    let mut workspace = workspace(WorkspaceState::Ready);
    workspace.template.resources.disk_gib = 100;
    workspace.home_volume_binding = Some(WorkspaceHomeVolumeBinding {
        namespace: workspace.runtime.namespace().to_owned(),
        claim_name: "existing-home-20gi".to_owned(),
        claim_uid: "persistent-home-uid".to_owned(),
        capacity_gib: 20,
    });
    assert!(matches!(
        builder.build(&workspace),
        Err(BuildError::HomeVolumeCapacityMismatch)
    ));
    workspace.template.resources.disk_gib = 20;
    workspace.home_volume_binding.as_mut().unwrap().namespace = "another-namespace".to_owned();
    assert!(matches!(
        builder.build(&workspace),
        Err(BuildError::HomeVolumeNamespaceMismatch)
    ));
    workspace.home_volume_binding.as_mut().unwrap().namespace =
        workspace.runtime.namespace().to_owned();
    workspace
        .home_volume_binding
        .as_mut()
        .unwrap()
        .claim_uid
        .clear();
    assert!(matches!(
        builder.build(&workspace),
        Err(BuildError::InvalidHomeVolumeIdentity)
    ));
    workspace.home_volume_binding = None;
    let spec = builder
        .build(&workspace)
        .unwrap()
        .stateful_set
        .spec
        .unwrap();
    assert_eq!(spec.volume_claim_templates.unwrap().len(), 1);
}

#[test]
fn ttyd_mtls_is_complete_and_isolated_to_the_ttyd_container() {
    let workspace = workspace(WorkspaceState::Ready);
    let mut resource_builder = builder();
    resource_builder.ttyd_mtls = Some(
        TtydMtlsConfig::new(
            "ttyd-server-tls".to_owned(),
            "ttyd-client-ca".to_owned(),
            "higress-system".to_owned(),
            "ttyd-client".to_owned(),
        )
        .unwrap(),
    );
    let resources = resource_builder.build(&workspace).unwrap();
    let pod = resources
        .stateful_set
        .spec
        .as_ref()
        .unwrap()
        .template
        .spec
        .as_ref()
        .unwrap();
    let ttyd = pod
        .containers
        .iter()
        .find(|container| container.name == "ttyd")
        .unwrap();
    let args = ttyd.args.as_ref().unwrap();
    let ssl_index = args
        .iter()
        .position(|argument| argument == "--ssl")
        .unwrap();
    assert_eq!(args[ssl_index + 1], "--ssl-cert");
    assert!(args.contains(&"/etc/mwc-ttyd-tls/tls.key".to_owned()));
    assert!(args.contains(&"/etc/mwc-ttyd-tls/ca.crt".to_owned()));
    assert!(ttyd.volume_mounts.as_ref().unwrap().iter().any(|mount| {
        mount.name == "ttyd-tls"
            && mount.mount_path == "/etc/mwc-ttyd-tls"
            && mount.read_only == Some(true)
    }));
    assert!(
        !pod.containers
            .iter()
            .find(|container| container.name == "workspace")
            .unwrap()
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .any(|mount| mount.name == "ttyd-tls")
    );
    let tls_volume = pod
        .volumes
        .as_ref()
        .unwrap()
        .iter()
        .find(|volume| volume.name == "ttyd-tls")
        .unwrap();
    let projected = tls_volume.projected.as_ref().unwrap();
    assert_eq!(projected.default_mode, Some(0o400));
    let sources = projected.sources.as_ref().unwrap();
    assert_eq!(sources.len(), 2);
    let server_secret = sources[0].secret.as_ref().unwrap();
    assert_eq!(server_secret.name, "ttyd-server-tls");
    assert_eq!(server_secret.optional, None);
    assert_eq!(
        server_secret
            .items
            .as_ref()
            .unwrap()
            .iter()
            .map(|item| (item.key.as_str(), item.path.as_str(), item.mode))
            .collect::<Vec<_>>(),
        [
            ("tls.crt", "tls.crt", Some(0o400)),
            ("tls.key", "tls.key", Some(0o400)),
        ]
    );
    let client_ca_secret = sources[1].secret.as_ref().unwrap();
    assert_eq!(client_ca_secret.name, "ttyd-client-ca");
    assert_eq!(client_ca_secret.optional, None);
    assert_eq!(
        client_ca_secret
            .items
            .as_ref()
            .unwrap()
            .iter()
            .map(|item| (item.key.as_str(), item.path.as_str(), item.mode))
            .collect::<Vec<_>>(),
        [("ca.crt", "ca.crt", Some(0o400))]
    );

    let annotations = resources
        .web_shell_ingress
        .unwrap()
        .metadata
        .annotations
        .unwrap();
    assert_eq!(
        annotations["nginx.ingress.kubernetes.io/backend-protocol"],
        "HTTPS"
    );
    assert_eq!(
        annotations["nginx.ingress.kubernetes.io/proxy-ssl-secret"],
        "higress-system/ttyd-client"
    );
    assert_eq!(
        annotations["nginx.ingress.kubernetes.io/proxy-ssl-verify"],
        "on"
    );
    assert_eq!(
        annotations["nginx.ingress.kubernetes.io/proxy-ssl-name"],
        "w-800000000001abcd.memeloop-workspace-control.svc.cluster.local"
    );
    let filter = serde_json::to_value(resources.web_shell_envoy_filter.unwrap()).unwrap();
    let patch = &filter["spec"]["configPatches"][0];
    assert_eq!(patch["match"]["context"], "GATEWAY");
    assert_eq!(patch["match"]["cluster"]["portNumber"], 7681);
    assert_eq!(
        patch["match"]["cluster"]["service"],
        "w-800000000001abcd.memeloop-workspace-control.svc.cluster.local"
    );
    assert_eq!(
        patch["patch"]["value"]["transport_socket"]["typed_config"]["common_tls_context"]["combined_validation_context"]
            ["default_validation_context"]["match_typed_subject_alt_names"][0]["matcher"]["exact"],
        "w-800000000001abcd.memeloop-workspace-control.svc.cluster.local"
    );
    assert_eq!(
        patch["patch"]["value"]["transport_socket"]["typed_config"]["common_tls_context"]["combined_validation_context"]
            ["validation_context_sds_secret_config"]["name"],
        "kubernetes-ingress://Kubernetes/higress-system/ttyd-client-cacert"
    );
    assert!(
        !patch
            .to_string()
            .contains("tls_certificate_sds_secret_configs")
    );
}

#[test]
fn ttyd_mtls_requires_the_configured_gateway_namespace_and_selector() {
    let workspace = workspace(WorkspaceState::Ready);
    let mut resource_builder = builder();
    resource_builder.ttyd_mtls = Some(
        TtydMtlsConfig::new(
            "server".into(),
            "client-ca".into(),
            "other-gateway".into(),
            "client".into(),
        )
        .unwrap(),
    );
    assert!(matches!(
        resource_builder.build(&workspace),
        Err(BuildError::TtydMtlsGatewayNamespaceMismatch)
    ));
    resource_builder.ttyd_mtls = Some(
        TtydMtlsConfig::new(
            "server".into(),
            "client-ca".into(),
            "higress-system".into(),
            "client".into(),
        )
        .unwrap(),
    );
    resource_builder.higress_pod_labels.clear();
    assert!(matches!(
        resource_builder.build(&workspace),
        Err(BuildError::TtydMtlsGatewaySelectorMissing)
    ));
}

fn node_template(image: &str, resources: Resources) -> WorkspaceTemplateSpec {
    let mut template = WorkspaceTemplateSpec::standard(image, AccessMode::Public, resources);
    template.workspace_user = "user".to_owned();
    template.workspace_home = "/home/user".to_owned();
    template.buildkit = true;
    template.pod_requests.cpu_millis = 1_000;
    template.pod_requests.memory_mib = 1_024;
    template
}

fn rust_template(image: &str, resources: Resources) -> WorkspaceTemplateSpec {
    let mut template = WorkspaceTemplateSpec::standard(image, AccessMode::Public, resources);
    template.workspace_user = "user".to_owned();
    template.workspace_home = "/home/user".to_owned();
    template.buildkit = true;
    template.pod_requests.cpu_millis = 2_000;
    template.pod_requests.memory_mib = 4_096;
    template
}

#[test]
fn workspace_generation_changes_the_pod_template_for_restart() {
    let mut first = workspace(WorkspaceState::Ready);
    first.generation = 7;
    let mut restarted = first.clone();
    restarted.generation = 8;
    restarted.state = WorkspaceState::Restarting;

    let first_template = builder()
        .build(&first)
        .unwrap()
        .stateful_set
        .spec
        .unwrap()
        .template;
    let restarted_template = builder()
        .build(&restarted)
        .unwrap()
        .stateful_set
        .spec
        .unwrap()
        .template;

    assert_ne!(first_template.metadata, restarted_template.metadata);
    assert_eq!(
        restarted_template.metadata.unwrap().annotations.unwrap()["workspace.memeloop.dev/generation"],
        "8"
    );
}

#[test]
fn workspace_pod_uses_the_template_runtime_class_without_a_fallback() {
    let mut sandboxed = workspace(WorkspaceState::Ready);
    sandboxed.template.runtime_class_name = Some("gvisor-sandbox".to_owned());
    let pod = builder()
        .build(&sandboxed)
        .unwrap()
        .stateful_set
        .spec
        .unwrap()
        .template
        .spec
        .unwrap();
    assert_eq!(pod.runtime_class_name.as_deref(), Some("gvisor-sandbox"));

    let standard_pod = builder()
        .build(&workspace(WorkspaceState::Ready))
        .unwrap()
        .stateful_set
        .spec
        .unwrap()
        .template
        .spec
        .unwrap();
    assert_eq!(standard_pod.runtime_class_name, None);
    for spec in [&pod, &standard_pod] {
        let mounts = spec
            .containers
            .iter()
            .find(|container| container.name == "workspace")
            .unwrap()
            .volume_mounts
            .as_ref()
            .unwrap();
        for path in ["/tmp", "/var/tmp"] {
            assert!(mounts.iter().any(|mount| {
                mount.mount_path == path
                    && mount.name == "workspace-scratch"
                    && mount.sub_path.as_deref() == Some("tmp")
            }));
        }
    }
}

#[test]
fn unrestricted_egress_keeps_the_existing_ingress_only_policy() {
    let mut unconfigured = builder();
    unconfigured.internet_egress = None;
    let policy = unconfigured
        .build(&workspace(WorkspaceState::Ready))
        .unwrap()
        .network_policy;
    let spec = policy.spec.unwrap();
    assert_eq!(spec.policy_types.unwrap(), vec!["Ingress"]);
    assert_eq!(spec.egress, None);
}

#[test]
fn internet_only_egress_allows_selected_dns_and_public_addresses_only() {
    let mut sandboxed = workspace(WorkspaceState::Ready);
    sandboxed.template.egress_policy = EgressPolicy::InternetOnly;
    let mut egress_builder = builder();
    egress_builder.internet_egress = Some(
        InternetEgressConfig::new(
            "platform-dns".to_owned(),
            BTreeMap::from([("app".to_owned(), "resolver".to_owned())]),
            vec![
                "198.51.100.25/32".parse().unwrap(),
                "2001:db8:ffff::/48".parse().unwrap(),
            ],
        )
        .unwrap(),
    );
    let policy = egress_builder.build(&sandboxed).unwrap().network_policy;
    let spec = policy.spec.unwrap();
    assert_eq!(spec.policy_types.unwrap(), vec!["Ingress", "Egress"]);
    let egress = spec.egress.unwrap();
    assert_eq!(egress.len(), 3);

    let dns = &egress[0];
    let dns_peer = &dns.to.as_ref().unwrap()[0];
    assert_eq!(
        dns_peer
            .namespace_selector
            .as_ref()
            .unwrap()
            .match_labels
            .as_ref()
            .unwrap()["kubernetes.io/metadata.name"],
        "platform-dns"
    );
    assert_eq!(
        dns_peer
            .pod_selector
            .as_ref()
            .unwrap()
            .match_labels
            .as_ref()
            .unwrap()["app"],
        "resolver"
    );
    let dns_ports = dns.ports.as_ref().unwrap();
    assert_eq!(dns_ports.len(), 2);
    assert!(dns_ports.iter().all(|port| port.port
        == Some(k8s_openapi::apimachinery::pkg::util::intstr::IntOrString::Int(53))));
    assert!(
        dns_ports
            .iter()
            .any(|port| port.protocol.as_deref() == Some("UDP"))
    );
    assert!(
        dns_ports
            .iter()
            .any(|port| port.protocol.as_deref() == Some("TCP"))
    );

    let ipv4 = egress[1].to.as_ref().unwrap()[0].ip_block.as_ref().unwrap();
    assert_eq!(ipv4.cidr, "0.0.0.0/0");
    let ipv4_except = ipv4.except.as_ref().unwrap();
    assert!(ipv4_except.contains(&"10.0.0.0/8".to_owned()));
    assert!(ipv4_except.contains(&"100.64.0.0/10".to_owned()));
    assert!(ipv4_except.contains(&"198.51.100.25/32".to_owned()));

    let ipv6 = egress[2].to.as_ref().unwrap()[0].ip_block.as_ref().unwrap();
    assert_eq!(ipv6.cidr, "2000::/3");
    let ipv6_except = ipv6.except.as_ref().unwrap();
    assert!(ipv6_except.contains(&"2001::/23".to_owned()));
    assert!(ipv6_except.contains(&"2001:db8::/32".to_owned()));
    assert!(ipv6_except.contains(&"2001:db8:ffff::/48".to_owned()));
}

#[test]
fn internet_only_egress_fails_closed_without_dns_configuration() {
    let mut sandboxed = workspace(WorkspaceState::Ready);
    sandboxed.template.egress_policy = EgressPolicy::InternetOnly;
    let mut unconfigured = builder();
    unconfigured.internet_egress = None;
    assert!(matches!(
        unconfigured.build(&sandboxed),
        Err(BuildError::InternetEgressNotConfigured)
    ));
}

#[test]
fn operator_block_covering_a_public_allow_removes_that_allow_rule() {
    let mut sandboxed = workspace(WorkspaceState::Ready);
    sandboxed.template.egress_policy = EgressPolicy::InternetOnly;
    let mut egress_builder = builder();
    egress_builder.internet_egress = Some(
        InternetEgressConfig::new(
            "kube-system".to_owned(),
            BTreeMap::from([("k8s-app".to_owned(), "kube-dns".to_owned())]),
            vec!["0.0.0.0/0".parse().unwrap(), "::/0".parse().unwrap()],
        )
        .unwrap(),
    );
    let egress = egress_builder
        .build(&sandboxed)
        .unwrap()
        .network_policy
        .spec
        .unwrap()
        .egress
        .unwrap();
    assert_eq!(egress.len(), 1, "only DNS remains allowed");

    egress_builder
        .internet_egress
        .as_mut()
        .unwrap()
        .additional_blocked_cidrs = vec!["2000::/2".parse().unwrap()];
    let egress = egress_builder
        .build(&sandboxed)
        .unwrap()
        .network_policy
        .spec
        .unwrap()
        .egress
        .unwrap();
    assert_eq!(egress.len(), 2);
    assert_eq!(
        egress[1].to.as_ref().unwrap()[0]
            .ip_block
            .as_ref()
            .unwrap()
            .cidr,
        "0.0.0.0/0"
    );
}

#[test]
fn egress_dns_configuration_rejects_an_empty_selector_or_invalid_namespace() {
    assert!(
        InternetEgressConfig::new("Bad.Namespace".to_owned(), BTreeMap::new(), Vec::new()).is_err()
    );
    assert!(
        InternetEgressConfig::new("kube-system".to_owned(), BTreeMap::new(), Vec::new()).is_err()
    );
}

#[test]
fn observability_labels_do_not_change_statefulset_immutable_fields() {
    let workspace = workspace(WorkspaceState::Ready);
    let stateful_set = builder().build(&workspace).unwrap().stateful_set;
    let spec = stateful_set.spec.unwrap();
    let selector = spec.selector.match_labels.unwrap();
    let pod_labels = spec.template.metadata.unwrap().labels.unwrap();
    let volume_claim_templates = spec.volume_claim_templates.unwrap();
    let claim_labels = volume_claim_templates[0].metadata.labels.as_ref().unwrap();

    assert!(!selector.contains_key(ORGANIZATION_ID_LABEL));
    assert!(!selector.contains_key(OWNER_USER_ID_LABEL));
    assert!(!selector.contains_key(TEMPLATE_ID_LABEL));
    assert_eq!(
        pod_labels[ORGANIZATION_ID_LABEL],
        workspace.organization_id.to_string()
    );
    assert_eq!(
        pod_labels[OWNER_USER_ID_LABEL],
        workspace.owner_id.to_string()
    );
    assert_eq!(
        pod_labels[TEMPLATE_ID_LABEL],
        workspace.template_id.unwrap().to_string()
    );
    assert!(!claim_labels.contains_key(ORGANIZATION_ID_LABEL));
    assert!(!claim_labels.contains_key(OWNER_USER_ID_LABEL));
    assert!(!claim_labels.contains_key(TEMPLATE_ID_LABEL));
}

#[test]
fn runtime_resource_names_are_derived_from_the_workspace_short_id() {
    let mut workspace = workspace(WorkspaceState::Ready);
    workspace.template.access_mode = AccessMode::Internal;
    workspace.template.cluster_access = true;
    let mut resource_builder = builder();
    resource_builder.internal_ssh_node_port_enabled = true;
    let resources = resource_builder.build(&workspace).unwrap();
    let names = runtime_names(&workspace);

    assert_eq!(
        metadata_name(&resources.namespace.metadata),
        "memeloop-workspace-control"
    );
    assert_eq!(
        metadata_name(&resources.stateful_set.metadata),
        names.resources.stateful_set
    );
    assert_eq!(
        metadata_name(&resources.service.metadata),
        names.resources.service
    );
    assert_eq!(
        metadata_name(&resources.internal_ssh_service.as_ref().unwrap().metadata),
        names.resources.ssh_service
    );
    assert_eq!(
        metadata_name(&resources.service_account.as_ref().unwrap().metadata),
        names.resources.service_account
    );
    assert_eq!(
        metadata_name(&resources.cluster_role_binding.as_ref().unwrap().metadata),
        names.cluster_admin_binding_name(&"public-a".parse().unwrap())
    );
    assert_eq!(
        metadata_name(&resources.workspace_config.metadata),
        names.resources.workspace_config
    );
    assert_eq!(
        metadata_name(&resources.ssh_identity.metadata),
        names.resources.ssh_identity_secret
    );
    assert_eq!(
        metadata_name(&resources.network_policy.metadata),
        names.resources.network_policy
    );
    assert_eq!(
        metadata_name(&resources.web_shell_ingress.as_ref().unwrap().metadata),
        names.resources.web_shell_ingress
    );
    assert_eq!(
        metadata_name(&resources.injections.environment_secret.metadata),
        names.resources.environment_secret
    );
    assert_eq!(
        metadata_name(&resources.injections.environment_config_map.metadata),
        names.resources.environment_config_map
    );
    assert_eq!(
        metadata_name(&resources.injections.file_secret.metadata),
        names.resources.files_secret
    );
    assert_eq!(
        metadata_name(&resources.injections.file_config_map.metadata),
        names.resources.files_config_map
    );

    let stateful_spec = resources.stateful_set.spec.as_ref().unwrap();
    assert_eq!(
        stateful_spec.service_name.as_deref(),
        Some(names.resources.service.as_str())
    );
    assert_eq!(
        stateful_spec.volume_claim_templates.as_ref().unwrap()[0]
            .metadata
            .name
            .as_deref(),
        Some(names.resources.data_claim_template.as_str())
    );
    assert_eq!(names.resources.pod_ordinal_zero(), "w-800000000001abcd-0");
    assert_eq!(
        names.resources.data_pvc_ordinal_zero(),
        "workspace-data-w-800000000001abcd-0"
    );
    let pod = stateful_spec.template.spec.as_ref().unwrap();
    assert_eq!(
        pod.service_account_name.as_deref(),
        Some(names.resources.service_account.as_str())
    );
    let ingress_path = &resources
        .web_shell_ingress
        .as_ref()
        .unwrap()
        .spec
        .as_ref()
        .unwrap()
        .rules
        .as_ref()
        .unwrap()[0]
        .http
        .as_ref()
        .unwrap()
        .paths[0];
    assert_eq!(
        ingress_path.path.as_deref(),
        Some(names.web_shell_path().as_str())
    );
    assert_eq!(
        ingress_path.backend.service.as_ref().unwrap().name,
        names.resources.service
    );
}

#[test]
fn prefixed_workspaces_share_a_namespace_without_resource_or_selector_collisions() {
    let first = second_workspace(
        "8000000000000001",
        Uuid::parse_str("018f0000-0000-7000-8000-000000000001").unwrap(),
    );
    let second = second_workspace(
        "8000000000000002",
        Uuid::parse_str("018f0000-0000-7000-8000-000000000002").unwrap(),
    );
    let mut resource_builder = builder();
    resource_builder.internal_ssh_node_port_enabled = true;
    let first_resources = resource_builder.build(&first).unwrap();
    let second_resources = resource_builder.build(&second).unwrap();

    assert_eq!(
        first_resources.namespace.metadata.name,
        second_resources.namespace.metadata.name
    );
    let namespace_labels = first_resources.namespace.metadata.labels.as_ref().unwrap();
    assert_eq!(namespace_labels[OWNER_INSTALLATION_LABEL], "public-a");
    assert_eq!(
        namespace_labels["app.kubernetes.io/managed-by"],
        "memeloop-workspace-control"
    );
    assert_eq!(namespace_labels.len(), 2);
    assert!(!namespace_labels.contains_key("workspace.memeloop.dev/workspace-id"));
    assert!(!namespace_labels.contains_key(ORGANIZATION_ID_LABEL));
    assert!(!namespace_labels.contains_key(OWNER_USER_ID_LABEL));

    let desired_names = |resources: &memeloop_workspace_control::kubernetes::DesiredResources| {
        BTreeMap::from([
            (
                "stateful_set",
                metadata_name(&resources.stateful_set.metadata).to_owned(),
            ),
            (
                "service",
                metadata_name(&resources.service.metadata).to_owned(),
            ),
            (
                "ssh_service",
                metadata_name(&resources.internal_ssh_service.as_ref().unwrap().metadata)
                    .to_owned(),
            ),
            (
                "service_account",
                metadata_name(&resources.service_account.as_ref().unwrap().metadata).to_owned(),
            ),
            (
                "config",
                metadata_name(&resources.workspace_config.metadata).to_owned(),
            ),
            (
                "ssh_identity",
                metadata_name(&resources.ssh_identity.metadata).to_owned(),
            ),
            (
                "environment_secret",
                metadata_name(&resources.injections.environment_secret.metadata).to_owned(),
            ),
            (
                "environment_config",
                metadata_name(&resources.injections.environment_config_map.metadata).to_owned(),
            ),
            (
                "files_secret",
                metadata_name(&resources.injections.file_secret.metadata).to_owned(),
            ),
            (
                "files_config",
                metadata_name(&resources.injections.file_config_map.metadata).to_owned(),
            ),
            (
                "network_policy",
                metadata_name(&resources.network_policy.metadata).to_owned(),
            ),
            (
                "ingress",
                metadata_name(&resources.web_shell_ingress.as_ref().unwrap().metadata).to_owned(),
            ),
        ])
    };
    let first_names = desired_names(&first_resources);
    let second_names = desired_names(&second_resources);
    for key in first_names.keys() {
        assert_ne!(first_names[key], second_names[key], "{key} collided");
    }
    assert_ne!(
        runtime_names(&first).resources.pod_ordinal_zero(),
        runtime_names(&second).resources.pod_ordinal_zero()
    );
    assert_ne!(
        runtime_names(&first).resources.data_pvc_ordinal_zero(),
        runtime_names(&second).resources.data_pvc_ordinal_zero()
    );

    let first_spec = first_resources.stateful_set.spec.as_ref().unwrap();
    let second_spec = second_resources.stateful_set.spec.as_ref().unwrap();
    assert_eq!(
        first_spec.service_name.as_deref(),
        Some(runtime_names(&first).resources.service.as_str())
    );
    assert_eq!(
        second_spec.service_name.as_deref(),
        Some(runtime_names(&second).resources.service.as_str())
    );
    assert_ne!(
        first_spec.selector.match_labels,
        second_spec.selector.match_labels
    );
    assert_eq!(
        first_spec.selector.match_labels.as_ref().unwrap()["workspace.memeloop.dev/workspace-id"],
        first.id.to_string()
    );
    assert_eq!(
        second_spec.selector.match_labels.as_ref().unwrap()["workspace.memeloop.dev/workspace-id"],
        second.id.to_string()
    );

    let first_ingress = first_resources.web_shell_ingress.as_ref().unwrap();
    let path = &first_ingress.spec.as_ref().unwrap().rules.as_ref().unwrap()[0]
        .http
        .as_ref()
        .unwrap()
        .paths[0];
    assert_eq!(
        path.path.as_deref(),
        Some("/shell/public-a-8000000000000001/")
    );
    assert_eq!(
        path.backend.service.as_ref().unwrap().name,
        runtime_names(&first).resources.service
    );
    let pod = first_spec.template.spec.as_ref().unwrap();
    let ttyd = pod
        .containers
        .iter()
        .find(|container| container.name == "ttyd")
        .unwrap();
    let ttyd_args = ttyd.args.as_ref().unwrap();
    assert_eq!(
        ttyd_args[ttyd_args
            .iter()
            .position(|arg| arg == "--base-path")
            .unwrap()
            + 1],
        "/shell/public-a-8000000000000001"
    );
    assert_eq!(
        first_resources
            .cluster_role_binding
            .as_ref()
            .unwrap()
            .metadata
            .name
            .as_deref(),
        Some("mwc-public-a-w-8000000000000001-admin")
    );
}

#[test]
fn internal_workspace_allows_cluster_ssh_without_a_public_jump_host() {
    let mut workspace = workspace(WorkspaceState::Ready);
    workspace.template.access_mode = AccessMode::Internal;
    let mut internal_builder = builder();
    internal_builder.web_shell_domain = None;
    let resources = internal_builder.build(&workspace).unwrap();
    assert!(resources.web_shell_ingress.is_none());
    let ingress = resources.network_policy.spec.unwrap().ingress.unwrap();
    let ssh = ingress
        .iter()
        .find(|rule| {
            rule.ports.as_ref().is_some_and(|ports| {
                ports.iter().any(|port| {
                    port.port
                        == Some(
                            k8s_openapi::apimachinery::pkg::util::intstr::IntOrString::Int(2222),
                        )
                })
            })
        })
        .unwrap();
    let peer = &ssh.from.as_ref().unwrap()[0];
    assert!(peer.namespace_selector.is_some());
    assert!(peer.pod_selector.is_none());
}

#[test]
fn web_shell_allows_configured_host_network_gateway_sources() {
    let resources = builder().build(&workspace(WorkspaceState::Ready)).unwrap();
    let ingress = resources.network_policy.spec.unwrap().ingress.unwrap();
    let ttyd = ingress
        .iter()
        .find(|rule| {
            rule.ports.as_ref().is_some_and(|ports| {
                ports.iter().any(|port| {
                    port.port
                        == Some(
                            k8s_openapi::apimachinery::pkg::util::intstr::IntOrString::Int(7681),
                        )
                })
            })
        })
        .unwrap();
    assert!(ttyd.from.as_ref().unwrap().iter().any(|peer| {
        peer.ip_block
            .as_ref()
            .is_some_and(|block| block.cidr == "192.0.2.6/31")
    }));
}

#[test]
fn configured_tailnet_access_adds_an_ssh_only_automatic_node_port() {
    let mut workspace = workspace(WorkspaceState::Ready);
    workspace.template.access_mode = AccessMode::Internal;
    let mut tailnet_builder = builder();
    tailnet_builder.internal_ssh_node_port_enabled = true;
    let resources = tailnet_builder.build(&workspace).unwrap();

    assert_eq!(
        resources.service.spec.as_ref().unwrap().type_.as_deref(),
        Some("ClusterIP")
    );
    assert_eq!(
        resources
            .service
            .spec
            .as_ref()
            .unwrap()
            .publish_not_ready_addresses,
        Some(true)
    );
    let ssh_service = resources.internal_ssh_service.unwrap();
    let spec = ssh_service.spec.unwrap();
    assert_eq!(spec.type_.as_deref(), Some("NodePort"));
    assert_eq!(spec.publish_not_ready_addresses, Some(true));
    let ports = spec.ports.unwrap();
    assert_eq!(ports.len(), 1, "ttyd must never be published by NodePort");
    assert_eq!(ports[0].name.as_deref(), Some("ssh"));
    assert_eq!(ports[0].port, 2222);
    assert_eq!(ports[0].node_port, None, "Kubernetes assigns the port");

    let ssh_rule = resources
        .network_policy
        .spec
        .unwrap()
        .ingress
        .unwrap()
        .into_iter()
        .find(|rule| {
            rule.ports.as_ref().is_some_and(|ports| {
                ports.iter().any(|port| {
                    port.port
                        == Some(
                            k8s_openapi::apimachinery::pkg::util::intstr::IntOrString::Int(2222),
                        )
                })
            })
        })
        .unwrap();
    assert!(ssh_rule.from.unwrap().iter().any(|peer| {
        peer.ip_block
            .as_ref()
            .is_some_and(|block| block.cidr == "100.64.0.0/10")
    }));
}

#[test]
fn internal_jump_rollout_preserves_direct_access_until_the_host_is_removed() {
    let mut workspace = workspace(WorkspaceState::Ready);
    let mut builder = builder();
    let public = builder.build(&workspace).unwrap();
    workspace.template.access_mode = AccessMode::Internal;
    builder.internal_ssh_node_port_enabled = true;
    let direct = builder.build(&workspace).unwrap();
    builder.internal_ssh_via_jump = true;
    let dual = builder.build(&workspace).unwrap();
    assert!(dual.internal_ssh_service.is_some());
    assert_eq!(dual.internal_ssh_service, direct.internal_ssh_service);
    assert_eq!(dual.network_policy, direct.network_policy);

    builder.internal_ssh_node_port_enabled = false;
    let jump = builder.build(&workspace).unwrap();
    assert!(jump.internal_ssh_service.is_none());
    let spec = jump.network_policy.spec.as_ref().unwrap();
    let ingress = spec.ingress.as_ref().unwrap();
    let original = direct.network_policy.spec.as_ref().unwrap();
    assert_eq!(ingress[0], original.ingress.as_ref().unwrap()[0]);
    let peers = ingress[1].from.as_ref().unwrap();
    assert_eq!(peers.len(), 2);
    workspace.template.access_mode = AccessMode::Public;
    assert_eq!(
        builder.build(&workspace).unwrap().network_policy,
        public.network_policy
    );
    let public_rules = public.network_policy.spec.unwrap().ingress.unwrap();
    let public_peers = public_rules[1].from.as_ref().unwrap();
    assert_eq!(public_peers.len(), 1);
    let selector = public_peers[0].pod_selector.as_ref().unwrap();
    assert_eq!(
        selector.match_labels.as_ref(),
        Some(&builder.jump_host_pod_labels)
    );
    for rendered in [dual, jump] {
        assert_eq!(rendered.stateful_set, direct.stateful_set);
        assert_eq!(rendered.service, direct.service);
        assert_eq!(rendered.ssh_identity, direct.ssh_identity);
    }
}

#[test]
fn tailnet_node_port_is_not_created_for_public_workspaces() {
    let workspace = workspace(WorkspaceState::Ready);
    let mut tailnet_builder = builder();
    tailnet_builder.internal_ssh_node_port_enabled = true;
    assert!(
        tailnet_builder
            .build(&workspace)
            .unwrap()
            .internal_ssh_service
            .is_none()
    );
}

#[test]
fn only_templates_requesting_cluster_access_receive_an_owned_cluster_admin_identity() {
    let mut workspace = workspace(WorkspaceState::Ready);
    workspace.template.cluster_access = true;
    workspace.template.workspace_user = "user".to_owned();
    workspace.template.workspace_home = "/home/user".to_owned();
    let workspace_id = workspace.id;
    let resources = builder().build(&workspace).unwrap();
    let names = runtime_names(&workspace);

    let service_account = resources.service_account.unwrap();
    assert_eq!(
        service_account.metadata.name.as_deref(),
        Some(names.resources.service_account.as_str())
    );
    assert_eq!(
        service_account.metadata.namespace.as_deref(),
        Some(names.namespace.as_str())
    );
    assert_eq!(service_account.automount_service_account_token, Some(true));

    let binding = resources.cluster_role_binding.unwrap();
    assert_eq!(
        binding.metadata.name.as_deref(),
        Some(
            names
                .cluster_admin_binding_name(&"public-a".parse().unwrap())
                .as_str()
        )
    );
    assert_eq!(binding.role_ref.kind, "ClusterRole");
    assert_eq!(binding.role_ref.name, "cluster-admin");
    let subject = &binding.subjects.unwrap()[0];
    assert_eq!(subject.kind, "ServiceAccount");
    assert_eq!(subject.name, names.resources.service_account);
    assert_eq!(subject.namespace.as_deref(), Some(names.namespace.as_str()));
    builder()
        .verify_delete_ownership(&binding.metadata, workspace_id)
        .unwrap();
    assert!(matches!(
        ResourceBuilder {
            installation_id: "other".parse().unwrap(),
            ..builder()
        }
        .verify_delete_ownership(&binding.metadata, workspace_id),
        Err(OwnershipError::LabelMismatch {
            key: OWNER_INSTALLATION_LABEL,
            ..
        })
    ));

    let pod = resources.stateful_set.spec.unwrap().template.spec.unwrap();
    assert_eq!(
        pod.service_account_name.as_deref(),
        Some(names.resources.service_account.as_str())
    );
    assert_eq!(pod.automount_service_account_token, Some(true));
    let workspace_container = pod
        .containers
        .iter()
        .find(|container| container.name == "workspace")
        .unwrap();
    let environment = workspace_container.env.as_ref().unwrap();
    assert!(environment.iter().any(|variable| {
        variable.name == "PATH"
            && variable
                .value
                .as_deref()
                .is_some_and(|value| value.contains("/usr/local/cargo/bin"))
    }));
    assert!(
        !environment
            .iter()
            .any(|variable| variable.name == "RUSTUP_HOME")
    );
    assert!(environment.iter().any(|variable| {
        variable.name == "MWC_IN_CLUSTER_KUBECONFIG" && variable.value.as_deref() == Some("true")
    }));
    assert!(environment.iter().any(|variable| {
        variable.name == "KUBECONFIG"
            && variable.value.as_deref() == Some("/run/mwc-ssh/kubeconfig")
    }));
    let config = resources.workspace_config.data.as_ref().unwrap();
    assert!(config["sshd_config"].contains("\"KUBECONFIG=/run/mwc-ssh/kubeconfig\""));
    assert!(config["mwc-workspace-bootstrap"].contains("server: https://kubernetes.default.svc"));
    assert!(
        config["mwc-workspace-bootstrap"]
            .contains("tokenFile: /var/run/secrets/kubernetes.io/serviceaccount/token")
    );
}

#[test]
fn templates_without_cluster_access_never_receive_a_service_account_token() {
    for (name, template) in [
        (
            "standard",
            WorkspaceTemplateSpec::standard(
                "registry.example/workspace:1",
                AccessMode::Public,
                Resources {
                    cpu_millis: 2_000,
                    memory_mib: 4_096,
                    gpu_count: 0,
                    disk_gib: 50,
                },
            ),
        ),
        (
            "rust",
            rust_template(
                "registry.example/workspace:1",
                Resources {
                    cpu_millis: 6_000,
                    memory_mib: 8_192,
                    gpu_count: 0,
                    disk_gib: 50,
                },
            ),
        ),
        (
            "node",
            node_template(
                "registry.example/workspace:1",
                Resources {
                    cpu_millis: 6_000,
                    memory_mib: 4_096,
                    gpu_count: 0,
                    disk_gib: 50,
                },
            ),
        ),
    ] {
        let mut workspace = workspace(WorkspaceState::Ready);
        workspace.template = template;
        let resources = builder().build(&workspace).unwrap();
        assert!(resources.service_account.is_none(), "{name}");
        assert!(resources.cluster_role_binding.is_none(), "{name}");
        let pod = resources.stateful_set.spec.unwrap().template.spec.unwrap();
        assert_eq!(pod.service_account_name, None, "{name}");
        assert_eq!(pod.automount_service_account_token, Some(false), "{name}");
        let workspace_container = pod
            .containers
            .iter()
            .find(|container| container.name == "workspace")
            .unwrap();
        assert!(
            workspace_container
                .env
                .as_ref()
                .unwrap()
                .iter()
                .any(|variable| {
                    variable.name == "MWC_IN_CLUSTER_KUBECONFIG"
                        && variable.value.as_deref() == Some("false")
                })
        );
        assert!(
            !workspace_container
                .env
                .as_ref()
                .unwrap()
                .iter()
                .any(|variable| variable.name == "KUBECONFIG")
        );
    }
}

#[test]
fn builds_single_replica_workspace_with_standard_components() {
    let workspace = workspace(WorkspaceState::Ready);
    let resources = builder().build(&workspace).unwrap();
    let names = runtime_names(&workspace);
    assert_eq!(
        resources.namespace.metadata.name.as_deref(),
        Some(names.namespace.as_str())
    );
    let namespace_labels = resources.namespace.metadata.labels.as_ref().unwrap();
    assert_eq!(
        namespace_labels["workspace.memeloop.dev/owner-installation"],
        "public-a"
    );
    assert!(!namespace_labels.contains_key("workspace.memeloop.dev/workspace-id"));
    assert!(!namespace_labels.contains_key("workspace.memeloop.dev/organization-id"));
    assert!(!namespace_labels.contains_key("workspace.memeloop.dev/owner-user-id"));
    assert!(!namespace_labels.contains_key("workspace.memeloop.dev/template-id"));
    assert_eq!(
        resources.stateful_set.spec.as_ref().unwrap().replicas,
        Some(1)
    );
    let containers = &resources
        .stateful_set
        .spec
        .as_ref()
        .unwrap()
        .template
        .spec
        .as_ref()
        .unwrap()
        .containers;
    assert_eq!(containers[0].name, "workspace");
    assert_eq!(containers[1].name, "ttyd");
    let ttyd_resources = containers[1].resources.as_ref().unwrap();
    assert_eq!(ttyd_resources.requests.as_ref().unwrap()["cpu"].0, "10m");
    assert_eq!(
        ttyd_resources.requests.as_ref().unwrap()["memory"].0,
        "16Mi"
    );
    assert_eq!(
        containers[1].command.as_deref(),
        Some(["/usr/bin/ttyd".to_owned()].as_slice())
    );
    assert!(
        containers[1]
            .args
            .as_ref()
            .unwrap()
            .contains(&"/usr/bin/ssh".to_owned())
    );
    let ttyd_args = containers[1].args.as_ref().unwrap();
    let base_path_index = ttyd_args
        .iter()
        .position(|argument| argument == "--base-path")
        .unwrap();
    assert_eq!(
        ttyd_args[base_path_index + 1],
        names.web_shell_path().trim_end_matches('/')
    );
    assert_eq!(
        containers[1].volume_mounts.as_ref().unwrap()[0].name,
        "runtime-ssh"
    );
    assert!(
        containers[0]
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .any(|mount| mount.name == "runtime-ssh")
    );
    assert_eq!(
        containers[0].command.as_ref().unwrap()[0],
        "/etc/workspace-platform/mwc-workspace-bootstrap"
    );
    assert_eq!(
        containers[0].args.as_deref(),
        Some(["serve".to_owned()].as_slice())
    );
    assert_eq!(
        resources.workspace_config.data.as_ref().unwrap()["sshd_config"]
            .lines()
            .find(|line| line.starts_with("HostKey")),
        Some("HostKey /run/mwc-ssh/ssh_host_ed25519_key")
    );
    assert!(
        resources.workspace_config.data.as_ref().unwrap()["sshd_config"]
            .contains("StrictModes yes")
    );
    assert_eq!(
        resources.service.spec.as_ref().unwrap().type_.as_deref(),
        Some("ClusterIP")
    );
    let web_shell_ingress = resources.web_shell_ingress.as_ref().unwrap();
    assert_eq!(
        web_shell_ingress.metadata.name.as_deref(),
        Some(names.resources.web_shell_ingress.as_str())
    );
    assert_eq!(
        web_shell_ingress.metadata.namespace.as_deref(),
        Some(names.namespace.as_str())
    );
    let web_shell_labels = web_shell_ingress.metadata.labels.as_ref().unwrap();
    assert_eq!(web_shell_labels[OWNER_INSTALLATION_LABEL], "public-a");
    assert_eq!(
        web_shell_labels["workspace.memeloop.dev/workspace-id"],
        workspace.id.to_string()
    );
    let web_shell_spec = web_shell_ingress.spec.as_ref().unwrap();
    assert_eq!(web_shell_spec.ingress_class_name.as_deref(), Some("nginx"));
    let web_shell_rule = &web_shell_spec.rules.as_ref().unwrap()[0];
    assert_eq!(web_shell_rule.host.as_deref(), Some("shell.example.com"));
    let web_shell_path = &web_shell_rule.http.as_ref().unwrap().paths[0];
    assert_eq!(
        web_shell_path.path.as_deref(),
        Some(names.web_shell_path().as_str())
    );
    assert_eq!(web_shell_path.path_type, "Prefix");
    let web_shell_backend = web_shell_path.backend.service.as_ref().unwrap();
    assert_eq!(web_shell_backend.name, names.resources.service);
    assert_eq!(web_shell_backend.port.as_ref().unwrap().number, Some(7681));
    let ingress = resources.network_policy.spec.unwrap().ingress.unwrap();
    assert!(ingress.iter().all(|rule| {
        let peer = &rule.from.as_ref().unwrap()[0];
        peer.namespace_selector.is_some() && peer.pod_selector.is_some()
    }));
}

#[test]
fn workspace_main_prepares_cold_layout_without_bootstrap_init() {
    for buildkit in [false, true] {
        let mut workspace = workspace(WorkspaceState::Ready);
        workspace.template.buildkit = buildkit;
        workspace.template.codex_daemon_uid = Some(1000);
        assert_eq!(workspace.template.workspace_user, "workspace");
        assert_eq!(workspace.template.workspace_home, "/workspace");
        let resources = builder().build(&workspace).unwrap();
        let pod = resources.stateful_set.spec.unwrap().template.spec.unwrap();
        let main = pod
            .containers
            .iter()
            .find(|container| container.name == "workspace")
            .unwrap();
        assert_eq!(
            main.command.as_deref(),
            Some(["/etc/workspace-platform/mwc-workspace-bootstrap".to_owned()].as_slice())
        );
        assert_eq!(main.args.as_deref(), Some(["serve".to_owned()].as_slice()));
        let expected = if buildkit {
            vec!["workspace-scratch-init"]
        } else {
            vec![]
        };
        assert_eq!(
            pod.init_containers
                .as_ref()
                .unwrap()
                .iter()
                .map(|container| container.name.as_str())
                .collect::<Vec<_>>(),
            expected
        );
        if let Some(directory) = std::env::var_os("MWC_COLD_START_FIXTURE_DIR") {
            let directory = std::path::Path::new(&directory);
            std::fs::create_dir_all(directory).unwrap();
            std::fs::write(
                directory.join(format!("buildkit-{buildkit}.json")),
                serde_json::to_vec_pretty(&serde_json::json!({
                    "pod": pod,
                    "config": resources.workspace_config.data.unwrap(),
                }))
                .unwrap(),
            )
            .unwrap();
        }
    }
}

#[test]
fn gpu_workspaces_request_the_standard_extended_resource() {
    let builder = builder();
    let mut workspace = workspace(WorkspaceState::Ready);
    workspace.template.resources.gpu_count = 2;

    let resources = builder
        .build(&workspace)
        .unwrap()
        .stateful_set
        .spec
        .unwrap()
        .template
        .spec
        .unwrap()
        .containers
        .into_iter()
        .find(|container| container.name == "workspace")
        .unwrap()
        .resources
        .unwrap();

    assert_eq!(resources.requests.unwrap()["nvidia.com/gpu"].0, "2");
    assert_eq!(resources.limits.unwrap()["nvidia.com/gpu"].0, "2");
}

#[test]
fn node_template_reuses_the_existing_image_with_platform_bootstrap() {
    let mut workspace = workspace(WorkspaceState::Ready);
    workspace.template = node_template(
        "registry.example.invalid/library/node-dev:fixed@sha256:abc",
        Resources {
            cpu_millis: 6_000,
            memory_mib: 4_096,
            gpu_count: 0,
            disk_gib: 30,
        },
    );

    let names = runtime_names(&workspace);
    let resources = builder().build(&workspace).unwrap();
    let pod = resources
        .stateful_set
        .spec
        .as_ref()
        .unwrap()
        .template
        .spec
        .as_ref()
        .unwrap();
    let dev = pod
        .containers
        .iter()
        .find(|container| container.name == "workspace")
        .unwrap();
    assert_eq!(
        dev.image.as_deref(),
        Some(workspace.template.image.as_str())
    );
    assert_eq!(
        dev.command.as_deref(),
        Some(["/etc/workspace-platform/mwc-workspace-bootstrap".to_owned()].as_slice())
    );
    assert_eq!(dev.args.as_deref(), Some(["serve".to_owned()].as_slice()));
    let readiness = dev.readiness_probe.as_ref().unwrap();
    assert_eq!(
        readiness.exec.as_ref().unwrap().command.as_deref(),
        Some(
            [
                "sh".to_owned(),
                "-c".to_owned(),
                r#"test -s /run/mwc-ssh/sshd.pid && IFS= read -r pid < /run/mwc-ssh/sshd.pid && kill -0 "$pid""#
                    .to_owned()
            ]
            .as_slice()
        )
    );
    assert_eq!(readiness.initial_delay_seconds.unwrap_or_default(), 0);
    assert_eq!(readiness.period_seconds, Some(2));
    assert!(dev.volume_mounts.as_ref().unwrap().iter().any(|mount| {
        mount.name == names.resources.data_claim_template && mount.mount_path == "/home/user"
    }));
    let quantities = dev.resources.as_ref().unwrap();
    assert_eq!(quantities.requests.as_ref().unwrap()["cpu"].0, "1000m");
    assert_eq!(quantities.requests.as_ref().unwrap()["memory"].0, "1024Mi");
    assert_eq!(quantities.limits.as_ref().unwrap()["cpu"].0, "6000m");
    assert_eq!(quantities.limits.as_ref().unwrap()["memory"].0, "4096Mi");
    assert!(pod.containers.iter().any(|container| {
        container.name == "buildkitd" && container.image.as_deref() == Some("moby/buildkit:test")
    }));
    let buildkit = pod
        .containers
        .iter()
        .find(|container| container.name == "buildkitd")
        .unwrap();
    assert_eq!(
        buildkit
            .security_context
            .as_ref()
            .unwrap()
            .app_armor_profile
            .as_ref()
            .unwrap()
            .type_,
        "Unconfined"
    );
    let init_containers = pod.init_containers.as_ref().unwrap();
    assert_eq!(init_containers.len(), 1);
    assert_eq!(init_containers[0].name, "workspace-scratch-init");
    assert_eq!(
        buildkit.command.as_ref().unwrap(),
        &["sh".to_owned(), "-c".to_owned()]
    );
    let buildkit_start = &buildkit.args.as_ref().unwrap()[0];
    assert!(buildkit_start.contains("cp /usr/bin/buildctl"));
    assert!(buildkit_start.contains("exec /usr/bin/rootlesskit /usr/bin/buildkitd"));
    assert!(
        resources.workspace_config.data.as_ref().unwrap()["sshd_config"]
            .contains("AllowUsers user")
    );
    assert!(
        resources.workspace_config.data.as_ref().unwrap()["sshd_config"]
            .contains("StrictModes yes")
    );
    let sshd_config = &resources.workspace_config.data.as_ref().unwrap()["sshd_config"];
    assert_eq!(sshd_config.matches("SetEnv ").count(), 1);
    assert!(sshd_config.contains(
        "\"PATH=/run/mwc-buildkit/bin:/home/user/.local/bin:/home/user/.local/share/pnpm:/home/user/.cargo/bin:/usr/local/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin\""
    ));
    assert!(!sshd_config.contains("RUSTUP_HOME="));
    assert!(sshd_config.contains("\"BUILDKIT_HOST=tcp://127.0.0.1:1234\""));
    assert!(
        resources.workspace_config.data.as_ref().unwrap()["mwc-workspace-bootstrap"]
            .contains("workspace image contract requires sshd and jq")
    );
    assert!(
        resources.workspace_config.data.as_ref().unwrap()["mwc-workspace-bootstrap"]
            .contains("install -d -m 1777")
    );
    assert!(
        resources.workspace_config.data.as_ref().unwrap()["mwc-workspace-bootstrap"]
            .contains("$runtime_dir/ssh_host_ed25519_key")
    );
    assert!(
        resources.workspace_config.data.as_ref().unwrap()["mwc-workspace-bootstrap"]
            .contains("usermod -p NP \"$workspace_user\"")
    );
    assert!(
        resources.workspace_config.data.as_ref().unwrap()["mwc-workspace-bootstrap"]
            .contains("install -d -m 0710 -o root -g \"$workspace_group\" \"$runtime_dir\"")
    );
    let bootstrap = &resources.workspace_config.data.as_ref().unwrap()["mwc-workspace-bootstrap"];
    assert!(bootstrap.contains("secret) mode=384"));
    assert!(bootstrap.contains("config_map) mode=420"));
    assert!(bootstrap.contains("prepare_runtime_sshd_config"));
    assert!(bootstrap.contains("PATH|HOME|RUSTUP_HOME|CARGO_HOME|NPM_CONFIG_CACHE|TMPDIR"));
    assert!(bootstrap.contains("$workspace_root/.codex/tmp"));
    assert!(bootstrap.contains("$workspace_root/.codex/.tmp"));
    assert!(bootstrap.contains("$codex_scratch/tmp"));
    assert!(bootstrap.contains("mark_home_degraded"));
    assert!(bootstrap.contains("regenerable_link_best_effort"));
    assert!(bootstrap.contains("release_reserve_if_critical"));
    assert!(bootstrap.contains("exec /usr/sbin/sshd -D -e -f \"$runtime_sshd_config\""));
    assert!(!bootstrap.contains("apt-get"));
}

#[test]
fn temporary_storage_uses_one_workspace_owned_claim_and_isolated_subpaths() {
    let mut workspace = workspace(WorkspaceState::Ready);
    workspace.template.buildkit = true;
    workspace.template.storage_policy.temporary_storage_gib = 26;

    let names = runtime_names(&workspace);
    let resources = builder().build(&workspace).unwrap();
    let claim_template = resources.scratch_claim.as_ref().unwrap();
    let claim_spec = claim_template.spec.as_ref().unwrap();
    let stateful_set = resources.stateful_set.spec.unwrap();
    let durable_claims = stateful_set.volume_claim_templates.as_ref().unwrap();
    assert_eq!(durable_claims.len(), 1);
    assert_eq!(
        durable_claims[0].metadata.name.as_deref(),
        Some(names.resources.data_claim_template.as_str())
    );
    assert_eq!(
        durable_claims[0].metadata.labels.as_ref().unwrap()[STORAGE_ROLE_LABEL],
        "home"
    );
    let pod = stateful_set.template.spec.unwrap();
    let volume = |name: &str| {
        pod.volumes
            .as_ref()
            .unwrap()
            .iter()
            .find(|volume| volume.name == name)
            .unwrap()
    };
    let empty_dir = |name: &str| volume(name).empty_dir.as_ref().unwrap();
    let scratch = volume("workspace-scratch");
    assert!(scratch.empty_dir.is_none());
    assert!(scratch.ephemeral.is_none());
    assert_eq!(
        scratch.persistent_volume_claim.as_ref().unwrap().claim_name,
        names.resources.scratch_pvc()
    );
    assert!(claim_template.metadata.owner_references.is_none());
    let expected_workspace_id = workspace.id.to_string();
    assert_eq!(
        claim_spec.access_modes.as_deref(),
        Some(["ReadWriteOnce".to_owned()].as_slice())
    );
    assert_eq!(
        claim_spec.storage_class_name.as_deref(),
        Some("local-nvme-scratch")
    );
    assert_eq!(
        claim_spec
            .resources
            .as_ref()
            .unwrap()
            .requests
            .as_ref()
            .unwrap()["storage"]
            .0,
        "26Gi"
    );
    assert_eq!(
        claim_template
            .metadata
            .labels
            .as_ref()
            .unwrap()
            .get(WORKSPACE_ID_LABEL)
            .map(String::as_str),
        Some(expected_workspace_id.as_str())
    );
    assert_eq!(
        claim_template.metadata.labels.as_ref().unwrap()[STORAGE_ROLE_LABEL],
        "temporary"
    );
    assert_eq!(
        pod.volumes
            .as_ref()
            .unwrap()
            .iter()
            .filter(|volume| volume.name.contains("scratch"))
            .count(),
        1
    );
    assert!(
        !pod.volumes
            .as_ref()
            .unwrap()
            .iter()
            .any(|volume| volume.name == "runtime-tmp")
    );
    assert_eq!(empty_dir("runtime-ssh").medium.as_deref(), Some("Memory"));
    assert_eq!(
        empty_dir("runtime-ssh").size_limit.as_ref().unwrap().0,
        "128Mi"
    );
    assert_eq!(empty_dir("ttyd-tmp").medium.as_deref(), Some("Memory"));
    assert_eq!(
        empty_dir("ttyd-tmp").size_limit.as_ref().unwrap().0,
        "128Mi"
    );

    let init_containers = pod.init_containers.as_ref().unwrap();
    assert_eq!(
        init_containers
            .iter()
            .map(|container| container.name.as_str())
            .collect::<Vec<_>>(),
        ["workspace-scratch-init"]
    );
    let scratch_init = &init_containers[0];
    let init_resources = scratch_init.resources.as_ref().unwrap();
    assert_eq!(init_resources.limits.as_ref().unwrap()["cpu"].0, "100m");
    let scratch_init_mount = &scratch_init.volume_mounts.as_ref().unwrap()[0];
    assert_eq!(scratch_init_mount.name, "workspace-scratch");
    assert_eq!(
        scratch_init_mount.mount_path,
        "/var/lib/mwc/workspace-scratch"
    );
    assert!(scratch_init_mount.sub_path.is_none());
    assert!(scratch_init.args.as_ref().unwrap()[0].contains("unsafe workspace scratch path"));
    assert!(!scratch_init.args.as_ref().unwrap()[0].contains("chown -R"));

    let workspace_container = pod
        .containers
        .iter()
        .find(|container| container.name == "workspace")
        .unwrap();
    let mounts = workspace_container.volume_mounts.as_ref().unwrap();
    for (path, sub_path) in [
        ("/tmp", "tmp"),
        ("/var/tmp", "tmp"),
        ("/run/lock", "run-lock"),
        ("/var/lib/mwc/build-scratch", "workspace-cache"),
        ("/var/lib/mwc/codex-scratch", "codex-session-scratch"),
        ("/run/mwc-buildkit", "build-cache"),
    ] {
        assert!(mounts.iter().any(|mount| {
            mount.name == "workspace-scratch"
                && mount.mount_path == path
                && mount.sub_path.as_deref() == Some(sub_path)
        }));
    }
    assert!(!mounts.iter().any(|mount| {
        mount.name == names.resources.data_claim_template
            && matches!(mount.mount_path.as_str(), "/tmp" | "/var/tmp")
    }));
    let ttyd = pod
        .containers
        .iter()
        .find(|container| container.name == "ttyd")
        .unwrap();
    let ttyd_mounts = ttyd.volume_mounts.as_ref().unwrap();
    assert!(ttyd_mounts.iter().any(|mount| {
        mount.name == "ttyd-tmp" && matches!(mount.mount_path.as_str(), "/tmp" | "/var/tmp")
    }));
    assert!(!ttyd_mounts.iter().any(|mount| mount.name == "runtime-tmp"));
    let environment = workspace_container.env.as_ref().unwrap();
    assert!(environment.iter().any(|variable| {
        variable.name == "CARGO_TARGET_DIR"
            && variable.value.as_deref() == Some("/var/lib/mwc/build-scratch/cargo-target")
    }));
    assert!(environment.iter().any(|variable| {
        variable.name == "BUILDKIT_HOST"
            && variable.value.as_deref() == Some("tcp://127.0.0.1:1234")
    }));
    assert!(environment.iter().any(|variable| {
        variable.name == "MWC_HOME_RESERVE_MIB" && variable.value.as_deref() == Some("1024")
    }));
    assert!(
        !workspace_container
            .resources
            .as_ref()
            .unwrap()
            .limits
            .as_ref()
            .unwrap()
            .contains_key("ephemeral-storage")
    );

    let buildkit = pod
        .containers
        .iter()
        .find(|container| container.name == "buildkitd")
        .unwrap();
    let buildkit_mounts = buildkit.volume_mounts.as_ref().unwrap();
    assert!(buildkit_mounts.iter().any(|mount| {
        mount.name == "workspace-scratch"
            && mount.mount_path == "/var/lib/mwc-buildkit"
            && mount.sub_path.as_deref() == Some("build-cache")
    }));
    assert!(buildkit_mounts.iter().any(|mount| {
        mount.name == "workspace-scratch"
            && mount.mount_path == "/tmp"
            && mount.sub_path.as_deref() == Some("build-cache/tmp")
    }));
    assert!(
        !buildkit
            .resources
            .as_ref()
            .unwrap()
            .limits
            .as_ref()
            .unwrap()
            .contains_key("ephemeral-storage")
    );
    assert_eq!(
        buildkit
            .resources
            .as_ref()
            .unwrap()
            .requests
            .as_ref()
            .unwrap()["ephemeral-storage"]
            .0,
        "256Mi"
    );

    let sshd = &resources.workspace_config.data.as_ref().unwrap()["sshd_config"];
    assert!(sshd.contains("AuthorizedKeysFile /run/mwc-ssh/authorized_keys"));
    assert!(sshd.contains("Banner /run/mwc-ssh/storage-banner"));
}

#[test]
fn buildkit_checks_workers_before_start_without_repeatedly_withdrawing_workspace_readiness() {
    let mut workspace = workspace(WorkspaceState::Ready);
    workspace.template.buildkit = true;
    let resources = builder().build(&workspace).unwrap();
    let pod = resources.stateful_set.spec.unwrap().template.spec.unwrap();
    let buildkit = pod
        .containers
        .iter()
        .find(|container| container.name == "buildkitd")
        .unwrap();

    let startup = buildkit.startup_probe.as_ref().unwrap();
    assert_eq!(
        startup.exec.as_ref().unwrap().command.as_deref().unwrap(),
        ["buildctl", "debug", "workers"]
    );
    assert!(buildkit.readiness_probe.is_none());
    let liveness = buildkit.liveness_probe.as_ref().unwrap();
    assert_eq!(liveness.exec, startup.exec);
    assert!(liveness.period_seconds > startup.period_seconds);
    assert!(liveness.timeout_seconds > Some(1));
}

#[test]
fn buildkit_image_declared_volume_uses_the_existing_scratch_cache() {
    let mut workspace = workspace(WorkspaceState::Ready);
    workspace.template.buildkit = true;
    let pod = builder()
        .build(&workspace)
        .unwrap()
        .stateful_set
        .spec
        .unwrap()
        .template
        .spec
        .unwrap();

    let buildkit = pod
        .containers
        .iter()
        .find(|container| container.name == "buildkitd")
        .unwrap();
    let mounts = buildkit.volume_mounts.as_ref().unwrap();
    for path in ["/var/lib/mwc-buildkit", "/home/user/.local/share/buildkit"] {
        let matching = mounts
            .iter()
            .filter(|mount| mount.mount_path == path)
            .collect::<Vec<_>>();
        assert_eq!(matching.len(), 1, "{path}");
        let mount = matching[0];
        assert_eq!(mount.name, "workspace-scratch");
        assert_eq!(mount.sub_path.as_deref(), Some("build-cache"));
        assert_eq!(mount.read_only, Some(false));
    }
}

#[test]
fn buildkit_disabled_omits_build_cache_initialization_mounts_and_containers() {
    let mut workspace = workspace(WorkspaceState::Ready);
    workspace.template.buildkit = false;
    let pod = builder()
        .build(&workspace)
        .unwrap()
        .stateful_set
        .spec
        .unwrap()
        .template
        .spec
        .unwrap();

    assert!(
        !pod.containers
            .iter()
            .any(|container| container.name == "buildkitd")
    );
    assert!(pod.init_containers.as_ref().unwrap().is_empty());
    for container in &pod.containers {
        assert!(
            !container
                .volume_mounts
                .as_ref()
                .unwrap()
                .iter()
                .any(|mount| {
                    mount.mount_path.contains("buildkit")
                        || mount
                            .sub_path
                            .as_deref()
                            .is_some_and(|path| path.starts_with("build-cache"))
                })
        );
    }
}

#[test]
fn rust_template_uses_the_single_canonical_rust_home() {
    let mut workspace = workspace(WorkspaceState::Ready);
    workspace.template = rust_template(
        "registry.example/workspace:1",
        Resources {
            cpu_millis: 6_000,
            memory_mib: 8_192,
            gpu_count: 0,
            disk_gib: 50,
        },
    );
    let names = runtime_names(&workspace);
    let resources = builder().build(&workspace).unwrap();
    let mounts = resources
        .stateful_set
        .spec
        .unwrap()
        .template
        .spec
        .unwrap()
        .containers
        .into_iter()
        .find(|container| container.name == "workspace")
        .unwrap()
        .volume_mounts
        .unwrap();
    assert!(mounts.iter().any(|mount| {
        mount.name == names.resources.data_claim_template && mount.mount_path == "/home/user"
    }));
    assert!(
        mounts
            .iter()
            .filter(|mount| mount.name == names.resources.data_claim_template)
            .all(|mount| mount.mount_path == "/home/user")
    );
}

#[test]
fn stopped_workspace_keeps_resources_and_scales_to_zero() {
    let resources = builder()
        .build(&workspace(WorkspaceState::Stopped))
        .unwrap();
    assert_eq!(resources.stateful_set.spec.unwrap().replicas, Some(0));
}

#[test]
fn delete_guards_match_namespace_installation_and_resource_workspace() {
    let workspace = workspace(WorkspaceState::Ready);
    let resources = builder().build(&workspace).unwrap();
    builder()
        .verify_installation_ownership(&resources.namespace.metadata)
        .unwrap();
    assert!(matches!(
        ResourceBuilder {
            installation_id: "other".parse().unwrap(),
            ..builder()
        }
        .verify_installation_ownership(&resources.namespace.metadata),
        Err(OwnershipError::LabelMismatch {
            key: OWNER_INSTALLATION_LABEL,
            ..
        })
    ));
    builder()
        .verify_delete_ownership(&resources.stateful_set.metadata, workspace.id)
        .unwrap();
    assert!(matches!(
        builder().verify_delete_ownership(&resources.stateful_set.metadata, Uuid::now_v7()),
        Err(OwnershipError::LabelMismatch {
            key: WORKSPACE_ID_LABEL,
            ..
        })
    ));
}

#[test]
fn deleting_workspace_has_no_desired_runtime_set() {
    assert!(matches!(
        builder().build(&workspace(WorkspaceState::Deleting)),
        Err(BuildError::WorkspaceBeingDeleted)
    ));
}

fn injection(
    key: &str,
    kind: InjectionKind,
    target: &str,
    value: &str,
    sensitive: bool,
) -> InjectionItem {
    InjectionItem {
        key: key.to_owned(),
        kind,
        target: target.to_owned(),
        value: InjectionValue::Utf8(value.to_owned()),
        sensitive,
        locked: false,
        version: 1,
        file_mode: Some(0o600),
        owner: Some("workspace".to_owned()),
        group: Some("workspace".to_owned()),
        template_selector: None,
        labels: BTreeMap::new(),
    }
}

#[test]
fn materializes_values_without_putting_secrets_in_metadata_or_manifest() {
    let secret_value = "token-secret-value";
    let config_value = "first\n\n  indented\nlast\n";
    let resolved = resolve_injections(
        &[injection(
            "token",
            InjectionKind::EnvironmentVariable,
            "REGISTRY_TOKEN",
            secret_value,
            true,
        )],
        &[],
        &[injection(
            "settings",
            InjectionKind::ConfigFile,
            "/workspace/.config/settings.yml",
            config_value,
            false,
        )],
    )
    .unwrap();
    let workspace = workspace(WorkspaceState::Ready);
    let materialized = builder()
        .materialize_injections(
            workspace.id,
            &workspace.short_id,
            &workspace.runtime,
            &resolved,
        )
        .unwrap();

    assert_eq!(
        materialized.environment_secret.data.as_ref().unwrap()["REGISTRY_TOKEN"].0,
        secret_value.as_bytes()
    );
    assert!(
        materialized
            .environment_config_map
            .data
            .as_ref()
            .unwrap()
            .is_empty()
    );
    assert!(
        materialized
            .file_config_map
            .data
            .as_ref()
            .unwrap()
            .iter()
            .any(|(key, value)| key.starts_with("file-") && value == config_value)
    );
    let manifest = &materialized.file_config_map.data.as_ref().unwrap()["workspace-files.json"];
    assert!(manifest.contains("/workspace/.config/settings.yml"));
    assert!(!manifest.contains(config_value));
    let environment_manifest =
        &materialized.file_config_map.data.as_ref().unwrap()["workspace-environment.json"];
    assert!(environment_manifest.contains("REGISTRY_TOKEN"));
    assert!(environment_manifest.contains("env-0000"));
    assert!(!environment_manifest.contains(secret_value));
    assert_eq!(
        materialized.file_secret.data.as_ref().unwrap()["env-0000"].0,
        secret_value.as_bytes()
    );
    let serialized = serde_json::to_string(&materialized.environment_secret.metadata).unwrap();
    assert!(!serialized.contains(secret_value));
}

#[test]
fn snapshot_cpu_overcommit_scales_every_container_request_without_changing_other_resources() {
    let mut workspace = workspace(WorkspaceState::Ready);
    workspace.template.pod_requests.cpu_millis = 1_000;
    workspace.template.buildkit = true;
    let original = builder()
        .build(&workspace)
        .unwrap()
        .stateful_set
        .spec
        .unwrap()
        .template
        .spec
        .unwrap();
    workspace.template.cpu_overcommit_ratio = Some(1);
    let explicit_one = builder()
        .build(&workspace)
        .unwrap()
        .stateful_set
        .spec
        .unwrap()
        .template
        .spec
        .unwrap();
    assert_eq!(
        original, explicit_one,
        "existing snapshots and ratio 1 preserve the same Pod"
    );
    workspace.template.cpu_overcommit_ratio = Some(10);
    let scaled = builder()
        .build(&workspace)
        .unwrap()
        .stateful_set
        .spec
        .unwrap()
        .template
        .spec
        .unwrap();
    let cpu_millis = |container: &k8s_openapi::api::core::v1::Container| {
        container
            .resources
            .as_ref()
            .unwrap()
            .requests
            .as_ref()
            .unwrap()["cpu"]
            .0
            .strip_suffix('m')
            .unwrap()
            .parse::<u64>()
            .unwrap()
    };
    let containers = original
        .containers
        .iter()
        .chain(original.init_containers.as_ref().unwrap());
    let scaled_containers = scaled
        .containers
        .iter()
        .chain(scaled.init_containers.as_ref().unwrap());
    for (before, after) in containers.zip(scaled_containers) {
        assert_eq!(before.name, after.name);
        assert_eq!(
            cpu_millis(after),
            cpu_millis(before).div_ceil(10).max(1),
            "{}",
            after.name
        );
        let mut resources = after.resources.clone().unwrap();
        resources.requests.as_mut().unwrap().insert(
            "cpu".to_owned(),
            before
                .resources
                .as_ref()
                .unwrap()
                .requests
                .as_ref()
                .unwrap()["cpu"]
                .clone(),
        );
        assert_eq!(
            resources,
            before.resources.clone().unwrap(),
            "{} changed non-CPU resources or limits",
            after.name
        );
    }
    let effective_request = |pod: &k8s_openapi::api::core::v1::PodSpec| {
        let steady = pod.containers.iter().map(cpu_millis).sum::<u64>();
        let initialization = pod
            .init_containers
            .as_ref()
            .unwrap()
            .iter()
            .map(cpu_millis)
            .max()
            .unwrap();
        steady.max(initialization)
    };
    assert_eq!(effective_request(&original), 1_260);
    assert_eq!(effective_request(&scaled), 126);
    assert!(effective_request(&scaled) <= 460);
    assert!(effective_request(&original) > 460);
}

#[test]
fn scratch_claim_is_shared_by_native_sandbox_and_buildkit_and_absent_when_stopped() {
    for runtime in [None, Some("gvisor")] {
        for buildkit in [false, true] {
            let mut workspace = workspace(WorkspaceState::Ready);
            workspace.template.runtime_class_name = runtime.map(str::to_owned);
            workspace.template.buildkit = buildkit;
            let built = builder().build(&workspace).unwrap();
            let name = runtime_names(&workspace).resources.scratch_pvc();
            assert_eq!(
                built.scratch_claim.unwrap().metadata.name.as_deref(),
                Some(name.as_str())
            );
            let pod = built.stateful_set.spec.unwrap().template.spec.unwrap();
            assert!(pod.volumes.unwrap().iter().any(|volume| {
                volume.name == "workspace-scratch"
                    && volume
                        .persistent_volume_claim
                        .as_ref()
                        .is_some_and(|claim| claim.claim_name == name)
            }));
            workspace.state = WorkspaceState::Stopped;
            assert!(builder().build(&workspace).unwrap().scratch_claim.is_none());
        }
    }
}

#[test]
fn missing_scratch_class_only_blocks_provisioning_a_separate_claim() {
    let mut builder = builder();
    let mut ws = workspace(WorkspaceState::Starting);
    ws.template.storage_policy.temporary_storage_gib = 26;
    for (home, scratch) in [
        (None, None),
        (Some("home".to_owned()), None),
        (Some("home".to_owned()), Some("  ".to_owned())),
    ] {
        builder.storage_class_name = home;
        builder.scratch_storage_class_name = scratch;
        assert!(matches!(
            builder.build(&ws),
            Err(BuildError::MissingScratchStorageClass)
        ));
    }
    ws.state = WorkspaceState::Stopped;
    assert!(builder.build(&ws).unwrap().scratch_claim.is_none());
}

#[test]
fn explicitly_bound_scratch_keeps_its_claim_without_allocating_a_default_claim() {
    let mut workspace = workspace(WorkspaceState::Ready);
    workspace.scratch_volume_binding = Some(WorkspaceHomeVolumeBinding {
        namespace: workspace.runtime.namespace().into(),
        claim_name: "bound-scratch".into(),
        claim_uid: "bound-uid".into(),
        capacity_gib: workspace.template.storage_policy.temporary_storage_gib,
    });
    let mut builder = builder();
    builder.scratch_storage_class_name = None;
    let resources = builder.build(&workspace).unwrap();
    assert!(resources.scratch_claim.is_none());
    let pod = resources.stateful_set.spec.unwrap().template.spec.unwrap();
    let scratch = pod
        .volumes
        .unwrap()
        .into_iter()
        .find(|volume| volume.name == "workspace-scratch")
        .unwrap();
    assert_eq!(
        scratch.persistent_volume_claim.unwrap().claim_name,
        "bound-scratch"
    );
    assert!(scratch.ephemeral.is_none());
}

#[test]
fn zero_extra_storage_uses_one_dynamic_home_claim_across_restarts() {
    let mut builder = builder();
    builder.scratch_storage_class_name = None;
    for buildkit in [false, true] {
        let mut ws = workspace(WorkspaceState::Provisioning);
        ws.template.resources.disk_gib = 30;
        ws.template.storage_policy.temporary_storage_gib = 0;
        ws.template.buildkit = buildkit;
        let names = runtime_names(&ws);
        for state in [
            WorkspaceState::Provisioning,
            WorkspaceState::Stopped,
            WorkspaceState::Starting,
        ] {
            ws.state = state;
            ws.generation += 1;
            let desired = builder.build(&ws).unwrap();
            assert!(desired.scratch_claim.is_none());
            let set = desired.stateful_set.spec.unwrap();
            let claims = set.volume_claim_templates.unwrap();
            assert_eq!(claims.len(), 1);
            assert_eq!(
                claims[0].metadata.name.as_ref(),
                Some(&names.resources.data_claim_template)
            );
            let requests = claims[0]
                .spec
                .as_ref()
                .unwrap()
                .resources
                .as_ref()
                .unwrap()
                .requests
                .as_ref()
                .unwrap();
            assert_eq!(requests["storage"].0, "30Gi");
            let pod = set.template.spec.unwrap();
            assert_eq!(pod.host_users, Some(false));
            assert!(
                pod.volumes
                    .iter()
                    .flatten()
                    .all(|v| v.name != "workspace-scratch")
            );
            let mounts = pod
                .containers
                .iter()
                .find(|c| c.name == "workspace")
                .unwrap()
                .volume_mounts
                .as_ref()
                .unwrap();
            for subpath in ["home", "temporary/tmp"] {
                assert!(
                    mounts
                        .iter()
                        .any(|m| m.name == names.resources.data_claim_template
                            && m.sub_path.as_deref() == Some(subpath))
                );
            }
        }
    }
}

#[test]
fn shared_home_and_scratch_claim_uses_one_volume_and_isolates_container_mounts() {
    let mut workspace = workspace(WorkspaceState::Ready);
    workspace.template.buildkit = true;
    workspace.template.storage_policy.temporary_storage_gib = workspace.template.resources.disk_gib;
    let separate = workspace.clone();
    let binding = WorkspaceHomeVolumeBinding {
        namespace: workspace.runtime.namespace().to_owned(),
        claim_name: "shared-workspace-claim".to_owned(),
        claim_uid: "shared-claim-uid".to_owned(),
        capacity_gib: workspace.template.resources.disk_gib,
    };
    workspace.home_volume_binding = Some(binding.clone());
    workspace.scratch_volume_binding = Some(binding);
    let names = runtime_names(&workspace);

    let separate_resources = builder().build(&separate).unwrap();
    let separate_pod = separate_resources
        .stateful_set
        .spec
        .unwrap()
        .template
        .spec
        .unwrap();
    let resources = builder().build(&workspace).unwrap();
    assert!(resources.scratch_claim.is_none());
    for key in ["buildkit-subuid", "buildkit-subgid"] {
        assert!(
            !separate_resources
                .workspace_config
                .data
                .as_ref()
                .unwrap()
                .contains_key(key)
        );
        assert_eq!(
            resources.workspace_config.data.as_ref().unwrap()[key],
            "user:1:999\nuser:1001:64535\n"
        );
    }
    let stateful_set = resources.stateful_set.spec.unwrap();
    assert!(stateful_set.volume_claim_templates.is_none());
    let pod = stateful_set.template.spec.unwrap();
    assert_eq!(pod.host_users, Some(false));
    assert_eq!(separate_pod.host_users, None);
    let volumes = pod.volumes.as_ref().unwrap();
    let config = volumes
        .iter()
        .find(|v| v.name == "workspace-config")
        .unwrap();
    assert_eq!(
        config.config_map.as_ref().unwrap().name,
        names.resources.workspace_config
    );
    assert!(
        volumes
            .iter()
            .all(|volume| volume.name != "workspace-scratch")
    );
    let pvcs = volumes
        .iter()
        .filter(|volume| volume.persistent_volume_claim.is_some())
        .collect::<Vec<_>>();
    assert_eq!(pvcs.len(), 1);
    assert_eq!(pvcs[0].name, names.resources.data_claim_template);
    assert_eq!(
        pvcs[0].persistent_volume_claim.as_ref().unwrap().claim_name,
        "shared-workspace-claim"
    );

    let before = separate_pod
        .containers
        .iter()
        .chain(separate_pod.init_containers.iter().flatten())
        .collect::<Vec<_>>();
    let after = pod
        .containers
        .iter()
        .chain(pod.init_containers.iter().flatten())
        .collect::<Vec<_>>();
    assert_eq!(before.len(), after.len());
    for name in ["workspace", "buildkitd", "ttyd", "workspace-scratch-init"] {
        assert!(
            after.iter().any(|container| container.name == name),
            "{name}"
        );
    }
    let mut home_mounts = 0;
    for (before, after) in before.into_iter().zip(after) {
        assert_eq!(before.name, after.name);
        let before_mounts = before.volume_mounts.as_ref().unwrap();
        let after_mounts = after.volume_mounts.as_ref().unwrap();
        let buildkit = after.name == "buildkitd";
        assert_eq!(
            before_mounts.len() + if buildkit { 2 } else { 0 },
            after_mounts.len()
        );
        if buildkit {
            for file in ["subuid", "subgid"] {
                let path = format!("/etc/{file}");
                let mapping = after_mounts.iter().find(|m| m.mount_path == path).unwrap();
                assert_eq!(mapping.name, "workspace-config");
                assert_eq!(mapping.read_only, Some(true));
                assert_eq!(mapping.sub_path, Some(format!("buildkit-{file}")));
            }
        }
        if after.name == "workspace-scratch-init" {
            let script = &after.args.as_ref().unwrap()[0];
            assert!(script.contains("$scratch_root/build-cache-userns/tmp"));
            assert!(!script.contains("$scratch_root/build-cache/"));
            assert!(!script.contains("$scratch_root/build-cache\""));
        }
        for (before, after) in before_mounts.iter().zip(after_mounts) {
            assert_eq!(before.mount_path, after.mount_path);
            assert_eq!(before.read_only, after.read_only);
            assert_ne!(after.name, "workspace-scratch");
            let prefix = if before.name == names.resources.data_claim_template {
                home_mounts += 1;
                assert_eq!(after.mount_path, "/workspace");
                "home"
            } else if before.name == "workspace-scratch" {
                "temporary"
            } else {
                assert_eq!(after.name, before.name);
                assert_eq!(after.sub_path, before.sub_path);
                continue;
            };
            assert_eq!(after.name, names.resources.data_claim_template);
            let expected = before
                .sub_path
                .as_deref()
                .map_or_else(|| prefix.to_owned(), |path| format!("{prefix}/{path}"))
                .replace("/build-cache", "/build-cache-userns");
            assert_eq!(
                after.sub_path.as_deref(),
                Some(expected.as_str()),
                "{} {}",
                after.name,
                after.mount_path
            );
        }
    }
    assert_eq!(home_mounts, 1);
    let mut disabled = workspace.clone();
    disabled.template.buildkit = false;
    let disabled = builder().build(&disabled).unwrap();
    assert!(
        !disabled
            .workspace_config
            .data
            .unwrap()
            .keys()
            .any(|key| key.starts_with("buildkit-"))
    );
    let mut managed = workspace.clone();
    managed.template.runtime_class_name = Some("mwc-native".into());
    let managed = builder()
        .build(&managed)
        .unwrap()
        .stateful_set
        .spec
        .unwrap()
        .template
        .spec
        .unwrap();
    for (name, path) in [
        ("workspace", "/run/mwc-buildkit"),
        ("buildkitd", "/var/lib/mwc-buildkit"),
        ("buildkitd", "/home/user/.local/share/buildkit"),
    ] {
        let container = managed
            .containers
            .iter()
            .find(|container| container.name == name)
            .unwrap();
        assert!(container.volume_mounts.iter().flatten().any(|mount| {
            mount.mount_path == path
                && mount.name == "workspace-data"
                && mount.sub_path.as_deref() == Some("temporary/data/build-cache-userns")
        }));
    }
    let mut drifted = workspace.clone();
    drifted.scratch_volume_binding.as_mut().unwrap().claim_uid = "other".into();
    assert!(builder().build(&drifted).is_err());
    let mut drifted = workspace;
    drifted
        .scratch_volume_binding
        .as_mut()
        .unwrap()
        .capacity_gib += 1;
    drifted.template.storage_policy.temporary_storage_gib += 1;
    assert!(builder().build(&drifted).is_err());
}
