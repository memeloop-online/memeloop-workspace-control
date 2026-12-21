use std::collections::BTreeMap;

use k8s_openapi::{
    ByteString,
    api::{
        core::v1::{
            ConfigMap, Secret, Service, ServiceAccount, ServicePort, ServiceSpec, VolumeMount,
        },
        rbac::v1::{ClusterRoleBinding, RoleRef, Subject},
    },
    apimachinery::pkg::{apis::meta::v1::ObjectMeta, util::intstr::IntOrString},
};

use super::{
    COMPONENT_LABEL, bootstrap_refresh::WORKSPACE_BOOTSTRAP, buildkit, workload::restricted_ssh,
    workspace_pod::WorkspacePod,
};
use crate::{workspace_runtime::WorkspaceRuntimeNames, workspaces::AccessMode};

pub(super) fn service(
    runtime: &WorkspaceRuntimeNames,
    labels: &BTreeMap<String, String>,
    pod_labels: &BTreeMap<String, String>,
    web_shell: bool,
) -> Service {
    let mut ports = vec![service_port("ssh", 2222)];
    if web_shell {
        ports.push(service_port("web-shell", 7681));
    }
    Service {
        metadata: namespaced_metadata(&runtime.resources.service, &runtime.namespace, labels),
        spec: Some(ServiceSpec {
            type_: Some("ClusterIP".to_owned()),
            // SSH is the recovery channel. An optional sidecar (for example BuildKit) must not
            // remove the workspace endpoint while sshd itself remains available.
            publish_not_ready_addresses: Some(true),
            selector: Some(pod_labels.clone()),
            ports: Some(ports),
            ..ServiceSpec::default()
        }),
        ..Service::default()
    }
}

pub(super) fn internal_ssh_service(
    runtime: &WorkspaceRuntimeNames,
    labels: &BTreeMap<String, String>,
    pod_labels: &BTreeMap<String, String>,
    access_mode: AccessMode,
    enabled: bool,
) -> Option<Service> {
    (enabled && access_mode == AccessMode::Internal).then(|| Service {
        metadata: namespaced_metadata(&runtime.resources.ssh_service, &runtime.namespace, labels),
        spec: Some(ServiceSpec {
            type_: Some("NodePort".to_owned()),
            publish_not_ready_addresses: Some(true),
            selector: Some(pod_labels.clone()),
            // Deliberately omit nodePort: Kubernetes owns stable allocation for the life of
            // this Service. ttyd remains reachable only on the separate ClusterIP Service.
            ports: Some(vec![service_port("ssh", 2222)]),
            ..ServiceSpec::default()
        }),
        ..Service::default()
    })
}

pub(super) fn cluster_admin_service_account(
    runtime: &WorkspaceRuntimeNames,
    labels: &BTreeMap<String, String>,
    enabled: bool,
) -> Option<ServiceAccount> {
    enabled.then(|| ServiceAccount {
        metadata: namespaced_metadata(
            &runtime.resources.service_account,
            &runtime.namespace,
            labels,
        ),
        automount_service_account_token: Some(true),
        ..ServiceAccount::default()
    })
}

pub(super) fn cluster_admin_binding(
    name: &str,
    runtime: &WorkspaceRuntimeNames,
    labels: &BTreeMap<String, String>,
    enabled: bool,
) -> Option<ClusterRoleBinding> {
    enabled.then(|| ClusterRoleBinding {
        metadata: ObjectMeta {
            name: Some(name.to_owned()),
            labels: Some(labels.clone()),
            ..ObjectMeta::default()
        },
        role_ref: RoleRef {
            api_group: Some("rbac.authorization.k8s.io".to_owned()),
            kind: "ClusterRole".to_owned(),
            name: "cluster-admin".to_owned(),
        },
        subjects: Some(vec![Subject {
            kind: "ServiceAccount".to_owned(),
            name: runtime.resources.service_account.clone(),
            namespace: Some(runtime.namespace.clone()),
            ..Subject::default()
        }]),
    })
}

pub(super) fn pod_labels(labels: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut labels = labels.clone();
    labels.insert(COMPONENT_LABEL.to_owned(), "workspace".to_owned());
    labels
}

pub(crate) fn namespaced_metadata(
    name: &str,
    namespace: &str,
    labels: &BTreeMap<String, String>,
) -> ObjectMeta {
    ObjectMeta {
        name: Some(name.to_owned()),
        namespace: Some(namespace.to_owned()),
        labels: Some(labels.clone()),
        ..ObjectMeta::default()
    }
}

pub(super) fn mount(name: &str, path: &str, read_only: bool) -> VolumeMount {
    VolumeMount {
        name: name.to_owned(),
        mount_path: path.to_owned(),
        read_only: Some(read_only),
        ..VolumeMount::default()
    }
}

pub(super) fn workspace_mounts(
    data_volume_name: &str,
    home: &str,
    secondary_home: Option<&str>,
) -> Vec<VolumeMount> {
    let mut mounts = vec![
        mount(data_volume_name, home, false),
        mount("runtime-ssh", "/run/mwc-ssh", false),
        mount("ssh-identity", "/etc/ssh/platform", true),
        mount("workspace-config", "/etc/workspace-platform", true),
        mount(
            "workspace-files-secret",
            "/var/run/workspace-injections/secret",
            true,
        ),
        mount(
            "workspace-files-config",
            "/var/run/workspace-injections/config",
            true,
        ),
    ];
    if let Some(secondary_home) = secondary_home {
        mounts.push(mount(data_volume_name, secondary_home, false));
    }
    mounts
}

pub(super) fn workspace_config(
    runtime: &WorkspaceRuntimeNames,
    labels: &BTreeMap<String, String>,
    pod: WorkspacePod<'_>,
) -> ConfigMap {
    let mut data = if pod.restricted_ssh() {
        restricted_ssh::config(pod)
    } else {
        BTreeMap::from([
            (
                "sshd_config".to_owned(),
                format!(
                    "Port 2222\nListenAddress 0.0.0.0\nHostKey /run/mwc-ssh/ssh_host_ed25519_key\nAuthorizedKeysFile /run/mwc-ssh/authorized_keys\nBanner /run/mwc-ssh/storage-banner\nStrictModes {}\n{}PasswordAuthentication no\nKbdInteractiveAuthentication no\nPermitRootLogin no\nAllowUsers {}\nAllowTcpForwarding yes\nPermitTunnel no\nX11Forwarding no\nSubsystem sftp internal-sftp\nPidFile /run/mwc-ssh/sshd.pid\n",
                    pod.ssh_strict_modes(),
                    pod.ssh_set_env(),
                    pod.login_user
                ),
            ),
            (
                WORKSPACE_BOOTSTRAP.0.to_owned(),
                WORKSPACE_BOOTSTRAP.1.to_owned(),
            ),
        ])
    };
    if pod.has_buildkit() {
        data.insert("buildkitd.toml".to_owned(), buildkit::CONFIG.to_owned());
        if pod.shared_claim {
            for file in buildkit::ID_FILES {
                data.insert(
                    format!("buildkit-{file}"),
                    buildkit::SUBORDINATE_IDS.to_owned(),
                );
            }
        }
    }
    ConfigMap {
        metadata: namespaced_metadata(
            &runtime.resources.workspace_config,
            &runtime.namespace,
            labels,
        ),
        data: Some(data),
        ..ConfigMap::default()
    }
}

pub(super) fn ssh_identity(
    runtime: &WorkspaceRuntimeNames,
    labels: &BTreeMap<String, String>,
    identity: Option<&crate::storage::WorkspaceSshIdentity>,
) -> Secret {
    let data = identity.map(|identity| {
        BTreeMap::from([
            (
                "ssh_host_ed25519_key".to_owned(),
                ByteString(identity.private_key.as_bytes().to_vec()),
            ),
            (
                "ssh_host_ed25519_key.pub".to_owned(),
                ByteString(identity.public.public_key.as_bytes().to_vec()),
            ),
        ])
    });
    Secret {
        metadata: namespaced_metadata(
            &runtime.resources.ssh_identity_secret,
            &runtime.namespace,
            labels,
        ),
        data,
        type_: Some("Opaque".to_owned()),
        ..Secret::default()
    }
}

fn service_port(name: &str, port: i32) -> ServicePort {
    ServicePort {
        name: Some(name.to_owned()),
        port,
        protocol: Some("TCP".to_owned()),
        target_port: Some(IntOrString::Int(port)),
        ..ServicePort::default()
    }
}
