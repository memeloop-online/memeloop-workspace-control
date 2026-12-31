use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll},
    time::{Duration, Instant},
};

use axum::http::{Method, Request, Response};
use hyper_timeout::TimeoutConnector;
use hyper_util::{client::legacy::Client as HttpClient, rt::TokioExecutor};
use kube::{
    Client, Config,
    client::{Body, ClientBuilder, ConfigExt},
};
use tower::{BoxError, Service, ServiceBuilder};
use tower_http::trace::TraceLayer;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const READ_TIMEOUT: Duration = Duration::from_secs(15);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

/// Build the client for finite control-plane requests. Long-lived Kubernetes
/// watch/exec/attach streams must use a separately configured client.
pub fn request_client(mut config: Config) -> Result<Client, kube::Error> {
    config.connect_timeout = Some(CONNECT_TIMEOUT);
    config.read_timeout = Some(READ_TIMEOUT);
    config.write_timeout = Some(WRITE_TIMEOUT);
    // Persisted jobs already schedule retries. Hidden SDK retries, especially
    // Retry-After responses, would keep an executor occupied and unobservable.
    config.default_retry = false;
    let client = if config.proxy_url.is_some() || config.auth_info.exec.is_some() {
        // Keep kube's proxy handling and exec credential expiration metadata.
        ClientBuilder::try_from(config)?
            .with_layer(&tower::layer::layer_fn(|inner| StartupHeaders { inner }))
            .build()
    } else {
        direct_request_client(config)?
    };
    tracing::info!(
        connect_timeout_seconds = CONNECT_TIMEOUT.as_secs(),
        read_timeout_seconds = READ_TIMEOUT.as_secs(),
        write_timeout_seconds = WRITE_TIMEOUT.as_secs(),
        sdk_retries = false,
        "configured finite Kubernetes API requests"
    );
    Ok(client)
}

fn direct_request_client(config: Config) -> Result<Client, kube::Error> {
    let auth_layer = config.auth_layer()?;
    let mut connector = TimeoutConnector::new(config.rustls_https_connector()?);
    connector.set_connect_timeout(config.connect_timeout);
    connector.set_read_timeout(config.read_timeout);
    connector.set_write_timeout(config.write_timeout);
    // Hyper reads idle HTTP/1 connections to detect EOF. A new request must
    // not inherit the time already spent waiting in the connection pool.
    connector.set_reset_reader_on_write(true);

    let http = HttpClient::builder(TokioExecutor::new()).build::<_, Body>(connector);
    let service = ServiceBuilder::new()
        .layer(config.base_uri_layer())
        .option_layer(auth_layer)
        .layer(config.extra_headers_layer()?)
        .layer(TraceLayer::new_for_http())
        .map_err(BoxError::from)
        .service(http);
    Ok(Client::new(
        StartupHeaders { inner: service },
        config.default_namespace,
    ))
}

/// Watches have a server-side 60-second lifetime. Keep their read inactivity
/// timeout separate from finite requests; neither timeout is an overall deadline.
pub fn watch_client(mut config: Config) -> Result<Client, kube::Error> {
    config.connect_timeout = Some(CONNECT_TIMEOUT);
    config.read_timeout = Some(Duration::from_secs(75));
    config.write_timeout = Some(WRITE_TIMEOUT);
    config.default_retry = false;
    Client::try_from(config)
}

// This layer observes call-to-headers only, inside the SDK's existing buffer.
// It never polls the response body; cancelled futures produce no completion event.
struct StartupHeaders<S> {
    inner: S,
}

impl<S, B> Service<Request<Body>> for StartupHeaders<S>
where
    S: Service<Request<Body>, Response = Response<B>>,
    S::Future: Send + 'static,
    S::Error: Send + 'static,
    B: Send + 'static,
{
    type Response = Response<B>;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: Request<Body>) -> Self::Future {
        let path = request.uri().path();
        let method = request.method().clone();
        let targeted = match path.split('/').collect::<Vec<_>>().as_slice() {
            ["", "api", "v1", "namespaces", namespace, "configmaps", name] => {
                !namespace.is_empty()
                    && ((method == Method::GET && name.ends_with("-startup-gate"))
                        || (matches!(method, Method::GET | Method::PATCH)
                            && name.ends_with("-files-config")))
            }
            [
                "",
                "apis",
                "apps",
                "v1",
                "namespaces",
                namespace,
                "statefulsets",
                name,
            ] => {
                method == Method::PATCH
                    && !namespace.is_empty()
                    && name.starts_with("w-")
                    && name.len() > 2
            }
            [
                "",
                "apis",
                "networking.k8s.io",
                "v1",
                "namespaces",
                namespace,
                "networkpolicies",
                name,
            ] => {
                matches!(method, Method::GET | Method::PATCH)
                    && !namespace.is_empty()
                    && !name.is_empty()
            }
            _ => false,
        };
        let resource_path = targeted.then(|| path.to_owned());
        let started = Instant::now();
        let future = self.inner.call(request);
        Box::pin(async move {
            let result = future.await;
            if let Some(resource_path) = resource_path {
                let headers_ms = started.elapsed().as_secs_f64() * 1000.0;
                match &result {
                    Ok(response) => {
                        let audit_id = response
                            .headers()
                            .get("audit-id")
                            .and_then(|value| value.to_str().ok())
                            .and_then(|value| uuid::Uuid::parse_str(value).ok())
                            .map(|value| value.to_string());
                        tracing::info!(target: "mwc::kubernetes::startup_headers",
                            method = %method, resource_path, headers_ms,
                            status = response.status().as_u16(), audit_id,
                            result = "headers", "startup Kubernetes transport completed");
                    }
                    Err(_) => tracing::info!(target: "mwc::kubernetes::startup_headers",
                        method = %method, resource_path, headers_ms,
                        result = "service_error", "startup Kubernetes transport completed"),
                }
            }
            result
        })
    }
}

#[cfg(test)]
#[path = "request_client_tests.rs"]
mod tests;
