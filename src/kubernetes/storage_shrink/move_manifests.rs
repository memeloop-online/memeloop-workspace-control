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
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DeltaVolume {
    Home,
    Temporary,
}

impl DeltaVolume {
    pub(super) const ALL: [Self; 2] = [Self::Home, Self::Temporary];

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Home => "home",
            Self::Temporary => "temporary",
        }
    }

    pub(super) fn binding(self, operation: &StorageShrinkOperation) -> &StorageShrinkVolume {
        match self {
            Self::Home => &operation.home,
            Self::Temporary => &operation.temporary,
        }
    }

    pub(super) fn resource_role(self, side: Side) -> &'static str {
        match (self, side) {
            (Self::Home, Side::Import) => "delta-home-import",
            (Self::Home, Side::Export) => "delta-home-export",
            (Self::Temporary, Side::Import) => "delta-temporary-import",
            (Self::Temporary, Side::Export) => "delta-temporary-export",
        }
    }

    pub(super) fn resource_name(self, operation: &StorageShrinkOperation, side: Side) -> String {
        format!(
            "move-{}-{}",
            operation.id.simple(),
            self.resource_role(side)
        )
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
    render_policy(operation, side, metadata, Side::name)
}

pub(super) fn delta_move_metadata(
    operation: &StorageShrinkOperation,
    volume: DeltaVolume,
    side: Side,
    mut metadata: ObjectMeta,
) -> ObjectMeta {
    metadata.name = Some(volume.resource_name(operation, side));
    let labels = metadata.labels.get_or_insert_default();
    labels.insert(OPERATION_LABEL.to_owned(), operation.id.to_string());
    labels.insert(
        MOVE_ROLE_LABEL.to_owned(),
        volume.resource_role(side).to_owned(),
    );
    metadata
}

pub(super) fn delta_move_policy(
    operation: &StorageShrinkOperation,
    side: Side,
    metadata: ObjectMeta,
    volume: DeltaVolume,
) -> Result<NetworkPolicy, String> {
    let metadata = delta_move_metadata(operation, volume, side, metadata);
    // Use a distinct role in both selectors so offline and other volume policies
    // cannot add permissions to this pair. The node SNAT exception still requires mTLS.
    render_policy(operation, side, metadata, |side| volume.resource_role(side))
}

fn render_policy(
    operation: &StorageShrinkOperation,
    side: Side,
    metadata: ObjectMeta,
    role: impl Fn(Side) -> &'static str,
) -> Result<NetworkPolicy, String> {
    let selector = |side| json!({"matchLabels": {OPERATION_LABEL: operation.id.to_string(), MOVE_ROLE_LABEL: role(side)}});
    let peer = json!({"podSelector": selector(side.peer())});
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
        "spec": {"podSelector": selector(side), "policyTypes": ["Ingress", "Egress"], "ingress": ingress, "egress": egress}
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
    pub(super) seed: bool,
}

pub(super) fn quick_delta(operation: &StorageShrinkOperation) -> bool {
    operation.uses_project_seed() && operation.phase == crate::storage::StorageShrinkPhase::Copying
}

pub(super) fn move_pod(
    operation: &StorageShrinkOperation,
    metadata: ObjectMeta,
    plan: &MovePod<'_>,
) -> Result<Pod, String> {
    let mut args = vec![plan.side.name().to_owned(), operation.id.to_string()];
    if let Some(peer_ip) = plan.peer_ip {
        args.push(peer_ip.to_string());
    }
    let claims = selected_volumes(operation)
        .map(|(role, volume)| {
            let binding = side_binding(plan.side, volume)?;
            args.push(binding.claim_uid.clone());
            Ok((role, binding))
        })
        .collect::<Result<Vec<_>, String>>()?;
    render_pod(operation, metadata, plan, "storage_move.py", args, claims)
}

pub(super) fn delta_move_pod(
    operation: &StorageShrinkOperation,
    metadata: ObjectMeta,
    plan: &MovePod<'_>,
    volume: DeltaVolume,
    mount_snapshot: bool,
) -> Result<Pod, String> {
    let role = volume.name();
    let source = side_binding(Side::Export, volume.binding(operation))?;
    let target = side_binding(Side::Import, volume.binding(operation))?;
    let mut args = vec![
        plan.side.name().to_owned(),
        operation.id.to_string(),
        role.to_owned(),
        source.claim_uid.clone(),
        target.claim_uid.clone(),
    ];
    let claim = match plan.side {
        Side::Import => target,
        Side::Export => {
            args.push(
                plan.peer_ip
                    .ok_or("delta importer Pod IP is missing")?
                    .to_string(),
            );
            source
        }
    };
    let mut claims = vec![(role, claim)];
    if mount_snapshot && plan.side == Side::Export && quick_delta(operation) {
        let snapshot = operation.move_seeds.get(role).ok_or("missing move seed")?;
        claims.push(("seed", snapshot));
    }
    render_pod(
        operation,
        delta_move_metadata(operation, volume, plan.side, metadata),
        plan,
        "storage_delta.py",
        args,
        claims,
    )
}

fn render_pod<'a>(
    operation: &StorageShrinkOperation,
    metadata: ObjectMeta,
    plan: &MovePod<'_>,
    script: &str,
    args: Vec<String>,
    claims: impl IntoIterator<Item = (&'a str, &'a WorkspaceHomeVolumeBinding)>,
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
    for (role, binding) in claims {
        if importing {
            volumes.push(
                json!({"name":role,"persistentVolumeClaim":{"claimName":binding.claim_name}}),
            );
            let mut mount = json!({"name":role,"mountPath":format!("/{role}-volume")});
            if operation.request.local_project().is_some() {
                mount["subPath"] = json!(role);
            }
            mounts.push(mount);
        } else {
            volumes.push(json!({"name":role,"persistentVolumeClaim":{"claimName":binding.claim_name,"readOnly":true}}));
            let mut mount =
                json!({"name":role,"mountPath":format!("/{role}-volume"),"readOnly":true});
            if operation.request.shared_source() {
                // Shared sources export only Home, including its snapshot.
                mount["subPath"] = json!("home");
            }
            mounts.push(mount);
        }
    }
    let mut container = json!({
        "name":"migrate", "image":plan.image, "command":["/usr/bin/python3","-I",format!("/usr/local/lib/mwc/{script}")], "args":args,
        "securityContext":{"allowPrivilegeEscalation":false,"privileged":false,"readOnlyRootFilesystem":true,"capabilities":{"drop":["ALL"],"add":["CHOWN","DAC_OVERRIDE","FOWNER","FSETID"]}},
        "resources":{"requests":{"cpu":"100m","memory":"128Mi"}},
        "terminationMessagePolicy":"File", "volumeMounts":mounts
    });
    let mut env = Vec::new();
    if importing {
        container["readinessProbe"] = json!({"exec":{"command":["/usr/bin/test","-f","/tmp/mwc-move-ready"]}, "periodSeconds":1, "timeoutSeconds":1, "failureThreshold":3, "successThreshold":1});
        env.push(json!({"name":"POD_IP","valueFrom":{"fieldRef":{"apiVersion":"v1","fieldPath":"status.podIP"}}}));
    }
    if plan.seed {
        env.push(json!({"name":"MWC_MOVE_SEED","value":"1"}));
    }
    // Only a verified online project seed can skip rsync's second full read.
    // Both ends still compare metadata and payloads changed since the snapshot.
    if script == "storage_delta.py" && quick_delta(operation) {
        env.push(json!({"name":"MWC_DELTA_QUICK","value":"1"}));
    }
    if !env.is_empty() {
        container["env"] = json!(env);
    }
    let mut manifest = json!({"apiVersion":"v1","kind":"Pod","metadata":metadata,"spec":{
        "restartPolicy":"Never", "activeDeadlineSeconds":86400, "terminationGracePeriodSeconds":1,
        "nodeSelector":selector, "automountServiceAccountToken":false, "enableServiceLinks":false,
        "securityContext":{"runAsUser":0,"runAsGroup":0,"seccompProfile":{"type":"RuntimeDefault"}},
        "containers":[container], "volumes":volumes
    }});
    if operation.request.local_project().is_some() {
        let limit = operation
            .project_idmap_max
            .ok_or("missing project mapping proof")?;
        if script != "storage_delta.py" {
            return Err("local project requires the verified file delta".into());
        }
        manifest["spec"]["hostUsers"] = json!(!importing);
        manifest["spec"]["containers"][0]["command"] = json!([
            "/usr/bin/python3",
            "-I",
            "-c",
            super::project_ids::GUARD,
            limit.to_string()
        ]);
    }
    serde_json::from_value(manifest).map_err(safe_error)
}
