use super::*;

#[test]
fn rejects_values_that_are_not_dns_labels() {
    for invalid in ["", "Public", "-public", "public-", "public_a"] {
        assert!(invalid.parse::<InstallationId>().is_err(), "{invalid}");
    }
}

#[test]
fn sqlite_rejects_horizontal_scaling() {
    let config = AppConfig {
        installation_id: "test".parse().unwrap(),
        listen_address: "127.0.0.1:8080".parse().unwrap(),
        database_url: "sqlite::memory:".to_owned(),
        replica_count: 2,
        instance_id: "one".to_owned(),
        ssh_public_host: None,
        internal_ssh_via_jump: false,
        internal_ssh_host: None,
        web_shell_public_origin: None,
        port_mapping_public_domain: None,
        prometheus_url: None,
        plugin_dir: None,
    };
    assert_eq!(
        config.validate(),
        Err(ConfigError::SqliteMultipleReplicas(2))
    );
}

#[test]
fn public_ssh_jump_address_accepts_hosts_with_optional_ports() {
    let label = "a".repeat(63);
    let longest = format!("{label}.{label}.{label}.{}:65535", "b".repeat(61));
    for address in [
        "ssh.example.com",
        "ssh.example.com.",
        "ssh.example.com.:2222",
        "10.50.0.1",
        "10.50.0.1:2222",
        "jump-1.example.com:1",
        "jump:65535",
        &longest,
    ] {
        let config = AppConfig {
            ssh_public_host: Some(address.to_owned()),
            ..ssh_config()
        };
        assert_eq!(config.validate(), Ok(()), "{address}");
    }
}

#[test]
fn public_ssh_jump_address_rejects_invalid_hosts_ports_and_extra_syntax() {
    let label = "a".repeat(63);
    let too_long = format!("{label}.{label}.{label}.{}:22", "b".repeat(62));
    for address in [
        "",
        ":22",
        "ssh:",
        "ssh:0",
        "ssh:65536",
        "ssh:+22",
        "ssh:-1",
        "ssh:abc",
        "ssh:22:23",
        "ssh:22\n",
        "ssh -p 22",
        "user@ssh:22",
        "ssh,other:22",
        "ssh;id:22",
        "SSH.example.com:22",
        "ssh..example.com",
        "-jump:22",
        "jump-.example.com:22",
        &format!("{label}a.example.com:22"),
        &too_long,
    ] {
        let config = AppConfig {
            ssh_public_host: Some(address.to_owned()),
            ..ssh_config()
        };
        assert_eq!(
            config.validate(),
            Err(ConfigError::InvalidSshPublicHost),
            "{address:?}"
        );
    }
}

fn ssh_config() -> AppConfig {
    AppConfig {
        installation_id: "test".parse().unwrap(),
        listen_address: "127.0.0.1:8080".parse().unwrap(),
        database_url: "sqlite::memory:".to_owned(),
        replica_count: 1,
        instance_id: "one".to_owned(),
        ssh_public_host: None,
        internal_ssh_via_jump: false,
        internal_ssh_host: None,
        web_shell_public_origin: None,
        port_mapping_public_domain: None,
        prometheus_url: None,
        plugin_dir: None,
    }
}

#[test]
fn internal_jump_requires_a_destination_and_allows_direct_overlap() {
    use crate::workspaces::AccessMode;

    let mut config = ssh_config();
    assert!(config.ssh_via_jump(AccessMode::Public));
    assert!(!config.ssh_via_jump(AccessMode::Internal));
    config.internal_ssh_via_jump = true;
    assert_eq!(config.validate(), Err(ConfigError::MissingSshJumpHost));
    config.ssh_public_host = Some("10.50.0.1:2222".to_owned());
    assert_eq!(config.validate(), Ok(()));
    config.internal_ssh_host = Some("10.50.0.1".to_owned());
    assert!(config.ssh_via_jump(AccessMode::Internal));
    assert_eq!(config.validate(), Ok(()));
}

#[test]
fn internal_ssh_host_accepts_tailnet_addresses_and_rejects_shell_text() {
    let base = AppConfig {
        internal_ssh_host: Some("100.64.12.34".to_owned()),
        ..ssh_config()
    };
    assert!(base.validate().is_ok());
    assert!(
        AppConfig {
            internal_ssh_host: Some("workspace-node.tailnet.example".to_owned()),
            ..base.clone()
        }
        .validate()
        .is_ok()
    );
    assert_eq!(
        AppConfig {
            internal_ssh_host: Some("node;touch /tmp/no".to_owned()),
            ..base
        }
        .validate(),
        Err(ConfigError::InvalidInternalSshHost)
    );
}

#[test]
fn prometheus_url_accepts_safe_base_urls_only() {
    let base = AppConfig {
        installation_id: "test".parse().unwrap(),
        listen_address: "127.0.0.1:8080".parse().unwrap(),
        database_url: "sqlite::memory:".to_owned(),
        replica_count: 1,
        instance_id: "one".to_owned(),
        ssh_public_host: None,
        internal_ssh_via_jump: false,
        internal_ssh_host: None,
        web_shell_public_origin: None,
        port_mapping_public_domain: None,
        prometheus_url: Some(
            "http://prometheus.monitoring.svc:9090/prometheus"
                .parse()
                .unwrap(),
        ),
        plugin_dir: None,
    };
    assert!(base.validate().is_ok());
    for invalid in [
        "ftp://prometheus.example",
        "http://user:password@prometheus.example",
        "http://prometheus.example?query=up",
        "http://prometheus.example/#fragment",
    ] {
        assert_eq!(
            AppConfig {
                prometheus_url: Some(invalid.parse().unwrap()),
                ..base.clone()
            }
            .validate(),
            Err(ConfigError::InvalidPrometheusUrl),
            "{invalid}"
        );
    }
}
