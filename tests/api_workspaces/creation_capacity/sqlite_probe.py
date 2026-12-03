"""Install runner-only probes into the exact locked SQLx archives."""
import hashlib
import json
from pathlib import Path
import sys
import tarfile
import tomllib


REGISTRY = "registry+https://github.com/rust-lang/crates.io-index"
VERSION = "0.8.6"


def replace(source, anchor, probe):
    if source.count(anchor) != 1:
        raise SystemExit(f"unexpected SQLx source anchor: {anchor.splitlines()[0]}")
    return source.replace(anchor, probe, 1)


def pool_probe(source):
    return replace(
        source,
        """        if self.live.is_some() || self.pool.options.min_connections > 0 {
            crate::rt::spawn(self.return_to_pool());
        }
""",
        """        if self.live.is_some() || self.pool.options.min_connections > 0 {
            let drop_started = Instant::now();
            let returning = self.return_to_pool();
            let spawn_ready = Instant::now();
            crate::rt::spawn(async move {
                let first_poll = Instant::now();
                tracing::warn!(target: "mwc_ci_pool_drop",
                    preparation_secs = (spawn_ready - drop_started).as_secs_f64(),
                    queued_secs = (first_poll - spawn_ready).as_secs_f64());
                returning.await;
            });
        }
""",
    )


WORKER_TYPES = """use std::sync::atomic::AtomicU64;
use std::time::Instant;

struct TimedCommand {
    command: Command,
    span: Span,
    sent: Instant,
    seq: u64,
}

impl TimedCommand {
    fn new(command: Command) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self { command, span: Span::current(), sent: Instant::now(),
            seq: NEXT.fetch_add(1, Ordering::Relaxed) }
    }
}

struct WorkerTiming {
    worker: u64,
    seq: u64,
    kind: u64,
    sent: Instant,
    start: Instant,
    ready: Option<Instant>,
}

impl Drop for WorkerTiming {
    fn drop(&mut self) {
        if self.kind == 0 { return; }
        let end = Instant::now();
        let ready = self.ready.unwrap_or(end);
        tracing::warn!(target: "mwc_ci_sqlite_worker",
            worker = self.worker, seq = self.seq, kind = self.kind,
            dispatch_secs = (self.start - self.sent).as_secs_f64(),
            work_secs = (ready - self.start).as_secs_f64(),
            after_ready_secs = (end - ready).as_secs_f64());
    }
}

"""


def worker_probe(source):
    source = replace(source, "pub(crate) struct ConnectionWorker {", WORKER_TYPES + "pub(crate) struct ConnectionWorker {")
    source = replace(source, "flume::Sender<(Command, tracing::Span)>", "flume::Sender<TimedCommand>")
    source = replace(
        source,
        "                for (cmd, span) in command_rx {\n                    let _guard = span.enter();",
        """                static NEXT_WORKER: AtomicU64 = AtomicU64::new(1);
                let worker = NEXT_WORKER.fetch_add(1, Ordering::Relaxed);
                for TimedCommand { command: cmd, span, sent, seq } in command_rx {
                    let start = Instant::now();
                    let kind = match &cmd {
                        Command::Execute { .. } => 1,
                        Command::Begin { .. } => 2,
                        Command::Commit { .. } => 3,
                        Command::Rollback { .. } => 4,
                        _ => 0,
                    };
                    let mut timing = WorkerTiming { worker, seq, kind, sent, start, ready: None };
                    let _guard = span.enter();""",
    )
    for arm in ("Begin { tx, statement }", "Commit { tx }", "Rollback { tx }"):
        start = source.index(f"                        Command::{arm} => {{")
        target = "                            let res_ok = res.is_ok();"
        ready = source.index(target, start)
        source = source[:ready] + "                            timing.ready = Some(Instant::now());\n" + source[ready:]
    source = replace(
        source,
        """            .send_async((
                Command::Execute {
                    query: query.into(),
                    arguments: args.map(SqliteArguments::into_static),
                    persistent,
                    tx,
                    limit,
                },
                Span::current(),
            ))""",
        """            .send_async(TimedCommand::new(Command::Execute {
                query: query.into(),
                arguments: args.map(SqliteArguments::into_static),
                persistent,
                tx,
                limit,
            }))""",
    )
    source = replace(source, ".send((Command::Rollback { tx: None }, Span::current()))", ".send(TimedCommand::new(Command::Rollback { tx: None }))")
    source = replace(source, ".send_async((Command::UnlockDb, Span::current()))", ".send_async(TimedCommand::new(Command::UnlockDb))")
    source = replace(source, ".send((Command::Shutdown { tx }, Span::current()))", ".send(TimedCommand::new(Command::Shutdown { tx }))")
    # The two helpers use different oneshot APIs, so their full anchors are unique.
    source = replace(
        source,
        """            .send_async((command(tx), Span::current()))
            .await
            .map_err(|_| Error::WorkerCrashed)?;

        rx.await.map_err(|_| Error::WorkerCrashed)""",
        """            .send_async(TimedCommand::new(command(tx)))
            .await
            .map_err(|_| Error::WorkerCrashed)?;

        rx.await.map_err(|_| Error::WorkerCrashed)""",
    )
    return replace(
        source,
        """        let (tx, rx) = rendezvous_oneshot::channel();

        self.command_tx
            .send_async((command(tx), Span::current()))
            .await
            .map_err(|_| Error::WorkerCrashed)?;

        rx.recv().await.map_err(|_| Error::WorkerCrashed)""",
        """        let (tx, rx) = rendezvous_oneshot::channel();
        let command = TimedCommand::new(command(tx));
        let (seq, sent) = (command.seq, command.sent);

        self.command_tx
            .send_async(command)
            .await
            .map_err(|_| Error::WorkerCrashed)?;

        let result = rx.recv().await.map_err(|_| Error::WorkerCrashed);
        tracing::warn!(target: "mwc_ci_sqlite_holder", seq,
            holder_secs = sent.elapsed().as_secs_f64());
        result""",
    )


def patch(package, member, transform):
    src = Path(package["manifest_path"]).parent
    archive = src.parents[2] / "cache" / src.parent.name / f"{src.name}.crate"
    locked, = [p for p in lock if (p["name"], p["version"], p.get("source")) ==
               (package["name"], VERSION, REGISTRY)]
    if hashlib.sha256(archive.read_bytes()).hexdigest() != locked["checksum"]:
        raise SystemExit(f"{src.name} archive does not match Cargo.lock")
    with tarfile.open(archive) as crate:
        original = crate.extractfile(f"{src.name}/{member}").read()
    target = src / member
    if target.read_bytes() != original:
        raise SystemExit(f"{src.name}/{member} does not match locked archive")
    target.write_bytes(transform(original.decode()).encode())


lock = tomllib.loads(Path("Cargo.lock").read_text())["package"]
packages = json.load(sys.stdin)["packages"]
for name, path, apply in (
    ("sqlx-core", "src/pool/connection.rs", pool_probe),
    ("sqlx-sqlite", "src/connection/worker.rs", worker_probe),
):
    package, = [p for p in packages if (p["name"], p["version"], p["source"]) == (name, VERSION, REGISTRY)]
    patch(package, path, apply)
