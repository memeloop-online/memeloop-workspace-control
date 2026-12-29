use std::{collections::HashSet, sync::Arc, time::Duration};

use super::{
    Api, ApiError, AppState, Client, Deserialize, Json, Path, Permission, Pod, Serialize, State,
    ToSchema, Uuid, WORKSPACE_NAMESPACE, Workspace, principal, runtime_selector, ssh_pod_uid,
    unix_timestamp,
};
use crate::{
    auth::Role,
    storage::{Database, Principal, StorageError},
    workspace_runtime::workspace_short_id_for,
    workspaces::WorkspaceState,
};
use axum::http::{HeaderMap, StatusCode};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use kube::api::AttachParams;
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::Semaphore,
    time::{Instant, timeout, timeout_at},
};

use ApiError::{ProcessSnapshotStale as Stale, ProcessTerminationUnavailable as Unavailable};

// Only send and compile the code needed by this exec in the workspace.
const READ_ONLY: [&str; 3] = ["/bin/sh", "-c", include_str!("processes.sh")];
const SAMPLE_HELPER: &str = concat!(
    include_str!("processes.py"),
    "\n",
    include_str!("processes/sample.py")
);
const TERMINATE_HELPER: &str = concat!(
    include_str!("processes.py"),
    "\n",
    include_str!("processes/terminate.py")
);
const EXEC_TIMEOUT: Duration = Duration::from_secs(4);
// Give a cold interpreter more than one exec window, but never all eight
// seconds: even a hung interpreter must leave time for a read-only snapshot.
const SAMPLE_TIMEOUT: Duration = Duration::from_secs(8);
const FALLBACK_RESERVE: Duration = Duration::from_secs(2);
const TICKET_WRITE_TIMEOUT: Duration = Duration::from_millis(200);

#[derive(Deserialize, Serialize, ToSchema)]
pub(super) struct Process {
    pid: u32,
    name: String,
    rss_bytes: u64,
    /// One-time confirmation for this sample, valid for 60 seconds.
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    termination_token: Option<String>,
}

#[derive(Clone, Copy, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(in crate::api) enum ProcessTerminationReason {
    SignalDenied,
    FallbackSample,
}

pub(super) struct Snapshot<T> {
    pub(super) rows: Vec<T>,
    pub(super) reason: Option<ProcessTerminationReason>,
    pub(super) io_pressure: Option<IoPressure>,
}

#[derive(Clone, Copy, Serialize, ToSchema)]
pub(in crate::api) struct IoPressure {
    /// At least one task stalled on I/O.
    some: IoWaitPercent,
    /// All non-idle tasks stalled on I/O.
    full: IoWaitPercent,
}

/// Percentage of time stalled, averaged over 10, 60 and 300 seconds.
#[derive(Clone, Copy, Serialize, ToSchema)]
pub(in crate::api) struct IoWaitPercent {
    avg10: f64,
    avg60: f64,
    avg300: f64,
}

// Both helpers append the same optional trailer outside the process payload.
// A malformed reading must never invalidate rows or trigger a second exec.
fn split_pressure(body: &str) -> (&str, Option<IoPressure>) {
    let Some((rows, raw)) = body.split_once("\npsi\t") else {
        return (body, None);
    };
    (rows, parse_pressure(raw))
}

fn parse_pressure(raw: &str) -> Option<IoPressure> {
    let averages = |kind: &str| {
        let line = raw
            .lines()
            .find(|line| line.split_ascii_whitespace().next() == Some(kind))?;
        let percent = |prefix: &str| {
            let value = line
                .split_ascii_whitespace()
                .find_map(|field| field.strip_prefix(prefix))?
                .parse::<f64>()
                .ok()?;
            (0.0..=100.0).contains(&value).then_some(value)
        };
        Some(IoWaitPercent {
            avg10: percent("avg10=")?,
            avg60: percent("avg60=")?,
            avg300: percent("avg300=")?,
        })
    };
    Some(IoPressure {
        some: averages("some")?,
        full: averages("full")?,
    })
}

#[derive(Deserialize)]
struct Sample {
    #[serde(flatten)]
    process: Process,
    target: Option<Target>,
}

#[derive(Deserialize, Serialize)]
struct Target {
    pid: u32,
    identity: String,
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(super) struct Container(String);

impl Container {
    pub(super) fn from_pod(pod: &Pod, workspace_id: Uuid) -> Option<Self> {
        let (id, pod_uid) = ssh_pod_uid(pod)?;
        let status = pod
            .status
            .as_ref()?
            .container_statuses
            .as_ref()?
            .iter()
            .find(|c| c.name == "workspace" && c.ready)?;
        let container_id = status.container_id.as_deref()?;
        if id != workspace_id || pod_uid.is_empty() || container_id.is_empty() {
            return None;
        }
        let digest = Sha256::digest(format!("{pod_uid}\0{container_id}"));
        Some(Self(URL_SAFE_NO_PAD.encode(digest)))
    }
}

#[derive(Serialize, Deserialize)]
struct Selection {
    container: Container,
    target: Target,
}

pub(super) fn can_offer_termination(
    enabled: bool,
    actor: &Principal,
    workspace: &Workspace,
) -> bool {
    enabled
        && (actor.user_id == workspace.owner_id
            || actor.system_admin
            || actor.memberships.iter().any(|m| {
                m.organization_id == workspace.organization_id && m.role == Role::OrganizationAdmin
            }))
}

fn may_terminate(enabled: bool, actor: &Principal, workspace: &Workspace) -> bool {
    let org = workspace.organization_id;
    actor.allows(Permission::ReadWorkspace, org)
        && actor.allows(Permission::ConnectWorkspace, org)
        && actor.may_access_workspace_template(workspace.template_id)
        && can_offer_termination(enabled, actor, workspace)
}

pub(in crate::api) struct Inspector {
    pods: Api<Pod>,
    scope: Scope,
    slots: Semaphore,
}

enum Scope {
    Named(HashSet<String>),
    Guarded,
}

fn pod_name(id: Uuid) -> String {
    format!("w-{}-0", workspace_short_id_for(id))
}

impl Inspector {
    pub(in crate::api) fn new(client: Client, pods: &str) -> Self {
        let names = pods.split(',').map(str::to_owned).collect();
        Self::with_scope(client, Scope::Named(names))
    }

    pub(in crate::api) fn guarded(client: Client) -> Self {
        Self::with_scope(client, Scope::Guarded)
    }

    fn with_scope(client: Client, scope: Scope) -> Self {
        Self {
            pods: Api::namespaced(client, WORKSPACE_NAMESPACE),
            scope,
            slots: Semaphore::new(4),
        }
    }

    pub(super) fn supports(&self, workspace: &Workspace) -> bool {
        workspace.state == WorkspaceState::Ready
            && !workspace.template.restricted_ssh
            && match &self.scope {
                Scope::Named(names) => names.contains(&pod_name(workspace.id)),
                Scope::Guarded => true,
            }
    }

    async fn exec(&self, id: Uuid, command: &[&str], target: Option<&Target>) -> Option<String> {
        let params = AttachParams::default()
            .container("workspace")
            .stdin(target.is_some())
            .stderr(false);
        let mut exec = self
            .pods
            .exec(&pod_name(id), command.iter().copied(), &params)
            .await
            .ok()?;
        // Keep stdin open until the remote status arrives (also on older exec protocols).
        let mut stdin = exec.stdin();
        if let Some(target) = target {
            let mut input = serde_json::to_vec(target).ok()?;
            input.push(b'\n');
            stdin.as_mut()?.write_all(&input).await.ok()?;
        }
        let mut body = String::new();
        exec.stdout()?
            .take(4097)
            .read_to_string(&mut body)
            .await
            .ok()?;
        if body.len() > 4096 || exec.take_status()?.await?.status.as_deref() != Some("Success") {
            return None;
        }
        Some(body)
    }

    pub(super) async fn inspect(
        &self,
        database: &Database,
        workspace: &Workspace,
        actor: Uuid,
        container: Option<Container>,
    ) -> Option<Snapshot<Process>> {
        let _slot = self.slots.try_acquire().ok()?;
        // Only opted-in, authorized samples can run the helper's SIGTERM probe.
        // A denied probe still returns valid rows, just without targets.
        let helper = python(SAMPLE_HELPER);
        let Snapshot {
            rows,
            reason,
            io_pressure,
        } = collect_sample(
            Instant::now() + SAMPLE_TIMEOUT,
            container
                .as_ref()
                .map(|_| self.exec(workspace.id, &helper, None)),
            self.exec(workspace.id, &READ_ONLY, None),
        )
        .await?;
        let rows = match container {
            Some(container) if reason.is_none() => {
                issue_tokens(container, rows, async |selections| {
                    let write = database.issue_process_tickets(
                        workspace,
                        actor,
                        selections,
                        unix_timestamp(),
                    );
                    bounded_ticket_write(write).await
                })
                .await
            }
            _ => rows.into_iter().map(|row| row.process).collect(),
        };
        Some(Snapshot {
            rows,
            reason,
            io_pressure,
        })
    }

    async fn send(
        &self,
        selector: &str,
        workspace: Uuid,
        ticket: &Selection,
    ) -> Result<(), ApiError> {
        let _slot = self.slots.try_acquire().map_err(|_| Unavailable)?;
        let pods = self
            .pods
            .list(&super::ListParams::default().labels(selector))
            .await
            .map_err(|_| Unavailable)?;
        let current = pods
            .items
            .iter()
            .find_map(|pod| Container::from_pod(pod, workspace));
        if current.as_ref() != Some(&ticket.container) {
            return Err(Stale);
        }
        let result = self
            .exec(workspace, &python(TERMINATE_HELPER), Some(&ticket.target))
            .await;
        delivery(result.as_deref())
    }
}

async fn collect_sample(
    deadline: Instant,
    primary: Option<impl Future<Output = Option<String>>>,
    fallback: impl Future<Output = Option<String>>,
) -> Option<Snapshot<Sample>> {
    let attempted_primary = primary.is_some();
    if let Some(primary) = primary
        && let Ok(Some(body)) = timeout_at(deadline - FALLBACK_RESERVE, primary).await
        && let Some(sample) = snapshot(&body)
    {
        return Some(sample);
    }
    let now = Instant::now();
    if now >= deadline {
        return None;
    }
    let body = timeout_at(deadline.min(now + EXEC_TIMEOUT), fallback)
        .await
        .ok()??;
    let (body, io_pressure) = split_pressure(&body);
    Some(Snapshot {
        rows: parse(body)?,
        io_pressure,
        reason: attempted_primary.then_some(ProcessTerminationReason::FallbackSample),
    })
}

fn delivery(result: Option<&str>) -> Result<(), ApiError> {
    match result {
        Some("sent\n") => Ok(()),
        Some("stale\n") => Err(Stale),
        _ => Err(Unavailable),
    }
}

fn snapshot(body: &str) -> Option<Snapshot<Sample>> {
    #[derive(Deserialize)]
    struct HelperOutput {
        rows: Vec<Sample>,
        #[serde(default)]
        signal_denied: bool,
    }
    let (body, io_pressure) = split_pressure(body);
    let HelperOutput {
        rows,
        signal_denied,
    } = serde_json::from_str(body).ok()?;
    if !(1..=5).contains(&rows.len()) || rows.iter().any(|r| !valid_name(&r.process.name)) {
        return None;
    }
    Some(Snapshot {
        rows,
        io_pressure,
        reason: signal_denied.then_some(ProcessTerminationReason::SignalDenied),
    })
}

// Ticket persistence is optional: a slow write must not hold up the process list.
async fn bounded_ticket_write(
    write: impl Future<Output = Result<Vec<String>, StorageError>>,
) -> Option<Vec<String>> {
    timeout(TICKET_WRITE_TIMEOUT, write).await.ok()?.ok()
}

async fn issue_tokens(
    container: Container,
    mut rows: Vec<Sample>,
    write: impl AsyncFnOnce(&[String]) -> Option<Vec<String>>,
) -> Vec<Process> {
    let mut selections = Vec::new();
    let mut eligible = Vec::new();
    for row in &mut rows {
        if let Some(target) = row.target.take()
            && target.pid == row.process.pid
            && target.pid > 1
            && let Ok(bytes) = serde_json::to_vec(&Selection {
                container: container.clone(),
                target,
            })
        {
            selections.push(URL_SAFE_NO_PAD.encode(bytes));
            eligible.push(&mut row.process);
        }
    }
    if !selections.is_empty()
        && let Some(tokens) = write(&selections).await
    {
        for (process, token) in eligible.into_iter().zip(tokens) {
            process.termination_token = Some(token);
        }
    }
    rows.into_iter().map(|row| row.process).collect()
}

async fn consume(
    database: &Database,
    token: &str,
    actor: Uuid,
    workspace: Uuid,
) -> Result<Selection, ApiError> {
    // Authenticate the entire token and consume it before parsing its payload.
    if !database
        .consume_process_ticket(token, actor, workspace, unix_timestamp())
        .await
        .map_err(|_| Unavailable)?
    {
        return Err(Stale);
    }
    let (_, encoded) = token.split_once('.').ok_or(Stale)?;
    let bytes = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| Stale)?;
    serde_json::from_slice(&bytes).map_err(|_| Stale)
}

fn python(helper: &'static str) -> [&'static str; 6] {
    ["/usr/bin/python3", "-I", "-S", "-B", "-c", helper]
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(in crate::api) struct TerminateRequest {
    termination_token: String,
}

#[utoipa::path(
    post,
    path = "/api/v1/workspaces/{workspace_id}/processes/terminate",
    params(("workspace_id" = Uuid, Path)),
    request_body = TerminateRequest,
    responses(
        (status = 204, description = "SIGTERM sent; process exit is not guaranteed"),
        (status = 401, body = crate::api::ErrorEnvelope),
        (status = 403, body = crate::api::ErrorEnvelope),
        (status = 409, body = crate::api::ErrorEnvelope),
        (status = 503, body = crate::api::ErrorEnvelope)
    )
)]
pub(in crate::api) async fn terminate(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(workspace_id): Path<Uuid>,
    Json(request): Json<TerminateRequest>,
) -> Result<StatusCode, ApiError> {
    let actor = principal(&state, &headers).await?;
    let workspace = state.database.get_workspace(workspace_id).await?;
    if !may_terminate(state.process_termination, &actor, &workspace) {
        return Err(ApiError::Forbidden);
    }
    let inspector = state
        .process_inspection
        .as_deref()
        .ok_or(ApiError::Forbidden)?;
    if !inspector.supports(&workspace) {
        return Err(Stale);
    }
    let ticket = consume(
        &state.database,
        &request.termination_token,
        actor.user_id,
        workspace_id,
    )
    .await?;
    let selector = runtime_selector(
        &state.config.installation_id,
        std::slice::from_ref(&workspace),
    );
    let attempt = Uuid::now_v7();
    let audit = |action: &'static str, outcome: &'static str| {
        state.database.record_audit(
            Some(actor.user_id),
            Some(workspace.organization_id),
            Some(workspace_id),
            action,
            serde_json::json!({"attempt": attempt, "pid": ticket.target.pid, "outcome": outcome}),
            unix_timestamp(),
        )
    };
    // A disconnect after exec starts must not leave an unaudited signal.
    audit("workspace.process.terminate_requested", "requested")
        .await
        .map_err(|_| Unavailable)?;
    let result = timeout(
        EXEC_TIMEOUT,
        inspector.send(&selector, workspace_id, &ticket),
    )
    .await
    .unwrap_or(Err(Unavailable));
    let outcome = match &result {
        Ok(()) => "sent",
        Err(Stale) => "stale",
        Err(_) => "unconfirmed",
    };
    if audit("workspace.process.terminate", outcome).await.is_err() {
        tracing::warn!(%attempt, %workspace_id, outcome, "process outcome audit unavailable");
    }
    result.map(|()| StatusCode::NO_CONTENT)
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && !name.chars().any(char::is_control)
}

fn parse(body: &str) -> Option<Vec<Sample>> {
    let rows = body
        .lines()
        .map(|line| {
            let mut cols = line.splitn(3, '\t');
            let rss_bytes = cols.next()?.parse::<u64>().ok()?.checked_mul(1024)?;
            let pid = cols.next()?.parse::<u32>().ok()?;
            let name = cols.next()?;
            if !valid_name(name) {
                return None;
            }
            Some(Sample {
                process: Process {
                    pid,
                    name: name.to_owned(),
                    rss_bytes,
                    termination_token: None,
                },
                target: None,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    (1..=5).contains(&rows.len()).then_some(rows)
}

#[cfg(test)]
mod tests;
