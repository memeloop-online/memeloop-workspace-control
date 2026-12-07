use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use futures::{StreamExt, stream};
use serde::Serialize;
use tokio::{
    io::{AsyncRead, AsyncReadExt, BufReader},
    net::TcpStream,
    sync::{mpsc, watch},
    task::JoinHandle,
    time::{Instant as Deadline, timeout_at},
};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::kubernetes::WorkspaceObservations;

const CADENCE: Duration = Duration::from_secs(10);
// Keep the latest sample across the dashboard's 30-second refresh and its jitter.
const EXPIRY: Duration = Duration::from_secs(45);
const SAMPLE_TIMEOUT: Duration = Duration::from_secs(2);
const CONCURRENT: usize = 8;
const QUEUE_SIZE: usize = 32;
const CACHE_SIZE: usize = 1024;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(in crate::api) enum SshEndpointHealth {
    Available,
    Unavailable,
    #[default]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Target {
    workspace_id: Uuid,
    generation: u64,
    uid: String,
    ip: IpAddr,
}

#[derive(Default)]
struct Entry {
    pending: bool,
    sample: Option<(Instant, SshEndpointHealth)>,
}

type Cache = Arc<Mutex<HashMap<Target, Entry>>>;

#[derive(Clone)]
pub(in crate::api) struct Sampler {
    observations: WorkspaceObservations,
    queue: mpsc::Sender<Target>,
    cache: Cache,
}

impl Sampler {
    pub(in crate::api) fn spawn(
        observations: WorkspaceObservations,
        mut shutdown: watch::Receiver<bool>,
    ) -> (Self, JoinHandle<()>) {
        let (queue, receiver) = mpsc::channel(QUEUE_SIZE);
        let cache = Cache::default();
        let worker_cache = cache.clone();
        let worker_observations = observations.clone();
        let task = tokio::spawn(async move {
            if *shutdown.borrow() {
                return;
            }
            let samples = stream::unfold(receiver, |mut receiver| async {
                receiver.recv().await.map(|target| (target, receiver))
            })
            .for_each_concurrent(CONCURRENT, |target: Target| {
                let cache = worker_cache.clone();
                let observations = worker_observations.clone();
                async move {
                    let result = if is_current(&observations, &target) {
                        sample(SocketAddr::new(target.ip, 2222), SAMPLE_TIMEOUT).await
                    } else {
                        SshEndpointHealth::Unknown
                    };
                    if let Some(entry) = cache
                        .lock()
                        .expect("SSH health cache poisoned")
                        .get_mut(&target)
                    {
                        entry.pending = false;
                        entry.sample = Some((Instant::now(), result));
                    }
                }
            });
            tokio::select! {
                _ = shutdown.changed() => {}
                _ = samples => {}
            }
        });
        (
            Self {
                observations,
                queue,
                cache,
            },
            task,
        )
    }

    /// A runtime read returns cached data and may request a future sample.
    pub(in crate::api) fn observe(
        &self,
        workspace_id: Uuid,
        generation: u64,
        observed_uid: &str,
    ) -> SshEndpointHealth {
        let Some((uid, ip)) = self.observations.ssh_probe_target(workspace_id, generation) else {
            return SshEndpointHealth::Unknown;
        };
        if uid != observed_uid {
            return SshEndpointHealth::Unknown;
        }
        observe_target(
            &self.cache,
            &self.queue,
            Target {
                workspace_id,
                generation,
                uid,
                ip,
            },
            Instant::now(),
        )
    }
}

fn observe_target(
    cache: &Cache,
    queue: &mpsc::Sender<Target>,
    target: Target,
    now: Instant,
) -> SshEndpointHealth {
    let mut cache = cache.lock().expect("SSH health cache poisoned");
    let observed = cache
        .get(&target)
        .and_then(|entry| entry.sample)
        .filter(|(when, _)| now.saturating_duration_since(*when) < EXPIRY)
        .map(|(_, health)| health)
        .unwrap_or_default();
    if cache.get(&target).is_some_and(|entry| {
        entry.pending
            || entry
                .sample
                .is_some_and(|(when, _)| now.saturating_duration_since(when) < CADENCE)
    }) {
        return observed;
    }
    if cache.len() >= CACHE_SIZE && !cache.contains_key(&target) {
        cache.retain(|_, entry| {
            entry.pending
                || entry
                    .sample
                    .is_some_and(|(when, _)| now.saturating_duration_since(when) < EXPIRY)
        });
    }
    if (cache.len() < CACHE_SIZE || cache.contains_key(&target))
        && queue.try_send(target.clone()).is_ok()
    {
        cache.entry(target).or_default().pending = true;
    }
    observed
}

fn is_current(observations: &WorkspaceObservations, target: &Target) -> bool {
    observations
        .ssh_probe_target(target.workspace_id, target.generation)
        .is_some_and(|(uid, ip)| uid == target.uid && ip == target.ip)
}

async fn sample(endpoint: SocketAddr, budget: Duration) -> SshEndpointHealth {
    let deadline = Deadline::now() + budget;
    let Ok(Ok(socket)) = timeout_at(deadline, TcpStream::connect(endpoint)).await else {
        // A denied or unreachable path from the control plane says nothing
        // about SSH availability from the user's configured route.
        return SshEndpointHealth::Unknown;
    };
    match timeout_at(deadline, read_identification(socket)).await {
        Ok(true) => SshEndpointHealth::Available,
        Ok(false) => SshEndpointHealth::Unknown,
        Err(_) => SshEndpointHealth::Unavailable,
    }
}

async fn read_identification(socket: impl AsyncRead + Unpin) -> bool {
    let mut reader = BufReader::with_capacity(256, socket);
    let mut line = Vec::with_capacity(255);
    // SSH permits notices before identification. Bound both line and total size.
    for _ in 0..1024 {
        let Ok(byte) = reader.read_u8().await else {
            return false;
        };
        line.push(byte);
        if line.len() > 255 {
            return false;
        }
        if byte == b'\n' {
            if line.starts_with(b"SSH-") {
                return line
                    .strip_prefix(b"SSH-2.0-")
                    .and_then(|rest| rest.strip_suffix(b"\r\n"))
                    .is_some_and(|rest| {
                        let software = rest.split(|byte| *byte == b' ').next().unwrap_or_default();
                        !software.is_empty() && software.iter().all(u8::is_ascii_graphic)
                    });
            }
            line.clear();
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{io::AsyncWriteExt, net::TcpListener};

    #[tokio::test]
    async fn accepted_tcp_without_identification_is_unavailable_until_ssh_responds() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (silent, _) = listener.accept().await.unwrap();
            // Keep the first socket open while accepting the retry.
            let (mut recovered, _) = listener.accept().await.unwrap();
            recovered
                .write_all(b"notice\r\nSSH-2.0-OpenSSH_9.2\r\n")
                .await
                .unwrap();
            drop(silent);
        });
        assert_eq!(
            sample(endpoint, Duration::from_millis(100)).await,
            SshEndpointHealth::Unavailable
        );
        assert_eq!(
            sample(endpoint, Duration::from_secs(2)).await,
            SshEndpointHealth::Available
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn a_non_ssh_response_is_inconclusive() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
        });
        assert_eq!(
            sample(endpoint, Duration::from_secs(2)).await,
            SshEndpointHealth::Unknown
        );
        server.await.unwrap();
    }

    #[test]
    fn cached_samples_are_coalesced_and_do_not_survive_expiry_or_pod_replacement() {
        let cache = Cache::default();
        let (queue, mut receiver) = mpsc::channel(QUEUE_SIZE);
        let now = Instant::now();
        let original = Target {
            workspace_id: Uuid::nil(),
            generation: 1,
            uid: "original".into(),
            ip: "192.0.2.1".parse().unwrap(),
        };
        assert_eq!(
            observe_target(&cache, &queue, original.clone(), now),
            SshEndpointHealth::Unknown
        );
        observe_target(&cache, &queue, original.clone(), now);
        assert_eq!(receiver.try_recv().unwrap(), original);
        assert!(receiver.try_recv().is_err());
        cache.lock().unwrap().insert(
            original.clone(),
            Entry {
                pending: false,
                sample: Some((now, SshEndpointHealth::Unavailable)),
            },
        );
        assert_eq!(
            observe_target(&cache, &queue, original.clone(), now),
            SshEndpointHealth::Unavailable
        );
        assert!(receiver.try_recv().is_err());
        assert_eq!(
            observe_target(
                &cache,
                &queue,
                original.clone(),
                now + Duration::from_secs(32)
            ),
            SshEndpointHealth::Unavailable
        );
        assert_eq!(receiver.try_recv().unwrap(), original);
        let replacement = Target {
            uid: "replacement".into(),
            ..original.clone()
        };
        assert_eq!(
            observe_target(&cache, &queue, replacement.clone(), now),
            SshEndpointHealth::Unknown
        );
        assert_eq!(receiver.try_recv().unwrap(), replacement);
        assert_eq!(
            observe_target(&cache, &queue, original, now + EXPIRY),
            SshEndpointHealth::Unknown
        );
    }
}
