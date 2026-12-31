use std::collections::BTreeMap;

use k8s_openapi::{
    api::core::v1::{
        Container, ContainerPort, EnvVar, ExecAction, LocalObjectReference, Probe,
        ResourceRequirements, VolumeMount,
    },
    apimachinery::pkg::api::resource::Quantity,
};

use crate::{templates::WorkspaceTemplateSpec, workspace_runtime::WorkspaceResourceNames};

use super::{
    buildkit,
    resource_helpers::{mount, workspace_mounts},
};

mod support;

pub(super) use support::quantities;
use support::{env, injection_env_from, root_security_context, sshd_argument};

const BOOTSTRAP: &str = "/etc/workspace-platform/mwc-workspace-bootstrap";
pub(super) const SCRATCH_INIT: &str = "workspace-scratch-init";
pub(super) const SCRATCH_INIT_CPU_LIMIT: &str = "100m";
pub(super) const RESTRICTED_SSH_CPU_LIMIT: &str = "500m";
const SCRATCH_ROOT: &str = "/var/lib/mwc/workspace-scratch";
const WORKSPACE_CACHE_SUB_PATH: &str = "workspace-cache";
const CODEX_SESSION_SUB_PATH: &str = "codex-session-scratch";
const BUILD_SCRATCH: &str = "/var/lib/mwc/build-scratch";
const CODEX_SCRATCH: &str = "/var/lib/mwc/codex-scratch";
const BUILDKIT_VOLUME_MOUNT: &str = "/run/mwc-buildkit";
pub(super) const CODEX_DAEMON_VOLUME: &str = "codex-daemon";
const CODEX_DAEMON_UID_ENV: &str = "MWC_CODEX_DAEMON_UID";
const INTERNAL_PLATFORM_ENVIRONMENT: [&str; 11] = [
    CODEX_DAEMON_UID_ENV,
    "MWC_WORKSPACE_USER",
    "MWC_WORKSPACE_HOME",
    "MWC_IN_CLUSTER_KUBECONFIG",
    "MWC_BUILDKIT_ENABLED",
    "MWC_BUILD_SCRATCH",
    "MWC_HOME_RESERVE_MIB",
    "MWC_DESKTOP_ENABLED",
    "MWC_DESKTOP_PORT",
    "MWC_PORT_MAPPINGS_FILE",
    "MWC_PORT_MAPPINGS_JSON",
];

fn pid_probe(desktop: bool) -> ExecAction {
    let check = |name| {
        let file = format!("/run/mwc-ssh/{name}.pid");
        format!(r#"test -s {file} && IFS= read -r pid < {file} && kill -0 "$pid""#)
    };
    let mut script = check("sshd");
    if desktop {
        script.push_str(" && ");
        script.push_str(&check("desktop"));
    }
    ExecAction {
        command: Some(vec!["sh".to_owned(), "-c".to_owned(), script]),
    }
}

pub(super) fn preserve_legacy_pid_probe(previous: &Probe, desired: &mut Probe) {
    const SSHD: &str = r#"test -s /run/mwc-ssh/sshd.pid && kill -0 "$(cat /run/mwc-ssh/sshd.pid)""#;
    const DESKTOP: &str =
        r#" && test -s /run/mwc-ssh/desktop.pid && kill -0 "$(cat /run/mwc-ssh/desktop.pid)""#;
    let Some([sh, flag, script]) = previous.exec.as_ref().and_then(|e| e.command.as_deref()) else {
        return;
    };
    let desktop = match script.strip_prefix(SSHD) {
        Some("") => false,
        Some(DESKTOP) => true,
        _ => return,
    };
    if sh == "sh" && flag == "-c" && desired.exec == Some(pid_probe(desktop)) {
        desired.exec.clone_from(&previous.exec);
    }
}

#[derive(Clone, Copy)]
pub(super) struct WorkspacePod<'a> {
    pub login_user: &'a str,
    pub home: &'a str,
    template: &'a WorkspaceTemplateSpec,
    pub(super) gpu: Option<&'a super::NodeGpu>,
    pub(super) shared_claim: bool,
}

impl<'a> WorkspacePod<'a> {
    pub fn from_workspace(workspace: &'a crate::workspaces::Workspace) -> Self {
        Self {
            shared_claim: super::workload::shared_home_scratch_claim(workspace),
            ..Self::from_template(&workspace.template)
        }
    }

    pub fn from_template(template: &'a WorkspaceTemplateSpec) -> Self {
        Self {
            login_user: &template.workspace_user,
            home: &template.workspace_home,
            template,
            gpu: None,
            shared_claim: false,
        }
    }

    pub fn resource_requests(&self) -> BTreeMap<String, Quantity> {
        quantities(
            format!(
                "{}m",
                self.cpu_request_millis(self.template.pod_requests.cpu_millis)
            ),
            format!("{}Mi", self.template.pod_requests.memory_mib),
            Some("512Mi".to_owned()),
        )
    }

    pub fn cpu_request_millis(&self, base_millis: u64) -> u64 {
        self.template.cpu_request_millis(base_millis)
    }

    pub fn ssh_strict_modes(self) -> &'static str {
        "yes"
    }

    pub fn restricted_ssh(self) -> bool {
        self.template.restricted_ssh
    }

    fn stock_codex_daemon_uid(self) -> Option<u32> {
        if self.restricted_ssh() {
            None
        } else {
            self.template.codex_daemon_uid
        }
    }

    pub(super) fn has_codex_daemon_mount(self) -> bool {
        self.template.codex_daemon_uid.is_some()
    }

    pub fn ssh_set_env(self) -> String {
        let assignments = self
            .session_platform_env()
            .into_iter()
            .chain(std::iter::once(env(
                "MWC_PORT_MAPPINGS_FILE",
                "/etc/workspace-platform/port-mappings.json",
            )))
            .filter_map(|variable| {
                variable
                    .value
                    .map(|value| sshd_argument(&variable.name, &value))
            })
            .collect::<Vec<_>>();
        if assignments.is_empty() {
            String::new()
        } else {
            format!("SetEnv {}\n", assignments.join(" "))
        }
    }

    pub fn resource_limits(&self) -> BTreeMap<String, Quantity> {
        quantities(
            format!("{}m", self.template.resources.cpu_millis),
            format!("{}Mi", self.template.resources.memory_mib),
            None,
        )
    }

    pub(super) fn runtime_class_name(&self) -> Option<&str> {
        if self.restricted_ssh() {
            return None;
        }
        self.template
            .runtime_class_name
            .as_deref()
            .or_else(|| self.gpu?.runtime_class_name.as_deref())
    }

    fn quota_runtime(&self) -> bool {
        matches!(self.runtime_class_name(), Some("mwc-native" | "mwc-runsc"))
    }

    fn scratch_runtime_container(&self, mut container: Container) -> Container {
        if self.quota_runtime() {
            // These two opt-in handlers place writable layers and CRI logs on
            // the scratch PVC. Their fail-closed wrapper reserves runtime-private/.
            for mount in container.volume_mounts.iter_mut().flatten() {
                if mount.name == buildkit::SCRATCH_VOLUME {
                    mount.sub_path = Some(match mount.sub_path.as_deref() {
                        Some(path) => format!("data/{path}"),
                        None => "data".to_owned(),
                    });
                }
            }
        }
        container
    }

    pub fn workspace_scratch_init_container(&self, image: &str) -> Container {
        // Key generation runs before the gateway, so it can use the same CPU burst.
        let cpu_limit = if self.restricted_ssh() {
            RESTRICTED_SSH_CPU_LIMIT
        } else {
            SCRATCH_INIT_CPU_LIMIT
        };
        self.scratch_runtime_container(Container {
            name: SCRATCH_INIT.to_owned(),
            image: Some(image.to_owned()),
            command: Some(vec!["sh".to_owned(), "-c".to_owned()]),
            args: Some(vec![
                scratch_init_script().replace("@BUILD_CACHE@", self.buildkit_cache()),
            ]),
            env: Some(vec![
                env("MWC_WORKSPACE_USER", self.login_user),
                env(
                    "MWC_BUILDKIT_ENABLED",
                    if self.template.buildkit {
                        "true"
                    } else {
                        "false"
                    },
                ),
            ]),
            volume_mounts: Some(vec![mount(buildkit::SCRATCH_VOLUME, SCRATCH_ROOT, false)]),
            resources: Some(ResourceRequirements {
                requests: Some(quantities(
                    format!("{}m", self.cpu_request_millis(10)),
                    "16Mi",
                    None,
                )),
                limits: Some(quantities(cpu_limit, "64Mi", None)),
                ..ResourceRequirements::default()
            }),
            security_context: Some(root_security_context(true)),
            ..Container::default()
        })
    }

    pub fn workspace_container(
        &self,
        image: &str,
        resources: ResourceRequirements,
        names: &WorkspaceResourceNames,
    ) -> Container {
        let env = self.platform_env();
        let mut ports = vec![ContainerPort {
            container_port: 2222,
            name: Some("ssh".to_owned()),
            protocol: Some("TCP".to_owned()),
            ..ContainerPort::default()
        }];
        if let Some(desktop) = &self.template.desktop {
            ports.push(ContainerPort {
                container_port: i32::from(desktop.internal_port),
                name: Some("desktop".to_owned()),
                protocol: Some("TCP".to_owned()),
                ..ContainerPort::default()
            });
        }
        self.scratch_runtime_container(Container {
            name: "workspace".to_owned(),
            image: Some(image.to_owned()),
            command: Some(vec![BOOTSTRAP.to_owned()]),
            args: Some(vec!["serve".to_owned()]),
            ports: Some(ports),
            readiness_probe: Some(Probe {
                exec: Some(pid_probe(self.template.desktop.is_some())),
                // Let kubelet probe as soon as the process is running. The PID
                // checks still gate traffic while SSH or the desktop starts.
                period_seconds: Some(2),
                timeout_seconds: Some(3),
                success_threshold: Some(1),
                failure_threshold: Some(3),
                ..Probe::default()
            }),
            resources: Some(resources),
            env: Some(env),
            env_from: Some(injection_env_from(names)),
            volume_mounts: Some(self.development_mounts(names)),
            security_context: Some(root_security_context(false)),
            ..Container::default()
        })
    }

    pub fn buildkit_container(&self, image: &str) -> Option<Container> {
        buildkit::container(*self, image).map(|container| self.scratch_runtime_container(container))
    }

    pub(super) fn buildkit_cache(self) -> &'static str {
        // RootlessKit's old subordinate IDs are not the pod userns mapping.
        // Isolate the entire daemon root, client and tmp; never chown the old tree.
        if self.shared_claim {
            "build-cache-userns"
        } else {
            "build-cache"
        }
    }

    pub fn pod_security_context(&self) -> Option<k8s_openapi::api::core::v1::PodSecurityContext> {
        None
    }

    pub fn image_pull_secrets(&self) -> Option<Vec<LocalObjectReference>> {
        // The current Harbor library images are public. A future template field can name a
        // namespaced pull Secret without changing image identity semantics.
        None
    }

    pub(super) fn has_buildkit(&self) -> bool {
        self.template.buildkit
    }

    fn secondary_home(&self) -> Option<&str> {
        None
    }

    fn platform_env(&self) -> Vec<EnvVar> {
        let mut environment = vec![
            env("MWC_WORKSPACE_USER", self.login_user),
            env("MWC_WORKSPACE_HOME", self.home),
            env(
                "MWC_IN_CLUSTER_KUBECONFIG",
                if self.template.cluster_access {
                    "true"
                } else {
                    "false"
                },
            ),
            env(
                "MWC_BUILDKIT_ENABLED",
                if self.template.buildkit {
                    "true"
                } else {
                    "false"
                },
            ),
            env("MWC_BUILD_SCRATCH", BUILD_SCRATCH),
            env(
                "MWC_HOME_RESERVE_MIB",
                &fixed_home_disk_margin_mib(self.template.resources.disk_gib).to_string(),
            ),
        ];
        if !self.restricted_ssh() {
            // An explicit empty value prevents an injected variable from enabling the
            // bootstrap action on a stock template without a socket mount.
            let uid = self.stock_codex_daemon_uid().map(|uid| uid.to_string());
            environment.push(env(
                CODEX_DAEMON_UID_ENV,
                uid.as_deref().unwrap_or_default(),
            ));
        }
        environment.extend(self.session_platform_env());
        if let Some(desktop) = &self.template.desktop {
            environment.extend([
                env("MWC_DESKTOP_ENABLED", "true"),
                env("MWC_DESKTOP_PORT", &desktop.internal_port.to_string()),
            ]);
        }
        environment
    }

    fn session_platform_env(self) -> Vec<EnvVar> {
        let mut environment = vec![
            env(
                "PATH",
                &format!(
                    "{}{}/.local/bin:{}/.local/share/pnpm:{}/.cargo/bin:/usr/local/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
                    if self.template.restricted_ssh {
                        "/opt/mwc-rust/bin:"
                    } else {
                        ""
                    },
                    self.home,
                    self.home,
                    self.home
                ),
            ),
            env("HOME", self.home),
            env("CARGO_HOME", &format!("{}/.cargo", self.home)),
            env("NPM_CONFIG_CACHE", &format!("{BUILD_SCRATCH}/cache/npm")),
            env("TMPDIR", &format!("{BUILD_SCRATCH}/tmp")),
            env("TMP", &format!("{BUILD_SCRATCH}/tmp")),
            env("TEMP", &format!("{BUILD_SCRATCH}/tmp")),
            env("XDG_CACHE_HOME", &format!("{BUILD_SCRATCH}/cache")),
            env("CARGO_TARGET_DIR", &format!("{BUILD_SCRATCH}/cargo-target")),
        ];
        if self.template.cluster_access {
            environment.push(env("KUBECONFIG", "/run/mwc-ssh/kubeconfig"));
        }
        if self.template.buildkit {
            environment[0] = env(
                "PATH",
                &format!(
                    "/run/mwc-buildkit/bin:{}/.local/bin:{}/.local/share/pnpm:{}/.cargo/bin:/usr/local/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
                    self.home, self.home, self.home,
                ),
            );
            environment.push(env("BUILDKIT_HOST", buildkit::ENDPOINT));
        }
        environment
    }

    fn is_platform_environment(self, name: &str) -> bool {
        INTERNAL_PLATFORM_ENVIRONMENT.contains(&name)
            || matches!(name, "PATH" | "HOME" | "RUSTUP_HOME" | "CARGO_HOME")
            || matches!(
                name,
                "TMPDIR"
                    | "TMP"
                    | "TEMP"
                    | "XDG_CACHE_HOME"
                    | "CARGO_TARGET_DIR"
                    | "NPM_CONFIG_CACHE"
            )
            || self.template.cluster_access && name == "KUBECONFIG"
            || self.template.buildkit && name == "BUILDKIT_HOST"
    }

    fn development_mounts(&self, names: &WorkspaceResourceNames) -> Vec<VolumeMount> {
        let mut mounts =
            workspace_mounts(&names.data_claim_template, self.home, self.secondary_home());
        mounts.extend([
            scratch_sub_path_mount("/tmp", "tmp"),
            scratch_sub_path_mount("/var/tmp", "tmp"),
            scratch_sub_path_mount("/run/lock", "run-lock"),
            scratch_sub_path_mount(BUILD_SCRATCH, WORKSPACE_CACHE_SUB_PATH),
            scratch_sub_path_mount(CODEX_SCRATCH, CODEX_SESSION_SUB_PATH),
        ]);
        if self.has_buildkit() {
            mounts.push(scratch_sub_path_mount(
                BUILDKIT_VOLUME_MOUNT,
                self.buildkit_cache(),
            ));
        }
        if let Some(uid) = self.stock_codex_daemon_uid() {
            mounts.push(codex_daemon_mount(uid));
        }
        mounts
    }
}

pub(super) fn codex_daemon_mount(uid: u32) -> VolumeMount {
    mount(
        CODEX_DAEMON_VOLUME,
        &format!("/tmp/codex-daemon-{uid}"),
        false,
    )
}

fn scratch_sub_path_mount(path: &str, sub_path: &str) -> VolumeMount {
    VolumeMount {
        name: buildkit::SCRATCH_VOLUME.to_owned(),
        mount_path: path.to_owned(),
        sub_path: Some(sub_path.to_owned()),
        read_only: Some(false),
        ..VolumeMount::default()
    }
}

fn fixed_home_disk_margin_mib(disk_gib: u64) -> u64 {
    disk_gib.saturating_mul(1_024).saturating_div(10).min(1_024)
}

fn scratch_init_script() -> &'static str {
    r#"set -eu
scratch_root=/var/lib/mwc/workspace-scratch
workspace_group=$(id -gn "$MWC_WORKSPACE_USER")

prepare_directory() {
    path=$1
    owner=$2
    group=$3
    if [ -L "$path" ] || { [ -e "$path" ] && [ ! -d "$path" ]; }; then
        echo "unsafe workspace scratch path: $path" >&2
        exit 70
    fi
    mkdir -p -- "$path"
    chown "$owner:$group" -- "$path"
    chmod 0700 -- "$path"
}

if [ -L "$scratch_root" ] || [ ! -d "$scratch_root" ]; then
    echo "workspace scratch volume is not mounted" >&2
    exit 70
fi
prepare_directory "$scratch_root/workspace-cache" "$MWC_WORKSPACE_USER" "$workspace_group"
prepare_directory "$scratch_root/codex-session-scratch" "$MWC_WORKSPACE_USER" "$workspace_group"
if [ "$MWC_BUILDKIT_ENABLED" = true ]; then
    prepare_directory "$scratch_root/@BUILD_CACHE@" 1000 1000
    prepare_directory "$scratch_root/@BUILD_CACHE@/tmp" 1000 1000
fi
"#
}

pub(super) fn apply_injected_environment_overrides(
    template: &WorkspaceTemplateSpec,
    container: &mut Container,
    injected_targets: &std::collections::BTreeSet<String>,
) {
    let Some(environment) = container.env.as_mut() else {
        return;
    };
    let pod = WorkspacePod::from_template(template);
    environment.retain(|variable| {
        if pod.is_platform_environment(&variable.name) {
            return true;
        }
        !injected_targets.contains(&variable.name)
    });
}

#[cfg(test)]
mod tests;
