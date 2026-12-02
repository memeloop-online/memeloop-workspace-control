use super::*;

pub(super) const MOVE_ROLE_LABEL: &str = "workspace.memeloop.dev/storage-move-role";
const DATA_PORT: i32 = 7443;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Side {
    Import,
    Export,
}

impl Side {
    pub(super) const ALL: [Self; 2] = [Self::Import, Self::Export];

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Import => "import",
            Self::Export => "export",
        }
    }

    pub(super) fn resource_name(self, operation: &StorageShrinkOperation) -> String {
        format!("move-{}-{}", operation.id.simple(), self.name())
    }

    fn peer(self) -> Self {
        match self {
            Self::Import => Self::Export,
            Self::Export => Self::Import,
        }
    }

    fn selector(self, operation: &StorageShrinkOperation) -> serde_json::Value {
        json!({"matchLabels": {OPERATION_LABEL: operation.id.to_string(), MOVE_ROLE_LABEL: self.name()}})
    }
}

pub(super) fn selected_volumes(
    operation: &StorageShrinkOperation,
) -> impl Iterator<Item = (&'static str, &StorageShrinkVolume)> {
    [
        ("home", &operation.home),
        ("temporary", &operation.temporary),
    ]
    .into_iter()
    .filter(|(_, volume)| volume.source.is_some())
}

pub(super) fn side_binding(
    side: Side,
    volume: &StorageShrinkVolume,
) -> Result<&WorkspaceHomeVolumeBinding, String> {
    match side {
        Side::Import => volume.destination.as_ref(),
        Side::Export => volume.source.as_ref(),
    }
    .ok_or_else(|| format!("{} claim is missing", side.name()))
}

pub(super) fn move_policy(
    operation: &StorageShrinkOperation,
    side: Side,
    metadata: ObjectMeta,
) -> Result<NetworkPolicy, String> {
    let peer = json!({"podSelector": side.peer().selector(operation)});
    let ports = json!([{"port": DATA_PORT, "protocol": "TCP"}]);
    let (ingress, egress) = match side {
        Side::Import => {
            let mut from = vec![peer];
            if let Some(ip) = operation.move_source_node_ip {
                let prefix = if ip.is_ipv4() { 32 } else { 128 };
                from.push(json!({"ipBlock": {"cidr": format!("{ip}/{prefix}")}}));
            }
            (json!([{"ports": ports, "from": from}]), json!([]))
        }
        Side::Export => (json!([]), json!([{"ports": ports, "to": [peer]}])),
    };
    serde_json::from_value(json!({
        "apiVersion": "networking.k8s.io/v1", "kind": "NetworkPolicy", "metadata": metadata,
        "spec": {"podSelector": side.selector(operation), "policyTypes": ["Ingress", "Egress"], "ingress": ingress, "egress": egress}
    })).map_err(safe_error)
}

pub(super) fn validate_move_policy(
    actual: &NetworkPolicy,
    desired: &NetworkPolicy,
) -> Result<(), String> {
    let mut spec = actual
        .spec
        .clone()
        .ok_or("move NetworkPolicy spec is missing")?;
    // The API server omits empty rule lists on storage/readback.
    spec.ingress.get_or_insert_default();
    spec.egress.get_or_insert_default();
    if Some(spec) != desired.spec {
        return Err("move NetworkPolicy transport scope changed".to_owned());
    }
    Ok(())
}

pub(super) struct MovePod<'a> {
    pub(super) side: Side,
    pub(super) node: &'a str,
    pub(super) peer_ip: Option<std::net::IpAddr>,
    pub(super) image: &'a str,
}

pub(super) fn move_pod(
    operation: &StorageShrinkOperation,
    metadata: ObjectMeta,
    plan: &MovePod<'_>,
) -> Result<Pod, String> {
    let importing = plan.side == Side::Import;
    let mut selector = if importing {
        operation.move_node_selector.clone()
    } else {
        BTreeMap::new()
    };
    selector.insert("kubernetes.io/hostname".to_owned(), plan.node.to_owned());
    let uid_file_mode = 0o400;
    let mut volumes = vec![
        json!({"name":"tls", "secret":{"secretName":plan.side.resource_name(operation), "defaultMode":uid_file_mode}}),
        json!({"name":"tmp", "emptyDir":{"medium":"Memory", "sizeLimit":"128Mi"}}),
    ];
    let mut mounts = vec![
        json!({"name":"tls", "mountPath":"/tls", "readOnly":true}),
        json!({"name":"tmp", "mountPath":"/tmp"}),
    ];
    let mut args = vec![plan.side.name().to_owned(), operation.id.to_string()];
    if let Some(peer_ip) = plan.peer_ip {
        args.push(peer_ip.to_string());
    }
    for (role, volume) in selected_volumes(operation) {
        let binding = side_binding(plan.side, volume)?;
        if importing {
            volumes.push(
                json!({"name":role,"persistentVolumeClaim":{"claimName":binding.claim_name}}),
            );
            mounts.push(json!({"name":role,"mountPath":format!("/{role}-volume")}));
        } else {
            volumes.push(json!({"name":role,"persistentVolumeClaim":{"claimName":binding.claim_name,"readOnly":true}}));
            mounts.push(json!({"name":role,"mountPath":format!("/{role}-volume"),"readOnly":true}));
        }
        args.push(binding.claim_uid.clone());
    }
    let mut container = json!({
        "name":"migrate", "image":plan.image, "command":["/usr/bin/python3","-I","/usr/local/lib/mwc/storage_move.py"], "args":args,
        "securityContext":{"allowPrivilegeEscalation":false,"privileged":false,"readOnlyRootFilesystem":true,"capabilities":{"drop":["ALL"],"add":["CHOWN","DAC_OVERRIDE","FOWNER","FSETID"]}},
        "resources":{"requests":{"cpu":"100m","memory":"128Mi"},"limits":{"cpu":"1000m","memory":"512Mi"}},
        "terminationMessagePolicy":"File", "volumeMounts":mounts
    });
    if importing {
        container["readinessProbe"] = json!({"exec":{"command":["/usr/bin/test","-f","/tmp/mwc-move-ready"]}, "periodSeconds":1, "timeoutSeconds":1, "failureThreshold":3, "successThreshold":1});
        container["env"] = json!([{"name":"POD_IP","valueFrom":{"fieldRef":{"apiVersion":"v1","fieldPath":"status.podIP"}}}]);
    }
    serde_json::from_value(json!({"apiVersion":"v1","kind":"Pod","metadata":metadata,"spec":{
        "restartPolicy":"Never", "activeDeadlineSeconds":86400, "terminationGracePeriodSeconds":1,
        "nodeSelector":selector, "automountServiceAccountToken":false, "enableServiceLinks":false,
        "securityContext":{"runAsUser":0,"runAsGroup":0,"seccompProfile":{"type":"RuntimeDefault"}},
        "containers":[container], "volumes":volumes
    }})).map_err(safe_error)
}
