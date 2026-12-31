use std::{
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{Json, Router, extract::ConnectInfo, http::StatusCode, response::IntoResponse};
use k8s_openapi::api::core::v1::ConfigMap;
use kube::{Api, Config};
use tokio::{net::TcpListener, sync::Notify, task::JoinHandle};

use super::request_client;

struct Server {
    api: Api<ConfigMap>,
    task: JoinHandle<()>,
}

impl Server {
    async fn start(router: Router) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let config = Config::new(format!("http://{address}").parse().unwrap());
        let api = Api::namespaced(request_client(config).unwrap(), "default");
        let task = tokio::spawn(async move {
            let service = router.into_make_service_with_connect_info::<SocketAddr>();
            axum::serve(listener, service).await.unwrap();
        });
        Self { api, task }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn status_response(status: StatusCode) -> axum::response::Response {
    (
        status,
        [("retry-after", "120")],
        Json(serde_json::json!({
            "apiVersion": "v1", "kind": "Status", "status": "Failure",
            "message": "injected API failure",
            "reason": status.canonical_reason().unwrap().replace(' ', ""),
            "code": status.as_u16(),
        })),
    )
        .into_response()
}

#[tokio::test]
async fn retry_after_errors_surface_once_without_becoming_missing_objects() {
    for status in [
        StatusCode::TOO_MANY_REQUESTS,
        StatusCode::SERVICE_UNAVAILABLE,
        StatusCode::GATEWAY_TIMEOUT,
    ] {
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = attempts.clone();
        let server = Server::start(Router::new().fallback(move || {
            let counter = counter.clone();
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                status_response(status)
            }
        }))
        .await;
        let result = tokio::time::timeout(
            Duration::from_secs(3),
            server.api.get_metadata_opt("startup-approval"),
        )
        .await
        .expect("Retry-After must be handled by the job queue, not hidden SDK retries");
        assert!(matches!(result, Err(kube::Error::Api(error)) if error.code == status.as_u16()));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn direct_requests_preserve_kube_base_path_namespace_and_credentials() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut config = Config::new(format!("http://{address}/cluster").parse().unwrap());
    config.default_namespace = "test-ns".into();
    config.auth_info.token = Some("test-token".to_owned().into());
    config.auth_info.impersonate = Some("test-user".into());
    config
        .headers
        .push(("x-test".parse().unwrap(), "extra-header".parse().unwrap()));
    let api = Api::<ConfigMap>::default_namespaced(request_client(config).unwrap());
    let router = Router::new().route(
        "/cluster/api/v1/namespaces/test-ns/configmaps/probe",
        axum::routing::get(|headers: axum::http::HeaderMap| async move {
            assert_eq!(headers["authorization"], "Bearer test-token");
            assert_eq!(headers["impersonate-user"], "test-user");
            assert_eq!(headers["x-test"], "extra-header");
            Json(serde_json::json!({"metadata":{"name":"probe"}}))
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let result = api.get("probe").await;
    server.abort();
    assert_eq!(result.unwrap().metadata.name.as_deref(), Some("probe"));
}

#[tokio::test]
async fn reused_connection_gives_each_get_a_fresh_read_timeout() {
    // Both waits fit individually (10s < 15s), but not together (20s > 15s).
    let delay = super::READ_TIMEOUT * 2 / 3;
    let peers = Arc::new(Mutex::new(Vec::new()));
    let observed = peers.clone();
    let server = Server::start(Router::new().fallback(
        move |ConnectInfo(peer): ConnectInfo<SocketAddr>| {
            let mut requests = observed.lock().unwrap();
            requests.push(peer);
            let delayed = requests.len() > 1;
            async move {
                if delayed {
                    tokio::time::sleep(delay).await;
                }
                Json(serde_json::json!({
                    "apiVersion": "v1", "kind": "ConfigMap", "metadata": {"name": "probe"}
                }))
            }
        },
    ))
    .await;

    server.api.get("probe").await.unwrap();
    tokio::time::sleep(delay).await;
    let started = tokio::time::Instant::now();
    let second = server.api.get("probe").await;

    let peers = peers.lock().unwrap();
    assert_eq!(peers.len(), 2, "expected exactly two GETs without retries");
    assert_eq!(
        peers[0], peers[1],
        "the second GET must reuse the same TCP connection"
    );
    assert!(
        second.is_ok(),
        "GET after {delay:?} idle failed after {:?} (response delay {delay:?}): {second:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn unresponsive_api_read_times_out_instead_of_becoming_an_absent_object() {
    let entered = Arc::new(Notify::new());
    let signal = entered.clone();
    let server = Server::start(Router::new().fallback(move || {
        let signal = signal.clone();
        async move {
            signal.notify_one();
            std::future::pending::<StatusCode>().await
        }
    }))
    .await;
    let request = server.api.get_metadata_opt("startup-approval");
    tokio::pin!(request);
    tokio::select! {
        result = &mut request => panic!("request finished before the server accepted it: {result:?}"),
        () = entered.notified() => {},
        () = tokio::time::sleep(Duration::from_secs(3)) => panic!("mock server did not receive the request"),
    }
    let result = tokio::time::timeout(Duration::from_secs(20), request)
        .await
        .expect("a stalled response must release its executor within the read timeout");
    assert!(
        result.is_err(),
        "timeouts must never authorize creating over an unknown object"
    );
}

#[tokio::test]
async fn only_not_found_is_absence_and_successful_metadata_still_preserves_ownership() {
    let server = Server::start(Router::new().fallback(|uri: axum::http::Uri| async move {
        if uri.path().ends_with("/missing") {
            return status_response(StatusCode::NOT_FOUND);
        }
        Json(serde_json::json!({
            "apiVersion": "meta.k8s.io/v1", "kind": "PartialObjectMetadata",
            "metadata": {"name": "owned", "labels": {"workspace.memeloop.dev/owner-installation": "test-installation"}},
        }))
        .into_response()
    }))
    .await;
    assert!(
        server
            .api
            .get_metadata_opt("missing")
            .await
            .unwrap()
            .is_none()
    );
    let metadata = server.api.get_metadata_opt("owned").await.unwrap().unwrap();
    assert_eq!(metadata.metadata.name.as_deref(), Some("owned"));
    assert_eq!(
        metadata.metadata.labels.unwrap()["workspace.memeloop.dev/owner-installation"],
        "test-installation"
    );
}

#[path = "request_client_header_tests.rs"]
mod header_tests;
