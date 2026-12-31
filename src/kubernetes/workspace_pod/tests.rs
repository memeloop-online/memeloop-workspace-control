use std::collections::BTreeSet;

use super::*;
use crate::{quota::Resources, workspace_runtime::WorkspaceResourceNames, workspaces::AccessMode};

fn resource_names() -> WorkspaceResourceNames {
    WorkspaceResourceNames::for_prefix("w-test")
}

fn template() -> WorkspaceTemplateSpec {
    WorkspaceTemplateSpec::standard(
        "registry.example/workspace:1",
        AccessMode::Internal,
        Resources {
            cpu_millis: 1_000,
            memory_mib: 1_024,
            gpu_count: 0,
            disk_gib: 10,
        },
    )
}

#[test]
fn injected_targets_do_not_remove_canonical_platform_environment() {
    let template = template();
    let pod = WorkspacePod::from_template(&template);
    let mut container = pod.workspace_container(
        "registry.example/workspace:1",
        ResourceRequirements::default(),
        &resource_names(),
    );
    apply_injected_environment_overrides(
        &template,
        &mut container,
        &BTreeSet::from([
            "HOME".to_owned(),
            "MWC_WORKSPACE_HOME".to_owned(),
            "CARGO_HOME".to_owned(),
            "NPM_CONFIG_CACHE".to_owned(),
        ]),
    );

    let environment = container.env.unwrap();
    assert!(!environment.iter().any(|item| item.name == "RUSTUP_HOME"));
    assert!(pod.is_platform_environment("RUSTUP_HOME"));
    assert_eq!(
        environment
            .iter()
            .filter(|item| item.name == "HOME")
            .map(|item| item.value.as_deref())
            .collect::<Vec<_>>(),
        [Some("/workspace")]
    );
    for (name, expected) in [
        ("CARGO_HOME", "/workspace/.cargo"),
        ("NPM_CONFIG_CACHE", "/var/lib/mwc/build-scratch/cache/npm"),
    ] {
        assert_eq!(
            environment
                .iter()
                .filter(|item| item.name == name)
                .map(|item| item.value.as_deref())
                .collect::<Vec<_>>(),
            [Some(expected)]
        );
    }
    assert_eq!(
        environment
            .iter()
            .filter(|item| item.name == "MWC_WORKSPACE_HOME")
            .map(|item| item.value.as_deref())
            .collect::<Vec<_>>(),
        [Some("/workspace")]
    );
}

#[test]
fn sshd_set_env_quotes_spaces_and_quotation_marks() {
    let mut template = template();
    template.workspace_home = "/home/node-dev".to_owned();
    template.cluster_access = true;
    template.buildkit = true;
    let config = WorkspacePod::from_template(&template).ssh_set_env();
    assert!(config.contains("\"HOME=/home/node-dev\""));
    assert!(!config.contains("RUSTUP_HOME="));
    assert!(config.contains("\"KUBECONFIG=/run/mwc-ssh/kubeconfig\""));
    assert!(config.contains("\"BUILDKIT_HOST=tcp://127.0.0.1:1234\""));
    assert!(config.contains(
        "\"PATH=/run/mwc-buildkit/bin:/home/node-dev/.local/bin:/home/node-dev/.local/share/pnpm:/home/node-dev/.cargo/bin:/usr/local/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin\""
    ));
    assert!(config.contains("\"CARGO_HOME=/home/node-dev/.cargo\""));
    assert!(config.contains("\"NPM_CONFIG_CACHE=/var/lib/mwc/build-scratch/cache/npm\""));
}

#[test]
fn workspace_disk_size_never_adds_a_node_storage_eviction_limit() {
    let mut template = template();
    template.storage_policy.temporary_storage_gib = 256;

    let limits = WorkspacePod::from_template(&template).resource_limits();
    assert!(!limits.contains_key("ephemeral-storage"));
}

#[test]
fn only_explicit_quota_handlers_move_container_budgets_to_scratch() {
    for runtime in [
        None,
        Some("runc"),
        Some("runsc"),
        Some("mwc-storage-ci"),
        Some("mwc-native-other"),
        Some("mwc-native"),
        Some("mwc-runsc"),
    ] {
        for buildkit in [false, true] {
            let mut template = template();
            template.runtime_class_name = runtime.map(str::to_owned);
            template.buildkit = buildkit;
            let pod = WorkspacePod::from_template(&template);
            let quota = matches!(runtime, Some("mwc-native" | "mwc-runsc"));
            let limits = pod.resource_limits();
            assert!(!limits.contains_key("ephemeral-storage"));
            assert_eq!(limits.get("cpu"), Some(&Quantity("1000m".to_owned())));
            assert_eq!(limits.get("memory"), Some(&Quantity("1024Mi".to_owned())));
            assert_eq!(
                pod.resource_requests().get("ephemeral-storage"),
                Some(&Quantity("512Mi".to_owned()))
            );
            let mut containers = vec![
                pod.workspace_container(
                    &template.image,
                    ResourceRequirements {
                        limits: Some(limits),
                        ..ResourceRequirements::default()
                    },
                    &resource_names(),
                ),
                pod.workspace_scratch_init_container(&template.image),
            ];
            containers.extend(pod.buildkit_container("buildkit"));
            let lock_mount = containers[0]
                .volume_mounts
                .iter()
                .flatten()
                .find(|mount| mount.mount_path == "/run/lock")
                .expect("workspace lock directory must use scratch");
            assert_eq!(lock_mount.name, "workspace-scratch");
            let lock_path = if quota { "data/run-lock" } else { "run-lock" };
            assert_eq!(lock_mount.sub_path.as_deref(), Some(lock_path));
            for container in containers {
                for mount in container
                    .volume_mounts
                    .iter()
                    .flatten()
                    .filter(|mount| mount.name == "workspace-scratch")
                {
                    let path = mount.sub_path.as_deref().unwrap_or("");
                    assert_eq!(path == "data" || path.starts_with("data/"), quota);
                }
                assert!(
                    !container
                        .resources
                        .as_ref()
                        .and_then(|r| r.limits.as_ref())
                        .is_some_and(|limits| limits.contains_key("ephemeral-storage"))
                );
            }
        }
    }
}

#[test]
fn scratch_init_prepares_only_enabled_top_level_subpaths() {
    let mut template = template();
    template.buildkit = false;
    let container =
        WorkspacePod::from_template(&template).workspace_scratch_init_container(&template.image);

    assert_eq!(container.name, "workspace-scratch-init");
    let mount = &container.volume_mounts.as_ref().unwrap()[0];
    assert_eq!(mount.name, "workspace-scratch");
    assert_eq!(mount.mount_path, "/var/lib/mwc/workspace-scratch");
    assert!(mount.sub_path.is_none());
    let environment = container.env.as_ref().unwrap();
    assert!(environment.iter().any(|variable| {
        variable.name == "MWC_BUILDKIT_ENABLED" && variable.value.as_deref() == Some("false")
    }));
    let script = &container.args.as_ref().unwrap()[0];
    assert!(script.contains("workspace-cache"));
    assert!(script.contains("codex-session-scratch"));
    assert!(script.contains("if [ \"$MWC_BUILDKIT_ENABLED\" = true ]"));
    assert!(script.contains("prepare_directory \"$scratch_root/build-cache\" 1000 1000"));
    assert!(script.contains("prepare_directory \"$scratch_root/build-cache/tmp\" 1000 1000"));
    assert!(!script.contains("chown -R"));
}

#[test]
fn buildkit_disabled_omits_its_scratch_mount() {
    let mut template = template();
    template.buildkit = false;
    let mounts = WorkspacePod::from_template(&template)
        .workspace_container(
            &template.image,
            ResourceRequirements::default(),
            &resource_names(),
        )
        .volume_mounts
        .unwrap();

    assert!(mounts.iter().any(|mount| {
        mount.name == "workspace-scratch"
            && mount.mount_path == "/var/lib/mwc/build-scratch"
            && mount.sub_path.as_deref() == Some("workspace-cache")
    }));
    assert!(mounts.iter().any(|mount| {
        mount.name == "workspace-scratch"
            && mount.mount_path == "/var/lib/mwc/codex-scratch"
            && mount.sub_path.as_deref() == Some("codex-session-scratch")
    }));
    assert!(!mounts.iter().any(|mount| {
        mount.mount_path == "/run/mwc-buildkit"
            || mount
                .sub_path
                .as_deref()
                .is_some_and(|path| path.starts_with("build-cache"))
    }));
}

#[test]
fn home_disk_margin_uses_the_fixed_platform_algorithm() {
    assert_eq!(fixed_home_disk_margin_mib(5), 512);
    assert_eq!(fixed_home_disk_margin_mib(60), 1_024);
}

#[test]
fn pid_probes_use_only_shell_builtins_and_require_each_process() {
    let dir = tempfile::tempdir().unwrap();
    let ready = |desktop| {
        let command = pid_probe(desktop).command.unwrap();
        std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(command[2].replace("/run/mwc-ssh/", "./"))
            .current_dir(dir.path())
            .env("PATH", "")
            .output()
            .unwrap()
            .status
            .success()
    };
    let live = format!("{}\n", std::process::id());
    let dead = "2147483647\n"; // Above Linux PID_MAX_LIMIT.
    let sshd = dir.path().join("sshd.pid");
    let desktop = dir.path().join("desktop.pid");
    assert!(!ready(false));
    std::fs::write(&sshd, "").unwrap();
    assert!(!ready(false));
    std::fs::write(&sshd, dead).unwrap();
    assert!(!ready(false));
    std::fs::write(&sshd, &live).unwrap();
    assert!(ready(false));
    assert!(!ready(true));
    std::fs::write(&desktop, dead).unwrap();
    assert!(!ready(true));
    std::fs::write(&desktop, live).unwrap();
    assert!(ready(true));
    std::fs::write(&sshd, dead).unwrap();
    assert!(!ready(true));
}

#[test]
fn desktop_probe_only_keeps_the_exact_legacy_pair() {
    let sshd = r#"test -s /run/mwc-ssh/sshd.pid && kill -0 "$(cat /run/mwc-ssh/sshd.pid)""#;
    let desktop =
        r#"test -s /run/mwc-ssh/desktop.pid && kill -0 "$(cat /run/mwc-ssh/desktop.pid)""#;
    let pair = format!("{sshd} && {desktop}");
    for script in [sshd, &pair, &format!("{pair} && false")] {
        let previous = Probe {
            exec: Some(ExecAction {
                command: Some(vec!["sh".into(), "-c".into(), script.into()]),
            }),
            ..Probe::default()
        };
        let mut desired = Probe {
            exec: Some(pid_probe(true)),
            ..Probe::default()
        };
        preserve_legacy_pid_probe(&previous, &mut desired);
        if script == pair {
            assert_eq!(desired.exec, previous.exec);
        } else {
            assert_eq!(desired.exec, Some(pid_probe(true)));
        }
    }
}

#[test]
fn desktop_template_injects_immutable_desktop_contract_and_declares_its_port() {
    let mut template = template();
    template.desktop = Some(crate::templates::DesktopEndpoint {
        internal_port: 6080,
        display_name: Some("Kali browser desktop".to_owned()),
    });
    let pod = WorkspacePod::from_template(&template);
    let mut container = pod.workspace_container(
        &template.image,
        ResourceRequirements::default(),
        &resource_names(),
    );
    apply_injected_environment_overrides(
        &template,
        &mut container,
        &BTreeSet::from([
            "MWC_DESKTOP_ENABLED".to_owned(),
            "MWC_DESKTOP_PORT".to_owned(),
        ]),
    );

    let environment = container.env.expect("workspace environment");
    assert!(environment.iter().any(|item| {
        item.name == "MWC_DESKTOP_ENABLED" && item.value.as_deref() == Some("true")
    }));
    assert!(
        environment.iter().any(|item| {
            item.name == "MWC_DESKTOP_PORT" && item.value.as_deref() == Some("6080")
        })
    );
    let ports = container.ports.expect("workspace ports");
    assert!(
        ports
            .iter()
            .any(|port| { port.name.as_deref() == Some("desktop") && port.container_port == 6080 })
    );
    let readiness = container
        .readiness_probe
        .and_then(|probe| probe.exec)
        .and_then(|action| action.command)
        .expect("desktop readiness command")
        .join(" ");
    assert!(readiness.contains("/run/mwc-ssh/sshd.pid"));
    assert!(readiness.contains("/run/mwc-ssh/desktop.pid"));
}
