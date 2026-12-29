use std::collections::BTreeMap;

use k8s_openapi::{
    api::{
        apps::v1::{StatefulSet, StatefulSetSpec},
        core::v1::{
            Affinity, ConfigMapVolumeSource, Container, EmptyDirVolumeSource, KeyToPath,
            NodeAffinity, NodeSelector, NodeSelectorRequirement, NodeSelectorTerm,
            PersistentVolumeClaim, PersistentVolumeClaimSpec, PersistentVolumeClaimVolumeSource,
            PodSpec, PodTemplateSpec, PreferredSchedulingTerm, ProjectedVolumeSource,
            ResourceRequirements, SecretProjection, SecretVolumeSource, Volume, VolumeProjection,
            VolumeResourceRequirements,
        },
    },
    apimachinery::pkg::{
        api::resource::Quantity,
        apis::meta::v1::{LabelSelector, ObjectMeta},
    },
};

use crate::{
    workspace_runtime::{WorkspaceResourceNames, WorkspaceRuntimeNames},
    workspaces::Workspace,
};

use super::{
    NodeGpu, ResolvedPlacement, ResourceBuilder, namespaced_metadata,
    resource_helpers::{mount, pod_labels},
    workspace_pod::{CODEX_DAEMON_VOLUME, WorkspacePod},
};

#[path = "workload_port_api.rs"]
mod port_api;
#[path = "workload_restricted_ssh.rs"]
pub(super) mod restricted_ssh;
#[path = "workload_ttyd.rs"]
mod ttyd;

pub(super) fn stateful_set(
    builder: &ResourceBuilder,
    runtime: &WorkspaceRuntimeNames,
    labels: &BTreeMap<String, String>,
    workspace: &Workspace,
    placement: &ResolvedPlacement,
    replicas: i32,
    port_api: Option<&str>,
) -> StatefulSet {
    let names = &runtime.resources;
    let stable_labels = builder.labels(workspace.id);
    let mut pod = WorkspacePod::from_workspace(workspace);
    if workspace.template.resources.gpu_count > 0 {
        pod.gpu = placement_gpu(&builder.gpu_by_node, workspace, placement);
    }
    let containers = containers(builder, pod, workspace, names, &runtime.route_key);
    let mut spec = pod_spec(builder, pod, workspace, containers, names, placement);
    let mut annotations = BTreeMap::from([(
        "workspace.memeloop.dev/generation".to_owned(),
        workspace.generation.to_string(),
    )]);
    if let Some(endpoint) = port_api {
        port_api::configure(&mut spec, &mut annotations, endpoint);
    }
    StatefulSet {
        metadata: namespaced_metadata(&names.stateful_set, &runtime.namespace, labels),
        spec: Some(StatefulSetSpec {
            replicas: Some(replicas),
            service_name: Some(names.service.clone()),
            selector: LabelSelector {
                match_labels: Some(pod_labels(&stable_labels)),
                ..LabelSelector::default()
            },
            template: PodTemplateSpec {
                metadata: Some(ObjectMeta {
                    labels: Some(pod_labels(labels)),
                    annotations: Some(annotations),
                    ..ObjectMeta::default()
                }),
                spec: Some(spec),
            },
            volume_claim_templates: workspace
                .home_volume_binding
                .is_none()
                .then(|| vec![workspace_claim(builder, stable_labels, workspace, names)]),
            ..StatefulSetSpec::default()
        }),
        ..StatefulSet::default()
    }
}

fn placement_gpu<'a>(
    by_node: &'a BTreeMap<String, NodeGpu>,
    workspace: &Workspace,
    placement: &ResolvedPlacement,
) -> Option<&'a NodeGpu> {
    if let Some(host) = workspace
        .node_name
        .as_ref()
        .or_else(|| placement.selector.get("kubernetes.io/hostname"))
    {
        return by_node.get(host);
    }

    // Preferences cannot rule out other hosts. Only infer a mapping shared by
    // every host allowed by the required list and the workspace's exclusions.
    let mut hosts = placement
        .required_hosts
        .iter()
        .filter(|host| !workspace.template.automatic_excluded_hosts.contains(host));
    let gpu = by_node.get(hosts.next()?)?;
    hosts
        .all(|host| by_node.get(host) == Some(gpu))
        .then_some(gpu)
}

fn containers(
    builder: &ResourceBuilder,
    pod: WorkspacePod<'_>,
    workspace: &Workspace,
    names: &WorkspaceResourceNames,
    route_key: &str,
) -> Vec<Container> {
    let mut containers = vec![pod.workspace_container(
        &workspace.template.image,
        workspace_resources(pod, workspace),
        names,
    )];
    if let Some(buildkit) = pod.buildkit_container(&builder.buildkit_image) {
        containers.push(buildkit);
    }
    if !workspace.template.restricted_ssh {
        containers.push(ttyd::container(builder, pod, route_key));
    }
    containers
}

fn pod_spec(
    builder: &ResourceBuilder,
    pod: WorkspacePod<'_>,
    workspace: &Workspace,
    containers: Vec<Container>,
    names: &WorkspaceResourceNames,
    placement: &ResolvedPlacement,
) -> PodSpec {
    let init_containers = if workspace.template.buildkit {
        vec![pod.workspace_scratch_init_container(&workspace.template.image)]
    } else {
        Vec::new()
    };
    let cluster_access = workspace.template.cluster_access;
    let mut spec = PodSpec {
        automount_service_account_token: Some(cluster_access),
        service_account_name: cluster_access.then(|| names.service_account.clone()),
        runtime_class_name: pod.runtime_class_name().map(str::to_owned),
        init_containers: Some(init_containers),
        containers,
        affinity: placement_affinity(
            placement,
            workspace.node_name.as_deref(),
            &workspace.template.automatic_excluded_hosts,
        ),
        node_selector: (!placement.selector.is_empty()).then(|| placement.selector.clone()),
        security_context: pod.pod_security_context(),
        image_pull_secrets: pod.image_pull_secrets(),
        volumes: Some(workspace_volumes(
            workspace,
            names,
            builder.ttyd_mtls.as_ref(),
            builder.http_proxy_enabled() && !workspace.template.restricted_ssh,
        )),
        ..PodSpec::default()
    };
    if workspace.template.restricted_ssh {
        restricted_ssh::configure(&mut spec, pod, &workspace.template.image);
    }
    if workspace.template.codex_daemon_uid.is_some() {
        spec.volumes.get_or_insert_default().push(Volume {
            name: CODEX_DAEMON_VOLUME.to_owned(),
            empty_dir: Some(bounded_empty_dir("1Mi", Some("Memory"))),
            ..Volume::default()
        });
    }
    if pod.shared_claim {
        // Project inheritance can be changed by file owners in the initial
        // user namespace. This covers init, workspace and sidecar containers.
        spec.host_users = Some(false);
        if let Some(volumes) = spec.volumes.as_mut() {
            volumes.retain(|volume| volume.name != "workspace-scratch");
        }
        rewrite_shared_claim_mounts(&mut spec, names);
    }
    spec
}

fn placement_affinity(
    placement: &ResolvedPlacement,
    node_name: Option<&str>,
    manual_only_nodes: &[String],
) -> Option<Affinity> {
    let mut requirements = Vec::new();
    if !placement.required_hosts.is_empty() {
        requirements.push(hostname_requirement("In", placement.required_hosts.clone()));
    }
    if let Some(name) = node_name {
        requirements.push(hostname_requirement("In", vec![name.to_owned()]));
    } else if !manual_only_nodes.is_empty() {
        requirements.push(hostname_requirement("NotIn", manual_only_nodes.to_vec()));
    }
    let required = (!requirements.is_empty()).then(|| NodeSelector {
        node_selector_terms: vec![NodeSelectorTerm {
            match_expressions: Some(requirements),
            ..NodeSelectorTerm::default()
        }],
    });
    let preferred = (!placement.preferred_hosts.is_empty()).then(|| {
        vec![PreferredSchedulingTerm {
            weight: 100,
            preference: NodeSelectorTerm {
                match_expressions: Some(vec![hostname_requirement(
                    "In",
                    placement.preferred_hosts.clone(),
                )]),
                ..NodeSelectorTerm::default()
            },
        }]
    });
    if required.is_none() && preferred.is_none() {
        return None;
    }
    Some(Affinity {
        node_affinity: Some(NodeAffinity {
            required_during_scheduling_ignored_during_execution: required,
            preferred_during_scheduling_ignored_during_execution: preferred,
        }),
        ..Affinity::default()
    })
}

fn hostname_requirement(operator: &str, values: Vec<String>) -> NodeSelectorRequirement {
    NodeSelectorRequirement {
        key: "kubernetes.io/hostname".to_owned(),
        operator: operator.to_owned(),
        values: Some(values),
    }
}

fn workspace_resources(pod: WorkspacePod<'_>, workspace: &Workspace) -> ResourceRequirements {
    let mut requests = pod.resource_requests();
    let mut limits = pod.resource_limits();
    if workspace.template.resources.gpu_count > 0 {
        let quantity = Quantity(workspace.template.resources.gpu_count.to_string());
        let resource = pod.gpu.map_or(NodeGpu::DEFAULT_RESOURCE_NAME, |gpu| {
            gpu.resource_name.as_str()
        });
        requests.insert(resource.to_owned(), quantity.clone());
        limits.insert(resource.to_owned(), quantity);
    }
    ResourceRequirements {
        requests: Some(requests),
        limits: Some(limits),
        ..ResourceRequirements::default()
    }
}

fn workspace_volumes(
    workspace: &Workspace,
    names: &WorkspaceResourceNames,
    ttyd_mtls: Option<&super::TtydMtlsConfig>,
    http_proxy_enabled: bool,
) -> Vec<Volume> {
    let mut volumes = vec![
        Volume {
            name: "ssh-identity".to_owned(),
            secret: Some(SecretVolumeSource {
                secret_name: Some(names.ssh_identity_secret.clone()),
                default_mode: Some(0o400),
                ..SecretVolumeSource::default()
            }),
            ..Volume::default()
        },
        Volume {
            name: "workspace-files-secret".to_owned(),
            secret: Some(SecretVolumeSource {
                secret_name: Some(names.files_secret.clone()),
                ..SecretVolumeSource::default()
            }),
            ..Volume::default()
        },
        Volume {
            name: "workspace-files-config".to_owned(),
            config_map: Some(ConfigMapVolumeSource {
                name: names.files_config_map.clone(),
                ..ConfigMapVolumeSource::default()
            }),
            ..Volume::default()
        },
        Volume {
            name: "workspace-config".to_owned(),
            config_map: Some(ConfigMapVolumeSource {
                name: names.workspace_config.clone(),
                default_mode: Some(0o555),
                ..ConfigMapVolumeSource::default()
            }),
            ..Volume::default()
        },
        Volume {
            name: "runtime-ssh".to_owned(),
            empty_dir: Some(bounded_empty_dir("128Mi", Some("Memory"))),
            ..Volume::default()
        },
        Volume {
            name: "ttyd-tmp".to_owned(),
            empty_dir: Some(bounded_empty_dir("128Mi", Some("Memory"))),
            ..Volume::default()
        },
        scratch_volume(workspace, names),
    ];
    if let Some(binding) = &workspace.home_volume_binding {
        volumes.push(Volume {
            name: names.data_claim_template.clone(),
            persistent_volume_claim: Some(PersistentVolumeClaimVolumeSource {
                claim_name: binding.claim_name.clone(),
                read_only: Some(false),
            }),
            ..Volume::default()
        });
    }
    if let Some(mtls) = ttyd_mtls {
        volumes.push(ttyd_tls_volume(mtls));
    }
    if http_proxy_enabled {
        volumes.push(Volume {
            name: "http-proxy-routes".to_owned(),
            config_map: Some(ConfigMapVolumeSource {
                name: names.http_proxy_config.clone(),
                optional: Some(true),
                ..ConfigMapVolumeSource::default()
            }),
            ..Volume::default()
        });
    }
    volumes
}

fn scratch_volume(workspace: &Workspace, names: &WorkspaceResourceNames) -> Volume {
    Volume {
        name: "workspace-scratch".to_owned(),
        persistent_volume_claim: Some(PersistentVolumeClaimVolumeSource {
            claim_name: workspace
                .scratch_volume_binding
                .as_ref()
                .map_or_else(|| names.scratch_pvc(), |binding| binding.claim_name.clone()),
            read_only: Some(false),
        }),
        ..Volume::default()
    }
}

pub(crate) fn shared_home_scratch_claim(workspace: &Workspace) -> bool {
    // StatefulSet-generated claims have no explicit binding. The persisted
    // template determines the mount layout before the scheduler binds the PVC.
    if workspace.template.storage_policy.temporary_storage_gib == 0 {
        return true;
    }
    let (Some(home), Some(scratch)) = (
        workspace.home_volume_binding.as_ref(),
        workspace.scratch_volume_binding.as_ref(),
    ) else {
        return false;
    };
    home.is_valid()
        && scratch.is_valid()
        && home.namespace == scratch.namespace
        && home.claim_name == scratch.claim_name
        && home.claim_uid == scratch.claim_uid
}

fn rewrite_shared_claim_mounts(spec: &mut PodSpec, names: &WorkspaceResourceNames) {
    for container in spec
        .init_containers
        .iter_mut()
        .flatten()
        .chain(spec.containers.iter_mut())
    {
        for mount in container.volume_mounts.iter_mut().flatten() {
            let (rename, prefix) = if mount.name == names.data_claim_template {
                (false, "home")
            } else if mount.name == "workspace-scratch" {
                (true, "temporary")
            } else {
                continue;
            };
            if rename {
                mount.name = names.data_claim_template.clone();
            }
            mount.sub_path = Some(match mount.sub_path.as_deref() {
                Some(path) if !path.is_empty() => format!("{prefix}/{path}"),
                _ => prefix.to_owned(),
            });
        }
    }
}

pub(super) fn scratch_claim(
    builder: &ResourceBuilder,
    runtime: &WorkspaceRuntimeNames,
    stable_labels: &BTreeMap<String, String>,
    workspace: &Workspace,
) -> PersistentVolumeClaim {
    let mut labels = stable_labels.clone();
    labels.insert(super::STORAGE_ROLE_LABEL.to_owned(), "temporary".to_owned());
    PersistentVolumeClaim {
        metadata: namespaced_metadata(
            &runtime.resources.scratch_pvc(),
            &runtime.namespace,
            &labels,
        ),
        spec: Some(PersistentVolumeClaimSpec {
            access_modes: Some(vec!["ReadWriteOnce".to_owned()]),
            storage_class_name: Some(builder.scratch_storage_class_name.clone()),
            resources: Some(storage_resources(&format!(
                "{}Gi",
                workspace.template.storage_policy.temporary_storage_gib
            ))),
            ..PersistentVolumeClaimSpec::default()
        }),
        ..PersistentVolumeClaim::default()
    }
}

fn ttyd_tls_volume(mtls: &super::TtydMtlsConfig) -> Volume {
    Volume {
        name: "ttyd-tls".to_owned(),
        projected: Some(ProjectedVolumeSource {
            default_mode: Some(0o400),
            sources: Some(vec![
                VolumeProjection {
                    secret: Some(SecretProjection {
                        name: mtls.server_tls_secret_name.clone(),
                        optional: None,
                        items: Some(vec![
                            KeyToPath {
                                key: "tls.crt".to_owned(),
                                path: "tls.crt".to_owned(),
                                mode: Some(0o400),
                            },
                            KeyToPath {
                                key: "tls.key".to_owned(),
                                path: "tls.key".to_owned(),
                                mode: Some(0o400),
                            },
                        ]),
                    }),
                    ..VolumeProjection::default()
                },
                VolumeProjection {
                    secret: Some(SecretProjection {
                        name: mtls.client_ca_secret_name.clone(),
                        optional: None,
                        items: Some(vec![KeyToPath {
                            key: "ca.crt".to_owned(),
                            path: "ca.crt".to_owned(),
                            mode: Some(0o400),
                        }]),
                    }),
                    ..VolumeProjection::default()
                },
            ]),
        }),
        ..Volume::default()
    }
}

fn bounded_empty_dir(size: &str, medium: Option<&str>) -> EmptyDirVolumeSource {
    EmptyDirVolumeSource {
        medium: medium.map(str::to_owned),
        size_limit: Some(Quantity(size.to_owned())),
    }
}

fn workspace_claim(
    builder: &ResourceBuilder,
    mut stable_labels: BTreeMap<String, String>,
    workspace: &Workspace,
    names: &WorkspaceResourceNames,
) -> PersistentVolumeClaim {
    stable_labels.insert(super::STORAGE_ROLE_LABEL.to_owned(), "home".to_owned());
    PersistentVolumeClaim {
        metadata: ObjectMeta {
            name: Some(names.data_claim_template.clone()),
            labels: Some(stable_labels),
            ..ObjectMeta::default()
        },
        spec: Some(PersistentVolumeClaimSpec {
            access_modes: Some(vec!["ReadWriteOnce".to_owned()]),
            storage_class_name: if workspace.template.storage_policy.use_longhorn {
                Some("longhorn".to_owned())
            } else {
                builder.storage_class_name.clone()
            },
            resources: Some(storage_resources(&format!(
                "{}Gi",
                workspace.template.resources.disk_gib
            ))),
            ..PersistentVolumeClaimSpec::default()
        }),
        ..PersistentVolumeClaim::default()
    }
}

fn storage_resources(size: &str) -> VolumeResourceRequirements {
    VolumeResourceRequirements {
        requests: Some(BTreeMap::from([(
            "storage".to_owned(),
            Quantity(size.to_owned()),
        )])),
        ..VolumeResourceRequirements::default()
    }
}
