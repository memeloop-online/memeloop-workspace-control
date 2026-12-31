use std::{io, net::SocketAddr, num::NonZeroU16, sync::Arc};

use clap::Parser;
use memeloop_workspace_control::{
    admin::{Cli, Command, execute_admin, execute_database},
    api::{AppState, internal_router, router, workspace_port_router},
    config::AppConfig,
    crypto::EnvelopeCipher,
    jobs::{ControlPlaneJobHandler, JobWorker, WebhookDeliveryHandler, WorkspaceReconcileHandler},
    kubernetes::{
        DynamicEgressRefresh, KubernetesCoordinator, ResourceBuilder, WorkspaceCapacitySource,
        WorkspaceObservations, config as kubernetes_config,
    },
    plugins::PluginRuntime,
    runtime_incidents::SchedulingClassifier,
    storage::{Database, RuntimeSettings},
};
use tokio::{net::TcpListener, sync::Notify};
use tracing::info;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .json()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    let cli = Cli::parse();
    let config = cli.config;
    config.validate()?;
    let database = Database::connect(&config.database_url, config.installation_id.clone()).await?;
    database.migrate().await?;
    match cli.command.unwrap_or(Command::Serve) {
        Command::Serve => {
            initialize_runtime_settings(&database).await?;
            serve(config, database).await?;
        }
        Command::Admin { command } => execute_admin(&database, command).await?,
        Command::Database { command } => execute_database(&database, command).await?,
    }
    Ok(())
}

async fn serve(config: AppConfig, database: Database) -> Result<(), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind(config.listen_address).await?;
    let address = listener.local_addr()?;
    let installation_id = config.installation_id.clone();
    let cipher = load_cipher()?;
    let plugins = PluginRuntime::load(config.plugin_dir.as_deref(), database.clone())?;
    plugins.synchronize().await?;
    plugins.spawn_catalog_refresher();
    let kubernetes_enabled = env_bool("MWC_KUBERNETES_ENABLED", false)?;
    let workspace_cluster_access = env_bool("MWC_WORKSPACE_CLUSTER_ACCESS", true)?;
    let manual_only_workspace_nodes = kubernetes_config::manual_only_workspace_nodes()?;
    let diagnostics_enabled = env_bool("MWC_DIAGNOSTICS_ENABLED", false)?;
    #[cfg(target_os = "linux")]
    if diagnostics_enabled {
        jemalloc_pprof::activate_jemalloc_profiling().await;
    }
    let (shutdown_tx, _) = tokio::sync::watch::channel(false);
    let job_wakeup = Arc::new(Notify::new());
    let KubernetesRuntime {
        client: kubernetes_client,
        capacity_source,
        scheduling,
        stream_client,
        handler: workspace_handler,
        observations,
        coordinator,
        background: kubernetes_background_handle,
    } = kubernetes_runtime(
        kubernetes_enabled.then_some(&config),
        &database,
        &cipher,
        workspace_cluster_access,
        manual_only_workspace_nodes.clone(),
        shutdown_tx.subscribe(),
        job_wakeup.clone(),
    )
    .await?;
    let mut state = app_state(
        &config,
        database.clone(),
        cipher.clone(),
        kubernetes_client,
        kubernetes_enabled,
        diagnostics_enabled,
        plugins,
    )?;
    state.set_job_wakeup(job_wakeup.clone());
    state.set_workspace_capacity_source(capacity_source);
    state.set_scheduling_classifier(scheduling);
    configure_process_inspection(&mut state, stream_client)?;
    state.set_manual_only_workspace_nodes(manual_only_workspace_nodes);
    state.set_workspace_cluster_access(workspace_cluster_access);
    let ssh_endpoint_health_handle = observations.as_ref().map(|observations| {
        state.spawn_ssh_endpoint_health(observations.clone(), shutdown_tx.subscribe())
    });
    configure_ssh_node_hosts(&mut state, observations)?;
    let storage_metrics_handle = state.spawn_storage_metrics(shutdown_tx.subscribe());
    let pod_metrics_handle = state.spawn_pod_metrics(shutdown_tx.subscribe());
    let incident_handle = state.spawn_runtime_incidents(shutdown_tx.subscribe());
    let worker = job_worker(
        &config,
        &database,
        &cipher,
        workspace_handler,
        state.observability(),
        job_wakeup,
    )?;
    let ssh_routes =
        start_network_reconciliation(coordinator, &config, &database, shutdown_tx.subscribe())
            .await?;
    let worker_handle = worker.map(|worker| {
        let shutdown = shutdown_tx.subscribe();
        tokio::spawn(async move { worker.run_pool_until_shutdown(shutdown).await })
    });
    let state = Arc::new(state);
    let listeners = start_listeners(
        &state,
        kubernetes_enabled,
        diagnostics_enabled,
        config.port_mapping_public_domain.is_some(),
        shutdown_tx.subscribe(),
    )
    .await?;
    let app = router(state);
    info!(%address, %installation_id, kubernetes_enabled, "control plane listening");
    let server_result = serve_http(listener, app, shutdown_tx.clone()).await;
    let _ = shutdown_tx.send(true);
    let background = [
        kubernetes_background_handle,
        ssh_routes,
        incident_handle,
        storage_metrics_handle,
        pod_metrics_handle,
        ssh_endpoint_health_handle,
    ];
    await_background_tasks(worker_handle, listeners, background).await?;
    server_result.map_err(Into::into)
}

type InternalServerHandle = tokio::task::JoinHandle<Result<(), io::Error>>;
type WorkerHandle =
    tokio::task::JoinHandle<Result<(), memeloop_workspace_control::jobs::JobWorkerError>>;
type BackgroundHandle = tokio::task::JoinHandle<()>;

async fn serve_http(
    listener: TcpListener,
    app: axum::Router,
    signal: tokio::sync::watch::Sender<bool>,
) -> io::Result<()> {
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            let _ = signal.send(true);
        })
        .await
}

#[derive(Default)]
struct KubernetesRuntime {
    client: Option<kube::Client>,
    coordinator: Option<KubernetesCoordinator>,
    capacity_source: Option<WorkspaceCapacitySource>,
    scheduling: SchedulingClassifier,
    stream_client: Option<kube::Client>,
    handler: Option<WorkspaceReconcileHandler>,
    observations: Option<WorkspaceObservations>,
    background: Option<BackgroundHandle>,
}

async fn start_network_reconciliation(
    coordinator: Option<KubernetesCoordinator>,
    config: &AppConfig,
    database: &Database,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<Option<BackgroundHandle>, Box<dyn std::error::Error>> {
    let Some(coordinator) = coordinator else {
        return Ok(None);
    };
    // Validate the installation (including its node overrides) before changing ingress.
    let refreshed = coordinator.refresh_network_policies(database).await?;
    info!(refreshed, "existing workspace network policies refreshed");
    if !config.internal_ssh_via_jump && config.internal_ssh_host.is_none() {
        return Ok(None);
    }
    let database = database.clone();
    Ok(Some(tokio::spawn(async move {
        let reconcile = async {
            // A previous controller replica may finish writing the old routes during a
            // rolling upgrade. Recheck after startup even if no workspaces change state.
            loop {
                if let Err(error) = coordinator.reconcile_ssh_services(&database).await {
                    tracing::warn!(%error, "will retry workspace SSH service reconciliation");
                }
                tokio::time::sleep(std::time::Duration::from_secs(300)).await;
                if let Err(error) = coordinator.refresh_network_policies(&database).await {
                    tracing::warn!(%error, "will retry workspace network policy refresh");
                }
            }
        };
        tokio::select! {
            () = wait_for_shutdown(shutdown) => {}
            () = reconcile => {}
        }
    })))
}

async fn start_listeners(
    state: &Arc<AppState>,
    kubernetes: bool,
    diagnostics: bool,
    port_domain: bool,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<[Option<InternalServerHandle>; 2], Box<dyn std::error::Error>> {
    let address = internal_listener_address(kubernetes, diagnostics)?;
    let internal =
        start_internal_listener(address, state.as_ref().clone(), shutdown.clone()).await?;
    let ports = start_port_listener(kubernetes && port_domain, state.clone(), shutdown).await?;
    Ok([internal, ports])
}

async fn start_port_listener(
    enabled: bool,
    state: Arc<AppState>,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<Option<InternalServerHandle>, io::Error> {
    if !enabled || kubernetes_config::workspace_port_api().is_none() {
        return Ok(None);
    }
    let socket = TcpListener::bind("0.0.0.0:8082").await?;
    let routes = workspace_port_router(state).into_make_service_with_connect_info::<SocketAddr>();
    Ok(Some(tokio::spawn(async move {
        axum::serve(socket, routes)
            .with_graceful_shutdown(wait_for_shutdown(shutdown))
            .await
    })))
}

async fn start_internal_listener(
    address: Option<std::net::SocketAddr>,
    mut state: AppState,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<Option<InternalServerHandle>, io::Error> {
    let Some(address) = address else {
        return Ok(None);
    };
    state.trust_internal_network();
    let listener = TcpListener::bind(address).await?;
    let actual_address = listener.local_addr()?;
    info!(%actual_address, "internal authorization listener started");
    Ok(Some(tokio::spawn(async move {
        axum::serve(listener, internal_router(Arc::new(state)))
            .with_graceful_shutdown(wait_for_shutdown(shutdown))
            .await
    })))
}

async fn await_background_tasks(
    worker: Option<WorkerHandle>,
    internal: [Option<InternalServerHandle>; 2],
    background: [Option<BackgroundHandle>; 6],
) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(handle) = worker {
        handle.await??;
    }
    for handle in internal.into_iter().flatten() {
        handle.await??;
    }
    for handle in background.into_iter().flatten() {
        handle.await?;
    }
    Ok(())
}

fn load_cipher() -> Result<Option<EnvelopeCipher>, Box<dyn std::error::Error>> {
    match std::env::var("MWC_ENCRYPTION_KEY") {
        Ok(encoded_key) => Ok(Some(EnvelopeCipher::from_base64(&encoded_key)?)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

async fn initialize_dynamic_egress(
    builder: &ResourceBuilder,
) -> Result<Option<DynamicEgressRefresh>, Box<dyn std::error::Error>> {
    let Some(refresh) = kubernetes_config::dynamic_egress_refresh(builder)? else {
        return Ok(None);
    };
    let result = refresh.refresh_addresses().await?;
    if result.failed_queries > 0 {
        return Err(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            "not every configured public DNS name could be resolved",
        )
        .into());
    }
    info!(
        resolved_addresses = result.resolved_addresses,
        added_addresses = result.added_addresses,
        successful_queries = result.successful_queries,
        failed_queries = result.failed_queries,
        "dynamic workspace egress blocks initialized"
    );
    Ok(Some(refresh))
}

async fn kubernetes_runtime(
    config: Option<&AppConfig>,
    database: &Database,
    cipher: &Option<EnvelopeCipher>,
    workspace_cluster_access: bool,
    manual_only_workspace_nodes: Arc<Vec<String>>,
    shutdown: tokio::sync::watch::Receiver<bool>,
    job_wakeup: Arc<Notify>,
) -> Result<KubernetesRuntime, Box<dyn std::error::Error>> {
    let Some(config) = config else {
        return Ok(KubernetesRuntime::default());
    };
    let workspace_cipher = cipher.clone().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "MWC_ENCRYPTION_KEY is required when Kubernetes coordination is enabled",
        )
    })?;
    let kube_config = kube::Config::infer().await?;
    let client = memeloop_workspace_control::kubernetes::request_client(kube_config.clone())?;
    let stream_client = memeloop_workspace_control::kubernetes::watch_client(kube_config)?;
    let builder = kubernetes_config::resource_builder(config)?;
    let scheduling = SchedulingClassifier::new(builder.gpu_by_node.values());
    let coordinator = KubernetesCoordinator::new(client.clone(), builder.clone())
        .with_workspace_cluster_access(workspace_cluster_access)
        .with_shared_storage_class_by_node_pool(
            kubernetes_config::shared_storage_class_by_node_pool()?,
        )
        .with_longhorn_storage_class_by_node_pool(
            kubernetes_config::longhorn_storage_class_by_node_pool()?,
        )
        .with_storage_move_source_node_snat(env_bool("MWC_STORAGE_MOVE_SOURCE_NODE_SNAT", false)?);
    let coordinator =
        if let Some((storage_class, capacity_namespace)) = kubernetes_config::scratch_fallback()? {
            coordinator.with_scratch_fallback(storage_class, capacity_namespace)
        } else {
            coordinator
        };
    let dynamic_egress = initialize_dynamic_egress(&builder).await?;
    let observations = WorkspaceObservations::new(database.clone(), config.installation_id.clone())
        .with_job_wakeup(job_wakeup);
    let prepull = memeloop_workspace_control::kubernetes::prepull::run(
        client.clone(),
        database.clone(),
        builder.ttyd_image.clone(),
        builder.buildkit_image.clone(),
        manual_only_workspace_nodes,
        shutdown.clone(),
    );
    let handler = WorkspaceReconcileHandler::new(
        database.clone(),
        workspace_cipher,
        builder,
        coordinator.clone(),
    )
    .with_observations(observations.clone());
    let background_client = client.clone();
    let background_database = database.clone();
    let observer_shutdown = shutdown.clone();
    let route_observations = observations.clone();
    let inspection_client = stream_client.clone();
    let bootstrap_coordinator = coordinator.clone();
    let network_coordinator = coordinator.clone();
    let capacity_source = coordinator.workspace_capacity_source();
    let bootstrap_shutdown = shutdown.clone();
    let background_handle = tokio::spawn(async move {
        tokio::join!(
            prepull,
            async move {
                tokio::select! {
                    () = wait_for_shutdown(bootstrap_shutdown) => {},
                    () = bootstrap_coordinator.refresh_workspace_bootstrap() => {},
                }
            },
            observations.run_until_shutdown(background_client, stream_client, observer_shutdown),
            async move {
                if let Some(refresh) = dynamic_egress {
                    refresh
                        .run(background_database, coordinator, shutdown)
                        .await;
                }
            }
        );
    });
    Ok(KubernetesRuntime {
        client: Some(client),
        coordinator: Some(network_coordinator),
        capacity_source,
        scheduling,
        stream_client: Some(inspection_client),
        handler: Some(handler),
        observations: Some(route_observations),
        background: Some(background_handle),
    })
}

fn job_worker(
    config: &AppConfig,
    database: &Database,
    cipher: &Option<EnvelopeCipher>,
    workspace_handler: Option<WorkspaceReconcileHandler>,
    observability: memeloop_workspace_control::observability::Observability,
    job_wakeup: Arc<Notify>,
) -> Result<Option<JobWorker<ControlPlaneJobHandler>>, Box<dyn std::error::Error>> {
    let Some(worker_cipher) = cipher.clone() else {
        return Ok(None);
    };
    let webhook_handler =
        WebhookDeliveryHandler::new(database.clone(), worker_cipher, observability)?;
    let handler = Arc::new(ControlPlaneJobHandler::new(
        workspace_handler,
        webhook_handler,
    ));
    Ok(Some(
        JobWorker::new(database.clone(), handler, config.instance_id.clone())
            .with_job_wakeup(job_wakeup),
    ))
}

fn app_state(
    config: &AppConfig,
    database: Database,
    cipher: Option<EnvelopeCipher>,
    kubernetes_client: Option<kube::Client>,
    kubernetes_enabled: bool,
    diagnostics_enabled: bool,
    plugins: PluginRuntime,
) -> Result<AppState, Box<dyn std::error::Error>> {
    let mut state = match cipher {
        Some(cipher) => AppState::with_cipher(config.clone(), database, cipher),
        None => AppState::new(config.clone(), database),
    };
    if let Some(client) = kubernetes_client {
        state.set_kubernetes_client(client);
        if let Ok(ips) = std::env::var("MWC_WORKSPACE_PORT_API_SNAT_IPS_JSON") {
            state.set_workspace_port_snat_ips(serde_json::from_str(&ips)?);
        }
    }
    state.set_plugin_runtime(plugins);
    if let Some(origin) = std::env::var_os("MWC_OIDC_ORIGIN") {
        state
            .configure_oidc(
                &std::env::var("MWC_OIDC_ISSUER")?,
                &std::env::var("MWC_OIDC_CLIENT_ID")?,
                &std::env::var("MWC_OIDC_CLIENT_SECRET")?,
                &origin.into_string().map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "invalid MWC_OIDC_ORIGIN")
                })?,
            )
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    } else if let Ok(origin) = std::env::var("MWC_PORT_LOGIN_ORIGIN") {
        state.set_port_login_origin(&origin)?;
    }
    if diagnostics_enabled {
        state.enable_diagnostics();
    }
    if env_bool("MWC_WORKSPACE_LIVE_MEMORY_RESIZE", false)? {
        state.enable_workspace_live_memory_resize();
    }
    if let Ok(public_key) = std::env::var("MWC_SSH_JUMP_HOST_PUBLIC_KEY") {
        state.set_jump_host_public_key(&public_key)?;
    }
    configure_internal_auth(&mut state, kubernetes_enabled || diagnostics_enabled)?;
    Ok(state)
}

fn configure_process_inspection(
    state: &mut AppState,
    client: Option<kube::Client>,
) -> io::Result<()> {
    let Some(client) = client else {
        return Ok(());
    };
    if env_bool("MWC_PROCESS_INSPECTION_GUARDED", false)? {
        state.enable_guarded_process_inspection(client);
    } else if let Ok(pods) = std::env::var("MWC_PROCESS_INSPECTION_PODS") {
        state.enable_process_inspection(client, &pods);
    } else {
        return Ok(());
    }
    if env_bool("MWC_PROCESS_TERMINATION", false)? {
        state.enable_process_termination();
    }
    Ok(())
}

fn configure_ssh_node_hosts(
    state: &mut AppState,
    observations: Option<WorkspaceObservations>,
) -> Result<(), Box<dyn std::error::Error>> {
    if let (Some(observations), Some(hosts)) = (
        observations,
        std::env::var_os("MWC_INTERNAL_SSH_NODE_HOSTS_JSON"),
    ) {
        let hosts = serde_json::from_str(hosts.to_str().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid MWC_INTERNAL_SSH_NODE_HOSTS_JSON",
            )
        })?)?;
        state
            .set_ssh_node_hosts(observations, hosts)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    }
    Ok(())
}

fn configure_internal_auth(
    state: &mut AppState,
    kubernetes_enabled: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    match std::env::var("MWC_INTERNAL_AUTH_TOKEN") {
        Ok(token) if token.len() >= 32 => state.set_internal_auth_token(&token),
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "MWC_INTERNAL_AUTH_TOKEN must contain at least 32 bytes",
            )
            .into());
        }
        Err(std::env::VarError::NotPresent) if kubernetes_enabled => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "MWC_INTERNAL_AUTH_TOKEN is required when Kubernetes coordination is enabled",
            )
            .into());
        }
        Err(std::env::VarError::NotPresent) => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn internal_listener_address(
    kubernetes_enabled: bool,
    diagnostics_enabled: bool,
) -> Result<Option<std::net::SocketAddr>, Box<dyn std::error::Error>> {
    match std::env::var("MWC_INTERNAL_LISTEN_ADDRESS") {
        Ok(value) => Ok(Some(value.parse()?)),
        Err(std::env::VarError::NotPresent) if kubernetes_enabled => {
            Ok(Some("0.0.0.0:8081".parse()?))
        }
        Err(std::env::VarError::NotPresent) if diagnostics_enabled => {
            Ok(Some("127.0.0.1:8081".parse()?))
        }
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

async fn wait_for_shutdown(mut shutdown: tokio::sync::watch::Receiver<bool>) {
    while !*shutdown.borrow() {
        if shutdown.changed().await.is_err() {
            return;
        }
    }
}

fn env_bool(name: &'static str, default: bool) -> Result<bool, io::Error> {
    match std::env::var(name) {
        Ok(value) if matches!(value.as_str(), "1" | "true") => Ok(true),
        Ok(value) if matches!(value.as_str(), "0" | "false") => Ok(false),
        Ok(value) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{name} must be true, false, 1, or 0; got {value}"),
        )),
        Err(std::env::VarError::NotPresent) => Ok(default),
        Err(error) => Err(io::Error::new(io::ErrorKind::InvalidInput, error)),
    }
}

async fn initialize_runtime_settings(
    database: &Database,
) -> Result<(), Box<dyn std::error::Error>> {
    let concurrency = initial_setting("MWC_INITIAL_JOB_WORKER_CONCURRENCY")?;
    let ratio = initial_setting("MWC_INITIAL_CPU_OVERCOMMIT_RATIO")?;
    if concurrency.is_some() || ratio.is_some() {
        let defaults = RuntimeSettings::default();
        database
            .initialize_runtime_settings(RuntimeSettings {
                job_worker_concurrency: concurrency.unwrap_or(defaults.job_worker_concurrency),
                cpu_overcommit_ratio: ratio.unwrap_or(defaults.cpu_overcommit_ratio),
            })
            .await?;
    }
    Ok(())
}

fn initial_setting(name: &'static str) -> Result<Option<u16>, io::Error> {
    match std::env::var(name) {
        Ok(value) => value
            .parse::<NonZeroU16>()
            .map(|value| Some(value.get()))
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{name} must be an integer from 1 to 65535"),
                )
            }),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(error) => Err(io::Error::new(io::ErrorKind::InvalidInput, error)),
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
}
