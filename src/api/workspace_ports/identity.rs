use std::net::IpAddr;

use axum::http::HeaderMap;
use k8s_openapi::api::{
    authentication::v1::{TokenReview, TokenReviewSpec, TokenReviewStatus},
    core::v1::Pod,
};
use kube::{Api, ResourceExt, api::PostParams};
use uuid::Uuid;

use crate::{
    api::{ApiError, AppState, auth::bearer},
    config::InstallationId,
    kubernetes::{OWNER_INSTALLATION_LABEL, WORKSPACE_ID_LABEL},
    workspace_runtime::{
        WORKSPACE_NAMESPACE, WorkspaceRuntimeIdentity, WorkspaceRuntimeNames,
        workspace_short_id_for,
    },
};

const AUDIENCE: &str = "mwc-workspace-ports";

pub(super) async fn authenticate(
    state: &AppState,
    peer: IpAddr,
    headers: &HeaderMap,
) -> Result<(Uuid, String), ApiError> {
    let token = bearer(headers)?
        .filter(|token| !token.is_empty())
        .ok_or(ApiError::Unauthorized)?;
    let client = state
        .kubernetes_client
        .clone()
        .ok_or(ApiError::KubernetesUnavailable)?;
    let review = TokenReview {
        spec: TokenReviewSpec {
            audiences: Some(vec![AUDIENCE.to_owned()]),
            token: token.to_owned(),
        },
        ..Default::default()
    };
    let response = Api::<TokenReview>::all(client.clone())
        .create(&PostParams::default(), &review)
        .await
        // A Kubernetes error can echo the submitted TokenReview, including the bearer.
        .map_err(|_| ApiError::KubernetesUnavailable)?;
    let binding = response
        .status
        .as_ref()
        .and_then(PodBinding::reviewed)
        .ok_or(ApiError::Unauthorized)?;
    let pod = Api::<Pod>::namespaced(client, WORKSPACE_NAMESPACE)
        .get_opt(binding.name)
        .await
        .map_err(ApiError::Kubernetes)?
        .ok_or(ApiError::Unauthorized)?;
    let id = binding
        .workspace_id(
            &pod,
            &state.config.installation_id,
            peer,
            &state.workspace_port_snat_ips,
        )
        .ok_or(ApiError::Unauthorized)?;
    Ok((id, binding.uid.to_owned()))
}

struct PodBinding<'a> {
    service_account: &'a str,
    name: &'a str,
    uid: &'a str,
}

impl<'a> PodBinding<'a> {
    fn reviewed(status: &'a TokenReviewStatus) -> Option<Self> {
        if status.authenticated != Some(true)
            || !matches!(status.audiences.as_deref()?, [aud] if aud == AUDIENCE)
        {
            return None;
        }
        let user = status.user.as_ref()?;
        let service_account = user
            .username
            .as_deref()?
            .strip_prefix(&format!("system:serviceaccount:{WORKSPACE_NAMESPACE}:"))?;
        let extra = user.extra.as_ref()?;
        let single = |key: &str| match extra.get(key)?.as_slice() {
            [value] if !value.is_empty() => Some(value.as_str()),
            _ => None,
        };
        Some(Self {
            service_account,
            name: single("authentication.kubernetes.io/pod-name")?,
            uid: single("authentication.kubernetes.io/pod-uid")?,
        })
    }

    fn workspace_id(
        &self,
        pod: &Pod,
        installation: &InstallationId,
        peer: IpAddr,
        snat_ips: &[IpAddr],
    ) -> Option<Uuid> {
        let meta = &pod.metadata;
        let spec = pod.spec.as_ref()?;
        let labels = pod.labels();
        if meta.namespace.as_deref()? != WORKSPACE_NAMESPACE
            || meta.name.as_deref()? != self.name
            || meta.uid.as_deref()? != self.uid
            || spec.service_account_name.as_deref()? != self.service_account
            || meta.deletion_timestamp.is_some()
            || spec.host_network == Some(true)
            || labels.get(OWNER_INSTALLATION_LABEL)? != installation.as_str()
            || labels.get("app.kubernetes.io/component")? != "workspace"
            || labels.get("app.kubernetes.io/managed-by")? != "memeloop-workspace-control"
        {
            return None;
        }
        let id = Uuid::parse_str(labels.get(WORKSPACE_ID_LABEL)?).ok()?;
        let names = WorkspaceRuntimeNames::for_workspace(
            installation,
            &WorkspaceRuntimeIdentity,
            &workspace_short_id_for(id),
        )
        .ok()?
        .resources;
        let owner = pod
            .owner_references()
            .iter()
            .find(|owner| owner.controller == Some(true))?;
        if self.name != names.pod_ordinal_zero()
            || (self.service_account != "default" && self.service_account != names.service_account)
            || owner.api_version != "apps/v1"
            || owner.kind != "StatefulSet"
            || owner.name != names.stateful_set
        {
            return None;
        }
        let status = pod.status.as_ref()?;
        let peer = peer.to_canonical();
        let parse_ip = |ip: &String| ip.parse::<IpAddr>().ok().map(|ip| ip.to_canonical());
        let via_node =
            snat_ips.contains(&peer) && status.host_ip.as_ref().and_then(parse_ip) == Some(peer);
        // Even with node SNAT, the bound Pod must have an assigned IP.
        status
            .pod_ip
            .iter()
            .chain(status.pod_ips.iter().flatten().map(|entry| &entry.ip))
            .filter_map(parse_ip)
            .any(|ip| ip == peer || via_node)
            .then_some(id)
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use axum::{
        body::{Body, to_bytes},
        http::{Method, Request, Response, header::AUTHORIZATION},
    };
    use serde_json::{Value, json};
    use tower::service_fn;

    use super::*;

    const ID: &str = "018f0000-0000-7000-8000-000000000001";
    const POD: &str = "w-8000000000000001-0";

    fn review() -> Value {
        json!({
            "authenticated": true, "audiences": [AUDIENCE],
            "user": {
                "username": format!("system:serviceaccount:{WORKSPACE_NAMESPACE}:default"),
                "extra": {
                    "authentication.kubernetes.io/pod-name": [POD],
                    "authentication.kubernetes.io/pod-uid": ["pod-uid"]
                }
            }
        })
    }

    fn pod() -> Value {
        json!({
            "metadata": {
                "namespace": WORKSPACE_NAMESPACE, "name": POD, "uid": "pod-uid",
                "labels": {
                    (WORKSPACE_ID_LABEL): ID, (OWNER_INSTALLATION_LABEL): "test-a",
                    "app.kubernetes.io/component": "workspace",
                    "app.kubernetes.io/managed-by": "memeloop-workspace-control"
                },
                "ownerReferences": [{
                    "controller": true, "apiVersion": "apps/v1", "kind": "StatefulSet",
                    "name": "w-8000000000000001", "uid": "set-uid"
                }]
            },
            "spec": { "serviceAccountName": "default", "containers": [] },
            "status": {
                "hostIP": "192.0.2.10", "podIP": "10.0.0.1",
                "podIPs": [{"ip": "10.0.0.1"}, {"ip": "fd00::1"}]
            }
        })
    }

    #[tokio::test]
    async fn reviews_only_the_ports_audience_and_uses_the_direct_peer() {
        let service = service_fn(|request: Request<kube::client::Body>| async move {
            let reply = if request.method() == Method::POST {
                assert_eq!(
                    request.uri().path(),
                    "/apis/authentication.k8s.io/v1/tokenreviews"
                );
                let body = to_bytes(Body::new(request.into_body()), usize::MAX)
                    .await
                    .unwrap();
                let request: TokenReview = serde_json::from_slice(&body).unwrap();
                assert_eq!(request.spec.audiences.as_deref().unwrap(), [AUDIENCE]);
                assert_eq!(request.spec.token, "test-token");
                json!({
                    "apiVersion": "authentication.k8s.io/v1", "kind": "TokenReview",
                    "spec": request.spec, "status": review()
                })
            } else {
                assert_eq!(request.method(), Method::GET);
                assert_eq!(
                    request.uri().path(),
                    format!("/api/v1/namespaces/{WORKSPACE_NAMESPACE}/pods/{POD}")
                );
                pod()
            };
            Ok::<_, Infallible>(Response::new(Body::from(reply.to_string())))
        });
        let mut state = crate::api::tests::test_state().await;
        state.set_kubernetes_client(kube::Client::new(service, WORKSPACE_NAMESPACE));
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "10.0.0.1".parse().unwrap());
        headers.insert("forwarded", "for=10.0.0.1".parse().unwrap());
        let peer = "10.0.0.1".parse().unwrap();
        assert!(matches!(
            authenticate(&state, peer, &headers).await,
            Err(ApiError::Unauthorized)
        ));
        headers.insert(AUTHORIZATION, "Bearer test-token".parse().unwrap());
        for addr in ["10.0.0.1", "::ffff:10.0.0.1", "fd00::1"] {
            assert_eq!(
                authenticate(&state, addr.parse().unwrap(), &headers)
                    .await
                    .unwrap(),
                (Uuid::parse_str(ID).unwrap(), "pod-uid".to_owned())
            );
        }
        assert!(matches!(
            authenticate(&state, "10.0.0.2".parse().unwrap(), &headers).await,
            Err(ApiError::Unauthorized)
        ));
        let node = "192.0.2.10".parse().unwrap();
        let other = "192.0.2.11".parse().unwrap();
        assert!(matches!(
            authenticate(&state, node, &headers).await,
            Err(ApiError::Unauthorized)
        ));
        state.set_workspace_port_snat_ips(vec![node, other]);
        assert!(matches!(
            authenticate(&state, other, &headers).await,
            Err(ApiError::Unauthorized)
        ));
        for addr in [node, peer] {
            assert_eq!(
                authenticate(&state, addr, &headers).await.unwrap(),
                (Uuid::parse_str(ID).unwrap(), "pod-uid".to_owned())
            );
        }
    }

    #[test]
    fn node_snat_requires_both_the_live_host_ip_and_an_assigned_pod_ip() {
        let status = serde_json::from_value(review()).unwrap();
        let binding = PodBinding::reviewed(&status).unwrap();
        let installation = "test-a".parse().unwrap();
        let node = "2001:db8::1".parse().unwrap();
        for (status, expected) in [
            (json!({"hostIP": "2001:db8::1", "podIP": "fd00::1"}), true),
            (json!({"podIP": "fd00::1"}), false),
            (json!({"hostIP": "2001:db8::1"}), false),
            (json!({"hostIP": "2001:db8::1", "podIP": ""}), false),
        ] {
            let mut candidate = pod();
            candidate["status"] = status;
            let pod = serde_json::from_value(candidate).unwrap();
            assert_eq!(
                binding
                    .workspace_id(&pod, &installation, node, &[node])
                    .is_some(),
                expected
            );
        }
    }

    #[test]
    fn rejects_forged_or_ambiguous_pod_credentials() {
        let pod_name = "/user/extra/authentication.kubernetes.io~1pod-name";
        let pod_uid = "/user/extra/authentication.kubernetes.io~1pod-uid";
        for (path, value) in [
            ("/authenticated", json!(false)),
            ("/audiences", json!([])),
            ("/audiences", json!(["kubernetes"])),
            ("/audiences", json!([AUDIENCE, "kubernetes"])),
            (
                "/user/username",
                json!("system:serviceaccount:other:default"),
            ),
            ("/user/username", json!("default")),
            ("/user/extra", Value::Null),
            (pod_name, json!([])),
            (pod_uid, json!([""])),
            (pod_uid, json!(["pod-uid", "other-uid"])),
        ] {
            let mut response = review();
            *response.pointer_mut(path).unwrap() = value;
            let status = serde_json::from_value(response).unwrap();
            assert!(PodBinding::reviewed(&status).is_none(), "{path}");
        }
    }

    #[test]
    fn rejects_replaced_pods_helpers_and_cross_workspace_owners() {
        let status = serde_json::from_value(review()).unwrap();
        let binding = PodBinding::reviewed(&status).unwrap();
        let installation = "test-a".parse().unwrap();
        let peer = "10.0.0.1".parse().unwrap();
        let accepts = |binding: &PodBinding<'_>, value| {
            let pod = serde_json::from_value(value).unwrap();
            let node = "192.0.2.10".parse().unwrap();
            let direct = binding.workspace_id(&pod, &installation, peer, &[]);
            assert_eq!(
                binding.workspace_id(&pod, &installation, node, &[node]),
                direct
            );
            direct.is_some()
        };
        let meta = "/metadata";
        let labels = "/metadata/labels";
        let owner = "/metadata/ownerReferences/0";
        let admin = "w-8000000000000001-admin";
        let deleted = json!("2026-01-01T00:00:00Z");
        for (parent, field, value) in [
            (meta, "namespace", json!("other")),
            (meta, "name", json!("helper")),
            (meta, "uid", json!("new-uid")),
            (meta, "deletionTimestamp", deleted),
            ("/spec", "hostNetwork", json!(true)),
            ("/spec", "serviceAccountName", json!(admin)),
            (labels, OWNER_INSTALLATION_LABEL, json!("test-b")),
            (
                labels,
                WORKSPACE_ID_LABEL,
                json!("018f0000-0000-7000-8000-000000000002"),
            ),
            (labels, "app.kubernetes.io/component", json!("helper")),
            (owner, "controller", json!(false)),
            (owner, "kind", json!("Job")),
            (owner, "name", json!("w-8000000000000002")),
        ] {
            let mut candidate = pod();
            candidate.pointer_mut(parent).unwrap()[field] = value;
            assert!(!accepts(&binding, candidate), "{parent}/{field}");
        }
        for (service_account, expected) in [
            (admin, true),
            ("w-8000000000000002-admin", false),
            ("mwc-controller", false),
        ] {
            let mut candidate = pod();
            candidate["spec"]["serviceAccountName"] = json!(service_account);
            let caller = PodBinding {
                service_account,
                ..binding
            };
            assert_eq!(accepts(&caller, candidate), expected, "{service_account}");
        }
    }
}
