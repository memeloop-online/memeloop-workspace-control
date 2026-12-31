use std::collections::BTreeMap;

use k8s_openapi::api::core::v1::{
    Capabilities, Container, ContainerPort, PodSecurityContext, PodSpec, ResourceRequirements,
    SeccompProfile, SecurityContext, Volume,
};

use crate::templates::RESTRICTED_SSH_UID;

use super::{
    super::{
        bootstrap_refresh::RESTRICTED_SSH,
        workspace_pod::{
            CODEX_DAEMON_VOLUME, RESTRICTED_SSH_CPU_LIMIT, WorkspacePod, codex_daemon_mount,
            quantities,
        },
    },
    bounded_empty_dir, mount,
};

const SCRIPT: &str = "/etc/workspace-platform/mwc-restricted-ssh";
const RUNTIME: &str = "/run/mwc-ssh";
const PEERS: &str = "/run/mwc-ssh-peers";
const GATEWAY_RUNTIME: &str = "restricted-ssh-gateway";
const PEER_KEYS: &str = "restricted-ssh-peers";

fn security(read_only_root: bool) -> SecurityContext {
    SecurityContext {
        allow_privilege_escalation: Some(false),
        capabilities: Some(Capabilities {
            drop: Some(vec!["ALL".to_owned()]),
            ..Capabilities::default()
        }),
        read_only_root_filesystem: Some(read_only_root),
        ..SecurityContext::default()
    }
}

fn script_args(mode: &str) -> Option<Vec<String>> {
    Some(vec![SCRIPT.to_owned(), mode.to_owned()])
}

pub(super) fn configure(spec: &mut PodSpec, pod: WorkspacePod<'_>, image: &str) {
    spec.security_context = Some(PodSecurityContext {
        run_as_user: Some(i64::from(RESTRICTED_SSH_UID)),
        run_as_group: Some(1000),
        run_as_non_root: Some(true),
        fs_group: Some(1000),
        fs_group_change_policy: Some("OnRootMismatch".to_owned()),
        seccomp_profile: Some(SeccompProfile {
            type_: "RuntimeDefault".to_owned(),
            ..SeccompProfile::default()
        }),
        ..PodSecurityContext::default()
    });
    let volumes = spec.volumes.get_or_insert_default();
    for name in [GATEWAY_RUNTIME, PEER_KEYS] {
        volumes.push(Volume {
            name: name.to_owned(),
            empty_dir: Some(bounded_empty_dir("1Mi", Some("Memory"))),
            ..Volume::default()
        });
    }

    let workspace = &mut spec.containers[0];
    workspace.command = Some(vec!["/bin/sh".to_owned()]);
    workspace.args = script_args("workspace");
    workspace.security_context = Some(security(false));
    workspace.ports = None; // Backend SSH listens only on 127.0.0.1.
    let readiness_probe = workspace.readiness_probe.clone();
    let mounts = workspace.volume_mounts.get_or_insert_default();
    mounts.retain(|mount| {
        !matches!(
            mount.name.as_str(),
            "ssh-identity" | "workspace-files-config" | "workspace-files-secret"
        )
    });
    mounts.push(mount(PEER_KEYS, PEERS, true));
    if pod.has_codex_daemon_mount() {
        let mut socket_mount = codex_daemon_mount(RESTRICTED_SSH_UID);
        socket_mount.sub_path = Some("socket".to_owned());
        mounts.push(socket_mount);
    }

    let mut init = pod.workspace_scratch_init_container(image);
    init.command = Some(vec!["/bin/sh".to_owned()]);
    init.args = script_args("init");
    init.security_context = Some(security(true));
    init.volume_mounts.get_or_insert_default().extend([
        mount("workspace-config", "/etc/workspace-platform", true),
        mount("runtime-ssh", RUNTIME, false),
        mount(GATEWAY_RUNTIME, "/run/mwc-ssh-gateway", false),
        mount(PEER_KEYS, PEERS, false),
    ]);
    if pod.has_codex_daemon_mount() {
        init.volume_mounts.get_or_insert_default().push(mount(
            CODEX_DAEMON_VOLUME,
            "/run/mwc-codex",
            false,
        ));
    }
    spec.init_containers = Some(vec![init]);

    spec.containers.push(Container {
        name: "ssh-gateway".to_owned(),
        image: Some(image.to_owned()),
        command: Some(vec!["/bin/sh".to_owned()]),
        args: script_args("gateway"),
        working_dir: Some("/".to_owned()),
        security_context: Some(security(true)),
        ports: Some(vec![ContainerPort {
            container_port: 2222,
            name: Some("ssh".to_owned()),
            ..ContainerPort::default()
        }]),
        readiness_probe,
        resources: Some(ResourceRequirements {
            requests: Some(quantities(
                format!("{}m", pod.cpu_request_millis(10)),
                "16Mi",
                None,
            )),
            // Allow a CPU burst for both SSH handshakes: incoming and backend.
            limits: Some(quantities(RESTRICTED_SSH_CPU_LIMIT, "64Mi", None)),
            ..ResourceRequirements::default()
        }),
        volume_mounts: Some(vec![
            mount("ssh-identity", "/etc/ssh/platform", true),
            mount("workspace-config", "/etc/workspace-platform", true),
            mount(
                "workspace-files-config",
                "/var/run/workspace-injections/config",
                true,
            ),
            mount(
                "workspace-files-secret",
                "/var/run/workspace-injections/secret",
                true,
            ),
            mount(GATEWAY_RUNTIME, RUNTIME, false),
            mount(PEER_KEYS, PEERS, true),
        ]),
        ..Container::default()
    });
}

pub(in crate::kubernetes) fn config(pod: WorkspacePod<'_>) -> BTreeMap<String, String> {
    const COMMON: &str = "UsePAM no\nAllowUsers workspace\nPermitRootLogin no\nPasswordAuthentication no\nKbdInteractiveAuthentication no\nAuthenticationMethods publickey\nAuthorizedKeysFile none\nAuthorizedKeysCommandUser workspace\nPermitUserRC no\nDisableForwarding yes\nPidFile /run/mwc-ssh/sshd.pid\n";
    BTreeMap::from([
        (RESTRICTED_SSH.0.to_owned(), RESTRICTED_SSH.1.to_owned()),
        (
            "restricted_workspace_sshd".to_owned(),
            format!(
                "{COMMON}Port 2223\nListenAddress 127.0.0.1\nHostKey {RUNTIME}/workspace_host\nAuthorizedKeysCommand /bin/sh {SCRIPT} workspace-keys\nForceCommand /bin/sh {SCRIPT} shell\n{}",
                pod.ssh_set_env()
            ),
        ),
        (
            "restricted_gateway_sshd".to_owned(),
            format!(
                "{COMMON}Port 2222\nListenAddress 0.0.0.0\nHostKey {RUNTIME}/mwc_host\nAuthorizedKeysCommand /bin/sh {SCRIPT} gateway-keys\nForceCommand /bin/sh {SCRIPT} relay\n"
            ),
        ),
    ])
}
