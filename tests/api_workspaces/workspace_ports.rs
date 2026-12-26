use axum::extract::ConnectInfo;
use memeloop_workspace_control::api::workspace_port_router;

use super::*;

const PATH: &str = "/api/v1/self/port-mappings";
const POD_TOKEN: &str = "bound-workspace-token";

fn reviewed_client(kube: Arc<KubernetesFixture>) -> kube::Client {
    let namespace = kube.namespace.clone();
    let service = service_fn(move |req: Request<kube::client::Body>| {
        let kube = kube.clone();
        async move {
            if req.uri().path() != "/apis/authentication.k8s.io/v1/tokenreviews" {
                return Ok::<_, Infallible>(kube.respond(req).await);
            }
            assert_eq!(req.method(), Method::POST);
            let bytes = req.into_body().collect().await.unwrap().to_bytes();
            let review: Value = serde_json::from_slice(&bytes).unwrap();
            let spec = &review["spec"];
            assert_eq!(spec["audiences"], json!(["mwc-workspace-ports"]));
            let reply = json!({
                "apiVersion":"authentication.k8s.io/v1","kind":"TokenReview","spec":spec,
                "status":{
                    "authenticated":spec["token"] == POD_TOKEN,"audiences":spec["audiences"],
                    "user":{
                        "username":format!("system:serviceaccount:{}:default", kube.namespace),
                        "extra":{
                            "authentication.kubernetes.io/pod-name":[kube.pod],
                            "authentication.kubernetes.io/pod-uid":["original-pod"]
                        }
                    }
                }
            });
            Ok(axum::Json(reply).into_response())
        }
    });
    kube::Client::new(service, namespace)
}

#[tokio::test]
async fn bound_pod_publishes_and_lists_only_its_own_stable_mapping() {
    let (_, database, owner) = test_app().await;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let workspace = ready_workspace(&database, owner, now).await;
    let kube = Arc::new(KubernetesFixture::new(&workspace, &database));
    let app = workspace_port_router(Arc::new(port_state(&database, reviewed_client(kube))));
    let call = async |token: &str, peer: u8, input: Option<Value>| {
        let method = if input.is_some() {
            Method::POST
        } else {
            Method::GET
        };
        let mut req = request(method, PATH, Some(token), None, input);
        let addr = SocketAddr::from(([10, 0, 0, peer], 43210));
        req.extensions_mut().insert(ConnectInfo(addr));
        req.headers_mut()
            .insert("x-forwarded-for", "10.0.0.1".parse().unwrap());
        body(app.clone().oneshot(req).await.unwrap()).await
    };

    let port = json!({"internal_port":3001});
    for (token, peer) in [(ADMIN_TOKEN, 1), (POD_TOKEN, 2)] {
        let (status, _) = call(token, peer, Some(port.clone())).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    for input in [
        json!({"internal_port":3001,"workspace_id":Uuid::now_v7()}),
        json!({"internal_port":3001,"subdomain":"forged"}),
        json!({"internal_port":65536}),
    ] {
        let (status, _) = call(POD_TOKEN, 1, Some(input)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }
    let (status, _) = call(POD_TOKEN, 1, Some(json!({"internal_port":2222}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let publish = async |name: &str| {
        let input = json!({"internal_port":3000,"display_name":name});
        let (status, bytes) = call(POD_TOKEN, 1, Some(input)).await;
        assert_eq!(status, StatusCode::CREATED);
        serde_json::from_slice::<Value>(&bytes).unwrap()
    };
    let created = publish("Preview").await;
    assert_eq!(created["internal_port"], 3000);
    assert_eq!(created["display_name"], "Preview");
    assert_eq!(publish("Do not rename").await, created);
    let stored = database.list_port_mappings(workspace.id).await.unwrap();
    assert_eq!(stored.len(), 1);
    let label = &stored[0].subdomain;
    assert_eq!(created["https_url"], format!("https://p-{label}.{DOMAIN}"));
    assert_eq!(call(POD_TOKEN, 2, None).await.0, StatusCode::UNAUTHORIZED);
    let (status, bytes) = call(POD_TOKEN, 1, None).await;
    assert_eq!(status, StatusCode::OK);
    let listed: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(listed, json!([created]));
}
