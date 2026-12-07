use super::*;
use crate::kubernetes::bootstrap_refresh::{RESTRICTED_SSH, WORKSPACE_BOOTSTRAP};

#[derive(Clone, Copy)]
enum Recovery {
    Owned,
    Restricted,
    CurrentScript,
    MixedFields,
    ForeignReplacement,
    OtherField,
    StaleVersion,
}

#[tokio::test]
async fn bootstrap_conflict_recovery_requires_owned_unchanged_config_and_no_other_conflicts() {
    for recovery in [
        Recovery::Owned,
        Recovery::Restricted,
        Recovery::CurrentScript,
        Recovery::MixedFields,
        Recovery::ForeignReplacement,
        Recovery::OtherField,
        Recovery::StaleVersion,
    ] {
        let (result, attempts) = reconcile_conflicting_workspace_config(recovery).await;
        match recovery {
            Recovery::Owned | Recovery::Restricted => {
                result.unwrap();
                assert_eq!(attempts, 5);
            }
            Recovery::ForeignReplacement => {
                assert!(matches!(result, Err(ReconcileError::Ownership(_))));
                assert_eq!(attempts, 3);
            }
            Recovery::OtherField
            | Recovery::StaleVersion
            | Recovery::CurrentScript
            | Recovery::MixedFields => {
                assert!(
                    matches!(result, Err(ReconcileError::Kubernetes(kube::Error::Api(status))) if status.code == 409)
                );
                assert_eq!(
                    attempts,
                    if matches!(recovery, Recovery::StaleVersion) {
                        5
                    } else {
                        4
                    }
                );
            }
        }
    }
}

async fn reconcile_conflicting_workspace_config(
    recovery: Recovery,
) -> (Result<(), ReconcileError>, usize) {
    let mut workspace = workspace(workspace_id());
    workspace.state = WorkspaceState::Provisioning;
    workspace.template.restricted_ssh =
        matches!(recovery, Recovery::Restricted | Recovery::MixedFields);
    let mock = Arc::new(GateMock::default());
    let builder = coordinator(mock.clone()).builder;
    let name = builder
        .runtime_names(&workspace)
        .unwrap()
        .resources
        .workspace_config;
    let path = format!(
        "/api/v1/namespaces/{}/configmaps/{name}",
        workspace.runtime.namespace()
    );
    let attempts = Arc::new(AtomicUsize::new(0));
    let request_attempts = attempts.clone();
    let service = service_fn(move |request: Request<kube::client::Body>| {
        let (mock, matches) = (mock.clone(), request.uri().path() == path);
        let name = name.clone();
        let attempts = request_attempts.clone();
        async move {
            if !matches {
                return Ok::<_, Infallible>(mock.respond(request).await);
            }
            let attempt = attempts.fetch_add(1, Ordering::SeqCst);
            Ok(config_response(request, recovery, attempt, &name).await)
        }
    });
    let result = KubernetesCoordinator::new(kube::Client::new(service, "default"), builder)
        .reconcile(&workspace)
        .await;
    (result, attempts.load(Ordering::SeqCst))
}

async fn config_response(
    request: Request<kube::client::Body>,
    recovery: Recovery,
    attempt: usize,
    name: &str,
) -> Response<Body> {
    let (key, script) = if matches!(recovery, Recovery::Restricted | Recovery::MixedFields) {
        RESTRICTED_SSH
    } else {
        WORKSPACE_BOOTSTRAP
    };
    if matches!(attempt, 0 | 2) {
        assert_eq!(request.method(), Method::GET);
        let owner = if attempt == 2 && matches!(recovery, Recovery::ForeignReplacement) {
            "foreign"
        } else {
            "public-a"
        };
        if attempt == 0 {
            return config_metadata(name, owner);
        }
        let current = if matches!(recovery, Recovery::CurrentScript) {
            script
        } else {
            "old script"
        };
        return json_response(
            StatusCode::OK,
            json!({
                "apiVersion":"v1", "kind":"ConfigMap",
                "metadata":{"name":name, "uid":"owned-config-uid", "resourceVersion":"7",
                    "labels":ownership_labels(owner, workspace_id())},
                "data":{(key):current}
            }),
        );
    }

    assert_eq!(request.method(), Method::PATCH);
    assert_eq!(
        request.headers()["content-type"],
        "application/apply-patch+yaml"
    );
    let params = url::form_urlencoded::parse(request.uri().query().unwrap_or_default().as_bytes())
        .into_owned()
        .collect::<BTreeMap<_, _>>();
    assert_eq!(
        params.get("fieldManager").map(String::as_str),
        Some("memeloop-workspace-control")
    );
    assert_eq!(
        params.get("force").map(String::as_str),
        (attempt == 4).then_some("true")
    );
    let patch: Value =
        serde_json::from_slice(&request.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(
        patch["metadata"]["uid"].as_str(),
        (attempt != 1).then_some("owned-config-uid")
    );
    assert_eq!(
        patch["metadata"]["resourceVersion"].as_str(),
        (attempt != 1).then_some("7")
    );
    assert_eq!(patch["data"][key].as_str(), Some(script));
    assert!(patch["data"].get("port-mappings.json").is_none());

    if attempt == 4 && matches!(recovery, Recovery::Owned | Recovery::Restricted) {
        return config_metadata(name, "public-a");
    }
    let causes = if attempt == 4 {
        vec![] // The API rejected the resourceVersion before saving.
    } else {
        let mut causes =
            vec![json!({"reason":"FieldManagerConflict", "field":format!(".data.{key}")})];
        if attempt == 3 && matches!(recovery, Recovery::OtherField | Recovery::MixedFields) {
            let unrelated = json!({"reason":"FieldManagerConflict", "field":".data.sshd_config"});
            if matches!(recovery, Recovery::OtherField) {
                causes.clear();
            }
            causes.push(unrelated);
        }
        causes
    };
    json_response(
        StatusCode::CONFLICT,
        json!({"apiVersion":"v1", "kind":"Status", "status":"Failure", "reason":"Conflict",
            "code":409, "details":{"causes":causes}}),
    )
}

fn config_metadata(name: &str, owner: &str) -> Response<Body> {
    json_response(
        StatusCode::OK,
        json!({
            "apiVersion":"meta.k8s.io/v1", "kind":"PartialObjectMetadata",
            "metadata":{"name":name, "uid":"owned-config-uid", "resourceVersion":"7",
                "labels":ownership_labels(owner, workspace_id())}
        }),
    )
}
