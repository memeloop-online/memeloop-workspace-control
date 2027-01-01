use k8s_openapi::api::core::v1::{PersistentVolume, PersistentVolumeClaim, Pod};

// A reference blocks destructive operations even when read-only or on a
// terminating Pod. Callers decide which claims and helper Pods are in scope.
pub(super) fn pod_claim_names(pod: &Pod) -> impl Iterator<Item = &str> {
    pod.spec
        .as_ref()
        .and_then(|spec| spec.volumes.as_deref())
        .into_iter()
        .flatten()
        .filter_map(|volume| volume.persistent_volume_claim.as_ref())
        .map(|claim| claim.claim_name.as_str())
}

pub(super) fn bound_to_claim(
    volume: &PersistentVolume,
    namespace: &str,
    name: &str,
    uid: &str,
) -> bool {
    volume.metadata.deletion_timestamp.is_none()
        && volume
            .status
            .as_ref()
            .and_then(|status| status.phase.as_deref())
            == Some("Bound")
        && volume
            .spec
            .as_ref()
            .and_then(|spec| spec.claim_ref.as_ref())
            .is_some_and(|claim| {
                claim.namespace.as_deref() == Some(namespace)
                    && claim.name.as_deref() == Some(name)
                    && claim.uid.as_deref() == Some(uid)
            })
}

// Pending alone does not exclude a selected node or a binding in progress.
pub(super) fn pending_without_binding(claim: &PersistentVolumeClaim) -> bool {
    claim
        .metadata
        .annotations
        .as_ref()
        .is_none_or(|annotations| {
            [
                "volume.kubernetes.io/selected-node",
                "pv.kubernetes.io/bind-completed",
                "pv.kubernetes.io/bound-by-controller",
            ]
            .iter()
            .all(|key| !annotations.contains_key(*key))
        })
        && claim
            .spec
            .as_ref()
            .is_some_and(|spec| spec.volume_name.is_none())
        && claim.status.as_ref().is_some_and(|status| {
            status.phase.as_deref() == Some("Pending") && status.capacity.is_none()
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn bound_volume_requires_the_exact_claim_even_after_name_reuse() {
        let volume = serde_json::from_value(json!({
            "spec":{"claimRef":{"namespace":"ns","name":"home","uid":"original"}},
            "status":{"phase":"Bound"}
        }))
        .unwrap();
        assert!(bound_to_claim(&volume, "ns", "home", "original"));
        assert!(!bound_to_claim(&volume, "ns", "home", "replacement"));
        assert!(!bound_to_claim(&volume, "other", "home", "original"));
        assert!(!bound_to_claim(&volume, "ns", "scratch", "original"));
    }

    #[test]
    fn terminating_pod_still_references_read_only_and_writable_claims() {
        let pod = serde_json::from_value(json!({
            "metadata":{"deletionTimestamp":"2026-01-01T00:00:00Z"},
            "spec":{"containers":[], "volumes":[
                {"name":"scratch","emptyDir":{}},
                {"name":"source","persistentVolumeClaim":{"claimName":"old","readOnly":true}},
                {"name":"target","persistentVolumeClaim":{"claimName":"new"}}
            ]}
        }))
        .unwrap();
        assert_eq!(pod_claim_names(&pod).collect::<Vec<_>>(), ["old", "new"]);
        assert_eq!(pod_claim_names(&Pod::default()).count(), 0);
    }
}
