use k8s_openapi::api::{core::v1::Pod, discovery::v1::EndpointSlice};
use kube::{Api, api::ListParams};

use super::{KubernetesCoordinator, ReconcileError, apply::observe_runtime_stage};
use crate::workspaces::{Workspace, WorkspaceState};

impl KubernetesCoordinator {
    // Pod readiness and Service publication are handled by different controllers.
    // A replacement may have the same ordinal and name as the previous backend.
    pub(super) async fn check_jump_publication(
        &self,
        workspace: &Workspace,
        service: &str,
        pod: &Pod,
    ) -> Result<(), ReconcileError> {
        if !matches!(
            workspace.state,
            WorkspaceState::Provisioning | WorkspaceState::Starting | WorkspaceState::Restarting
        ) || !workspace
            .template
            .access_mode
            .ssh_via_jump(self.builder.internal_ssh_via_jump)
        {
            return Ok(());
        }
        let slices =
            Api::<EndpointSlice>::namespaced(self.client.clone(), workspace.runtime.namespace());
        let params = ListParams::default().labels(&format!("kubernetes.io/service-name={service}"));
        let listed =
            observe_runtime_stage(workspace, "observe_ssh_publication", slices.list(&params)).await;
        match listed {
            Ok(list) if list.items.iter().any(|slice| publishes_ssh(slice, pod)) => Ok(()),
            Ok(_) => Err(ReconcileError::SshPublicationPending),
            // Existing installations may upgrade the executable before their namespace Role.
            Err(kube::Error::Api(error)) if matches!(error.code, 403 | 404) => Ok(()),
            Err(_) => Err(ReconcileError::SshDiscoveryUnavailable),
        }
    }
}

fn publishes_ssh(slice: &EndpointSlice, pod: &Pod) -> bool {
    slice.metadata.deletion_timestamp.is_none()
        && slice.ports.iter().flatten().any(|port| {
            port.port == Some(2222) && port.protocol.as_deref().is_none_or(|p| p == "TCP")
        })
        && slice.endpoints.iter().flatten().any(|endpoint| {
            endpoint
                .target_ref
                .as_ref()
                .and_then(|target| target.uid.as_ref())
                .is_some_and(|uid| pod.metadata.uid.as_ref() == Some(uid))
                && endpoint.conditions.as_ref().is_none_or(|conditions| {
                    conditions.ready != Some(false) && conditions.terminating != Some(true)
                })
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_a_current_non_terminating_tcp_backend_counts() {
        let pod = serde_json::from_value(json!({"metadata":{"uid":"current"}})).unwrap();
        let valid = json!({
            "addressType":"IPv4",
            "metadata":{},
            "ports":[{"port":2222,"protocol":"TCP"}],
            "endpoints":[{
                "addresses":["10.1.0.2"],
                "targetRef":{"kind":"Pod","name":"w-a-0","uid":"current"},
                "conditions":{"ready":true}
            }]
        });
        let published = |slice| publishes_ssh(&serde_json::from_value(slice).unwrap(), &pod);
        assert!(published(valid.clone()));
        for (path, value) in [
            ("/endpoints", json!(null)),
            ("/endpoints", json!([])),
            ("/endpoints/0/targetRef/uid", json!("old")),
            ("/endpoints/0/targetRef", json!(null)),
            ("/endpoints/0/conditions", json!({"ready":false})),
            ("/endpoints/0/conditions", json!({"terminating":true})),
            ("/ports/0/port", json!(7681)),
            ("/ports/0/protocol", json!("UDP")),
            (
                "/metadata",
                json!({"deletionTimestamp":"2026-01-01T00:00:00Z"}),
            ),
        ] {
            let mut changed = valid.clone();
            *changed.pointer_mut(path).unwrap() = value;
            assert!(!published(changed), "{path}");
        }
    }
}
