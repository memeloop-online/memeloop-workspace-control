use std::time::Duration;

use k8s_openapi::{
    api::{apps::v1::StatefulSet, core::v1::ConfigMap},
    apimachinery::pkg::apis::meta::v1::ObjectMeta,
};
use kube::{
    Api,
    api::{ListParams, Patch, PatchParams},
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    config::InstallationId,
    workspace_runtime::{
        WORKSPACE_NAMESPACE, WorkspaceRuntimeIdentity, WorkspaceRuntimeNames,
        workspace_short_id_for,
    },
};

use super::{KubernetesCoordinator, OWNER_INSTALLATION_LABEL, WORKSPACE_ID_LABEL, ownership};

const RETRY_DELAY: Duration = Duration::from_millis(250);

pub(super) const WORKSPACE_BOOTSTRAP: (&str, &str) = (
    "mwc-workspace-bootstrap",
    include_str!("../../images/workspace-base/mwc-workspace-bootstrap"),
);
pub(super) const RESTRICTED_SSH: (&str, &str) = (
    "mwc-restricted-ssh",
    include_str!("../../images/workspace-base/mwc-restricted-ssh"),
);

impl KubernetesCoordinator {
    /// Refresh projected scripts once per controller startup, without restarting workspaces.
    pub async fn refresh_workspace_bootstrap(&self) {
        let installation = &self.builder.installation_id;
        let workloads = Api::namespaced(self.client.clone(), WORKSPACE_NAMESPACE);
        let configs = Api::namespaced(self.client.clone(), WORKSPACE_NAMESPACE);
        match refresh(&workloads, &configs, installation).await {
            Ok(updated) => {
                tracing::info!(updated, "existing workspace bootstrap scripts refreshed")
            }
            Err(error) => tracing::warn!(%error, "workspace bootstrap inventory refresh failed"),
        }
    }
}

async fn refresh(
    workloads: &Api<StatefulSet>,
    configs: &Api<ConfigMap>,
    installation: &InstallationId,
) -> Result<u64, kube::Error> {
    // Namespaced controller RBAC permits listing StatefulSets and getting ConfigMaps by name.
    let selector = format!("{OWNER_INSTALLATION_LABEL}={installation},{WORKSPACE_ID_LABEL}");
    let mut params = ListParams::default().labels(&selector).limit(100);
    let mut updated = 0;
    loop {
        let page = retry(|| workloads.list(&params)).await?;
        for workload in page.items {
            let Some((workspace_id, name)) = target(&workload.metadata, installation) else {
                continue;
            };
            match refresh_config(configs, &name, installation, workspace_id).await {
                Ok(changed) => updated += u64::from(changed),
                Err(error) => tracing::warn!(%error, %name, "workspace bootstrap refresh failed"),
            }
        }
        let Some(cursor) = page.metadata.continue_.filter(|cursor| !cursor.is_empty()) else {
            return Ok(updated);
        };
        params = params.continue_token(&cursor);
    }
}

fn target(metadata: &ObjectMeta, installation: &InstallationId) -> Option<(Uuid, String)> {
    let workspace = metadata.labels.as_ref()?.get(WORKSPACE_ID_LABEL)?;
    let id = Uuid::parse_str(workspace).ok()?;
    let runtime = WorkspaceRuntimeNames::for_workspace(
        installation,
        &WorkspaceRuntimeIdentity,
        &workspace_short_id_for(id),
    )
    .ok()?;
    (metadata.namespace.as_deref() == Some(WORKSPACE_NAMESPACE)
        && metadata.name.as_deref() == Some(runtime.resources.stateful_set.as_str())
        && metadata.deletion_timestamp.is_none()
        && ownership::verify(metadata, installation.as_str(), &id.to_string()).is_ok())
    .then_some((id, runtime.resources.workspace_config))
}

async fn refresh_config(
    api: &Api<ConfigMap>,
    name: &str,
    installation: &InstallationId,
    workspace_id: Uuid,
) -> Result<bool, kube::Error> {
    let Some(mut current) = retry(|| api.get_opt(name)).await? else {
        return Ok(false);
    };
    let original_uid = current.metadata.uid.clone();
    for allow_retry in [true, false] {
        if current.metadata.uid != original_uid {
            return Ok(false);
        }
        let Some(patch) = script_patch(&current, name, installation, workspace_id) else {
            return Ok(false);
        };
        match api
            .patch(name, &PatchParams::default(), &Patch::Merge(&patch))
            .await
        {
            Ok(_) => return Ok(true),
            Err(kube::Error::Api(error)) if error.code == 404 => return Ok(false),
            Err(error)
                if allow_retry
                    && (matches!(&error, kube::Error::Api(status) if status.code == 409)
                        || transient(&error)) =>
            {
                // Recheck ownership, script shape and version, without adopting a replacement.
                tokio::time::sleep(RETRY_DELAY).await;
                let Some(latest) = retry(|| api.get_opt(name)).await? else {
                    return Ok(false);
                };
                current = latest;
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!("the final patch attempt returns")
}

fn script_patch(
    config: &ConfigMap,
    name: &str,
    installation: &InstallationId,
    workspace_id: Uuid,
) -> Option<Value> {
    let metadata = &config.metadata;
    if metadata.namespace.as_deref() != Some(WORKSPACE_NAMESPACE)
        || metadata.name.as_deref() != Some(name)
        || metadata.deletion_timestamp.is_some()
        || config.immutable == Some(true)
        || ownership::verify(metadata, installation.as_str(), &workspace_id.to_string()).is_err()
    {
        return None;
    }
    let uid = metadata.uid.as_deref().filter(|value| !value.is_empty())?;
    let version = metadata
        .resource_version
        .as_deref()
        .filter(|value| !value.is_empty())?;
    let data = config.data.as_ref()?;
    let (key, script, old) = match (data.get(WORKSPACE_BOOTSTRAP.0), data.get(RESTRICTED_SSH.0)) {
        (Some(old), None) => (WORKSPACE_BOOTSTRAP.0, WORKSPACE_BOOTSTRAP.1, old),
        (None, Some(old)) => (RESTRICTED_SSH.0, RESTRICTED_SSH.1, old),
        _ => return None,
    };
    (old != script).then(|| {
        json!({
            "metadata": {"uid": uid, "resourceVersion": version},
            "data": {(key): script},
        })
    })
}

fn transient(error: &kube::Error) -> bool {
    match error {
        kube::Error::Api(status) => matches!(status.code, 408 | 429 | 500..=599),
        _ => true,
    }
}

async fn retry<T, F: Future<Output = Result<T, kube::Error>>>(
    mut operation: impl FnMut() -> F,
) -> Result<T, kube::Error> {
    match operation().await {
        Err(error) if transient(&error) => {
            tokio::time::sleep(RETRY_DELAY).await;
            operation().await
        }
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        convert::Infallible,
        sync::{Arc, Mutex},
    };

    use axum::{
        body::{Body, to_bytes},
        http::{Request, Response},
    };
    use tower::service_fn;

    use super::*;

    #[tokio::test]
    async fn refresh_only_patches_existing_owned_script() {
        let workspace = "018f0000-0000-7000-8000-000000000001";
        let name = "w-8000000000000001";
        let config_name = format!("{name}-config");
        let install: InstallationId = "refresh-test".parse().unwrap();
        let labels = json!({
            (OWNER_INSTALLATION_LABEL): install.as_str(),
            (WORKSPACE_ID_LABEL): workspace,
        });
        let config = json!({
            "apiVersion": "v1", "kind": "ConfigMap",
            "metadata": {
                "namespace": WORKSPACE_NAMESPACE, "name": config_name,
                "uid": "config-uid", "resourceVersion": "42", "labels": labels,
            },
            "data": {(RESTRICTED_SSH.0): "prior revision", "other-projected-key": "preserve"}
        });
        let page = json!({
            "apiVersion": "apps/v1", "kind": "StatefulSetList", "metadata": {},
            "items": [
                {"metadata": {"namespace": WORKSPACE_NAMESPACE, "name": "foreign", "labels": labels}},
                {"metadata": {"namespace": WORKSPACE_NAMESPACE, "name": name, "labels": labels}}
            ],
        });
        let config_path =
            format!("/api/v1/namespaces/{WORKSPACE_NAMESPACE}/configmaps/{config_name}");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let capture = requests.clone();
        let replies = Arc::new(Mutex::new(VecDeque::from([page, config.clone(), config])));
        let service = service_fn(move |request: Request<kube::client::Body>| {
            let capture = capture.clone();
            let replies = replies.clone();
            async move {
                let (parts, body) = request.into_parts();
                let body = to_bytes(Body::new(body), 65536).await.unwrap();
                let patch = if body.is_empty() {
                    Value::Null
                } else {
                    serde_json::from_slice(&body).unwrap()
                };
                capture.lock().unwrap().push((
                    parts.method.to_string(),
                    parts.uri.path().to_owned(),
                    patch,
                ));
                let reply = replies
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("unexpected Kubernetes request");
                Ok::<_, Infallible>(
                    Response::builder()
                        .header("content-type", "application/json")
                        .body(Body::from(reply.to_string()))
                        .unwrap(),
                )
            }
        });
        let client = kube::Client::new(service, WORKSPACE_NAMESPACE);
        let workloads = Api::namespaced(client.clone(), WORKSPACE_NAMESPACE);
        let configs = Api::namespaced(client, WORKSPACE_NAMESPACE);

        assert_eq!(refresh(&workloads, &configs, &install).await.unwrap(), 1);
        assert_eq!(
            *requests.lock().unwrap(),
            [
                (
                    "GET".to_owned(),
                    format!("/apis/apps/v1/namespaces/{WORKSPACE_NAMESPACE}/statefulsets"),
                    Value::Null
                ),
                ("GET".to_owned(), config_path.clone(), Value::Null),
                (
                    "PATCH".to_owned(),
                    config_path,
                    json!({
                        "metadata": {"uid": "config-uid", "resourceVersion": "42"},
                        "data": {(RESTRICTED_SSH.0): RESTRICTED_SSH.1},
                    })
                ),
            ],
        );
    }
}
