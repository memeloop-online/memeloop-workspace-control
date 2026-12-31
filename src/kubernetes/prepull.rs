use std::{collections::BTreeMap, sync::Arc, time::Duration};

use k8s_openapi::api::apps::v1::DaemonSet;
use kube::{
    Api, Client, ResourceExt,
    api::{DeleteParams, ListParams, PostParams, Preconditions},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::watch;

use crate::{
    storage::{Database, NodePool},
    templates::WorkspaceTemplateSpec,
    workspace_runtime::WORKSPACE_NAMESPACE,
};

const OWNER: &str = "workspace.memeloop.dev/prepull";
const HOSTNAME: &str = "kubernetes.io/hostname";

pub async fn run(
    client: Client,
    db: Database,
    ttyd: String,
    buildkit: String,
    manual_only_nodes: Arc<Vec<String>>,
    mut stop: watch::Receiver<bool>,
) {
    let sets = Api::<DaemonSet>::namespaced(client, WORKSPACE_NAMESPACE);
    let mut interval = tokio::time::interval(Duration::from_secs(60));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = stop.changed() => return,
            _ = interval.tick() => {
                if let Err(error) = reconcile(&sets, &db, &ttyd, &buildkit, &manual_only_nodes).await {
                    tracing::warn!(%error, "workspace image prepull failed");
                }
            }
        }
    }
}

fn plan(
    templates: &[WorkspaceTemplateSpec],
    pools: &[NodePool],
    ttyd: &str,
    buildkit: &str,
    manual_only_nodes: &[String],
) -> BTreeMap<String, Vec<Value>> {
    let mut images = BTreeMap::<String, Vec<Value>>::new();
    for pool in pools.iter().filter(|p| p.enabled) {
        let selector = &pool.placement.selector;
        let hosts = &pool.placement.required_hosts;
        // A hostname selector narrows required_hosts to one host or an empty intersection.
        let manual_pool = match selector.get(HOSTNAME) {
            Some(host) if !hosts.is_empty() && !hosts.contains(host) => continue,
            Some(host) => manual_only_nodes.contains(host),
            None => !hosts.is_empty() && hosts.iter().all(|host| manual_only_nodes.contains(host)),
        };
        let mut terms: Vec<_> = selector
            .iter()
            .map(|(k, v)| json!({"key":k,"operator":"In","values":[v]}))
            .collect();
        if !hosts.is_empty() {
            terms.push(json!({"key":HOSTNAME,"operator":"In","values":hosts}));
        }
        if terms.is_empty() {
            terms.push(json!({"key":"kubernetes.io/os","operator":"In","values":["linux"]}));
        }
        // Pool terms are ORed. Only a pool pinned entirely to manual hosts opts them in.
        if !manual_pool && !manual_only_nodes.is_empty() {
            terms.push(json!({"key":HOSTNAME,"operator":"NotIn","values":manual_only_nodes}));
        }
        let term = json!({"matchExpressions":terms});
        for template in templates
            .iter()
            .filter(|t| t.prepull_image && t.placement.allowed_node_pools.contains(&pool.name))
        {
            let mut add = |image: &str| {
                let selectors = images.entry(image.to_owned()).or_default();
                if !selectors.contains(&term) {
                    selectors.push(term.clone());
                }
            };
            add(&template.image);
            add(ttyd);
            if template.buildkit {
                add(buildkit);
            }
        }
    }
    images
}

fn manifest(owner: &str, image: &str, terms: Vec<Value>) -> Result<DaemonSet, serde_json::Error> {
    let hash = format!(
        "{:x}",
        Sha256::digest(json!([owner, image, terms]).to_string())
    );
    let name = format!("mwc-prepull-{}", &hash[..24]);
    let labels = json!({(OWNER):owner,"app.kubernetes.io/name":name});
    serde_json::from_value(json!({
        "apiVersion":"apps/v1","kind":"DaemonSet",
        "metadata":{"name":name,"labels":labels},
        "spec":{"selector":{"matchLabels":labels},"template":{"metadata":{"labels":labels},
          "spec":{"automountServiceAccountToken":false,"enableServiceLinks":false,
            "terminationGracePeriodSeconds":1,
            "affinity":{"nodeAffinity":{"requiredDuringSchedulingIgnoredDuringExecution":{"nodeSelectorTerms":terms}}},
            "containers":[{"name":"cache","image":image,"imagePullPolicy":"Always",
              "command":["/bin/sh","-c","exec sleep 2147483647"],
              "securityContext":{"runAsNonRoot":true,"runAsUser":65534,"allowPrivilegeEscalation":false,
                "readOnlyRootFilesystem":true,"capabilities":{"drop":["ALL"]},"seccompProfile":{"type":"RuntimeDefault"}},
              "resources":{"requests":{"cpu":"1m","memory":"2Mi"},"limits":{"cpu":"20m","memory":"16Mi"}}
            }]
          }
        }}
    }))
}

async fn reconcile(
    sets: &Api<DaemonSet>,
    db: &Database,
    ttyd: &str,
    buildkit: &str,
    manual_only_nodes: &[String],
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let owner = db.installation_id().as_str();
    let templates = db.prepull_templates().await?;
    let pools = db.list_node_pools().await?;
    let selector = format!("{OWNER}={owner}");
    let mut old: BTreeMap<_, _> = sets
        .list(&ListParams::default().labels(&selector))
        .await?
        .into_iter()
        .filter(|ds| ds.name_any().starts_with("mwc-prepull-"))
        .map(|ds| (ds.name_any(), ds))
        .collect();
    for (image, terms) in plan(&templates, &pools, ttyd, buildkit, manual_only_nodes) {
        let desired = manifest(owner, &image, terms)?;
        if old.remove(&desired.name_any()).is_none() {
            match sets.create(&PostParams::default(), &desired).await {
                Ok(_) => (),
                Err(kube::Error::Api(e)) if e.code == 409 => (),
                Err(error) => {
                    tracing::warn!(%error, name=%desired.name_any(), "prepull creation failed")
                }
            }
        }
    }
    remove_stale(sets, old).await;
    Ok(())
}

async fn remove_stale(sets: &Api<DaemonSet>, old: BTreeMap<String, DaemonSet>) {
    for (name, ds) in old {
        let Some(uid) = ds.uid() else { continue };
        let params = DeleteParams::default().preconditions(Preconditions {
            uid: Some(uid),
            resource_version: ds.resource_version(),
        });
        if let Err(error) = sets.delete(&name, &params).await {
            tracing::warn!(%error, %name, "prepull cleanup failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{quota::Resources, workspaces::AccessMode};

    fn fixture() -> (WorkspaceTemplateSpec, NodePool) {
        let template = WorkspaceTemplateSpec::standard(
            "repo:v1",
            AccessMode::Internal,
            Resources {
                cpu_millis: 1000,
                memory_mib: 2048,
                disk_gib: 20,
                gpu_count: 0,
            },
        );
        let pool = NodePool {
            name: "default".into(),
            display_name: "Default".into(),
            enabled: true,
            placement: Default::default(),
            created_at: 0,
            updated_at: 0,
        };
        (template, pool)
    }

    #[test]
    fn only_enabled_templates_and_pools_follow_current_images() {
        let (mut template, pool) = fixture();
        let mut pools = [pool];
        let build = |ts: &[WorkspaceTemplateSpec], ps: &[NodePool]| plan(ts, ps, "tty", "kit", &[]);
        assert!(build(&[template.clone()], &pools).is_empty());
        template.prepull_image = true;
        let first = build(&[template.clone(), template.clone()], &pools);
        assert_eq!(first.len(), 2);
        let linux = json!({"key":"kubernetes.io/os","operator":"In","values":["linux"]});
        assert_eq!(first["repo:v1"], vec![json!({"matchExpressions":[linux]})]);
        template.image = "repo:v2".into();
        template.buildkit = true;
        let second = build(&[template.clone()], &pools);
        assert!(!second.contains_key("repo:v1"));
        assert!(second.contains_key("kit"));
        let ds = manifest("test", "repo:v2", second["repo:v2"].clone()).unwrap();
        let pod = ds.spec.unwrap().template.spec.unwrap();
        assert_eq!(pod.automount_service_account_token, Some(false));
        assert_eq!(pod.containers[0].image.as_deref(), Some("repo:v2"));
        pools[0].enabled = false;
        assert!(build(&[template], &pools).is_empty());
    }

    #[tokio::test]
    async fn prepull_tracks_image_approval_without_rewriting_the_template() {
        use crate::{storage::CreateWorkspaceTemplate, templates::WorkspaceTemplateDocument};

        let db = Database::connect("sqlite::memory:", "prepull-policy".parse().unwrap())
            .await
            .unwrap();
        db.migrate().await.unwrap();
        let (mut spec, pool) = fixture();
        spec.prepull_image = true;
        spec.buildkit = true;
        let document = WorkspaceTemplateDocument::new("Warm", spec);
        db.create_workspace_template(
            CreateWorkspaceTemplate {
                organization_id: None,
                yaml: document.to_yaml().unwrap(),
            },
            false,
            1,
        )
        .await
        .unwrap();
        assert!(db.prepull_templates().await.unwrap().is_empty());
        for (now, enabled) in [(2, true), (3, false)] {
            db.upsert_image_policy(&document.spec.image, enabled, now)
                .await
                .unwrap();
            let templates = db.prepull_templates().await.unwrap();
            let images = plan(&templates, std::slice::from_ref(&pool), "tty", "kit", &[]);
            for image in [document.spec.image.as_str(), "tty", "kit"] {
                assert_eq!(images.contains_key(image), enabled, "{image}");
            }
        }
    }

    #[test]
    fn open_and_mixed_pools_exclude_manual_nodes_for_all_images() {
        let (mut template, pool) = fixture();
        template.prepull_image = true;
        template.buildkit = true;
        let mut mixed = pool.clone();
        mixed.name = "mixed".into();
        mixed.placement.required_hosts = vec!["manual".into(), "auto".into()];
        template
            .placement
            .allowed_node_pools
            .push(mixed.name.clone());

        let manual = ["manual".into()];
        let mut unlisted = pool.clone();
        unlisted.name = "unlisted".into();
        unlisted.placement.required_hosts = manual.to_vec();
        let images = plan(&[template], &[pool, mixed, unlisted], "tty", "kit", &manual);
        let exclude =
            json!({"key":"kubernetes.io/hostname","operator":"NotIn","values":["manual"]});
        let expected = vec![
            json!({"matchExpressions":[
                {"key":"kubernetes.io/os","operator":"In","values":["linux"]}, exclude
            ]}),
            json!({"matchExpressions":[
                {"key":"kubernetes.io/hostname","operator":"In","values":["manual","auto"]}, exclude
            ]}),
        ];
        for image in ["repo:v1", "tty", "kit"] {
            assert_eq!(images[image], expected);
        }
    }

    #[test]
    fn allowed_manual_pools_prepull_the_same_images_as_automatic_pools() {
        let (mut template, mut pool) = fixture();
        template.prepull_image = true;
        template.buildkit = true;
        let mut pinned = pool.clone();
        pinned.name = "pinned".into();
        pinned
            .placement
            .selector
            .insert(HOSTNAME.into(), "a".into());
        pool.placement.required_hosts = vec!["a".into(), "b".into()];
        template
            .placement
            .allowed_node_pools
            .push(pinned.name.clone());

        let templates = [template];
        let pools = [pool, pinned];
        let manual = ["a".into(), "b".into()];
        let unrestricted = plan(&templates, &pools, "tty", "kit", &[]);
        assert_eq!(unrestricted["repo:v1"].len(), 2);
        assert_eq!(
            plan(&templates, &pools, "tty", "kit", &manual),
            unrestricted
        );
    }

    #[test]
    fn pinned_host_must_intersect_required_hosts() {
        let (mut template, mut pool) = fixture();
        template.prepull_image = true;
        pool.placement.selector.insert(HOSTNAME.into(), "a".into());
        pool.placement.required_hosts = vec!["a".into(), "auto".into()];
        let templates = [template];
        let mut pools = [pool];
        let manual = ["a".into()];
        let images = plan(&templates, &pools, "tty", "kit", &manual);
        assert_eq!(
            images["repo:v1"],
            vec![json!({"matchExpressions":[
                {"key":HOSTNAME,"operator":"In","values":["a"]},
                {"key":HOSTNAME,"operator":"In","values":["a","auto"]}
            ]})]
        );
        pools[0].placement.required_hosts = vec!["auto".into()];
        assert!(plan(&templates, &pools, "tty", "kit", &manual).is_empty());
    }
}
