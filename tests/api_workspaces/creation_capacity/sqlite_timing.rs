//! Test-only tracing, sharing the create handler and SQLx timings with production.
use std::{
    io::{self, Write},
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{extract::Request, middleware::Next, response::Response};
use memeloop_workspace_control::storage::Database;
use serde_json::{Value, json};
use tokio::task::JoinHandle;
use tracing::Instrument;

pub(super) async fn enable_pool_timing(database: Database) -> Database {
    let Database::Sqlite {
        pool,
        installation_id,
    } = database
    else {
        unreachable!()
    };
    let options = pool.options().clone();
    let connect = pool.connect_options();
    pool.close().await;
    // Use the product connection/pool settings; only turn on SQLx timing events.
    let pool = options
        .acquire_slow_threshold(Duration::ZERO)
        .connect_with((*connect).clone())
        .await
        .unwrap();
    Database::Sqlite {
        pool,
        installation_id,
    }
}

#[derive(Clone, Default)]
pub(super) struct Capture(Arc<Mutex<Vec<u8>>>);

fn seconds(fields: &Value, key: &str) -> f64 {
    fields[key]
        .as_f64()
        .filter(|value| value.is_finite() && *value >= 0.0)
        .unwrap_or_else(|| panic!("missing or invalid timing field: {key}"))
}

impl Write for Capture {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Capture {
    pub(super) fn start() -> Self {
        let capture = Self::default();
        let writer = capture.clone();
        // The workflow runs exactly this one test per process. Install globally so
        // the Tokio workers and SQLx's SQLite connection thread can emit events.
        tracing_subscriber::fmt()
            .json()
            .with_timer(tracing_subscriber::fmt::time::uptime())
            .with_env_filter("mwc_ci_offer=debug,sqlx::pool::acquire=warn,sqlx::query=debug")
            .with_writer(move || writer.clone())
            .try_init()
            .unwrap();
        capture
    }

    pub(super) fn finish(self, count: usize) -> Value {
        let data = std::mem::take(&mut *self.0.lock().unwrap());
        let mut requests = vec![Vec::new(); count];
        let mut heartbeat = Vec::new();
        let mut inflight = 0;
        let mut namespace_high_water = 0;
        for line in data.split(|b| *b == b'\n').filter(|line| !line.is_empty()) {
            let entry: Value = serde_json::from_slice(line).unwrap();
            let fields = &entry["fields"];
            let timestamp = &entry["timestamp"];
            let point = fields["point"].as_str();
            match point {
                Some("wave_complete") => break,
                Some("heartbeat") => {
                    heartbeat.push(json!([timestamp, seconds(fields, "lag_secs")]));
                    continue;
                }
                _ => {}
            }
            let index = fields["index"].as_u64().or_else(|| {
                entry["spans"]
                    .as_array()?
                    .iter()
                    .find_map(|span| span["index"].as_u64())
            });
            let Some(index) = index else { continue };
            let event = match (entry["target"].as_str(), point) {
                (Some("sqlx::pool::acquire"), _) => {
                    // SQLx 0.8.6 spells this field "aquired".
                    json!([
                        timestamp,
                        "pool_acquire",
                        seconds(fields, "aquired_after_secs")
                    ])
                }
                (Some("sqlx::query"), _) => {
                    let statement = fields["db.statement"].as_str().unwrap_or_default();
                    let kind = if statement.contains("FROM injection_items") {
                        "injection_sql"
                    } else {
                        "sql"
                    };
                    json!([timestamp, kind, seconds(fields, "elapsed_secs")])
                }
                (_, Some("namespace_enter")) => {
                    inflight += 1;
                    namespace_high_water = namespace_high_water.max(inflight);
                    json!([timestamp, "namespace_enter"])
                }
                (_, Some("namespace_exit")) => {
                    inflight -= 1;
                    json!([timestamp, "namespace_exit"])
                }
                (_, Some("client_start")) => {
                    json!([timestamp, "client_start", seconds(fields, "lag_secs")])
                }
                (_, Some("client_complete")) => {
                    json!([
                        timestamp,
                        "client_complete",
                        seconds(fields, "latency_secs")
                    ])
                }
                (_, Some(point)) => json!([timestamp, point]),
                _ => continue,
            };
            requests[index as usize].push(event);
        }
        assert!(!heartbeat.is_empty(), "missing runtime timer samples");
        assert_eq!(inflight, 0, "incomplete Namespace timing");
        for request in &requests {
            for mandatory in [
                "client_start",
                "server_enter",
                "namespace_enter",
                "namespace_exit",
                "pool_acquire",
                "injection_sql",
                "server_exit",
                "client_complete",
            ] {
                assert!(
                    request.iter().any(|ev| ev[1] == mandatory),
                    "missing {mandatory}"
                );
            }
        }
        json!({"timestamp": "monotonic process uptime", "requests_by_offer_index": requests,
            "namespace_max_inflight": namespace_high_water, "runtime_timer_lag_seconds": heartbeat})
    }
}

pub(super) async fn trace_request(request: Request, next: Next) -> Response {
    let index = request
        .headers()
        .get("Idempotency-Key")
        .and_then(|value| value.to_str().ok())
        .and_then(|key| key.rsplit_once('-'))
        .and_then(|(prefix, index)| {
            prefix
                .starts_with("offered-")
                .then(|| index.parse::<u64>().ok())
                .flatten()
        });
    let Some(index) = index else {
        return next.run(request).await;
    };
    async {
        tracing::debug!(target: "mwc_ci_offer", point = "server_enter");
        let response = next.run(request).await;
        tracing::debug!(target: "mwc_ci_offer", point = "server_exit");
        response
    }
    .instrument(tracing::debug_span!(target: "mwc_ci_offer", "offer", index))
    .await
}

pub(super) fn heartbeat() -> Option<JoinHandle<()>> {
    tracing::enabled!(target: "mwc_ci_offer", tracing::Level::DEBUG).then(|| {
        tokio::spawn(async {
            let mut timer = tokio::time::interval(Duration::from_millis(20));
            timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                let lag_secs = timer.tick().await.elapsed().as_secs_f64();
                tracing::debug!(target: "mwc_ci_offer", point = "heartbeat",
                    lag_secs);
            }
        })
    })
}
