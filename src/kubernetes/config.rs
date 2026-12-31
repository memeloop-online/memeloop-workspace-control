use std::{collections::BTreeMap, io, sync::Arc, time::Duration};

use ipnet::IpNet;

use super::{
    DynamicEgressRefresh, DynamicEgressRefreshConfig, InternetEgressConfig, ResourceBuilder,
    TtydMtlsConfig,
};
use crate::config::AppConfig;

pub fn manual_only_workspace_nodes() -> Result<Arc<Vec<String>>, io::Error> {
    Ok(Arc::new(
        optional_json_strings("MWC_MANUAL_ONLY_WORKSPACE_NODES_JSON")?.unwrap_or_default(),
    ))
}

pub fn workspace_port_api() -> Option<String> {
    std::env::var("MWC_WORKSPACE_PORT_API")
        .ok()
        .filter(|endpoint| !endpoint.trim().is_empty())
}

pub fn resource_builder(config: &AppConfig) -> Result<ResourceBuilder, io::Error> {
    let ttyd_image = std::env::var("MWC_TTYD_IMAGE").map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "MWC_TTYD_IMAGE is required when Kubernetes coordination is enabled",
        )
    })?;
    let buildkit_image = std::env::var("MWC_BUILDKIT_IMAGE").unwrap_or_else(|_| {
        "moby/buildkit:v0.33.0-rootless@sha256:80b15f0735e87bab7bf59ec4d695dfb4a7cfb25521cf56dc75d6f256285b63ef".to_owned()
    });
    let higress_namespace =
        std::env::var("MWC_HIGRESS_NAMESPACE").unwrap_or_else(|_| "higress-system".to_owned());
    let jump_host_namespace = std::env::var("MWC_JUMP_HOST_NAMESPACE")
        .unwrap_or_else(|_| crate::workspace_runtime::WORKSPACE_NAMESPACE.to_owned());
    let storage_class_name = std::env::var("MWC_STORAGE_CLASS_NAME")
        .ok()
        .filter(|value| !value.trim().is_empty());
    let scratch_storage_class_name = std::env::var("MWC_SCRATCH_STORAGE_CLASS_NAME")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "MWC_SCRATCH_STORAGE_CLASS_NAME is required when Kubernetes coordination is enabled",
            )
        })?;
    let web_shell_domain = std::env::var("MWC_WEB_SHELL_DOMAIN")
        .ok()
        .filter(|value| !value.trim().is_empty());
    if web_shell_domain.is_some() && !env_bool("MWC_WEB_SHELL_AUTH_CONFIGURED", false)? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "MWC_WEB_SHELL_AUTH_CONFIGURED=true is required before exposing ttyd routes",
        ));
    }
    if let Some(domain) = web_shell_domain.as_deref() {
        let expected_origin = format!("https://{domain}");
        if config.web_shell_public_origin.as_deref() != Some(expected_origin.as_str()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "MWC_WEB_SHELL_PUBLIC_ORIGIN must exactly match the configured Web Shell domain",
            ));
        }
    }
    let higress_pod_labels = match std::env::var("MWC_HIGRESS_POD_LABELS_JSON") {
        Ok(value) => {
            let labels: BTreeMap<String, String> =
                serde_json::from_str(&value).map_err(|error| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("MWC_HIGRESS_POD_LABELS_JSON must be a JSON string map: {error}"),
                    )
                })?;
            if labels.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "MWC_HIGRESS_POD_LABELS_JSON must not be empty",
                ));
            }
            labels
        }
        Err(std::env::VarError::NotPresent) => BTreeMap::from([(
            "app.kubernetes.io/name".to_owned(),
            "higress-gateway".to_owned(),
        )]),
        Err(error) => return Err(io::Error::new(io::ErrorKind::InvalidInput, error)),
    };
    let higress_source_cidrs = higress_source_cidrs()?;
    let internet_egress = internet_egress_config()?;
    let ttyd_mtls = authenticated_proxy_config(
        &higress_namespace,
        config.port_mapping_public_domain.as_deref(),
    )?;
    Ok(ResourceBuilder {
        installation_id: config.installation_id.clone(),
        ttyd_image,
        buildkit_image,
        gpu_by_node: gpu_by_node()?,
        ttyd_mtls,
        higress_namespace,
        higress_pod_labels,
        higress_source_cidrs,
        internet_egress,
        jump_host_namespace,
        jump_host_pod_labels: BTreeMap::from([(
            "app.kubernetes.io/name".to_owned(),
            "mwc-ssh-jump".to_owned(),
        )]),
        storage_class_name,
        scratch_storage_class_name,
        web_shell_domain,
        port_mapping_domain: config.port_mapping_public_domain.clone(),
        higress_gateway_name: std::env::var("MWC_HIGRESS_GATEWAY_NAME")
            .unwrap_or_else(|_| "higress-gateway".to_owned()),
        higress_https_section_name: std::env::var("MWC_HIGRESS_HTTPS_SECTION_NAME")
            .unwrap_or_else(|_| "https".to_owned()),
        internal_ssh_node_port_enabled: config.internal_ssh_host.is_some(),
        internal_ssh_via_jump: config.internal_ssh_via_jump,
    })
}

fn higress_source_cidrs() -> Result<Vec<String>, io::Error> {
    let Some(cidrs) = optional_json_strings("MWC_HIGRESS_SOURCE_CIDRS_JSON")? else {
        return Ok(Vec::new());
    };
    if cidrs.iter().any(|cidr| cidr.trim().is_empty()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "MWC_HIGRESS_SOURCE_CIDRS_JSON must not contain empty CIDRs",
        ));
    }
    Ok(cidrs)
}

fn authenticated_proxy_config(
    higress_namespace: &str,
    port_mapping_domain: Option<&str>,
) -> Result<Option<TtydMtlsConfig>, io::Error> {
    let config = ttyd_mtls_config(higress_namespace)?;
    if port_mapping_domain.is_some() && config.is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "authenticated port mappings require the workspace mTLS proxy configuration",
        ));
    }
    Ok(config)
}

pub fn dynamic_egress_refresh(
    builder: &ResourceBuilder,
) -> Result<Option<DynamicEgressRefresh>, io::Error> {
    let hostnames = optional_json_strings("MWC_EGRESS_DYNAMIC_BLOCKED_HOSTS_JSON")?;
    let Some(hostnames) = hostnames.filter(|hostnames| !hostnames.is_empty()) else {
        return Ok(None);
    };
    let egress = builder.internet_egress.clone().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "dynamic blocked hosts require internet-only egress configuration",
        )
    })?;
    let public_dns_servers = optional_json_strings("MWC_EGRESS_PUBLIC_DNS_SERVERS_JSON")?
        .unwrap_or_else(|| vec!["1.1.1.1".to_owned(), "1.0.0.1".to_owned()]);
    let public_dns_servers = public_dns_servers
        .into_iter()
        .map(|address| {
            address
                .parse()
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let interval = std::env::var("MWC_EGRESS_DYNAMIC_REFRESH_SECONDS")
        .unwrap_or_else(|_| "300".to_owned())
        .parse::<u64>()
        .map(Duration::from_secs)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    let config = DynamicEgressRefreshConfig::new(hostnames, public_dns_servers, interval)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    DynamicEgressRefresh::new(config, egress)
        .map(Some)
        .map_err(io::Error::other)
}

fn ttyd_mtls_config(gateway_namespace: &str) -> Result<Option<TtydMtlsConfig>, io::Error> {
    let server = optional_env("MWC_TTYD_MTLS_SERVER_SECRET")?;
    let client_ca = optional_env("MWC_TTYD_MTLS_CLIENT_CA_SECRET")?;
    let namespace = optional_env("MWC_HIGRESS_MTLS_CLIENT_SECRET_NAMESPACE")?;
    let client = optional_env("MWC_HIGRESS_MTLS_CLIENT_SECRET_NAME")?;
    parse_ttyd_mtls(server, client_ca, namespace, client, gateway_namespace)
}

fn parse_ttyd_mtls(
    server: Option<String>,
    client_ca: Option<String>,
    namespace: Option<String>,
    client: Option<String>,
    gateway_namespace: &str,
) -> Result<Option<TtydMtlsConfig>, io::Error> {
    match (server, client_ca, namespace, client) {
        (None, None, None, None) => Ok(None),
        (Some(server), Some(client_ca), Some(namespace), Some(client)) => {
            if namespace != gateway_namespace {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "MWC_HIGRESS_MTLS_CLIENT_SECRET_NAMESPACE must equal MWC_HIGRESS_NAMESPACE",
                ));
            }
            TtydMtlsConfig::new(server, client_ca, namespace, client)
                .map(Some)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "MWC_TTYD_MTLS_SERVER_SECRET, MWC_TTYD_MTLS_CLIENT_CA_SECRET, MWC_HIGRESS_MTLS_CLIENT_SECRET_NAMESPACE and MWC_HIGRESS_MTLS_CLIENT_SECRET_NAME must be configured together",
        )),
    }
}

fn internet_egress_config() -> Result<Option<InternetEgressConfig>, io::Error> {
    let namespace = optional_env("MWC_EGRESS_DNS_NAMESPACE")?;
    let labels = optional_json_map("MWC_EGRESS_DNS_POD_LABELS_JSON")?;
    let blocked = optional_cidrs("MWC_EGRESS_ADDITIONAL_BLOCKED_CIDRS_JSON")?;
    match (namespace, labels) {
        (None, None) if blocked.is_none() => Ok(None),
        (Some(namespace), Some(labels)) => {
            InternetEgressConfig::new(namespace, labels, blocked.unwrap_or_default())
                .map(Some)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "MWC_EGRESS_DNS_NAMESPACE and MWC_EGRESS_DNS_POD_LABELS_JSON must be set together when configuring internet-only egress",
        )),
    }
}

pub fn shared_storage_class_by_node_pool() -> Result<BTreeMap<String, String>, io::Error> {
    storage_classes_by_pool("MWC_SHARED_STORAGE_CLASS_BY_NODE_POOL_JSON", true)
}

pub fn longhorn_storage_class_by_node_pool() -> Result<BTreeMap<String, String>, io::Error> {
    storage_classes_by_pool("MWC_LONGHORN_STORAGE_CLASS_BY_NODE_POOL_JSON", false)
}

fn storage_classes_by_pool(
    key: &'static str,
    allow_host: bool,
) -> Result<BTreeMap<String, String>, io::Error> {
    let classes = optional_json_map::<String>(key)?.unwrap_or_default();
    for (target, class) in &classes {
        if !valid_storage_class_target(target, allow_host)
            || !super::ttyd_mtls::valid_dns_subdomain(class)
        {
            let targets = if allow_host {
                "pool or pool/hostname"
            } else {
                "pool"
            };
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{key} must map {targets} keys to valid StorageClass names"),
            ));
        }
    }
    Ok(classes)
}

fn valid_storage_class_target(target: &str, allow_host: bool) -> bool {
    match target.split_once('/') {
        Some((pool, host)) => {
            allow_host
                && crate::templates::valid_node_pool_name(pool)
                && crate::storage::valid_pool_host(host)
        }
        None => crate::templates::valid_node_pool_name(target),
    }
}

pub fn scratch_fallback() -> Result<Option<(String, String)>, io::Error> {
    let storage_class = optional_env("MWC_SCRATCH_FALLBACK_STORAGE_CLASS_NAME")?;
    let capacity_namespace = optional_env("MWC_SCRATCH_FALLBACK_CAPACITY_NAMESPACE")?;
    match (storage_class, capacity_namespace) {
        (None, None) => Ok(None),
        (Some(storage_class), Some(capacity_namespace))
            if !storage_class.is_empty() && !capacity_namespace.is_empty() =>
        {
            Ok(Some((storage_class, capacity_namespace)))
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "MWC_SCRATCH_FALLBACK_STORAGE_CLASS_NAME and MWC_SCRATCH_FALLBACK_CAPACITY_NAMESPACE must be set together",
        )),
    }
}

fn optional_env(name: &'static str) -> Result<Option<String>, io::Error> {
    match std::env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(error) => Err(io::Error::new(io::ErrorKind::InvalidInput, error)),
    }
}

fn env_bool(name: &'static str, default: bool) -> Result<bool, io::Error> {
    match std::env::var(name) {
        Ok(value) if matches!(value.as_str(), "1" | "true") => Ok(true),
        Ok(value) if matches!(value.as_str(), "0" | "false") => Ok(false),
        Ok(value) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{name} must be true, false, 1, or 0; got {value}"),
        )),
        Err(std::env::VarError::NotPresent) => Ok(default),
        Err(error) => Err(io::Error::new(io::ErrorKind::InvalidInput, error)),
    }
}

fn gpu_by_node() -> Result<BTreeMap<String, super::NodeGpu>, io::Error> {
    const KEY: &str = "MWC_GPU_BY_NODE_JSON";
    let nodes = optional_json_map::<super::NodeGpu>(KEY)?.unwrap_or_default();
    // An unqualified key like "cpu" would overwrite a standard container limit.
    for (node, gpu) in &nodes {
        if !gpu.resource_name.contains('/') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{KEY}: {node} needs an extended resourceName (domain/name)"),
            ));
        }
    }
    Ok(nodes)
}

fn optional_json_map<T: serde::de::DeserializeOwned>(
    name: &'static str,
) -> Result<Option<BTreeMap<String, T>>, io::Error> {
    let Some(value) = optional_env(name)? else {
        return Ok(None);
    };
    serde_json::from_str(&value).map(Some).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{name} must be a JSON map: {error}"),
        )
    })
}

fn optional_cidrs(name: &'static str) -> Result<Option<Vec<IpNet>>, io::Error> {
    let Some(value) = optional_env(name)? else {
        return Ok(None);
    };
    serde_json::from_str::<Vec<String>>(&value)
        .map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{name} must be a JSON string array: {error}"),
            )
        })?
        .into_iter()
        .map(|cidr| {
            cidr.parse::<IpNet>().map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{name} has invalid CIDR {cidr:?}: {error}"),
                )
            })
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

fn optional_json_strings(name: &'static str) -> Result<Option<Vec<String>>, io::Error> {
    let Some(value) = optional_env(name)? else {
        return Ok(None);
    };
    serde_json::from_str::<Vec<String>>(&value)
        .map(Some)
        .map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{name} must be a JSON string array: {error}"),
            )
        })
}

#[cfg(test)]
mod tests {
    use super::{parse_ttyd_mtls, valid_storage_class_target};

    #[test]
    fn only_local_storage_allows_an_explicit_pool_host() {
        for allow_host in [false, true] {
            assert!(valid_storage_class_target("compute", allow_host));
            assert_eq!(
                valid_storage_class_target("compute/worker-1.local", allow_host),
                allow_host
            );
            for invalid in ["", "1pool", "/host", "pool/", "pool/a/b", "pool/a b"] {
                assert!(!valid_storage_class_target(invalid, allow_host));
            }
        }
    }

    #[test]
    fn mtls_configuration_requires_all_four_references() {
        for mask in 0..16 {
            let result = parse_ttyd_mtls(
                (mask & 1 != 0).then(|| "ttyd-server".to_owned()),
                (mask & 2 != 0).then(|| "ttyd-client-ca".to_owned()),
                (mask & 4 != 0).then(|| "higress-system".to_owned()),
                (mask & 8 != 0).then(|| "ttyd-client".to_owned()),
                "higress-system",
            );
            match mask {
                0 => assert!(result.unwrap().is_none()),
                15 => assert!(result.unwrap().is_some()),
                _ => assert!(result.is_err()),
            }
        }
    }

    #[test]
    fn mtls_configuration_rejects_empty_secret_reference() {
        assert!(
            parse_ttyd_mtls(
                Some(String::new()),
                Some("ttyd-client-ca".to_owned()),
                Some("higress-system".to_owned()),
                Some("ttyd-client".to_owned()),
                "higress-system",
            )
            .is_err()
        );
    }

    #[test]
    fn mtls_namespace_must_match_the_gateway_at_startup() {
        for gateway in ["higress-system", "dedicated-gateway"] {
            assert!(
                parse_ttyd_mtls(
                    Some("ttyd-server".into()),
                    Some("ttyd-client-ca".into()),
                    Some(gateway.into()),
                    Some("client".into()),
                    gateway,
                )
                .is_ok()
            );
            let error = parse_ttyd_mtls(
                Some("ttyd-server".into()),
                Some("ttyd-client-ca".into()),
                Some("another-namespace".into()),
                Some("client".into()),
                gateway,
            )
            .unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        }
        assert!(
            parse_ttyd_mtls(None, None, None, None, "dedicated-gateway")
                .unwrap()
                .is_none()
        );
    }
}
