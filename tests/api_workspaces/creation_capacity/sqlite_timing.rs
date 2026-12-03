//! Test-only SQLx connection lifecycle sampling; never collects SQL or bind values.
use std::{
    fmt,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use memeloop_workspace_control::storage::Database;
use serde::Serialize;
use serde_json::{Value, json};
use tracing::{Event, Subscriber, field};
use tracing_subscriber::{
    Layer, filter::filter_fn, layer::Context, prelude::*, registry::LookupSpan,
};

#[derive(Serialize)]
struct Sample {
    at_secs: f64,
    point: &'static str,
    duration_secs: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    preparation_secs: Option<f64>,
}

#[derive(Serialize)]
struct CommandTiming {
    at_secs: f64,
    seq: u64,
    #[serde(flatten)]
    point: CommandPoint,
}

#[derive(Serialize)]
#[serde(tag = "point", rename_all = "snake_case")]
enum CommandPoint {
    Worker {
        worker: u64,
        kind: u64,
        dispatch_secs: f64,
        work_secs: f64,
        after_ready_secs: f64,
        family: Option<&'static str>,
    },
    Holder {
        holder_secs: f64,
    },
}

#[derive(Clone)]
pub(super) struct Capture {
    origin: Instant,
    samples: Arc<Mutex<Vec<Sample>>>,
    commands: Arc<Mutex<Vec<CommandTiming>>>,
}

impl Capture {
    pub(super) fn start() -> Self {
        let capture = Self {
            origin: Instant::now(),
            samples: Arc::new(Mutex::new(Vec::with_capacity(24_000))),
            commands: Arc::new(Mutex::new(Vec::with_capacity(12_000))),
        };
        // One process per wave; SQLx warnings on any runtime thread use this layer.
        let subscriber =
            tracing_subscriber::registry().with(capture.clone().with_filter(filter_fn(|meta| {
                matches!(
                    meta.target(),
                    "sqlx::pool::acquire"
                        | "mwc_ci_pool_drop"
                        | "mwc_ci_sqlite_worker"
                        | "mwc_ci_sqlite_holder"
                        | "mwc_ci_sqlite_family"
                ) && *meta.level() == tracing::Level::WARN
            })));
        tracing::subscriber::set_global_default(subscriber).unwrap();
        capture
    }

    pub(super) async fn enable(&self, database: Database) -> Database {
        let Database::Sqlite {
            pool,
            installation_id,
        } = database
        else {
            unreachable!()
        };
        let options = pool.options().clone();
        assert_eq!(
            options.get_max_connections(),
            1,
            "lifecycle analysis expects one connection"
        );
        let connect = pool.connect_options();
        pool.close().await;
        let (checkout, release, connect_done) = (self.clone(), self.clone(), self.clone());
        // Preserve the standard pool limit and ping behavior. Emit the existing
        // slow-acquisition event for each acquisition so pending work is observable.
        let pool = options
            .acquire_slow_threshold(Duration::ZERO)
            .before_acquire(move |_, meta| {
                checkout.record(
                    Instant::now(),
                    "checkout",
                    Some(meta.idle_for.as_secs_f64()),
                );
                Box::pin(async { Ok(true) })
            })
            .after_release(move |_, _| {
                release.mark(Instant::now(), "return_start");
                Box::pin(async { Ok(true) })
            })
            .after_connect(move |_, _| {
                connect_done.mark(Instant::now(), "connected");
                Box::pin(async { Ok(()) })
            })
            .connect_with((*connect).clone())
            .await
            .unwrap();
        Database::Sqlite {
            pool,
            installation_id,
        }
    }

    fn record(&self, at: Instant, point: &'static str, duration_secs: Option<f64>) {
        self.push(Sample {
            at_secs: at.duration_since(self.origin).as_secs_f64(),
            point,
            duration_secs,
            preparation_secs: None,
        });
    }

    fn push(&self, sample: Sample) {
        self.samples.lock().unwrap().push(sample);
    }

    pub(super) fn mark(&self, at: Instant, point: &'static str) {
        self.record(at, point, None);
    }

    pub(super) fn finish(self, accepted: usize) -> Value {
        let mut samples = std::mem::take(&mut *self.samples.lock().unwrap());
        samples.sort_unstable_by(|a, b| a.at_secs.total_cmp(&b.at_secs));
        let start = samples
            .iter()
            .position(|sample| sample.point == "wave_start")
            .unwrap();
        let end = samples
            .iter()
            .position(|sample| sample.point == "wave_end")
            .unwrap();
        let wave = &samples[start..=end];
        for point in ["checkout", "return_task_polled", "return_start", "acquired"] {
            assert!(
                wave.iter().any(|sample| sample.point == point),
                "missing pool sample: {point}"
            );
        }
        let connections_before_wave = samples[..start]
            .iter()
            .filter(|sample| sample.point == "connected")
            .count();
        assert!(
            connections_before_wave > 0,
            "missing initial SQLite connection"
        );
        let mut commands = std::mem::take(&mut *self.commands.lock().unwrap());
        commands
            .retain(|item| (samples[start].at_secs..=samples[end].at_secs).contains(&item.at_secs));
        commands.sort_unstable_by(|a, b| a.at_secs.total_cmp(&b.at_secs));
        for kind in [2, 3] {
            assert_eq!(commands.iter().filter(|item| matches!(item.point, CommandPoint::Worker {kind: value, family: Some("create_txn"), ..} if value == kind)).count(),
                accepted, "expected one BEGIN and COMMIT per admitted create");
        }
        for family in [
            "idempotency_expire",
            "idempotency_reserve",
            "idempotency_finish",
        ] {
            assert_eq!(commands.iter().filter(|item| matches!(item.point, CommandPoint::Worker {kind: 1, family: Some(value), ..} if value == family)).count(),
                accepted, "expected one command per admitted create for {family}");
        }
        assert_eq!(
            commands
                .iter()
                .filter(|item| matches!(item.point, CommandPoint::Holder { .. }))
                .count(),
            2 * accepted,
            "missing transaction ACK samples"
        );
        json!({
            "samples": wave,
            "connections_before_wave": connections_before_wave,
            "clock": "monotonic seconds from test capture start",
            "checkout_duration": "time since SQLx recorded the connection idle, includes checkout ping",
            "acquired_duration": "SQLx permit wait plus checkout work",
            "return_task_polled_duration": "spawn-ready to first poll; preparation_secs is Drop-to-spawn-ready",
            "sqlite_commands": commands,
            "sqlite_kinds": {"1": "execute", "2": "begin", "3": "commit", "4": "rollback"},
        })
    }
}

#[derive(Default)]
struct Durations {
    acquire: Option<f64>,
    prepare: Option<f64>,
    queued: Option<f64>,
    seq: u64,
    worker: u64,
    kind: u64,
    dispatch: Option<f64>,
    work: Option<f64>,
    after_ready: Option<f64>,
    holder: Option<f64>,
}

impl field::Visit for Durations {
    fn record_debug(&mut self, _: &field::Field, _: &dyn fmt::Debug) {}

    fn record_u64(&mut self, field: &field::Field, value: u64) {
        match field.name() {
            "seq" => self.seq = value,
            "worker" => self.worker = value,
            "kind" => self.kind = value,
            _ => {}
        }
    }

    fn record_f64(&mut self, field: &field::Field, seconds: f64) {
        let value = Some(seconds).filter(|n| n.is_finite() && *n >= 0.0);
        match field.name() {
            "aquired_after_secs" => self.acquire = value, // SQLx 0.8.6 spelling.
            "preparation_secs" => self.prepare = value,
            "queued_secs" => self.queued = value,
            "dispatch_secs" => self.dispatch = value,
            "work_secs" => self.work = value,
            "after_ready_secs" => self.after_ready = value,
            "holder_secs" => self.holder = value,
            _ => {}
        }
    }
}

impl<S: Subscriber + for<'span> LookupSpan<'span>> Layer<S> for Capture {
    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let at = Instant::now();
        let mut duration = Durations::default();
        event.record(&mut duration);
        let point = match event.metadata().target() {
            "mwc_ci_sqlite_worker" => CommandPoint::Worker {
                worker: duration.worker,
                kind: duration.kind,
                dispatch_secs: duration.dispatch.expect("missing SQLite dispatch duration"),
                work_secs: duration.work.expect("missing SQLite command work duration"),
                after_ready_secs: duration
                    .after_ready
                    .expect("missing SQLite result-ready duration"),
                family: ctx.event_scope(event).and_then(|scope| {
                    scope
                        .filter(|span| span.metadata().target() == "mwc_ci_sqlite_family")
                        .find_map(|span| match span.metadata().name() {
                            name @ ("auth"
                            | "template"
                            | "settings"
                            | "create_injections"
                            | "response_injections"
                            | "create_txn"
                            | "idempotency_expire"
                            | "idempotency_reserve"
                            | "idempotency_finish") => Some(name),
                            _ => None,
                        })
                }),
            },
            "mwc_ci_sqlite_holder" => CommandPoint::Holder {
                holder_secs: duration.holder.expect("missing SQLite holder duration"),
            },
            "mwc_ci_pool_drop" => {
                self.push(Sample {
                    at_secs: at.duration_since(self.origin).as_secs_f64(),
                    point: "return_task_polled",
                    duration_secs: Some(
                        duration
                            .queued
                            .expect("invalid SQLx return scheduling duration"),
                    ),
                    preparation_secs: Some(
                        duration
                            .prepare
                            .expect("invalid SQLx Drop preparation duration"),
                    ),
                });
                return;
            }
            _ => {
                self.record(
                    at,
                    "acquired",
                    Some(duration.acquire.expect("invalid SQLx acquire duration")),
                );
                return;
            }
        };
        assert!(duration.seq > 0, "missing SQLite command sequence");
        self.commands.lock().unwrap().push(CommandTiming {
            at_secs: at.duration_since(self.origin).as_secs_f64(),
            seq: duration.seq,
            point,
        });
    }
}
