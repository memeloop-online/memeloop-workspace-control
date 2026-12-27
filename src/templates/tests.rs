use super::*;

#[test]
fn yaml_round_trip_contains_only_explicit_template_fields() {
    let mut spec = WorkspaceTemplateSpec::standard(
        "registry.example/node@sha256:test",
        AccessMode::Internal,
        Resources {
            cpu_millis: 6_000,
            memory_mib: 4_096,
            gpu_count: 0,
            disk_gib: 60,
        },
    );
    spec.workspace_user = "node-dev".to_owned();
    spec.workspace_home = "/home/node-dev".to_owned();
    let document = WorkspaceTemplateDocument::new("Node.js 开发", spec);
    let yaml = document.to_yaml().unwrap();
    assert!(yaml.contains("access_mode: internal"));
    assert!(yaml.contains("workspace_user: node-dev"));
    assert!(yaml.contains("temporary_storage_gib: 10"));
    assert!(yaml.contains("allowed_node_pools:"));
    assert!(yaml.contains("default_node_pool: default"));
    assert!(yaml.contains("runtime_class_name: null"));
    assert!(yaml.contains("egress_policy: unrestricted"));
    assert_eq!(WorkspaceTemplateDocument::parse(&yaml).unwrap(), document);
    let json = serde_json::to_value(&document.spec).unwrap();
    assert_eq!(json["access_mode"], "internal");
    assert_eq!(json["workspace_user"], "node-dev");
    assert!(json.get("accessMode").is_none());
}

#[test]
fn storage_and_placement_defaults_are_neutral() {
    let yaml = r#"
apiVersion: workspace.memeloop.dev/v1
kind: WorkspaceTemplate
metadata:
  name: existing-template
spec:
  image: registry.example/dev:latest
  access_mode: internal
  resources:
    cpu_millis: 1000
    memory_mib: 1024
    gpu_count: 0
    disk_gib: 20
  pod_requests:
    cpu_millis: 1000
    memory_mib: 1024
  workspace_user: workspace
  workspace_home: /workspace
  storage_policy:
    temporary_storage_gib: 30
"#;
    let document = WorkspaceTemplateDocument::parse(yaml).unwrap();
    assert_eq!(document.spec.buildkit_on_start, None);
    assert_eq!(document.spec.storage_policy.temporary_storage_gib, 30);
    assert!(!document.spec.storage_policy.use_longhorn);
    assert_eq!(document.spec.placement, WorkspacePlacement::default());
}

#[test]
fn only_catalog_writes_default_missing_scratch_to_zero_and_check_the_total() {
    let base = r#"apiVersion: workspace.memeloop.dev/v1
kind: WorkspaceTemplate
metadata: {name: capacity}
spec:
  image: registry.example/workspace:1
  access_mode: internal
  resources: {cpu_millis: 500, memory_mib: 512, gpu_count: 0, disk_gib: 20}
  pod_requests: {cpu_millis: 500, memory_mib: 512}
  workspace_user: workspace
  workspace_home: /workspace
"#;
    for policy in ["", "  storage_policy: {use_longhorn: true}\n"] {
        let yaml = format!("{base}{policy}");
        let original = WorkspaceTemplateDocument::parse_catalog(&yaml).unwrap();
        assert_eq!(original.spec.storage_policy.temporary_storage_gib, 10);
        let image_edit = yaml.replace("workspace:1", "workspace:2");
        let (edited, stored) =
            WorkspaceTemplateDocument::for_catalog_write(image_edit.clone(), Some(&yaml)).unwrap();
        assert_eq!(edited.spec.storage_policy, original.spec.storage_policy);
        assert_eq!(stored, image_edit);
        let (new, saved) = WorkspaceTemplateDocument::for_catalog_write(yaml, None).unwrap();
        assert_eq!(new.spec.resources.disk_gib, 20);
        assert_eq!(new.spec.storage_policy.temporary_storage_gib, 0);
        assert_eq!(new.spec.storage_policy.use_longhorn, !policy.is_empty());
        assert_eq!(WorkspaceTemplateDocument::parse(&saved).unwrap(), new);
    }
    let split = format!("{base}  storage_policy: {{temporary_storage_gib: 10}}\n");
    let zero = split.replace("temporary_storage_gib: 10", "temporary_storage_gib: 0");
    for (before, after) in [(base, zero), (split.as_str(), base.to_owned())] {
        let (edited, _) =
            WorkspaceTemplateDocument::for_catalog_write(after, Some(before)).unwrap();
        assert_eq!(edited.spec.storage_policy.temporary_storage_gib, 0);
    }
    let at_limit = split.replace(
        "disk_gib: 20",
        &format!("disk_gib: {}", MAX_VOLUME_GIB - 10),
    );
    WorkspaceTemplateDocument::for_catalog_write(at_limit, None).unwrap();
    let over = split.replace("disk_gib: 20", &format!("disk_gib: {MAX_VOLUME_GIB}"));
    WorkspaceTemplateDocument::parse(&over).unwrap();
    assert_eq!(
        WorkspaceTemplateDocument::for_catalog_write(over, None),
        Err(TemplateError::StoragePolicy)
    );
}

#[test]
fn next_start_buildkit_round_trips_only_in_workspace_snapshots() {
    let mut document = WorkspaceTemplateDocument::new(
        "development",
        WorkspaceTemplateSpec::standard(
            "registry.example/dev:latest",
            AccessMode::Internal,
            Resources {
                cpu_millis: 1_000,
                memory_mib: 1_024,
                gpu_count: 0,
                disk_gib: 20,
            },
        ),
    );
    let yaml = document.to_yaml().unwrap();
    assert!(!yaml.contains("buildkit_on_start"));
    WorkspaceTemplateDocument::parse_catalog(&yaml).unwrap();
    for next in [false, true] {
        document.spec.buildkit = !next;
        document.spec.buildkit_on_start = Some(next);
        let snapshot = document.to_yaml().unwrap();
        assert_eq!(
            WorkspaceTemplateDocument::parse(&snapshot).unwrap(),
            document
        );
        assert!(WorkspaceTemplateDocument::parse_catalog(&snapshot).is_err());
    }
}

#[test]
fn desktop_endpoint_is_optional_and_validated_as_a_browser_http_port() {
    let mut spec = WorkspaceTemplateSpec::standard(
        "registry.example/dev:latest",
        AccessMode::Internal,
        Resources {
            cpu_millis: 1_000,
            memory_mib: 1_024,
            gpu_count: 0,
            disk_gib: 20,
        },
    );
    assert_eq!(spec.desktop, None);
    spec.desktop = Some(DesktopEndpoint {
        internal_port: 6901,
        display_name: Some("Browser desktop".to_owned()),
    });
    let document = WorkspaceTemplateDocument::new("desktop", spec.clone());
    assert_eq!(
        WorkspaceTemplateDocument::parse(&document.to_yaml().unwrap()).unwrap(),
        document
    );

    for port in [80, 443, 1023, 22, 2222, 7681, 8080, 8081, 8443, 3389] {
        spec.desktop.as_mut().unwrap().internal_port = port;
        assert_eq!(spec.validate(), Err(TemplateError::Desktop), "port {port}");
    }
}

#[test]
fn storage_policy_round_trips_and_rejects_removed_fields() {
    let policy = WorkspaceStoragePolicy {
        temporary_storage_gib: 64,
        use_longhorn: true,
    };
    let json = serde_json::to_value(policy).unwrap();
    assert_eq!(json["temporary_storage_gib"], 64);
    assert_eq!(json["use_longhorn"], true);
    assert_eq!(
        serde_json::from_value::<WorkspaceStoragePolicy>(json).unwrap(),
        policy
    );
    assert!(
        serde_json::from_str::<WorkspaceStoragePolicy>(
            r#"{"temporary_storage_gib":22,"scratch":"memory"}"#
        )
        .is_err()
    );
}

#[test]
fn catalog_cannot_supply_the_workspace_creation_policy() {
    let mut document = WorkspaceTemplateDocument::new(
        "development",
        WorkspaceTemplateSpec::standard(
            "registry.example/dev:latest",
            AccessMode::Internal,
            Resources {
                cpu_millis: 1_000,
                memory_mib: 1_024,
                gpu_count: 0,
                disk_gib: 20,
            },
        ),
    );
    let old_yaml = document.to_yaml().unwrap();
    assert!(!old_yaml.contains("automatic_excluded_hosts"));
    assert_eq!(
        WorkspaceTemplateDocument::parse_catalog(&old_yaml).unwrap(),
        document
    );
    let empty_catalog_policy =
        old_yaml.replace("spec:\n", "spec:\n  automatic_excluded_hosts: []\n");
    assert_eq!(
        WorkspaceTemplateDocument::parse_catalog(&empty_catalog_policy),
        Err(TemplateError::Placement)
    );

    document
        .spec
        .automatic_excluded_hosts
        .push("westlake".to_owned());
    let workspace_snapshot = document.to_yaml().unwrap();
    assert_eq!(
        WorkspaceTemplateDocument::parse(&workspace_snapshot).unwrap(),
        document
    );
    assert_eq!(
        WorkspaceTemplateDocument::parse_catalog(&workspace_snapshot),
        Err(TemplateError::Placement)
    );
}

#[test]
fn runtime_class_name_is_optional_and_must_be_a_dns_label() {
    let mut spec = WorkspaceTemplateSpec::standard(
        "registry.example/dev:latest",
        AccessMode::Internal,
        Resources {
            cpu_millis: 1_000,
            memory_mib: 1_024,
            gpu_count: 0,
            disk_gib: 20,
        },
    );
    spec.runtime_class_name = Some("gvisor-sandbox".to_owned());
    let document = WorkspaceTemplateDocument::new("sandbox", spec.clone());
    let yaml = document.to_yaml().unwrap();
    assert!(yaml.contains("runtime_class_name: gvisor-sandbox"));
    assert_eq!(WorkspaceTemplateDocument::parse(&yaml).unwrap(), document);

    spec.runtime_class_name = Some("GVisor".to_owned());
    assert_eq!(spec.validate(), Err(TemplateError::RuntimeClass));
    spec.runtime_class_name = Some("gvisor sandbox".to_owned());
    assert_eq!(spec.validate(), Err(TemplateError::RuntimeClass));
}

#[test]
fn rejects_requests_above_limits() {
    let mut spec = WorkspaceTemplateSpec::standard(
        "registry.example/dev:latest",
        AccessMode::Internal,
        Resources {
            cpu_millis: 1_000,
            memory_mib: 1_024,
            gpu_count: 0,
            disk_gib: 20,
        },
    );
    spec.pod_requests.cpu_millis = 1_001;
    assert_eq!(spec.validate(), Err(TemplateError::PodResources));
}

#[test]
fn rejects_workspace_identity_that_could_escape_generated_ssh_configuration() {
    let resources = Resources {
        cpu_millis: 1_000,
        memory_mib: 1_024,
        gpu_count: 0,
        disk_gib: 20,
    };
    let mut spec = WorkspaceTemplateSpec::standard(
        "registry.example/dev:latest",
        AccessMode::Internal,
        resources,
    );
    spec.workspace_user = "workspace\nPermitRootLogin yes".to_owned();
    assert_eq!(spec.validate(), Err(TemplateError::WorkspaceIdentity));
}

#[test]
fn storage_policy_requires_positive_signed_byte_capacity_and_valid_placement() {
    let mut spec = WorkspaceTemplateSpec::standard(
        "registry.example/dev:latest",
        AccessMode::Internal,
        Resources {
            cpu_millis: 1_000,
            memory_mib: 1_024,
            gpu_count: 0,
            disk_gib: 20,
        },
    );
    spec.storage_policy.temporary_storage_gib = 0;
    assert_eq!(spec.validate(), Ok(()));

    spec.storage_policy = WorkspaceStoragePolicy::default();
    spec.storage_policy.temporary_storage_gib = 8_589_934_591;
    assert_eq!(spec.validate(), Ok(()));
    spec.storage_policy.temporary_storage_gib += 1;
    assert_eq!(spec.validate(), Err(TemplateError::StoragePolicy));

    spec.storage_policy = WorkspaceStoragePolicy::default();
    spec.placement.allowed_node_pools.push("gpu".to_owned());
    spec.placement.default_node_pool = "gpu".to_owned();
    assert_eq!(spec.validate(), Ok(()));
    spec.placement.allowed_node_pools.push("gpu".to_owned());
    assert_eq!(spec.validate(), Err(TemplateError::Placement));
}

#[test]
fn cpu_overcommit_is_optional_bounded_and_rounds_up_to_one_millicore() {
    let mut spec = WorkspaceTemplateSpec::standard(
        "registry.example/dev:latest",
        AccessMode::Internal,
        Resources {
            cpu_millis: 1_000,
            memory_mib: 1_024,
            gpu_count: 0,
            disk_gib: 20,
        },
    );
    let old_yaml = WorkspaceTemplateDocument::new("existing", spec.clone())
        .to_yaml()
        .unwrap();
    assert!(!old_yaml.contains("cpu_overcommit_ratio"));
    let old = WorkspaceTemplateDocument::parse(&old_yaml).unwrap();
    assert_eq!(old.spec.cpu_overcommit_ratio, None);
    assert_eq!(old.spec.cpu_request_millis(1_000), 1_000);
    for ratio in [1, 10, 1_001, u16::MAX] {
        spec.cpu_overcommit_ratio = Some(ratio);
        let document = WorkspaceTemplateDocument::new("overcommit", spec.clone());
        assert_eq!(
            WorkspaceTemplateDocument::parse(&document.to_yaml().unwrap()).unwrap(),
            document
        );
    }
    spec.cpu_overcommit_ratio = Some(10);
    assert_eq!(spec.cpu_request_millis(1_001), 101);
    assert_eq!(spec.cpu_request_millis(1), 1);
    assert_eq!(spec.cpu_request_millis(0), 1);
    assert_eq!(spec.cpu_request_millis(u64::MAX), u64::MAX.div_ceil(10));
    spec.cpu_overcommit_ratio = Some(0);
    assert_eq!(spec.validate(), Err(TemplateError::CpuOvercommitRatio));
}
